import { execFile } from 'child_process';
import * as crypto from 'crypto';
import * as fs from 'fs';
import * as https from 'https';
import * as path from 'path';
import { promisify } from 'util';
import * as vscode from 'vscode';
import {
  assertHttpsUrl,
  CARGO_INSTALL_COMMAND,
  getReleaseAsset,
  type GitHubRelease,
  INSTALL_GUIDE_URL,
  parseSha256Sums,
  releaseApiUrls,
  RELEASES_PAGE_URL,
  RUSTUP_POSIX_COMMAND,
  RUSTUP_URL,
  selectReleaseAssets,
  type ReleaseAssetSpec,
} from './release';
import {
  DEFAULT_SERVER_COMMAND,
  defaultFileExists,
  isDefaultServerSetting,
  managedServerBinaryPath,
  resolveCargoPath,
} from './server';

const execFileAsync = promisify(execFile);
const MAX_REDIRECTS = 5;

export interface DownloadResult {
  binaryPath: string;
  tagName: string;
}

class HttpStatusError extends Error {
  constructor(
    public readonly statusCode: number,
    public readonly url: string,
  ) {
    super(`HTTP ${statusCode} fetching ${url}`);
    this.name = 'HttpStatusError';
  }
}

class CancelledError extends Error {
  constructor() {
    super('Operation cancelled by user');
    this.name = 'CancelledError';
  }
}

function userAgent(extensionVersion: string): string {
  return `knav-vscode/${extensionVersion}`;
}

function httpsGetResponse(
  rawUrl: string,
  headers: Record<string, string>,
  token?: vscode.CancellationToken,
  redirectsLeft = MAX_REDIRECTS,
): Promise<import('http').IncomingMessage> {
  return new Promise((resolve, reject) => {
    if (token?.isCancellationRequested) {
      reject(new CancelledError());
      return;
    }

    let parsed: URL;
    try {
      parsed = assertHttpsUrl(rawUrl);
    } catch (err) {
      reject(err);
      return;
    }

    const req = https.get(
      parsed,
      {
        headers,
        timeout: 30_000,
      },
      (res) => {
        const status = res.statusCode ?? 0;
        const location = res.headers.location;
        if (status >= 300 && status < 400 && location) {
          res.resume();
          if (redirectsLeft <= 0) {
            reject(new Error(`Too many redirects fetching ${rawUrl}`));
            return;
          }
          const nextUrl = new URL(location, parsed).toString();
          const nextHeaders = { ...headers };
          // Drop GitHub API Accept header when redirected to asset storage.
          if (new URL(nextUrl).hostname !== parsed.hostname) {
            delete nextHeaders.Accept;
          }
          httpsGetResponse(nextUrl, nextHeaders, token, redirectsLeft - 1).then(resolve, reject);
          return;
        }

        if (status < 200 || status >= 300) {
          res.resume();
          reject(new HttpStatusError(status, rawUrl));
          return;
        }

        resolve(res);
      },
    );

    const cancelSub = token?.onCancellationRequested(() => {
      req.destroy(new CancelledError());
    });

    req.on('timeout', () => {
      req.destroy(new Error(`Timed out connecting to ${parsed.hostname}`));
    });
    req.on('error', (err) => {
      cancelSub?.dispose();
      reject(err);
    });
    req.on('close', () => {
      cancelSub?.dispose();
    });
  });
}

async function fetchText(
  url: string,
  headers: Record<string, string>,
  token?: vscode.CancellationToken,
): Promise<string> {
  const res = await httpsGetResponse(url, headers, token);
  return new Promise((resolve, reject) => {
    const chunks: Buffer[] = [];
    const cancelSub = token?.onCancellationRequested(() => {
      res.destroy(new CancelledError());
    });
    res.on('data', (chunk: Buffer) => chunks.push(chunk));
    res.on('end', () => {
      cancelSub?.dispose();
      resolve(Buffer.concat(chunks).toString('utf8'));
    });
    res.on('error', (err) => {
      cancelSub?.dispose();
      reject(err);
    });
  });
}

async function downloadToFile(
  url: string,
  destPath: string,
  headers: Record<string, string>,
  onProgress?: (downloadedBytes: number, totalBytes: number | undefined) => void,
  token?: vscode.CancellationToken,
): Promise<void> {
  const res = await httpsGetResponse(url, headers, token);
  const totalHeader = res.headers['content-length'];
  const totalBytes = totalHeader ? Number.parseInt(totalHeader, 10) : undefined;
  const knownTotal = totalBytes && Number.isFinite(totalBytes) && totalBytes > 0 ? totalBytes : undefined;

  await fs.promises.mkdir(path.dirname(destPath), { recursive: true });
  const fileStream = fs.createWriteStream(destPath);

  let downloaded = 0;
  await new Promise<void>((resolve, reject) => {
    const fail = (err: Error) => {
      res.destroy();
      fileStream.destroy();
      reject(err);
    };

    const cancelSub = token?.onCancellationRequested(() => {
      fail(new CancelledError());
    });

    res.on('data', (chunk: Buffer) => {
      downloaded += chunk.length;
      onProgress?.(downloaded, knownTotal);
    });
    res.on('error', (err) => {
      cancelSub?.dispose();
      fail(err);
    });
    fileStream.on('error', (err) => {
      cancelSub?.dispose();
      fail(err);
    });
    fileStream.on('finish', () => {
      cancelSub?.dispose();
      resolve();
    });
    res.pipe(fileStream);
  });
}

async function computeFileSha256(filePath: string): Promise<string> {
  return new Promise((resolve, reject) => {
    const hash = crypto.createHash('sha256');
    const stream = fs.createReadStream(filePath);
    stream.on('data', (chunk) => hash.update(chunk));
    stream.on('end', () => resolve(hash.digest('hex').toLowerCase()));
    stream.on('error', reject);
  });
}

async function extractArchive(
  spec: ReleaseAssetSpec,
  archivePath: string,
  destDir: string,
): Promise<void> {
  await fs.promises.mkdir(destDir, { recursive: true });
  if (spec.archiveFormat === 'tar.gz') {
    await execFileAsync('tar', ['-xzf', archivePath, '-C', destDir]);
    return;
  }

  // Windows zip archive: prefer built-in bsdtar, fall back to PowerShell Expand-Archive.
  try {
    await execFileAsync('tar', ['-xf', archivePath, '-C', destDir]);
  } catch {
    if (process.platform === 'win32') {
      await execFileAsync('powershell.exe', [
        '-NoProfile',
        '-NonInteractive',
        '-Command',
        `Expand-Archive -LiteralPath '${archivePath.replace(/'/g, "''")}' -DestinationPath '${destDir.replace(/'/g, "''")}' -Force`,
      ]);
    } else {
      await execFileAsync('unzip', ['-o', archivePath, '-d', destDir]);
    }
  }
}

async function findFileRecursive(dir: string, targetName: string): Promise<string | undefined> {
  const entries = await fs.promises.readdir(dir, { withFileTypes: true });
  for (const entry of entries) {
    const full = path.join(dir, entry.name);
    if (entry.isFile() && entry.name === targetName) {
      return full;
    }
    if (entry.isDirectory()) {
      const nested = await findFileRecursive(full, targetName);
      if (nested) {
        return nested;
      }
    }
  }
  return undefined;
}

/**
 * Atomically replace the managed binary. On macOS ARM64, unlinking first is
 * mandatory so the kernel does not SIGKILL the binary due to a stale vnode
 * code-signature cache.
 */
async function installExtractedBinary(sourcePath: string, destPath: string): Promise<void> {
  await fs.promises.mkdir(path.dirname(destPath), { recursive: true });
  try {
    await fs.promises.unlink(destPath);
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code !== 'ENOENT') {
      throw err;
    }
  }

  try {
    await fs.promises.rename(sourcePath, destPath);
  } catch {
    await fs.promises.copyFile(sourcePath, destPath);
  }

  if (process.platform !== 'win32') {
    await fs.promises.chmod(destPath, 0o755);
  }
}

async function fetchMatchingRelease(
  extensionVersion: string,
  spec: ReleaseAssetSpec,
  outputChannel: vscode.LogOutputChannel | undefined,
  token?: vscode.CancellationToken,
): Promise<{ tagName: string; archiveUrl: string; checksumsUrl?: string }> {
  const headers = {
    'User-Agent': userAgent(extensionVersion),
    Accept: 'application/vnd.github+json',
  };

  let lastErr: unknown;
  for (const apiUrl of releaseApiUrls(extensionVersion)) {
    try {
      outputChannel?.appendLine(`[knav] checking release metadata: ${apiUrl}`);
      const raw = await fetchText(apiUrl, headers, token);
      const release = JSON.parse(raw) as GitHubRelease;
      const selected = selectReleaseAssets(release, spec.archiveName);
      if (selected) {
        return selected;
      }
      lastErr = new Error(
        `Release ${release.tag_name} does not contain asset ${spec.archiveName}.`,
      );
    } catch (err) {
      if (err instanceof CancelledError) {
        throw err;
      }
      if (err instanceof HttpStatusError && err.statusCode === 404) {
        lastErr = err;
        continue;
      }
      throw err;
    }
  }

  throw (
    lastErr ??
    new Error(`No published GitHub release contains ${spec.archiveName} yet.`)
  );
}

/**
 * Download the prebuilt `knav` binary from GitHub Releases into extension
 * global storage (`<globalStorageUri>/bin/knav[.exe]`), verifying SHA-256 when
 * `SHA256SUMS.txt` is published alongside the release.
 */
export async function downloadPrebuiltServer(
  context: vscode.ExtensionContext,
  outputChannel: vscode.LogOutputChannel | undefined,
): Promise<DownloadResult | undefined> {
  const spec = getReleaseAsset(process.platform, process.arch);
  if (!spec) {
    void vscode.window.showErrorMessage(
      `No prebuilt knav binary is available for ${process.platform}/${process.arch}. Please install via Cargo instead.`,
    );
    return undefined;
  }

  const extensionVersion = String(context.extension.packageJSON?.version ?? '0.1.0');
  const storageDir = context.globalStorageUri.fsPath;
  const destBinary = managedServerBinaryPath(storageDir);
  const tmpDir = path.join(storageDir, 'tmp', `download-${Date.now()}`);
  const archivePath = path.join(tmpDir, spec.archiveName);
  const extractDir = path.join(tmpDir, 'extracted');

  try {
    return await vscode.window.withProgress(
      {
        location: vscode.ProgressLocation.Notification,
        title: 'knav',
        cancellable: true,
      },
      async (progress, token) => {
        progress.report({ message: 'Finding latest release...' });
        const selected = await fetchMatchingRelease(
          extensionVersion,
          spec,
          outputChannel,
          token,
        );

        progress.report({ message: `Downloading ${spec.archiveName} (${selected.tagName})...` });
        outputChannel?.appendLine(
          `[knav] downloading ${selected.archiveUrl} -> ${archivePath}`,
        );

        let lastPct = 0;
        await downloadToFile(
          selected.archiveUrl,
          archivePath,
          { 'User-Agent': userAgent(extensionVersion) },
          (downloaded, total) => {
            if (total && total > 0) {
              const pct = Math.min(100, Math.floor((downloaded / total) * 100));
              if (pct > lastPct) {
                const increment = pct - lastPct;
                lastPct = pct;
                progress.report({
                  increment,
                  message: `Downloading ${spec.archiveName} (${pct}%)...`,
                });
              }
            }
          },
          token,
        );

        if (selected.checksumsUrl) {
          progress.report({ message: 'Verifying SHA-256 checksum...' });
          const sumsText = await fetchText(
            selected.checksumsUrl,
            { 'User-Agent': userAgent(extensionVersion) },
            token,
          );
          const sums = parseSha256Sums(sumsText);
          const expected = sums.get(spec.archiveName);
          if (!expected) {
            // A configured checksum manifest without our archive must fail closed:
            // silently installing an unverified binary is not acceptable.
            throw new Error(
              `Checksum manifest ${selected.checksumsUrl} has no entry for ${spec.archiveName}; refusing to install an unverified binary.`,
            );
          }
          const actual = await computeFileSha256(archivePath);
          if (actual !== expected) {
            throw new Error(
              `Checksum mismatch for ${spec.archiveName}: expected ${expected}, got ${actual}`,
            );
          }
          outputChannel?.appendLine(`[knav] SHA-256 verified (${actual})`);
        }

        progress.report({ message: 'Extracting knav binary...' });
        await extractArchive(spec, archivePath, extractDir);

        const extractedBinary = await findFileRecursive(extractDir, spec.binaryName);
        if (!extractedBinary) {
          throw new Error(
            `Archive ${spec.archiveName} did not contain ${spec.binaryName}.`,
          );
        }

        await installExtractedBinary(extractedBinary, destBinary);
        await fs.promises.writeFile(
          path.join(path.dirname(destBinary), 'version.txt'),
          `${selected.tagName}\n`,
          'utf8',
        );

        outputChannel?.appendLine(
          `[knav] installed ${selected.tagName} to ${destBinary}`,
        );
        return { binaryPath: destBinary, tagName: selected.tagName };
      },
    );
  } catch (err) {
    if (err instanceof CancelledError) {
      outputChannel?.appendLine('[knav] binary download cancelled by user');
      return undefined;
    }
    outputChannel?.appendLine(`[knav] download failed: ${String(err)}`);
    throw err;
  } finally {
    await fs.promises.rm(tmpDir, { recursive: true, force: true }).catch(() => undefined);
  }
}

/**
 * Guide the user through installing `knav` via `cargo install knav`.
 * Detects whether `cargo` is already available; if not, guides Rustup setup.
 */
export async function runCargoInstallFlow(
  context: vscode.ExtensionContext,
  outputChannel: vscode.LogOutputChannel | undefined,
  onRestartRequested: () => Promise<void>,
): Promise<void> {
  const cargoPath = resolveCargoPath();

  if (!cargoPath) {
    const canDownload = getReleaseAsset(process.platform, process.arch) !== undefined;
    const buttons: string[] = [];
    if (canDownload) {
      buttons.push('Download Prebuilt Binary');
    }
    buttons.push('Install Rust (rustup.rs)');
    if (process.platform !== 'win32') {
      buttons.push('Copy Rustup Command');
    }
    buttons.push('Install Guide');

    const choice = await vscode.window.showWarningMessage(
      'Cargo (Rust) was not found on this machine. Install Rust from rustup.rs first, or download a prebuilt knav binary without installing Rust.',
      ...buttons,
    );

    if (choice === 'Download Prebuilt Binary') {
      await handleDownloadAndStart(context, outputChannel, onRestartRequested);
    } else if (choice === 'Install Rust (rustup.rs)') {
      await vscode.env.openExternal(vscode.Uri.parse(RUSTUP_URL));
    } else if (choice === 'Copy Rustup Command') {
      await vscode.env.clipboard.writeText(RUSTUP_POSIX_COMMAND);
      void vscode.window.showInformationMessage(
        `Copied Rustup install command. After installing Rust, run "${CARGO_INSTALL_COMMAND}" and click "Restart knav".`,
        'Restart knav',
      ).then((next) => {
        if (next === 'Restart knav') {
          void onRestartRequested();
        }
      });
    } else if (choice === 'Install Guide') {
      await vscode.env.openExternal(vscode.Uri.parse(INSTALL_GUIDE_URL));
    }
    return;
  }

  outputChannel?.appendLine(`[knav] starting Cargo install using ${cargoPath}`);
  const terminal = vscode.window.createTerminal({ name: 'knav installer' });
  terminal.show(true);
  const quotedCargo = cargoPath.includes(' ') ? `"${cargoPath}"` : cargoPath;
  terminal.sendText(`${quotedCargo} install knav`, true);

  const closeListener = vscode.window.onDidCloseTerminal((closed) => {
    if (closed === terminal) {
      closeListener.dispose();
      void onRestartRequested();
    }
  });

  const choice = await vscode.window.showInformationMessage(
    `Running "${CARGO_INSTALL_COMMAND}" in the terminal. When it finishes, click "Restart knav" to start the language server.`,
    'Restart knav',
  );
  if (choice === 'Restart knav') {
    closeListener.dispose();
    await onRestartRequested();
  }
}

/**
 * Let the user browse for an existing `knav` executable and save it to
 * `knav.serverPath`.
 */
export async function locateExistingBinary(
  outputChannel: vscode.LogOutputChannel | undefined,
): Promise<boolean> {
  const picked = await vscode.window.showOpenDialog({
    canSelectFiles: true,
    canSelectFolders: false,
    canSelectMany: false,
    openLabel: 'Select knav binary',
    title: 'Select the knav language server executable',
  });
  if (!picked || picked.length === 0) {
    return false;
  }

  const chosenPath = picked[0].fsPath;
  if (!defaultFileExists(chosenPath)) {
    void vscode.window.showErrorMessage(
      `Selected file is not executable: "${chosenPath}".`,
    );
    return false;
  }

  const config = vscode.workspace.getConfiguration('knav');
  await config.update('serverPath', chosenPath, vscode.ConfigurationTarget.Global);
  outputChannel?.appendLine(`[knav] updated knav.serverPath to ${chosenPath}`);
  void vscode.window.showInformationMessage(`knav server path set to "${chosenPath}".`);
  return true;
}

export async function handleDownloadAndStart(
  context: vscode.ExtensionContext,
  outputChannel: vscode.LogOutputChannel | undefined,
  onRestartRequested: () => Promise<void>,
  configured?: string,
): Promise<void> {
  try {
    const result = await downloadPrebuiltServer(context, outputChannel);
    if (!result) {
      return;
    }

    // If the user previously had a broken custom `knav.serverPath`, reset it to
    // the default `knav` so the newly downloaded managed binary is picked up.
    if (configured && !isDefaultServerSetting(configured)) {
      const config = vscode.workspace.getConfiguration('knav');
      await config.update(
        'serverPath',
        DEFAULT_SERVER_COMMAND,
        vscode.ConfigurationTarget.Global,
      );
    }

    void vscode.window.showInformationMessage(
      `Installed knav ${result.tagName}. Starting language server...`,
    );
    await onRestartRequested();
  } catch (err) {
    const message = err instanceof Error ? err.message : String(err);
    const choice = await vscode.window.showErrorMessage(
      `Could not download prebuilt knav binary (${message}). You can install via Cargo or locate an existing binary instead.`,
      'Install via Cargo',
      'Locate Binary...',
      'Open Releases',
      'Show Output',
    );
    if (choice === 'Install via Cargo') {
      await runCargoInstallFlow(context, outputChannel, onRestartRequested);
    } else if (choice === 'Locate Binary...') {
      await locateExistingBinary(outputChannel);
    } else if (choice === 'Open Releases') {
      await vscode.env.openExternal(vscode.Uri.parse(RELEASES_PAGE_URL));
    } else if (choice === 'Show Output') {
      outputChannel?.show(true);
    }
  }
}

interface SetupQuickPickItem extends vscode.QuickPickItem {
  action: 'download' | 'cargo' | 'locate' | 'settings' | 'guide';
}

/**
 * Interactive QuickPick setup menu invoked by `knav.installServer` or from the
 * missing-binary notification / status bar item.
 */
export async function openSetupWizard(
  context: vscode.ExtensionContext,
  outputChannel: vscode.LogOutputChannel | undefined,
  configured: string,
  onRestartRequested: () => Promise<void>,
): Promise<void> {
  const spec = getReleaseAsset(process.platform, process.arch);
  const cargoPath = resolveCargoPath();
  const items: SetupQuickPickItem[] = [];

  if (spec) {
    items.push({
      label: '$(cloud-download) Download prebuilt knav binary',
      description: 'Recommended — no Rust toolchain required',
      detail: `Downloads ${spec.archiveName} from GitHub Releases into VS Code storage`,
      action: 'download',
    });
  }

  items.push({
    label: `$(terminal) Install via Cargo (${CARGO_INSTALL_COMMAND})`,
    description: cargoPath ? 'cargo detected' : 'requires Rust / rustup',
    detail: cargoPath
      ? `Runs "${CARGO_INSTALL_COMMAND}" in a VS Code terminal`
      : 'Guides you to install Rust via rustup.rs, then installs knav from crates.io',
    action: 'cargo',
  });

  items.push({
    label: '$(folder-opened) Locate existing knav binary...',
    description: 'Browse filesystem',
    detail: 'Choose an already-installed knav executable and save it to knav.serverPath',
    action: 'locate',
  });

  items.push({
    label: '$(gear) Open knav.serverPath setting',
    detail: `Current value: "${configured}"`,
    action: 'settings',
  });

  items.push({
    label: '$(book) Open installation guide',
    description: 'GitHub',
    detail: INSTALL_GUIDE_URL,
    action: 'guide',
  });

  const picked = await vscode.window.showQuickPick(items, {
    title: 'knav Language Server Setup',
    placeHolder: 'Choose how to install or configure the knav language server binary',
  });
  if (!picked) {
    return;
  }

  switch (picked.action) {
    case 'download':
      await handleDownloadAndStart(context, outputChannel, onRestartRequested, configured);
      break;
    case 'cargo':
      await runCargoInstallFlow(context, outputChannel, onRestartRequested);
      break;
    case 'locate':
      await locateExistingBinary(outputChannel);
      break;
    case 'settings':
      await vscode.commands.executeCommand('workbench.action.openSettings', 'knav.serverPath');
      break;
    case 'guide':
      await vscode.env.openExternal(vscode.Uri.parse(INSTALL_GUIDE_URL));
      break;
  }
}

/**
 * Actionable onboarding prompt shown when `knav` cannot be found on activation.
 */
export async function promptMissingBinary(
  context: vscode.ExtensionContext,
  outputChannel: vscode.LogOutputChannel | undefined,
  configured: string,
  onRestartRequested: () => Promise<void>,
): Promise<void> {
  const isDefault = isDefaultServerSetting(configured);
  const spec = getReleaseAsset(process.platform, process.arch);

  if (!isDefault) {
    const buttons = spec
      ? ['Locate Binary...', 'Download knav', 'Open Settings']
      : ['Locate Binary...', 'Open Settings', 'Install via Cargo'];
    const choice = await vscode.window.showErrorMessage(
      `Configured knav server binary not found: "${configured}".`,
      ...buttons,
    );
    if (choice === 'Locate Binary...') {
      await locateExistingBinary(outputChannel);
    } else if (choice === 'Download knav') {
      await handleDownloadAndStart(context, outputChannel, onRestartRequested, configured);
    } else if (choice === 'Install via Cargo') {
      await runCargoInstallFlow(context, outputChannel, onRestartRequested);
    } else if (choice === 'Open Settings') {
      await vscode.commands.executeCommand('workbench.action.openSettings', 'knav.serverPath');
    }
    return;
  }

  if (spec) {
    const choice = await vscode.window.showWarningMessage(
      'knav language server binary was not found. Download the prebuilt binary now (no Rust required), or install it via Cargo?',
      'Download knav',
      'Install via Cargo',
      'More Options...',
    );
    if (choice === 'Download knav') {
      await handleDownloadAndStart(context, outputChannel, onRestartRequested, configured);
    } else if (choice === 'Install via Cargo') {
      await runCargoInstallFlow(context, outputChannel, onRestartRequested);
    } else if (choice === 'More Options...') {
      await openSetupWizard(context, outputChannel, configured, onRestartRequested);
    }
    return;
  }

  const choice = await vscode.window.showWarningMessage(
    `knav language server binary was not found (no prebuilt binary for ${process.platform}/${process.arch}). Install via Cargo or locate an existing binary?`,
    'Install via Cargo',
    'Locate Binary...',
    'Install Guide',
  );
  if (choice === 'Install via Cargo') {
    await runCargoInstallFlow(context, outputChannel, onRestartRequested);
  } else if (choice === 'Locate Binary...') {
    await locateExistingBinary(outputChannel);
  } else if (choice === 'Install Guide') {
    await vscode.env.openExternal(vscode.Uri.parse(INSTALL_GUIDE_URL));
  }
}

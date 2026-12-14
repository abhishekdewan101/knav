import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

/** Default executable name used when `knav.serverPath` is empty. */
export const DEFAULT_SERVER_COMMAND = 'knav';

export interface ResolveServerPathOptions {
  /** Value of `PATH` (injectable for tests). */
  envPath?: string;
  /** Value of `PATHEXT` on Windows (injectable for tests). */
  pathExt?: string;
  /** Platform to use for path rules (injectable for tests). */
  platform?: NodeJS.Platform;
  /** Home directory for `~` expansion and common user bin dirs (injectable for tests). */
  homeDir?: string;
  /** Windows `%LOCALAPPDATA%` directory (injectable for tests). */
  localAppData?: string;
  /** Path to the extension-managed downloaded binary, if any. */
  managedBinaryPath?: string;
  /** Whether to search common user/package-manager bin dirs when not on `PATH` (default: true). */
  includeCommonDirs?: boolean;
  /** File-existence probe (injectable for tests). */
  fileExists?: (candidate: string) => boolean;
}

/** True when `candidate` exists and is executable on POSIX platforms. */
export function defaultFileExists(
  candidate: string,
  platform: NodeJS.Platform = process.platform,
): boolean {
  try {
    if (!fs.statSync(candidate).isFile()) {
      return false;
    }
    if (platform !== 'win32') {
      fs.accessSync(candidate, fs.constants.X_OK);
    }
    return true;
  } catch {
    return false;
  }
}

/** Executable filename for the current platform (`knav` or `knav.exe`). */
export function serverBinaryName(platform: NodeJS.Platform = process.platform): string {
  return platform === 'win32' ? `${DEFAULT_SERVER_COMMAND}.exe` : DEFAULT_SERVER_COMMAND;
}

/** Path where the extension stores its auto-downloaded `knav` binary. */
export function managedServerBinaryPath(
  storageDir: string,
  platform: NodeJS.Platform = process.platform,
): string {
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  return pathApi.join(storageDir, 'bin', serverBinaryName(platform));
}

/** True when `configured` is blank or equals the default `knav` command name. */
export function isDefaultServerSetting(configured: string | undefined): boolean {
  const trimmed = (configured ?? '').trim();
  return trimmed.length === 0 || trimmed === DEFAULT_SERVER_COMMAND;
}

/**
 * Common directories where `knav` or `cargo` may be installed even when VS Code
 * is launched from a GUI launcher (e.g. macOS Dock) with a minimal `PATH`.
 */
export function commonSearchDirs(
  platform: NodeJS.Platform = process.platform,
  homeDir?: string,
  localAppData?: string,
): string[] {
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const dirs: string[] = [];

  if (platform === 'win32') {
    if (homeDir) {
      dirs.push(pathApi.join(homeDir, '.cargo', 'bin'));
    }
    if (localAppData) {
      dirs.push(pathApi.join(localAppData, 'knav', 'bin'));
    }
    return dirs;
  }

  if (homeDir) {
    dirs.push(pathApi.join(homeDir, '.cargo', 'bin'));
    dirs.push(pathApi.join(homeDir, '.local', 'bin'));
  }
  if (platform === 'darwin') {
    dirs.push('/opt/homebrew/bin');
  }
  dirs.push('/usr/local/bin');
  return dirs;
}

function expandLeadingTilde(
  value: string,
  platform: NodeJS.Platform,
  homeDir: string | undefined,
): string {
  if (!homeDir) {
    return value;
  }
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  if (value === '~') {
    return homeDir;
  }
  if (value.startsWith('~/') || (platform === 'win32' && value.startsWith('~\\'))) {
    return pathApi.join(homeDir, value.slice(2));
  }
  return value;
}

function searchInDirs(
  command: string,
  dirs: readonly string[],
  extensions: readonly string[],
  pathApi: typeof path.posix | typeof path.win32,
  fileExists: (candidate: string) => boolean,
): string | undefined {
  const seen = new Set<string>();
  // Never append PATHEXT to a name that already has an extension (`knav.exe`).
  const effectiveExtensions = pathApi.extname(command) ? [''] : extensions;
  for (const dir of dirs) {
    const trimmed = dir.trim();
    if (!trimmed || seen.has(trimmed)) {
      continue;
    }
    seen.add(trimmed);
    for (const ext of effectiveExtensions) {
      const candidate = pathApi.join(trimmed, `${command}${ext}`);
      if (fileExists(candidate)) {
        return candidate;
      }
    }
  }
  return undefined;
}

/**
 * Resolve the knav server executable from the `knav.serverPath` setting.
 *
 * - An absolute path, `~/...` path, or any value containing a path separator is
 *   used as-is when it points at an existing executable.
 * - A bare command name (the default, `knav`) is looked up on `PATH` (honouring
 *   `PATHEXT` on Windows).
 * - For the default `knav` command, if not found on `PATH`, the extension also
 *   checks its managed download path (`managedBinaryPath`) and common user bin
 *   directories (`~/.cargo/bin`, `~/.local/bin`, `/opt/homebrew/bin`, etc.) so
 *   GUI-launched VS Code windows still find `cargo install knav` binaries.
 *
 * Returns `undefined` when nothing executable can be found, so the caller can
 * launch the guided installer instead of crashing on spawn.
 */
export function resolveServerPath(
  configured: string | undefined,
  options: ResolveServerPathOptions = {},
): string | undefined {
  const platform = options.platform ?? process.platform;
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const homeDir = options.homeDir ?? os.homedir();
  const localAppData = options.localAppData ?? process.env.LOCALAPPDATA;
  const fileExists =
    options.fileExists ?? ((candidate: string) => defaultFileExists(candidate, platform));

  const rawValue = (configured ?? '').trim() || DEFAULT_SERVER_COMMAND;
  const value = expandLeadingTilde(rawValue, platform, homeDir);

  const hasSeparator =
    value.includes('/') || (platform === 'win32' && value.includes('\\'));
  if (pathApi.isAbsolute(value) || hasSeparator) {
    return fileExists(value) ? value : undefined;
  }

  const envPath = options.envPath ?? process.env.PATH ?? '';
  const pathDirs = envPath
    .split(platform === 'win32' ? ';' : ':')
    .map((dir) => dir.trim())
    .filter((dir) => dir.length > 0);

  const extensions =
    platform === 'win32'
      ? (options.pathExt ?? process.env.PATHEXT ?? '.EXE;.CMD;.BAT;.COM')
          .split(';')
          .filter((ext) => ext.length > 0)
      : [''];

  const fromPath = searchInDirs(value, pathDirs, extensions, pathApi, fileExists);
  if (fromPath) {
    return fromPath;
  }

  if (value === DEFAULT_SERVER_COMMAND) {
    if (options.managedBinaryPath && fileExists(options.managedBinaryPath)) {
      return options.managedBinaryPath;
    }

    if (options.includeCommonDirs !== false) {
      const fallbackDirs = commonSearchDirs(platform, homeDir, localAppData);
      const fromCommon = searchInDirs(value, fallbackDirs, extensions, pathApi, fileExists);
      if (fromCommon) {
        return fromCommon;
      }
    }
  }

  return undefined;
}

/**
 * Locate the `cargo` executable on `PATH` or in `~/.cargo/bin`.
 */
export function resolveCargoPath(
  options: Omit<ResolveServerPathOptions, 'managedBinaryPath'> = {},
): string | undefined {
  const platform = options.platform ?? process.platform;
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const homeDir = options.homeDir ?? os.homedir();
  const fileExists =
    options.fileExists ?? ((candidate: string) => defaultFileExists(candidate, platform));

  const envPath = options.envPath ?? process.env.PATH ?? '';
  const pathDirs = envPath
    .split(platform === 'win32' ? ';' : ':')
    .map((dir) => dir.trim())
    .filter((dir) => dir.length > 0);

  const cargoDirs = [...pathDirs];
  if (options.includeCommonDirs !== false && homeDir) {
    cargoDirs.push(pathApi.join(homeDir, '.cargo', 'bin'));
  }

  const extensions =
    platform === 'win32'
      ? (options.pathExt ?? process.env.PATHEXT ?? '.EXE;.CMD;.BAT;.COM')
          .split(';')
          .filter((ext) => ext.length > 0)
      : [''];

  return searchInDirs('cargo', cargoDirs, extensions, pathApi, fileExists);
}

/**
 * Build the argument list for `knav serve`. Extra arguments are appended after
 * `serve`, preserving order and dropping empty/non-string entries.
 */
export function buildServerArgs(extraArgs: readonly unknown[] | undefined): string[] {
  const args = ['serve'];
  for (const arg of extraArgs ?? []) {
    if (typeof arg === 'string' && arg.trim().length > 0) {
      args.push(arg);
    }
  }
  return args;
}

/**
 * Glob that scopes a language client's document selector (and file watcher) to
 * one workspace folder. VS Code matches this pattern against a URI's path, so
 * backslashes are normalised to forward slashes for Windows.
 */
export function folderDocumentSelectorPattern(folderFsPath: string): string {
  const normalized = folderFsPath.replace(/\\/g, '/').replace(/\/+$/, '');
  return `${normalized}/**/*`;
}

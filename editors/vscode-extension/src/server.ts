import * as fs from 'fs';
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

/**
 * Resolve the knav server executable from the `knav.serverPath` setting.
 *
 * - An absolute path (or any value containing a path separator) is used as-is
 *   when it points at an existing executable.
 * - A bare command name (the default, `knav`) is looked up on `PATH`, honouring
 *   `PATHEXT` on Windows.
 *
 * Returns `undefined` when nothing executable can be found, so the caller can
 * show an actionable error instead of crashing on spawn.
 */
export function resolveServerPath(
  configured: string | undefined,
  options: ResolveServerPathOptions = {},
): string | undefined {
  const platform = options.platform ?? process.platform;
  const pathApi = platform === 'win32' ? path.win32 : path.posix;
  const fileExists =
    options.fileExists ?? ((candidate: string) => defaultFileExists(candidate, platform));

  const value = (configured ?? '').trim() || DEFAULT_SERVER_COMMAND;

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

  for (const dir of pathDirs) {
    for (const ext of extensions) {
      const candidate = pathApi.join(dir, `${value}${ext}`);
      if (fileExists(candidate)) {
        return candidate;
      }
    }
  }

  return undefined;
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

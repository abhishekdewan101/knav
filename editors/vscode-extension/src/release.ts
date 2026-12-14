/** GitHub repository hosting prebuilt `knav` release binaries. */
export const GITHUB_REPO = 'abhishekdewan101/knav';
export const RELEASES_PAGE_URL = `https://github.com/${GITHUB_REPO}/releases`;
export const INSTALL_GUIDE_URL = `https://github.com/${GITHUB_REPO}#installation`;
export const RUSTUP_URL = 'https://rustup.rs';
export const RUSTUP_POSIX_COMMAND = "curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh";
export const CARGO_INSTALL_COMMAND = 'cargo install knav';
export const CHECKSUMS_ASSET_NAME = 'SHA256SUMS.txt';

export interface ReleaseAssetSpec {
  targetTriple: string;
  archiveName: string;
  archiveFormat: 'tar.gz' | 'zip';
  binaryName: string;
}

export interface GitHubReleaseAsset {
  name: string;
  browser_download_url: string;
}

export interface GitHubRelease {
  tag_name: string;
  html_url?: string;
  assets: GitHubReleaseAsset[];
}

export interface SelectedReleaseDownload {
  tagName: string;
  archiveUrl: string;
  checksumsUrl?: string;
}

/**
 * Return the expected GitHub Release archive for `(platform, arch)`, or
 * `undefined` when no prebuilt binary is published for that target.
 */
export function getReleaseAsset(
  platform: NodeJS.Platform = process.platform,
  arch: string = process.arch,
): ReleaseAssetSpec | undefined {
  if (platform === 'darwin' && arch === 'arm64') {
    return {
      targetTriple: 'aarch64-apple-darwin',
      archiveName: 'knav-aarch64-apple-darwin.tar.gz',
      archiveFormat: 'tar.gz',
      binaryName: 'knav',
    };
  }
  if (platform === 'darwin' && arch === 'x64') {
    return {
      targetTriple: 'x86_64-apple-darwin',
      archiveName: 'knav-x86_64-apple-darwin.tar.gz',
      archiveFormat: 'tar.gz',
      binaryName: 'knav',
    };
  }
  if (platform === 'linux' && arch === 'x64') {
    return {
      targetTriple: 'x86_64-unknown-linux-gnu',
      archiveName: 'knav-x86_64-unknown-linux-gnu.tar.gz',
      archiveFormat: 'tar.gz',
      binaryName: 'knav',
    };
  }
  if (platform === 'linux' && arch === 'arm64') {
    return {
      targetTriple: 'aarch64-unknown-linux-gnu',
      archiveName: 'knav-aarch64-unknown-linux-gnu.tar.gz',
      archiveFormat: 'tar.gz',
      binaryName: 'knav',
    };
  }
  if (platform === 'win32' && arch === 'x64') {
    return {
      targetTriple: 'x86_64-pc-windows-msvc',
      archiveName: 'knav-x86_64-pc-windows-msvc.zip',
      archiveFormat: 'zip',
      binaryName: 'knav.exe',
    };
  }
  return undefined;
}

/**
 * Candidate GitHub Releases API URLs to try in order: first the release tag
 * matching the extension version, then `latest` as a fallback.
 */
export function releaseApiUrls(extensionVersion: string | undefined): string[] {
  const urls: string[] = [];
  const trimmed = (extensionVersion ?? '').trim();
  if (trimmed.length > 0) {
    const tag = trimmed.startsWith('v') ? trimmed : `v${trimmed}`;
    urls.push(`https://api.github.com/repos/${GITHUB_REPO}/releases/tags/${encodeURIComponent(tag)}`);
  }
  urls.push(`https://api.github.com/repos/${GITHUB_REPO}/releases/latest`);
  return urls;
}

/**
 * Pick the archive and optional `SHA256SUMS.txt` download URLs from a GitHub
 * release payload.
 */
export function selectReleaseAssets(
  release: GitHubRelease,
  archiveName: string,
): SelectedReleaseDownload | undefined {
  const archive = release.assets.find((asset) => asset.name === archiveName);
  if (!archive || !archive.browser_download_url) {
    return undefined;
  }
  const checksums = release.assets.find((asset) => asset.name === CHECKSUMS_ASSET_NAME);
  return {
    tagName: release.tag_name,
    archiveUrl: archive.browser_download_url,
    checksumsUrl: checksums?.browser_download_url || undefined,
  };
}

/**
 * Parse a `sha256sum` / `shasum -a 256` manifest (`<hex>  <filename>` or
 * `<hex> *<filename>`) into a `filename -> lowercase hex` map.
 */
export function parseSha256Sums(manifest: string): Map<string, string> {
  const map = new Map<string, string>();
  for (const rawLine of manifest.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) {
      continue;
    }
    const match = /^([a-fA-F0-9]{64})\s+\*?(.+)$/.exec(line);
    if (!match) {
      continue;
    }
    const digest = match[1].toLowerCase();
    const filename = match[2].trim().replace(/^\.\//, '');
    if (filename.length > 0) {
      map.set(filename, digest);
    }
  }
  return map;
}

/**
 * Validate that a download or redirect URL is HTTPS before following it.
 */
export function assertHttpsUrl(rawUrl: string): URL {
  const parsed = new URL(rawUrl);
  if (parsed.protocol !== 'https:') {
    throw new Error(`Refusing non-HTTPS URL: ${rawUrl}`);
  }
  return parsed;
}

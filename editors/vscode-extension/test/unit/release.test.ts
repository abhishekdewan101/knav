import * as assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  assertHttpsUrl,
  getReleaseAsset,
  parseSha256Sums,
  releaseApiUrls,
  selectReleaseAssets,
} from '../../src/release';

test('getReleaseAsset maps supported platforms and architectures', () => {
  assert.equal(getReleaseAsset('darwin', 'arm64')?.archiveName, 'knav-aarch64-apple-darwin.tar.gz');
  assert.equal(getReleaseAsset('darwin', 'x64')?.archiveName, 'knav-x86_64-apple-darwin.tar.gz');
  assert.equal(getReleaseAsset('linux', 'x64')?.archiveName, 'knav-x86_64-unknown-linux-gnu.tar.gz');
  assert.equal(
    getReleaseAsset('linux', 'arm64')?.archiveName,
    'knav-aarch64-unknown-linux-gnu.tar.gz',
  );
  assert.equal(getReleaseAsset('win32', 'x64')?.archiveName, 'knav-x86_64-pc-windows-msvc.zip');
  assert.equal(getReleaseAsset('win32', 'x64')?.binaryName, 'knav.exe');
  assert.equal(getReleaseAsset('freebsd', 'x64'), undefined);
});

test('releaseApiUrls checks matching version tag before latest', () => {
  assert.deepEqual(releaseApiUrls('0.1.0'), [
    'https://api.github.com/repos/abhishekdewan101/knav/releases/tags/v0.1.0',
    'https://api.github.com/repos/abhishekdewan101/knav/releases/latest',
  ]);
  assert.deepEqual(releaseApiUrls('v0.2.0'), [
    'https://api.github.com/repos/abhishekdewan101/knav/releases/tags/v0.2.0',
    'https://api.github.com/repos/abhishekdewan101/knav/releases/latest',
  ]);
  assert.deepEqual(releaseApiUrls(undefined), [
    'https://api.github.com/repos/abhishekdewan101/knav/releases/latest',
  ]);
});

test('selectReleaseAssets finds binary archive and optional SHA256SUMS.txt', () => {
  const selected = selectReleaseAssets(
    {
      tag_name: 'v0.1.0',
      assets: [
        {
          name: 'knav-aarch64-apple-darwin.tar.gz',
          browser_download_url: 'https://github.com/abhishekdewan101/knav/releases/download/v0.1.0/knav-aarch64-apple-darwin.tar.gz',
        },
        {
          name: 'SHA256SUMS.txt',
          browser_download_url: 'https://github.com/abhishekdewan101/knav/releases/download/v0.1.0/SHA256SUMS.txt',
        },
      ],
    },
    'knav-aarch64-apple-darwin.tar.gz',
  );
  assert.deepEqual(selected, {
    tagName: 'v0.1.0',
    archiveUrl:
      'https://github.com/abhishekdewan101/knav/releases/download/v0.1.0/knav-aarch64-apple-darwin.tar.gz',
    checksumsUrl:
      'https://github.com/abhishekdewan101/knav/releases/download/v0.1.0/SHA256SUMS.txt',
  });
});

test('parseSha256Sums parses GNU and BSD checksum formats', () => {
  const hashA = 'a'.repeat(64);
  const hashB = 'B'.repeat(64);
  const sums = parseSha256Sums(
    `# comment\n${hashA}  knav-aarch64-apple-darwin.tar.gz\n${hashB} *./knav-x86_64-pc-windows-msvc.zip\ninvalid line\n`,
  );
  assert.equal(sums.get('knav-aarch64-apple-darwin.tar.gz'), hashA);
  assert.equal(sums.get('knav-x86_64-pc-windows-msvc.zip'), 'b'.repeat(64));
  assert.equal(sums.size, 2);
});

test('assertHttpsUrl rejects non-HTTPS protocols', () => {
  assert.equal(assertHttpsUrl('https://github.com/abhishekdewan101/knav').protocol, 'https:');
  assert.throws(() => assertHttpsUrl('http://example.com/knav.tar.gz'), /non-HTTPS/);
});

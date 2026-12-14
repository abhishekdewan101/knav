import * as assert from 'node:assert/strict';
import { test } from 'node:test';
import {
  buildServerArgs,
  commonSearchDirs,
  folderDocumentSelectorPattern,
  isDefaultServerSetting,
  managedServerBinaryPath,
  resolveCargoPath,
  resolveServerPath,
} from '../../src/server';

test('resolveServerPath returns an absolute path that exists', () => {
  const seen: string[] = [];
  const resolved = resolveServerPath('/opt/knav/bin/knav', {
    platform: 'darwin',
    fileExists: (candidate) => {
      seen.push(candidate);
      return candidate === '/opt/knav/bin/knav';
    },
  });
  assert.equal(resolved, '/opt/knav/bin/knav');
  assert.deepEqual(seen, ['/opt/knav/bin/knav']);
});

test('resolveServerPath rejects an absolute path that does not exist', () => {
  const resolved = resolveServerPath('/missing/knav', {
    platform: 'darwin',
    fileExists: () => false,
  });
  assert.equal(resolved, undefined);
});

test('resolveServerPath finds a bare command on PATH', () => {
  const resolved = resolveServerPath(undefined, {
    platform: 'darwin',
    envPath: '/usr/bin:/usr/local/bin:/opt/homebrew/bin',
    fileExists: (candidate) => candidate === '/opt/homebrew/bin/knav',
  });
  assert.equal(resolved, '/opt/homebrew/bin/knav');
});

test('resolveServerPath honours the configured command name', () => {
  const resolved = resolveServerPath('knav-dev', {
    platform: 'linux',
    envPath: '/usr/bin:/opt/knav',
    fileExists: (candidate) => candidate === '/opt/knav/knav-dev',
  });
  assert.equal(resolved, '/opt/knav/knav-dev');
});

test('resolveServerPath returns undefined when the command is not on PATH', () => {
  const resolved = resolveServerPath('knav', {
    platform: 'darwin',
    envPath: '/usr/bin:/bin',
    fileExists: () => false,
  });
  assert.equal(resolved, undefined);
});

test('resolveServerPath does not append PATHEXT to a name with an extension', () => {
  const seen: string[] = [];
  const resolved = resolveServerPath('knav.exe', {
    platform: 'win32',
    envPath: 'C:\\tools',
    pathExt: '.EXE;.CMD',
    fileExists: (candidate) => {
      seen.push(candidate);
      return candidate === 'C:\\tools\\knav.exe';
    },
  });
  assert.equal(resolved, 'C:\\tools\\knav.exe');
  assert.deepEqual(seen, ['C:\\tools\\knav.exe']);
});

test('resolveServerPath uses PATHEXT on Windows', () => {
  const resolved = resolveServerPath('knav', {
    platform: 'win32',
    envPath: 'C:\\tools;C:\\Windows\\System32',
    pathExt: '.EXE;.CMD',
    fileExists: (candidate) => candidate === 'C:\\tools\\knav.EXE',
  });
  assert.equal(resolved, 'C:\\tools\\knav.EXE');
});

test('resolveServerPath treats an empty setting as the default command', () => {
  const resolved = resolveServerPath('   ', {
    platform: 'darwin',
    envPath: '/usr/local/bin',
    fileExists: (candidate) => candidate === '/usr/local/bin/knav',
  });
  assert.equal(resolved, '/usr/local/bin/knav');
});

test('buildServerArgs always starts with serve', () => {
  assert.deepEqual(buildServerArgs(undefined), ['serve']);
  assert.deepEqual(buildServerArgs([]), ['serve']);
});

test('buildServerArgs appends extra args in order and drops empty values', () => {
  assert.deepEqual(
    buildServerArgs(['--log-level', 'debug', '', '   ', 42, null, '--stdio']),
    ['serve', '--log-level', 'debug', '--stdio'],
  );
});

test('folderDocumentSelectorPattern scopes a POSIX folder', () => {
  assert.equal(folderDocumentSelectorPattern('/work/app/'), '/work/app/**/*');
});

test('folderDocumentSelectorPattern normalises Windows separators', () => {
  assert.equal(
    folderDocumentSelectorPattern('C:\\work\\app\\'),
    'C:/work/app/**/*',
  );
});

test('resolveServerPath expands leading tilde paths', () => {
  const resolved = resolveServerPath('~/bin/knav', {
    platform: 'darwin',
    homeDir: '/Users/alice',
    fileExists: (candidate) => candidate === '/Users/alice/bin/knav',
  });
  assert.equal(resolved, '/Users/alice/bin/knav');
});

test('resolveServerPath checks managed binary before common dirs when not on PATH', () => {
  const managed = managedServerBinaryPath('/Users/alice/vscode/knav', 'darwin');
  const resolved = resolveServerPath('knav', {
    platform: 'darwin',
    envPath: '/usr/bin:/bin',
    homeDir: '/Users/alice',
    managedBinaryPath: managed,
    fileExists: (candidate) =>
      candidate === managed || candidate === '/Users/alice/.cargo/bin/knav',
  });
  assert.equal(resolved, managed);
});

test('resolveServerPath finds knav in ~/.cargo/bin when PATH is minimal', () => {
  const resolved = resolveServerPath('knav', {
    platform: 'darwin',
    envPath: '/usr/bin:/bin',
    homeDir: '/Users/alice',
    fileExists: (candidate) => candidate === '/Users/alice/.cargo/bin/knav',
  });
  assert.equal(resolved, '/Users/alice/.cargo/bin/knav');
});

test('resolveServerPath does not use managed binary for a custom command name', () => {
  const managed = managedServerBinaryPath('/Users/alice/vscode/knav', 'darwin');
  const resolved = resolveServerPath('knav-custom', {
    platform: 'darwin',
    envPath: '/usr/bin:/bin',
    homeDir: '/Users/alice',
    managedBinaryPath: managed,
    fileExists: (candidate) => candidate === managed,
  });
  assert.equal(resolved, undefined);
});

test('commonSearchDirs includes platform-specific user install directories', () => {
  assert.deepEqual(commonSearchDirs('darwin', '/Users/alice'), [
    '/Users/alice/.cargo/bin',
    '/Users/alice/.local/bin',
    '/opt/homebrew/bin',
    '/usr/local/bin',
  ]);
  assert.deepEqual(commonSearchDirs('linux', '/home/alice'), [
    '/home/alice/.cargo/bin',
    '/home/alice/.local/bin',
    '/usr/local/bin',
  ]);
  assert.deepEqual(
    commonSearchDirs('win32', 'C:\\Users\\alice', 'C:\\Users\\alice\\AppData\\Local'),
    ['C:\\Users\\alice\\.cargo\\bin', 'C:\\Users\\alice\\AppData\\Local\\knav\\bin'],
  );
});

test('resolveCargoPath finds cargo in ~/.cargo/bin when missing from PATH', () => {
  const resolved = resolveCargoPath({
    platform: 'linux',
    envPath: '/usr/bin:/bin',
    homeDir: '/home/alice',
    fileExists: (candidate) => candidate === '/home/alice/.cargo/bin/cargo',
  });
  assert.equal(resolved, '/home/alice/.cargo/bin/cargo');
});

test('isDefaultServerSetting detects blank and default knav values', () => {
  assert.equal(isDefaultServerSetting(undefined), true);
  assert.equal(isDefaultServerSetting(''), true);
  assert.equal(isDefaultServerSetting('  knav  '), true);
  assert.equal(isDefaultServerSetting('/usr/local/bin/knav'), false);
  assert.equal(isDefaultServerSetting('knav-dev'), false);
});

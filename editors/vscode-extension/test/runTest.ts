import { runTests } from '@vscode/test-electron';
import * as fs from 'fs';
import * as os from 'os';
import * as path from 'path';

/**
 * Launches a real VS Code instance with the extension under development and the
 * fixture workspace, then runs the mocha suite inside the extension host.
 *
 * - Uses an already-installed VS Code when one is found (set VSCODE_EXECUTABLE
 *   to override); otherwise @vscode/test-electron downloads a matching build.
 * - Copies test/fixture to a temp directory so it can write
 *   .vscode/settings.json with an absolute knav.serverPath.
 */
async function main(): Promise<void> {
  const extensionDevelopmentPath = path.resolve(__dirname, '../..');
  const extensionTestsPath = path.resolve(__dirname, './suite/index');

  const fixtureSource = path.join(extensionDevelopmentPath, 'test', 'fixture');
  const workspaceRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'knav-vscode-fixture-'));
  // Isolate the VS Code profile per run: @vscode/test-electron otherwise reuses
  // .vscode-test/user-data and a still-running instance from a previous run can
  // re-run the suite against a deleted workspace.
  const profileRoot = fs.mkdtempSync(path.join(os.tmpdir(), 'knav-vscode-profile-'));
  const workspacePaths = ['alpha', 'beta'].map((name) => path.join(workspaceRoot, name));
  for (const workspacePath of workspacePaths) {
    fs.cpSync(fixtureSource, workspacePath, { recursive: true });
  }

  const serverBinary =
    process.env.KNAV_SERVER_PATH ??
    path.resolve(extensionDevelopmentPath, '..', '..', 'target', 'release', 'knav');
  if (!fs.existsSync(serverBinary)) {
    throw new Error(
      `knav binary not found at ${serverBinary}. Build it with \`cargo build --release\` or set KNAV_SERVER_PATH.`,
    );
  }

  for (const workspacePath of workspacePaths) {
    const vscodeDir = path.join(workspacePath, '.vscode');
    fs.mkdirSync(vscodeDir, { recursive: true });
    fs.writeFileSync(
      path.join(vscodeDir, 'settings.json'),
      JSON.stringify(
        {
          'knav.serverPath': serverBinary,
          'knav.trace.server': 'off',
        },
        null,
        2,
      ),
    );
  }

  const executableCandidates = [
    process.env.VSCODE_EXECUTABLE,
    '/Applications/Visual Studio Code.app/Contents/MacOS/Code',
    '/usr/share/code/code',
    '/usr/bin/code',
    path.join(
      process.env.LOCALAPPDATA ?? '',
      'Programs',
      'Microsoft VS Code',
      'Code.exe',
    ),
  ].filter((candidate): candidate is string => Boolean(candidate));
  const vscodeExecutablePath = executableCandidates.find((candidate) =>
    fs.existsSync(candidate),
  );

  console.log(`[test] knav binary: ${serverBinary}`);
  console.log(`[test] workspaces:  ${workspacePaths.join(', ')}`);
  console.log(
    `[test] VS Code:     ${vscodeExecutablePath ?? '(download via @vscode/test-electron)'}`,
  );

  try {
    await runTests({
      vscodeExecutablePath,
      // `reuseMachineInstall` stops test-electron from appending its shared
      // profile arguments, so the isolated profile below wins.
      reuseMachineInstall: true,
      extensionDevelopmentPath,
      extensionTestsPath,
      launchArgs: [
        ...workspacePaths,
        `--user-data-dir=${path.join(profileRoot, 'user-data')}`,
        `--extensions-dir=${path.join(profileRoot, 'extensions')}`,
        '--disable-extensions',
        '--disable-workspace-trust',
        '--skip-welcome',
        '--skip-release-notes',
      ],
    });
  } finally {
    fs.rmSync(workspaceRoot, { recursive: true, force: true });
    fs.rmSync(profileRoot, { recursive: true, force: true });
  }
}

main().catch((err) => {
  console.error('Failed to run integration tests:', err);
  process.exit(1);
});

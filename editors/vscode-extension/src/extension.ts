import * as vscode from 'vscode';
import {
  LanguageClient,
  type LanguageClientOptions,
  type ServerOptions,
  State,
  Trace,
  TransportKind,
} from 'vscode-languageclient/node';
import { openSetupWizard, promptMissingBinary } from './installer';
import {
  buildServerArgs,
  folderDocumentSelectorPattern,
  managedServerBinaryPath,
  resolveServerPath,
} from './server';

interface FolderClient {
  key: string;
  folder: vscode.WorkspaceFolder | undefined;
  client: LanguageClient;
}

/** Public surface returned from `activate()` (also used by the integration tests). */
export interface KnavApi {
  readonly clientCount: number;
  readonly runningCount: number;
  isRunning(): boolean;
  getClients(): LanguageClient[];
}

const WATCH_GLOB = '**/*.{kt,kts,java,xml,gradle,toml,json}';

let extensionContext: vscode.ExtensionContext | undefined;
let outputChannel: vscode.LogOutputChannel | undefined;
let statusBarItem: vscode.StatusBarItem | undefined;
const clients = new Map<string, FolderClient>();
let missingBinaryReported = false;
let binaryMissing = false;

export async function activate(context: vscode.ExtensionContext): Promise<KnavApi> {
  extensionContext = context;
  outputChannel = vscode.window.createOutputChannel('knav Language Server', { log: true });
  statusBarItem = vscode.window.createStatusBarItem(vscode.StatusBarAlignment.Right, 100);
  statusBarItem.command = 'knav.showServerOutput';
  statusBarItem.show();

  context.subscriptions.push(
    outputChannel,
    statusBarItem,
    vscode.commands.registerCommand('knav.restartServer', async () => {
      outputChannel?.appendLine('[knav] restart requested');
      await restartAll();
    }),
    vscode.commands.registerCommand('knav.showServerOutput', () => outputChannel?.show(true)),
    vscode.commands.registerCommand('knav.installServer', async () => {
      const configured = vscode.workspace
        .getConfiguration('knav')
        .get<string>('serverPath', 'knav');
      await openSetupWizard(context, outputChannel, configured, restartAll);
    }),
    vscode.workspace.onDidChangeConfiguration((event) => void onConfigurationChanged(event)),
    vscode.workspace.onDidChangeWorkspaceFolders(() => void syncClients()),
  );

  await syncClients();

  return {
    get clientCount(): number {
      return clients.size;
    },
    get runningCount(): number {
      return runningClients().length;
    },
    isRunning(): boolean {
      return runningClients().length > 0;
    },
    getClients(): LanguageClient[] {
      return [...clients.values()].map((entry) => entry.client);
    },
  };
}

export async function deactivate(): Promise<void> {
  await stopAll();
}

function workspaceTargets(): Array<{ key: string; folder: vscode.WorkspaceFolder | undefined }> {
  const folders = vscode.workspace.workspaceFolders ?? [];
  if (folders.length === 0) {
    return [{ key: '', folder: undefined }];
  }
  return folders.map((folder) => ({ key: folder.uri.toString(), folder }));
}

/**
 * One language client per workspace folder: the knav server indexes a single
 * workspace root per process (`workspaceFolders[0]`), so multi-root workspaces
 * get one independent server per folder, each scoped to its own files.
 */
/**
 * Serialize client reconciliation. Two concurrent calls (a restart racing a
 * configuration change) both saw an empty map and each started a server for the
 * same folder, orphaning one of them.
 */
let syncQueue: Promise<void> = Promise.resolve();

function syncClients(): Promise<void> {
  const next = syncQueue.then(() => doSyncClients());
  syncQueue = next.catch(() => {});
  return next;
}

async function doSyncClients(): Promise<void> {
  const desired = workspaceTargets();
  const desiredKeys = new Set(desired.map((target) => target.key));

  for (const [key, entry] of [...clients]) {
    if (!desiredKeys.has(key)) {
      clients.delete(key);
      await stopClient(entry.client);
    }
  }

  for (const { key, folder } of desired) {
    if (!clients.has(key)) {
      const client = await startClient(folder);
      if (client) {
        clients.set(key, { key, folder, client });
      }
    }
  }

  await applyTrace();
  updateStatusBar();
}

async function restartAll(): Promise<void> {
  await stopAll();
  missingBinaryReported = false;
  binaryMissing = false;
  await syncClients();
}

async function stopAll(): Promise<void> {
  const entries = [...clients.values()];
  clients.clear();
  await Promise.all(entries.map((entry) => stopClient(entry.client)));
  updateStatusBar();
}

async function stopClient(client: LanguageClient): Promise<void> {
  try {
    if (client.state !== State.Stopped) {
      await client.stop();
    }
  } catch (err) {
    outputChannel?.appendLine(`[knav] error stopping client: ${String(err)}`);
  } finally {
    try {
      await client.dispose();
    } catch {
      // already disposed
    }
  }
}

async function startClient(
  folder: vscode.WorkspaceFolder | undefined,
): Promise<LanguageClient | undefined> {
  const config = vscode.workspace.getConfiguration('knav', folder?.uri);
  const configured = config.get<string>('serverPath', 'knav');
  const managedPath = extensionContext
    ? managedServerBinaryPath(extensionContext.globalStorageUri.fsPath)
    : undefined;
  const command = resolveServerPath(configured, { managedBinaryPath: managedPath });
  if (!command) {
    binaryMissing = true;
    reportMissingBinary(configured);
    return undefined;
  }
  missingBinaryReported = false;
  binaryMissing = false;

  const args = buildServerArgs(config.get<unknown[]>('extraArgs', []));
  const cwd = folder?.uri.fsPath;
  outputChannel?.appendLine(
    `[knav] starting: ${command} ${args.join(' ')}${cwd ? ` (cwd ${cwd})` : ''}`,
  );

  const serverOptions: ServerOptions = {
    run: { command, args, transport: TransportKind.stdio, options: { cwd } },
    debug: { command, args, transport: TransportKind.stdio, options: { cwd } },
  };

  const pattern = folder ? folderDocumentSelectorPattern(folder.uri.fsPath) : undefined;
  const documentSelector = pattern
    ? [
        { language: 'kotlin', scheme: 'file', pattern },
        { language: 'java', scheme: 'file', pattern },
      ]
    : [
        { language: 'kotlin', scheme: 'file' },
        { language: 'java', scheme: 'file' },
      ];

  const watcher = vscode.workspace.createFileSystemWatcher(
    folder ? new vscode.RelativePattern(folder, WATCH_GLOB) : WATCH_GLOB,
  );

  const clientOptions: LanguageClientOptions = {
    documentSelector,
    workspaceFolder: folder,
    synchronize: { fileEvents: [watcher] },
    outputChannel,
    traceOutputChannel: outputChannel,
  };

  const client = new LanguageClient(
    'knav',
    folder ? `knav (${folder.name})` : 'knav',
    serverOptions,
    clientOptions,
  );

  try {
    await client.start();
    outputChannel?.appendLine(`[knav] client started for ${folder?.name ?? 'workspace'}`);
  } catch (err) {
    outputChannel?.appendLine(`[knav] failed to start: ${String(err)}`);
    watcher.dispose();
    void vscode.window
      .showErrorMessage(
        `knav language server failed to start: ${String(err)}`,
        'Setup / Reinstall',
        'Show Output',
      )
      .then((choice) => {
        if (choice === 'Setup / Reinstall') {
          void vscode.commands.executeCommand('knav.installServer');
        } else if (choice === 'Show Output') {
          outputChannel?.show(true);
        }
      });
    return undefined;
  }

  updateStatusBar();
  return client;
}

async function applyTrace(): Promise<void> {
  const setting = vscode.workspace.getConfiguration('knav').get<string>('trace.server', 'off');
  const trace =
    setting === 'verbose' ? Trace.Verbose : setting === 'messages' ? Trace.Messages : Trace.Off;
  for (const entry of clients.values()) {
    try {
      await entry.client.setTrace(trace);
    } catch (err) {
      outputChannel?.appendLine(`[knav] setTrace failed: ${String(err)}`);
    }
  }
}

async function onConfigurationChanged(event: vscode.ConfigurationChangeEvent): Promise<void> {
  if (event.affectsConfiguration('knav.trace.server')) {
    await applyTrace();
  }
  if (
    event.affectsConfiguration('knav.serverPath') ||
    event.affectsConfiguration('knav.extraArgs')
  ) {
    await restartAll();
  }
}

function reportMissingBinary(configured: string): void {
  if (missingBinaryReported) {
    return;
  }
  missingBinaryReported = true;
  outputChannel?.appendLine(
    `[knav] server binary not found ("${configured}"); prompting setup wizard.`,
  );
  if (extensionContext) {
    void promptMissingBinary(extensionContext, outputChannel, configured, restartAll);
  }
}

function runningClients(): LanguageClient[] {
  return [...clients.values()]
    .map((entry) => entry.client)
    .filter((client) => client.state === State.Running);
}

function updateStatusBar(): void {
  if (!statusBarItem) {
    return;
  }
  const running = runningClients().length;
  const total = clients.size;
  if (running > 0) {
    statusBarItem.text = '$(check) knav';
    statusBarItem.tooltip = `knav language server running (${running}/${total} workspace folder${
      total === 1 ? '' : 's'
    })`;
    statusBarItem.command = 'knav.showServerOutput';
    statusBarItem.backgroundColor = undefined;
  } else if (binaryMissing) {
    statusBarItem.text = '$(cloud-download) knav: Setup';
    statusBarItem.tooltip = 'knav binary not found. Click to download or install knav.';
    statusBarItem.command = 'knav.installServer';
    statusBarItem.backgroundColor = new vscode.ThemeColor('statusBarItem.warningBackground');
  } else {
    statusBarItem.text = '$(error) knav';
    statusBarItem.tooltip = 'knav language server is not running. Click to show the server output.';
    statusBarItem.command = 'knav.showServerOutput';
    statusBarItem.backgroundColor = new vscode.ThemeColor('statusBarItem.warningBackground');
  }
}

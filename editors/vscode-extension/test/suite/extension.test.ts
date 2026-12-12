import * as assert from 'node:assert/strict';
import * as path from 'path';
import * as vscode from 'vscode';

interface KnavApi {
  readonly clientCount: number;
  readonly runningCount: number;
  isRunning(): boolean;
}

const EXTENSION_ID = 'knav.knav-vscode';

function workspaceFile(folderIndex: number, ...parts: string[]): vscode.Uri {
  const folder = vscode.workspace.workspaceFolders?.[folderIndex];
  assert.ok(folder, `expected workspace folder ${folderIndex} to be open`);
  return vscode.Uri.joinPath(folder.uri, ...parts);
}

async function openDocument(uri: vscode.Uri): Promise<vscode.TextDocument> {
  const document = await vscode.workspace.openTextDocument(uri);
  await vscode.window.showTextDocument(document, { preview: false });
  return document;
}

function firstLocation(
  result: readonly (vscode.Location | vscode.LocationLink)[] | undefined,
): vscode.Location | vscode.LocationLink | undefined {
  return result && result.length > 0 ? result[0] : undefined;
}

suite('knav VS Code extension', () => {
  let api: KnavApi;

  suiteSetup(async () => {
    const extension = vscode.extensions.getExtension<KnavApi>(EXTENSION_ID);
    assert.ok(extension, `extension ${EXTENSION_ID} was not found`);
    api = await extension.activate();
  });

  test('activates and starts one language client per workspace folder', () => {
    assert.ok(api, 'activate() did not return the knav API');
    const folders = vscode.workspace.workspaceFolders?.length ?? 0;
    assert.equal(folders, 2, `expected a two-folder workspace, got ${folders}`);
    assert.equal(
      api.clientCount,
      folders,
      `expected one client per folder (${folders}), got ${api.clientCount}`,
    );
    assert.equal(api.runningCount, folders, 'expected every knav client to be running');
    assert.ok(api.isRunning(), 'expected the knav language client to be running');
  });

  test('go-to-definition round trips through the LSP (Kotlin, every workspace folder)', async () => {
    for (const folderIndex of [0, 1]) {
      const uri = workspaceFile(
        folderIndex,
        'app',
        'src',
        'main',
        'kotlin',
        'com',
        'example',
        'Greeting.kt',
      );
      const document = await openDocument(uri);
      const text = document.getText();
      const referenceOffset = text.lastIndexOf('Greeting');
      assert.ok(referenceOffset > 0, 'fixture should contain a Greeting reference');
      const position = document.positionAt(referenceOffset + 1);

      const result = await vscode.commands.executeCommand<
        (vscode.Location | vscode.LocationLink)[]
      >('vscode.executeDefinitionProvider', document.uri, position);

      const location = firstLocation(result);
      assert.ok(location, `expected a definition Location from knav in folder ${folderIndex}`);
      const targetUri = 'targetUri' in location ? location.targetUri : location.uri;
      assert.ok(
        targetUri.fsPath.endsWith(path.join('com', 'example', 'Greeting.kt')),
        `unexpected definition target in folder ${folderIndex}: ${targetUri.fsPath}`,
      );
    }
  });

  test('completion round trips through the LSP (Kotlin)', async () => {
    const uri = workspaceFile(
      0,
      'app',
      'src',
      'main',
      'kotlin',
      'com',
      'example',
      'Greeting.kt',
    );
    const document = await openDocument(uri);
    const text = document.getText();
    const callOffset = text.lastIndexOf('.greet');
    assert.ok(callOffset > 0, 'fixture should call greeting.greet()');
    const position = document.positionAt(callOffset + 1);

    const result = await vscode.commands.executeCommand<
      vscode.CompletionList | vscode.CompletionItem[]
    >('vscode.executeCompletionItemProvider', document.uri, position);

    const items = Array.isArray(result) ? result : (result?.items ?? []);
    const labels = items.map((item) =>
      typeof item.label === 'string' ? item.label : item.label.label,
    );
    assert.ok(
      labels.includes('greet'),
      `expected a "greet" completion, got: ${labels.slice(0, 20).join(', ')}`,
    );
  });

  test('workspace/symbol round trips through the LSP', async () => {
    const symbols = await vscode.commands.executeCommand<vscode.SymbolInformation[]>(
      'vscode.executeWorkspaceSymbolProvider',
      'Greeting',
    );
    assert.ok(
      Array.isArray(symbols) && symbols.some((symbol) => symbol.name.includes('Greeting')),
      `expected a Greeting workspace symbol, got: ${JSON.stringify(symbols)}`,
    );
  });
});

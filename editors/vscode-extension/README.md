# knav for VS Code

First-class VS Code client for [knav](https://github.com/abhishekdewan101/knav), a zero-JVM
Kotlin / Java / Android language server written in Rust. The extension spawns
`knav serve` over stdio and wires it into VS Code with
[`vscode-languageclient`](https://github.com/microsoft/vscode-languageserver-node).

## Features

Everything knav advertises over LSP 3.17: go-to-definition and type definition,
implementation, references, call/type hierarchy, completion, signature help,
code actions, inlay hints, hover, document/workspace symbols, semantic tokens,
and safe `prepareRename` / `rename`.

- **Kotlin** (`.kt`, `.kts`) and **Java** documents.
- A small built-in Kotlin TextMate grammar (keywords, comments, strings, numbers)
  so the editor has something to show before semantic tokens arrive. knav's
  semantic tokens do the real highlighting.
- Custom knav token modifiers (`composable`, `async` = `suspend`, `extension`,
  `namedArgument`, `androidResource`, `mutable`, `smartCast`, `deprecated`) are
  mapped to TextMate scopes in `contributes.semanticTokenScopes`, so themes and
  `editor.semanticTokenColorCustomizations` can style them.

## Requirements

- VS Code 1.91 or newer.
- The `knav` binary, either on `PATH` or configured through `knav.serverPath`.
  Build it from the repository root with `cargo build --release`; the binary is
  `target/release/knav`.

## Run / install

From this directory (`editors/vscode-extension`):

```bash
npm install
npm run compile
# F5 in VS Code (Run Extension) or:
npx vsce package --out knav-vscode.vsix
code --install-extension knav-vscode.vsix
```

Open a Kotlin/Java workspace (one with `settings.gradle(.kts)`, `.knav`, or any
`.kt` file) and the extension activates automatically.

## Settings

| Setting | Default | Description |
| --- | --- | --- |
| `knav.serverPath` | `"knav"` | Absolute path to the executable, or a command name resolved on `PATH`. |
| `knav.extraArgs` | `[]` | Extra arguments appended after `serve`. |
| `knav.trace.server` | `"off"` | LSP tracing: `off`, `messages`, or `verbose` (shown in the knav output channel). |

Commands: **knav: Restart Language Server** and **knav: Show Server Output**.

## Multi-root workspaces

knav indexes **one workspace root per server process** (it reads
`workspaceFolders[0]` during `initialize`). The extension therefore starts
**one language client per workspace folder**, each with a document selector and
file watcher scoped to that folder. Adding or removing a folder starts or stops
the corresponding client. A window with no folder open gets a single client with
no workspace root.

## Development

```bash
npm install
npm run check              # tsc --noEmit
npm run test:unit          # node:test on the pure helpers (server path, args)
npm run test:integration   # launches a real VS Code via @vscode/test-electron
npm run package           # produces knav-vscode.vsix
```

The integration test copies `test/fixture` (a tiny Gradle Kotlin project) to a
temp directory, points `knav.serverPath` at `target/release/knav`, launches
VS Code, activates the extension, and performs real LSP round trips through the
VS Code API (`vscode.executeDefinitionProvider`, completion and workspace
symbol). It uses an installed VS Code when found (`VSCODE_EXECUTABLE` can
override the path), otherwise `@vscode/test-electron` downloads one.

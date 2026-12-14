# knav for Cursor / Open VSX / VS Code

First-class editor extension (published on [Open VSX](https://open-vsx.org/extension/knav/knav-vscode) for Cursor, Windsurf, VSCodium, and compatible editors, with `.vsix` packages on GitHub Releases for official VS Code) for [knav](https://github.com/abhishekdewan101/knav), a zero-JVM
Kotlin / Java / Android language server written in Rust. The extension spawns
`knav serve` over stdio and wires it into the editor with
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

## Requirements & Setup

- VS Code 1.91 or newer.
- The `knav` language server binary.

If `knav` is not already installed when you open a Kotlin or Java workspace, the extension guides you through setup automatically:

1. **Download prebuilt binary (Recommended — no Rust required):** Click **Download knav** in the prompt (or run **knav: Install or Download Language Server** from the Command Palette) to fetch the matching SHA-256-verified binary from GitHub Releases into VS Code storage.
2. **Install from crates.io via Cargo:** Run `cargo install knav` (the extension can run this for you in an integrated terminal, or point you to [rustup.rs](https://rustup.rs) if Cargo is not installed yet).
3. **Use an existing binary:** Click **Locate Binary...** or set `knav.serverPath` to your local `knav` executable.

The extension automatically looks for `knav` on `PATH`, in its managed download cache, and in common install directories (`~/.cargo/bin`, `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin`).

## Commands & Settings

| Setting | Default | Description |
| --- | --- | --- |
| `knav.serverPath` | `"knav"` | Absolute path to the executable, or a command name resolved on `PATH` (default `knav` also checks managed downloads and `~/.cargo/bin`). |
| `knav.extraArgs` | `[]` | Extra arguments appended after `serve`. |
| `knav.trace.server` | `"off"` | LSP tracing: `off`, `messages`, or `verbose` (shown in the knav output channel). |

Commands:
- **knav: Install or Download Language Server**
- **knav: Restart Language Server**
- **knav: Show Server Output**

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

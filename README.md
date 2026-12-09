<div align="center">

<img src="docs/assets/knav-mascot.png" alt="knav mascot" width="200" />

# knav

**A fast, zero-JVM language server for Kotlin, Java, Jetpack Compose and Android.**

Instant navigation, semantic highlighting, safe rename and code review across 100+ module Android projects in **Zed** and **Neovim** — no Gradle sync, no JVM, no Android Studio.

[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange?logo=rust)](https://www.rust-lang.org)
[![LSP 3.17](https://img.shields.io/badge/LSP-3.17-7F52FF)](https://microsoft.github.io/language-server-protocol/)
[![License: MIT](https://img.shields.io/badge/license-MIT-3DDC84)](LICENSE)

</div>

---

## Why knav

Opening a large Android repository in a lightweight editor usually means choosing between a heavyweight JVM language server that waits on Gradle, and no code intelligence at all. `knav` is the third option: a pure-Rust LSP that reads your Gradle files, source tree, Android SDK and cached `.jar`/`.aar` libraries directly, and is answering queries in milliseconds.

It is built for **reading, navigating and reviewing code**, not for compiling it.

## What you get

| Area | Highlights |
| --- | --- |
| **Navigation** | Go to definition / type definition / implementation, references, call and type hierarchies, document & workspace symbols. |
| **Kotlin & Compose** | Type inference through `StateFlow`/`collectAsState`, `by` delegates, destructuring, smart casts, generics and function-typed args, typealiases, companion extensions, callable references, `operator fun invoke`. |
| **Binary libraries** | Pure-Rust `.class` reader and Kotlin `@Metadata` decoder: parameter names, defaults, value classes (`Dp`, `Color`), `RowScope.weight`, `BoxScope.align`, `8.dp`, stdlib extensions — with `*-sources.jar` or synthesized stubs. |
| **Android** | `R.string` / `R.drawable` / `R.color` / `R.id` / `R.dimen` navigation and references into XML, hover previews, live re-indexing on save. |
| **Editing** | Completion (fuzzy/camelCase, expected type, Compose scopes, `R.*`, named args, trailing-lambda and `override` snippets, auto-import), signature help, code actions, inlay hints, hover. |
| **Safe refactoring** | Semantically verified rename and references with `prepareRename`/`rename` parity and guards for ambiguous overloads, callable refs, shared imports, aliases, implicit `it` and external symbols. |

See [Supported LSP features](#supported-lsp-features) for the full list.

## Supported LSP features

| | |
| --- | --- |
| `textDocument/definition` · `typeDefinition` | `textDocument/completion` |
| `textDocument/implementation` · `references` | `textDocument/signatureHelp` |
| `callHierarchy/incomingCalls` · `outgoingCalls` | `textDocument/codeAction` |
| `typeHierarchy/supertypes` · `subtypes` | `textDocument/inlayHint` |
| `textDocument/semanticTokens/full` | `textDocument/hover` |
| `textDocument/documentSymbol` · `workspace/symbol` | `textDocument/prepareRename` · `rename` |

## What knav deliberately skips

To stay under half a second for warm startup and sub-millisecond median queries:

- **No compiler diagnostics or build execution.** Use Gradle and CI for that.
- **No heavy compiler refactorings** (extract method, change signature).
- **Fast structural inference, not a full K2 constraint solver.** Unbuilt KSP/Hilt generated classes and full overload constraint solving are out of scope.

---

## Performance

Measured on Apple Silicon across twelve real-world Android / Kotlin / Compose / KMP repositories plus a generated 250-module monorepo:

| Target Workspace | Ecosystem | Modules | Files | Binary Classes | Resolution | Completion Top-5 / Any (p50) | Warm Startup | Peak RSS | Go-to-Def (p50 / p95) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **[Coil](https://github.com/coil-kt/coil)** | KMP + Compose + Android | 29 | 474 | 32,939 | **93.99%** | **85.8%** / 95.8% (0.33 ms) | **209 ms** | 230 MB | 0.088 ms / 1.55 ms |
| **[DuckDuckGo](https://github.com/duckduckgo/Android)** | Large production Android app | 202 | 7,011 | 20,125 | **89.52%** | **91.7%** / 99.2% (11.99 ms) | **673 ms** | 1,039 MB | 0.072 ms / 0.69 ms |
| **[CatchUp](https://github.com/ZacSweers/CatchUp)** | Android (Circuit + Metro + Compose) | 34 | 210 | 22,083 | **88.76%** | **94.2%** / 100.0% (0.25 ms) | **178 ms** | 156 MB | 0.164 ms / 1.58 ms |
| **[Thunderbird](https://github.com/thunderbird/thunderbird-android)** | Multi-module mail app | 157 | 3,850 | 21,170 | **88.71%** | **91.7%** / 98.3% (2.78 ms) | **565 ms** | 451 MB | 0.053 ms / 1.80 ms |
| **[Circuit](https://github.com/slackhq/circuit)** | Compose + KMP Presenter/UI | 45 | 561 | 49,032 | **88.18%** | **87.5%** / 99.2% (0.51 ms) | **360 ms** | 322 MB | 0.349 ms / 1.66 ms |
| **[OkHttp](https://github.com/square/okhttp)** | Large Kotlin + Java Interop | 35 | 631 | 30,151 | **87.98%** | **94.2%** / 99.2% (0.79 ms) | **184 ms** | 264 MB | 0.075 ms / 1.30 ms |
| **[Arrow](https://github.com/arrow-kt/arrow)** | Functional Kotlin, heavy generics | 37 | 776 | 24,862 | **87.97%** | **90.8%** / 95.0% (0.46 ms) | **260 ms** | 258 MB | 0.004 ms / 2.33 ms |
| **[NowInAndroid](https://github.com/android/nowinandroid)** | Official Compose + Hilt App | 36 | 309 | 26,314 | **87.01%** | **85.8%** / 88.3% (0.23 ms) | **195 ms** | 181 MB | 0.046 ms / 1.32 ms |
| **[NewPipe](https://github.com/TeamNewPipe/NewPipe)** | Java/Kotlin interop media app | 4 | 668 | 17,971 | **84.61%** | **80.0%** / 89.2% (0.85 ms) | **338 ms** | 199 MB | 0.066 ms / 0.75 ms |
| **[Metro](https://github.com/ZacSweers/metro)** | Kotlin DI + Compiler Plugin + KMP | 55 | 976 | 32,044 | **84.58%** | **88.3%** / 96.7% (1.46 ms) | **298 ms** | 391 MB | 0.003 ms / 5.42 ms |
| **[Detekt](https://github.com/detekt/detekt)** | Large multi-module Kotlin analysis | 41 | 1,073 | 29,743 | **80.26%** | **99.2%** / 99.2% (1.15 ms) | **206 ms** | 250 MB | 0.002 ms / 0.91 ms |
| **[SQLDelight](https://github.com/cashapp/sqldelight)** | KMP compiler plugin + SQL codegen | 43 | 653 | 28,083 | **72.82%** | **82.5%** / 82.5% (0.48 ms) | **218 ms** | 211 MB | 0.001 ms / 0.10 ms |
| **Synth250** (synthetic) | 250-Module Compose + Java Monorepo | 250 | 1,794 | 13,831 | **100.00%** | **100.0%** / 100.0% (0.30 ms) | **139 ms** | 108 MB | 0.005 ms / 0.06 ms |

Reproduce with `./scripts/bench-corpus.sh` and `./scripts/run-regression.sh`.

---

## Installation

**Prerequisites:** a [Rust toolchain](https://rustup.rs/) (1.85+). `ANDROID_HOME` and an existing `~/.gradle/caches` are picked up automatically if present.

```bash
git clone https://github.com/abhishekdewan101/knav.git
cd knav
cargo build --release
```

Install onto your `PATH`:

```bash
# macOS Apple Silicon: always unlink first. Overwriting a running Mach-O binary
# in place can make the kernel SIGKILL it on next launch (cached code signature).
rm -f /opt/homebrew/bin/knav ~/.local/bin/knav
cp target/release/knav /opt/homebrew/bin/knav
cp target/release/knav ~/.local/bin/knav
chmod +x /opt/homebrew/bin/knav ~/.local/bin/knav
```

Or: `cargo install --path crates/knav-cli`.

---

## Editor setup

`knav` speaks standard LSP over stdio. Any client works; tested configs live in [`editors/`](editors/).

### Zed

1. Install Zed's **Kotlin** (and optionally **Java**) extensions for Tree-sitter highlighting.
2. Apply the upgraded Kotlin/Compose/Gradle-KTS queries: `./scripts/install-zed-highlights.sh`
3. Merge [`editors/zed/settings.json`](editors/zed/settings.json) into `~/.config/zed/settings.json`. It registers `knav serve`, enables combined semantic tokens, and maps Compose/Android token modifiers to colors.
4. Optional: copy [`editors/zed/keymap.json`](editors/zed/keymap.json) for Android Studio-style navigation keys.

More detail in [`editors/zed/README.md`](editors/zed/README.md).

### Neovim (0.11+)

Source [`editors/neovim/knav.lua`](editors/neovim/knav.lua) (or drop it in `~/.config/nvim/lua/plugins/`). It registers `knav serve` for `kotlin` and `java`, roots on `settings.gradle(.kts)`, `.knav` or `.git`, and installs review-friendly keymaps.

### Any other LSP client

Point the client at `knav serve` over stdio with:

- **Filetypes:** `kotlin`, `java` (Gradle KTS also works)
- **Root markers:** `settings.gradle.kts`, `settings.gradle`, `.knav`, `.git`

### Optional: exact Gradle export (Tier 1)

Tier-0 static discovery works out of the box. For exact resolved module dependencies and transitive JAR/`sources.jar` paths from custom convention plugins, run once:

```bash
./gradlew --no-configuration-cache \
  --init-script /path/to/knav/scripts/knav-export.init.gradle \
  knavExportModel
```

This writes `.knav/project.json`, which `knav` loads automatically.

---

## CLI

```bash
knav serve                                   # LSP 3.17 server over stdio
knav inspect /path/to/repo                   # Discovered module graph, SDKs, libraries
knav index /path/to/repo                     # Cold/warm indexing speed and memory
knav stats /path/to/repo                     # Resolution rate and top unresolved symbols
knav bench /path/to/repo [--gate gate.json]  # Startup, RSS, accuracy, p50/p95/p99 latency
knav verify /path/to/repo truth.json         # Ground-truth navigation/references/rename suite
knav gen-synth ./synth250 --modules 250      # Generate an N-module Compose+Java+Android repo
```

---

## How we ensure coverage

Resolution is measured, not assumed. `knav stats` walks every reference in the workspace (declaration names excluded) and reports the share that resolves to a workspace declaration, local, binary symbol or Android resource. That number is a **coverage** metric: it says a target was found, not that it was the right one. Correctness is checked separately.

Four layers keep us honest:

1. **Ground-truth suites** — hand-written Definition / Implementation / References / Rename assertions, run with `knav verify` against real repositories ([`benchmarks/nowinandroid_ground_truth.json`](benchmarks/nowinandroid_ground_truth.json)) and the synthetic 250-module repo.
2. **Adversarial regression tests** — 60 LSP-level tests for rename safety, references, semantic tokens, protocol compliance and completion, alongside unit and E2E tests (`cargo test --workspace`).
3. **Performance & accuracy gates** — per-repo JSON gates enforce minimum resolution, completion accuracy, startup time, RSS and p95 latencies ([`benchmarks/`](benchmarks)).
4. **A real-world corpus** — twelve open-source Android/Kotlin/KMP repositories spanning production Compose apps, KMP libraries, Java interop, compiler plugins, DI, SQL codegen and large-scale analysis, plus a generated 250-module monorepo.

The full gate:

```bash
./scripts/run-regression.sh
```

runs the workspace tests, a clean release build, NowInAndroid ground truth + performance gate, synthetic generation, and the 250-module scale gate. The multi-repo corpus gate is separate:

```bash
./scripts/bench-corpus.sh                  # All repos (auto-clones into gitignored .bench/corpus/)
./scripts/bench-corpus.sh circuit metro    # A subset
```

## Documentation

- **[`AGENTS.md`](AGENTS.md)** — engineering and handoff guide: crate map, resolution/rename invariants, cache versioning, Tree-sitter and Kotlin `@Metadata` quirks, known boundaries and test workflows.
- **[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)** — architecture and data flow across the eight crates and editor integrations.

## License

[MIT](LICENSE)

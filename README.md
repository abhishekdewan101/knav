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

| Target Workspace | Ecosystem | Modules | Files | Binary Classes | KNAV Score | Completion Top-1 / Top-5 | Warm Startup | RSS | Go-to-Def p95 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **Synth250** (synthetic) | 250-Module Compose + Java Monorepo | 250 | 1,994 | 14,227 | **100.00** | **78.8%** / 95.0% | **158 ms** | 120 MB | 0.07 ms |
| **[Coil](https://github.com/coil-kt/coil)** | KMP + Compose + Android | 29 | 474 | 30,409 | **92.73** | **62.0%** / 87.0% | **217 ms** | 219 MB | 1.45 ms |
| **[DuckDuckGo](https://github.com/duckduckgo/Android)** | Large production Android app | 202 | 7,011 | 19,003 | **87.62** | **58.2%** / 80.8% | **1281 ms** | 894 MB | 1.46 ms |
| **[Thunderbird](https://github.com/thunderbird/thunderbird-android)** | Multi-module mail app | 157 | 3,865 | 20,262 | **87.52** | **62.2%** / 83.0% | **638 ms** | 389 MB | 1.45 ms |
| **[NowInAndroid](https://github.com/android/nowinandroid)** | Official Compose + Hilt App | 36 | 309 | 25,848 | **86.49** | **57.8%** / 80.0% | **221 ms** | 184 MB | 1.71 ms |
| **[CatchUp](https://github.com/ZacSweers/CatchUp)** | Android (Circuit + Metro + Compose) | 34 | 210 | 21,334 | **85.87** | **49.8%** / 78.5% | **190 ms** | 155 MB | 1.78 ms |
| **[Circuit](https://github.com/slackhq/circuit)** | Compose + KMP Presenter/UI | 45 | 561 | 48,603 | **83.58** | **55.5%** / 81.8% | **414 ms** | 322 MB | 1.73 ms |
| **[OkHttp](https://github.com/square/okhttp)** | Large Kotlin + Java Interop | 35 | 631 | 29,806 | **83.38** | **63.2%** / 83.2% | **263 ms** | 262 MB | 0.43 ms |
| **[NewPipe](https://github.com/TeamNewPipe/NewPipe)** | Java/Kotlin interop media app | 4 | 668 | 16,553 | **80.09** | **51.8%** / 76.8% | **206 ms** | 196 MB | 0.67 ms |
| **[Metro](https://github.com/ZacSweers/metro)** | Kotlin DI + Compiler Plugin + KMP | 55 | 976 | 31,676 | **78.91** | **48.8%** / 69.2% | **369 ms** | 342 MB | 1.65 ms |
| **[Arrow](https://github.com/arrow-kt/arrow)** | Functional Kotlin, heavy generics | 37 | 776 | 24,665 | **78.55** | **32.8%** / 58.0% | **192 ms** | 240 MB | 2.25 ms |
| **[Detekt](https://github.com/detekt/detekt)** | Large multi-module Kotlin analysis | 41 | 1,073 | 29,735 | **69.61** | **53.5%** / 76.0% | **231 ms** | 240 MB | 1.55 ms |
| **[SQLDelight](https://github.com/cashapp/sqldelight)** | KMP compiler plugin + SQL codegen | 43 | 653 | 28,003 | **69.10** | **50.0%** / 70.8% | **223 ms** | 213 MB | 0.76 ms |

Reproduce with `./scripts/bench-corpus.sh` and `./scripts/run-regression.sh`.

### Targets

The ratchet stops regressions; the ladder points at the next hole. Every benchmark run prints
the same table live (`knav bench <root> --ratchet <baseline> --targets benchmarks/targets.json`).
Sorted by gap to target.

| Workspace | KNAV Score | Target | Gap | Bottleneck | Completion top-1 | Top-1 target |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| NowInAndroid | **86.49** | 92.00 | +5.51 | members 79.2 | 57.8% | 75.0% |
| Thunderbird | **87.52** | 92.52 | +5.00 | calls 78.0 | 62.2% | 72.2% |
| DuckDuckGo | **87.62** | 92.62 | +5.00 | calls 75.0 | 58.2% | 68.2% |
| CatchUp | **85.87** | 90.87 | +5.00 | members 81.3 | 49.8% | 59.8% |
| OkHttp | **83.38** | 88.38 | +5.00 | calls 68.4 | 63.2% | 73.2% |
| Arrow | **78.55** | 83.55 | +5.00 | members 70.2 | 32.8% | 42.8% |
| Circuit | **83.58** | 88.58 | +5.00 | members 73.8 | 55.5% | 65.5% |
| NewPipe | **80.09** | 85.09 | +5.00 | members 75.0 | 51.8% | 61.8% |
| Metro | **78.91** | 83.91 | +5.00 | types 71.2 | 48.8% | 58.8% |
| Detekt | **69.61** | 74.61 | +5.00 | types 44.4 | 53.5% | 63.5% |
| SQLDelight | **69.10** | 74.10 | +5.00 | members 65.3 | 50.0% | 60.0% |
| Coil | **92.73** | 95.00 | +2.27 | members 86.6 | 62.0% | 72.0% |
| Synth250 | **100.00** | 100.00 | +0.00 | types 100.0 | 78.8% | 90.0% |

---

## Progress

<!-- progress:start -->
<!-- generated by scripts/update-progress.py from docs/progress.jsonl - do not edit by hand -->

![knav progress: NowInAndroid KNAV Score over improvement-loop iterations](docs/assets/knav-progress.svg)

**NowInAndroid KNAV Score: 86.56 -> 87.99** (+1.43) over 21 recorded points across 70 loop iterations (start 2026-12-10, latest 2026-12-13). synth250 holds at **100.00**.

<details>
<summary>Recorded milestones</summary>

| Iteration | Date | NowInAndroid | Delta | Note |
| ---: | --- | ---: | ---: | --- |
| 0 | 2026-12-10 | **86.56** | - | loop start (pre-iteration-1 measurement) |
| 1 | 2026-12-10 | **86.97** | +0.41 | I2 oracle file identity, members cluster, receiver-lambda scopes |
| 3 | 2026-12-10 | **86.98** | +0.01 | @JvmName/vararg overloads, with()/lambda receivers, references prefilter |
| 5 | 2026-12-10 | **86.99** | +0.01 | Java-Kotlin accessors, remaining member edges |
| 6 | 2026-12-10 | **87.10** | +0.11 | override stubs, literal receivers, version-catalog accessors |
| 8 | 2026-12-10 | **87.23** | +0.13 | convention plugins, signature help, index-owned text overlays |
| 9 | 2026-12-10 | **87.47** | +0.24 | Gradle Kotlin DSL jars, context-parameter receivers, R.* XML references |
| 13 | 2026-12-10 | **87.46** | -0.01 | KMP test source sets, XML resources, narrow out-of-scope-extension redo |
| 15 | 2026-12-10 | **87.50** | +0.04 | adversarial review of the cumulative loop diff |
| 16 | 2026-12-10 | **87.50** | +0.00 | content-addressed Gradle subsets, cache validation |
| 18 | 2026-12-10 | **87.52** | +0.02 | function-typed results, overload ties, extension ranking |
| 24 | 2026-12-11 | **87.52** | +0.00 | fresh 4-area sweep (#259-#269) |
| 26 | 2026-12-11 | **87.52** | +0.00 | trailing-lambda pinning, binary extension ranking |
| 40 | 2026-12-11 | **87.54** | +0.02 | qualifier segments unscored, String builtins, Bazel v1 discovery |
| 48 | 2026-12-11 | **87.71** | +0.17 | baseline re-record after the completion/hover/inference wave |
| 52 | 2026-12-11 | **87.83** | +0.12 | organize-imports safety, inlay/hover, LSP round 2, named args |
| 54 | 2026-12-12 | **87.89** | +0.06 | gap-analysis wave: binary generic substitution, named-arg completion, local chain hints (stdlib step table reverted) |
| 59 | 2026-12-12 | **87.92** | +0.03 | sweep wave: member lookup ranking, SDK resolution, Android XML, LSP sync |
| 62 | 2026-12-12 | **87.95** | +0.03 | sweep wave: gradle/binary/references/kotlin fixes |
| 66 | 2026-12-13 | **87.89** | -0.06 | wave 0: honest yardstick (leakage-free completion, Strict buckets, paired anchors, realistic didChange/RSS) + #408 redo; baselines re-anchored |
| 70 | 2026-12-13 | **87.99** | +0.10 | wave 4: reverse-dependent pruning (DDG refs p95 16.8 -> 6.0 ms), indexed completion, lazy codeAction, ResolveSessionGuard |

</details>
<!-- progress:end -->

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

### VS Code

The extension lives in [`editors/vscode-extension`](editors/vscode-extension). Build and install it locally:

```bash
cd editors/vscode-extension
npm install && npm run compile
npx vsce package --out knav-vscode.vsix
code --install-extension knav-vscode.vsix
```

It contributes Kotlin/Java support, starts `knav serve` over stdio (one client per workspace folder, so multi-root workspaces work), maps knav's semantic-token modifiers, and exposes `knav.serverPath` / `knav.extraArgs` / `knav.trace.server` plus restart and output commands. Set `knav.serverPath` if `knav` is not on `PATH`. See [its README](editors/vscode-extension/README.md) for details.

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
2. **Adversarial regression tests** — 87 LSP-level tests for rename safety, references, semantic tokens, protocol compliance and completion, alongside unit and E2E tests (`cargo test --workspace`).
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

<div align="center">

<img src="docs/assets/knav-mascot.png" alt="knav mascot" width="200" />

# knav

**A blazing-fast, zero-JVM Language Server (LSP) for multi-module Kotlin, Jetpack Compose, Java, and Android codebases.**

*Unshackle code inspection and agent-PR review from Android Studio — built in Rust for Zed and Neovim.*

[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange?logo=rust)](https://www.rust-lang.org)
[![LSP 3.17](https://img.shields.io/badge/LSP-3.17-7F52FF)](https://microsoft.github.io/language-server-protocol/)
[![License: MIT](https://img.shields.io/badge/license-MIT-3DDC84)](LICENSE)

</div>

---

## Why `knav`?

Reviewing code across 100+ module Android/Kotlin repositories in **Zed** or **Neovim** usually forces a painful choice: wait minutes for a heavyweight JVM compiler/Gradle sync that still breaks on multi-module Android projects, or fly blind with grep.

`knav` takes a different path: it is purpose-built for **instant code navigation, inspection, and safe small refactorings** with **zero JVM** and **zero Gradle sync wait**.

### What `knav` does

- **Zero-wait multi-module discovery:** Tier-0 static discovery parses `settings.gradle(.kts)`, `includeBuild`, `libs.versions.toml`, `build.gradle(.kts)` (including type-safe `projects.*` accessors), Android namespaces, `build/generated/`, `$ANDROID_HOME/platforms/android-*/android.jar`, and cached AndroidX/Compose/Coroutines `.aar`/`.jar` libraries in milliseconds. Optional Tier-1 Gradle export ([`scripts/knav-export.init.gradle`](scripts/knav-export.init.gradle)) is supported for exact transitive classpaths.
- **Native `.class` + Kotlin `@Metadata` decoding:** Pure-Rust JVMS Ch. 4 bytecode reader and Kotlin `@Metadata` protobuf decoder — inspect `Modifier.padding`, `8.dp`, `Flow.collectAsState`, `Color.Transparent`, `suspend fun delay`, and jump straight into extracted `*-sources.jar` files or synthesized Kotlin stubs.
- **Android resource navigation (`R.*` → XML):** Go to definition and hover previews (string/color values, namespaces, resource variants) across `R.string`, `R.drawable`, `R.color`, `R.id`, `R.dimen`, and aliased `R` imports.
- **Jetpack Compose & Kotlin idioms:** Type inference through `StateFlow` / `collectAsState` / `remember { mutableStateOf(...) }` delegates (`by`), `when`/`if` smart casts, multi-parameter generics, generic `typealias`, extension functions/properties, callable references (`::`), `operator fun invoke`, Kotlin↔Java bean getters (`tag.label` → `getLabel()`), and `$ident` string templates.
- **Semantically verified References, Hierarchies & Safe Rename:** O(1) inverted posting list (`ident_to_files`) paired with strict semantic receiver verification (`ResolveMode::Strict`), override chains, cross-file named arguments, `prepareRename`/`rename` parity, and automatic protection against renaming external library symbols, import aliases, or implicit `it`.
- **Full inspection LSP surface:**
  - `textDocument/definition` & `textDocument/typeDefinition`
  - `textDocument/implementation` (interfaces, sealed classes, overrides across modules)
  - `textDocument/references`
  - `callHierarchy/incomingCalls` & `callHierarchy/outgoingCalls`
  - `typeHierarchy/supertypes` & `typeHierarchy/subtypes`
  - `textDocument/hover` (inferred types, KDoc, module path, library coordinates, XML previews)
  - `textDocument/inlayHint` (inferred local variable types)
  - `textDocument/documentSymbol` & `workspace/symbol`
  - `textDocument/prepareRename` & `textDocument/rename`

### Explicit trade-offs (what `knav` intentionally skips)

To stay under ~100ms warm startup and sub-millisecond query latency without running `kotlinc` or a JVM:
- No full compiler diagnostics / red squiggles or build execution (use Gradle / CI for compilation checks).
- No autocomplete / complex extract-method refactorings.
- Type inference is fast and structural rather than a full Hindley-Milner / Kotlin K2 constraint solver.

---

## Performance Benchmarks

Measured on Apple Silicon (M-series) against real [`android/nowinandroid`](https://github.com/android/nowinandroid) and a generated 250-module Compose + Java + Android monorepo via `./scripts/run-regression.sh`:

| Target Workspace | Modules | Files | Binary Classes | Cold Startup | Warm Startup | Peak RSS | Go-to-Def (p50 / p95) | References (p50 / p95) | Hover (p50 / p95) | Workspace Symbol (p50 / p95) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **NowInAndroid** (real) | 36 | 309 | 23,581 | 601 ms | **62 ms** | 214 MB | 0.002 ms / 1.02 ms | 0.003 ms / 0.09 ms | 0.001 ms / 0.004 ms | 0.28 ms / 0.36 ms |
| **Synth250** (synthetic) | 250 | 1,794 | 13,039 | 326 ms | **75 ms** | 142 MB | 0.004 ms / 0.13 ms | 0.002 ms / 0.15 ms | 0.001 ms / 0.004 ms | 0.12 ms / 0.15 ms |

---

## Installation

### Prerequisites
- [Rust toolchain](https://rustup.rs/) (`cargo` / `rustc` 1.85+)
- Optional: `ANDROID_HOME` set (for `android.jar` and SDK sources) and `~/.gradle/caches` (automatically picked up if you've built Gradle projects on this machine)

### Build & Install

```bash
git clone https://github.com/abhishekdewan101/knav.git
cd knav
cargo build --release
```

Install the binary onto your `$PATH`:

```bash
# macOS (Apple Silicon note: always rm -f before cp to avoid Mach-O code-signature SIGKILL)
rm -f /opt/homebrew/bin/knav ~/.local/bin/knav
cp target/release/knav /opt/homebrew/bin/knav
chmod +x /opt/homebrew/bin/knav
```

Or install via Cargo:

```bash
cargo install --path crates/knav-cli
```

---

## Editor Setup

### Zed

1. Install the official **Kotlin** (and optionally **Java**) extensions in Zed for Tree-sitter syntax highlighting.
2. Merge [`editors/zed/settings.json`](editors/zed/settings.json) into `~/.config/zed/settings.json` so Zed launches `knav serve` for Kotlin and Java files.
3. Optionally copy the Android Studio–style navigation keybindings from [`editors/zed/keymap.json`](editors/zed/keymap.json) into `~/.config/zed/keymap.json`.
4. See [`editors/zed/README.md`](editors/zed/README.md) for details.

### Neovim (0.11+ / 0.12)

Copy or source [`editors/neovim/knav.lua`](editors/neovim/knav.lua) in your Neovim config. It registers `knav serve` for `kotlin` and `java` buffers rooted at `settings.gradle.kts`, `settings.gradle`, or `.git`.

### Optional Tier-1 Exact Gradle Export

`knav` works immediately out-of-the-box with Tier-0 static discovery. If a project uses complex custom Gradle convention plugins and you want exact resolved module dependencies and transitive JAR/sources paths, run once in your Android repo:

```bash
./gradlew --no-configuration-cache \
  --init-script /path/to/knav/scripts/knav-export.init.gradle \
  knavExportModel
```

This writes `.knav/project.json`, which `knav` detects and loads automatically on startup.

---

## CLI Commands

```bash
knav serve                                  # Start LSP 3.17 server over stdio
knav inspect /path/to/android-repo          # Print discovered multi-module graph & SDKs
knav index /path/to/android-repo            # Pre-warm .knav/cache disk caches
knav stats /path/to/android-repo            # Measure semantic resolution rate & top unresolved symbols
knav bench /path/to/android-repo            # Measure startup, RSS, accuracy, and p50/p95/p99 latencies
knav verify /path/to/repo truth.json        # Verify ground-truth navigation assertions
knav gen-synth ./synth250 --modules 250     # Generate an N-module Compose+Java+Android benchmark repo
```

---

## Regression & Performance Gate

Before and after any change, run the 5-stage automated regression gate:

```bash
./scripts/run-regression.sh
```

This verifies:
1. All unit, E2E LSP, and adversarial regression tests (`cargo test --workspace`)
2. Clean release build (`cargo build --release`)
3. Real `android/nowinandroid` ground-truth navigation assertions + performance/memory/accuracy gate ([`benchmarks/nowinandroid_gate.json`](benchmarks/nowinandroid_gate.json))
4. Generation of a 250-module Compose + Java + Android synthetic monorepo
5. 250-module scale ground-truth verification + performance gate ([`benchmarks/synth250_gate.json`](benchmarks/synth250_gate.json))

---

## Documentation for Contributors & AI Agents

- **[`AGENTS.md`](AGENTS.md)** — Complete engineering guide for AI coding agents and contributors: crate map, semantic invariants, cache versioning rules, Tree-sitter CST quirks, macOS ARM64 reinstall gotcha, and test/gate workflows.
- **[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)** — Deep-dive architecture and data flow across all 8 crates.

## License

[MIT](LICENSE)

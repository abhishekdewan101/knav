<div align="center">

<img src="docs/assets/knav-mascot.png" alt="knav mascot" width="200" />

# knav

**A blazing-fast, zero-JVM Language Server (LSP) & Zed syntax-highlighting suite for multi-module Kotlin, Jetpack Compose, Java, and Android codebases.**

*Unshackle code inspection and agent-PR review from Android Studio — built in Rust for Zed and Neovim.*

[![Rust](https://img.shields.io/badge/rust-1.85%2B-orange?logo=rust)](https://www.rust-lang.org)
[![LSP 3.17](https://img.shields.io/badge/LSP-3.17-7F52FF)](https://microsoft.github.io/language-server-protocol/)
[![License: MIT](https://img.shields.io/badge/license-MIT-3DDC84)](LICENSE)

</div>

---

## Why `knav`?

Reviewing code across 100+ module Android/Kotlin repositories in **Zed** or **Neovim** usually forces a painful choice: wait minutes for a heavyweight JVM compiler/Gradle sync that still breaks on multi-module Android projects, or fly blind with grep.

`knav` takes a different path: it is purpose-built for **instant code navigation, rich semantic highlighting, inspection, and safe small refactorings** with **zero JVM** and **zero Gradle sync wait**.

### What `knav` does

- **Zero-wait multi-module discovery:** Tier-0 static discovery parses `settings.gradle(.kts)`, `includeBuild`, `libs.versions.toml`, `build.gradle(.kts)` (including type-safe `projects.*` accessors), Android namespaces, `build/generated/`, `$ANDROID_HOME/platforms/android-*/android.jar`, and cached AndroidX/Compose/Coroutines `.aar`/`.jar` libraries (plus `kotlin-stdlib`) in milliseconds. Optional Tier-1 Gradle export ([`scripts/knav-export.init.gradle`](scripts/knav-export.init.gradle)) is supported for exact transitive classpaths.
- **Native `.class` + Kotlin `@Metadata` decoding:** Pure-Rust JVMS Ch. 4 bytecode reader and Kotlin `@Metadata` protobuf decoder (including `ValueParameter` names, default-argument flags, constructor parameters, and inline/value-class types like `Dp`, `Color`, `TextUnit`) — inspect `Modifier.padding(horizontal: Dp = ..., vertical: Dp = ...)`, `RowScope.weight`, `BoxScope.align`, `8.dp`, `WindowInsets.safeDrawing`, `Flow.collectAsState`, `Color.Transparent`, `suspend fun delay`, and `kotlin-stdlib` extensions, jumping straight into extracted `*-sources.jar` files or synthesized Kotlin stubs.
- **Rich Kotlin / Jetpack Compose / Android Semantic Highlighting (Zed):** Full LSP 3.17 `textDocument/semanticTokens/full` paired with upgraded Tree-sitter `highlights.scm` ([`editors/zed-extension/`](editors/zed-extension/)) — highlights `@Composable` calls/properties, `suspend` functions, extension functions/properties (including Compose scope modifiers like `Modifier.weight(1f)` and `Modifier.align(...)`), Android `R.*` resources, mutable `var` underlines, `@Deprecated` strikethrough, smart casts, and named arguments.
- **Android resource navigation (`R.*` → XML):** Go to definition, `findReferences`, and hover previews (string/color values, namespaces, resource variants) across `R.string`, `R.drawable`, `R.color`, `R.id`, `R.dimen`, and aliased `R` imports, with live XML re-indexing on save.
- **Jetpack Compose & Kotlin idioms:** Type inference through `StateFlow` / `collectAsState` / `remember { mutableStateOf(...) }` delegates (`by`), destructuring (`val (a, b) = pair`), `when`/`if`/early-return smart casts, multi-parameter generics (including function-typed args like `Map<(Int) -> Unit, Item>`), generic `typealias`, extension & companion-object extensions, callable references (`::`), `operator fun invoke`, Kotlin↔Java bean getters (`tag.label` → `getLabel()`), and `$ident` string templates.
- **Semantically verified References, Hierarchies & Safe Rename:** O(1) inverted posting list (`ident_to_files`) paired with strict semantic verification (`ResolveMode::Strict`), diamond override hierarchies, cross-file named arguments, `prepareRename`/`rename` parity, and comprehensive safety guards against ambiguous overloads, callable references, shared imports, external library symbols, import aliases, and implicit `it`.
- **Fast zero-JVM autocomplete, signature help & quick-fixes:**
  - **`textDocument/completion`**: Fuzzy / camelCase ranking, type-position filtering (`val x: `, `List<`, `is `), expected-type enum/sealed/local boosting, dot/member/cast chains (`(state as Success).`), Compose `Modifier` & scope extensions (`Row { Modifier.weight }`, `Box { Modifier.align }`), Android `R.*` & `R.string.*` with XML value previews, Kotlin named arguments across workspace & binary Compose/Java-annotation APIs (`Modifier.padding(horizontal = )`, `@Config(application = )`), smart trailing-lambda snippets (`Row { $0 }`, `map { $0 }`), `override ` stub generation, `@Annotation` & package-first `import` completions, and one-keypress auto-import `additionalTextEdits`.
  - **`textDocument/signatureHelp`**: Live parameter tooltips triggered on `(` and `,` across workspace overloads, constructors, and binary Compose/stdlib `@Metadata` APIs with positional & out-of-order named-argument highlighting.
  - **`textDocument/codeAction`**: `Cmd+.` quick-fixes for **auto-importing** unresolved symbols (`Import com.foo.Bar` / `Import androidx.compose...`) and **implementing missing interface/abstract members** (`Implement missing members (N)`).
- **Full inspection & editing LSP surface:**
  - `textDocument/completion` (fuzzy/camelCase, type-position & expected-type, Compose scopes, `R.*`, workspace & binary `@Metadata` named args, trailing-lambda & `override` snippets, `@Annotation`, `import`, auto-import)
  - `textDocument/signatureHelp` (multi-overload, positional & named-arg active parameter highlighting)
  - `textDocument/codeAction` (auto-import quick-fixes & implement missing interface/abstract members)
  - `textDocument/definition` & `textDocument/typeDefinition` (smart-cast & named-param aware)
  - `textDocument/implementation` (interfaces, sealed classes, enum entries, overrides across modules)
  - `textDocument/references` (including KMP `expect`/`actual` unification across source sets)
  - `textDocument/semanticTokens/full`
  - `callHierarchy/incomingCalls` & `callHierarchy/outgoingCalls` (including `::callableRef`)
  - `typeHierarchy/supertypes` & `typeHierarchy/subtypes` (including `typealias` & enum entries)
  - `textDocument/hover` (inferred types, Kotlin `@Metadata` binary signatures, KDoc, module path, library coordinates, XML previews)
  - `textDocument/inlayHint` (inferred local variable types + positional call parameter-name hints for workspace & binary `@Metadata` APIs)
  - `textDocument/documentSymbol` & `workspace/symbol`
  - `textDocument/prepareRename` & `textDocument/rename`

### Explicit trade-offs (what `knav` intentionally skips)

To stay well under half a second for warm startup and sub-millisecond median query latency without running `kotlinc` or a JVM:
- No full compiler diagnostics / red squiggles or build execution (use Gradle / CI for compilation checks).
- No heavy compiler refactorings like extract-method / change-signature.
- Type inference is fast and structural rather than a full Hindley-Milner / Kotlin K2 constraint solver (so unbuilt KSP/Hilt generated classes and full overload constraint solving are out of scope).

---

## Performance Benchmarks

Measured on Apple Silicon (M-series) across **6 real-world open-source Android / Kotlin / Compose / KMP repositories** (`./scripts/bench-corpus.sh`) plus a generated 250-module Compose + Java + Android monorepo (`./scripts/run-regression.sh`):

| Target Workspace | Ecosystem | Modules | Files | Binary Classes | Resolution | Completion Top-5 / Any (p50) | Warm Startup | Peak RSS | Go-to-Def (p50 / p95) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **[Coil](https://github.com/coil-kt/coil)** | KMP + Compose + Android | 29 | 474 | 32,939 | **93.99%** | **85.8%** / 95.8% (0.33 ms) | **209 ms** | 230 MB | 0.088 ms / 1.55 ms |
| **[CatchUp](https://github.com/ZacSweers/CatchUp)** | Android (Circuit + Metro + Compose) | 34 | 210 | 22,083 | **88.76%** | **94.2%** / 100.0% (0.25 ms) | **178 ms** | 156 MB | 0.164 ms / 1.58 ms |
| **[Circuit](https://github.com/slackhq/circuit)** | Compose + KMP Presenter/UI | 45 | 561 | 49,032 | **88.18%** | **87.5%** / 99.2% (0.51 ms) | **360 ms** | 322 MB | 0.349 ms / 1.66 ms |
| **[OkHttp](https://github.com/square/okhttp)** | Large Kotlin + Java Interop | 35 | 631 | 30,151 | **87.98%** | **94.2%** / 99.2% (0.79 ms) | **184 ms** | 264 MB | 0.075 ms / 1.30 ms |
| **[NowInAndroid](https://github.com/android/nowinandroid)** | Official Compose + Hilt App | 36 | 309 | 26,314 | **87.01%** | **85.8%** / 88.3% (0.23 ms) | **195 ms** | 181 MB | 0.046 ms / 1.32 ms |
| **[Metro](https://github.com/ZacSweers/metro)** | Kotlin DI + Compiler Plugin + KMP | 55 | 976 | 32,044 | **84.58%** | **88.3%** / 96.7% (1.46 ms) | **298 ms** | 391 MB | 0.003 ms / 5.42 ms |
| **Synth250** (synthetic) | 250-Module Compose + Java Monorepo | 250 | 1,794 | 13,831 | **100.00%** | **100.0%** / 100.0% (0.30 ms) | **139 ms** | 108 MB | 0.005 ms / 0.06 ms |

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
cp target/release/knav ~/.local/bin/knav
chmod +x /opt/homebrew/bin/knav ~/.local/bin/knav
```

Or install via Cargo:

```bash
cargo install --path crates/knav-cli
```

---

## Editor Setup

### Zed

1. Install the official **Kotlin** (and optionally **Java**) extensions in Zed for Tree-sitter syntax highlighting.
2. Install the upgraded Kotlin/Compose/Gradle KTS Tree-sitter queries:
   ```bash
   ./scripts/install-zed-highlights.sh
   ```
3. Merge [`editors/zed/settings.json`](editors/zed/settings.json) into `~/.config/zed/settings.json` so Zed launches `knav serve` for Kotlin and Java files with `"semantic_tokens": "combined"` and Compose/Android token rules.
4. Optionally copy the Android Studio–style navigation keybindings from [`editors/zed/keymap.json`](editors/zed/keymap.json) into `~/.config/zed/keymap.json`.
5. See [`editors/zed/README.md`](editors/zed/README.md) for details.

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
knav index /path/to/android-repo            # Measure cold/warm indexing and pre-warm .knav/cache disk caches
knav stats /path/to/android-repo            # Measure semantic resolution rate & top unresolved symbols
knav bench /path/to/android-repo [--gate g]  # Measure startup, RSS, accuracy, and p50/p95/p99 latencies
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
1. All 98 unit, E2E LSP, Zed query compile, autocomplete, and adversarial regression tests (`cargo test --workspace`)
2. Clean release build (`cargo build --release`)
3. Real `android/nowinandroid` ground-truth navigation assertions (9/9) + performance/memory/accuracy gate ([`benchmarks/nowinandroid_gate.json`](benchmarks/nowinandroid_gate.json))
4. Generation of a 250-module Compose + Java + Android synthetic monorepo
5. 250-module scale ground-truth verification (7/7) + performance gate ([`benchmarks/synth250_gate.json`](benchmarks/synth250_gate.json))

### Multi-Repo Real-World Corpus Suite

Run `knav` against all 6 open-source Android / Kotlin / KMP repos (**NowInAndroid**, **Circuit**, **Metro**, **CatchUp**, **Coil**, **OkHttp**) with per-repo accuracy, startup, RSS, and latency gates:

```bash
./scripts/bench-corpus.sh                  # All 6 repos (auto-clones into gitignored .bench/corpus/)
./scripts/bench-corpus.sh circuit metro    # Specific repos only
```

---

## Documentation for Contributors & AI Agents

- **[`AGENTS.md`](AGENTS.md)** — Authoritative engineering & handoff guide for AI coding agents and contributors: crate map, semantic/rename invariants, autocomplete engine, cache versioning (`WORKSPACE_CACHE_VERSION = 12`, `CACHE_FORMAT_VERSION = 14`), Tree-sitter CST & Kotlin `@Metadata` quirks, macOS ARM64 reinstall rule, known boundaries / future roadmap, and test/gate workflows.
- **[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md)** — Deep-dive architecture and data flow across all 8 crates and editor integrations.

## License

[MIT](LICENSE)

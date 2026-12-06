# AGENTS.md — Engineering Guide for Future Agents & Contributors

This document is the authoritative onboarding and operational guide for any AI coding agent or human contributor working on **`knav`**. Read this before making edits.

---

## 1. Mission & Non-Negotiable Principles

`knav` is a **zero-JVM**, pure-Rust Language Server (LSP 3.17) for multi-module **Kotlin, Jetpack Compose, Java, and Android** codebases (100s of modules) targeting **Zed** and **Neovim**.

**Core priorities:**
1. **Speed & low memory:** Sub-second cold startup, <100ms warm startup, sub-millisecond median navigation/hover/reference latency, zero Gradle daemon wait.
2. **Semantic safety for refactoring & references:** Never silently corrupt code on `rename`, never emit overlapping `TextEdit`s, never cross unrelated types in `findReferences` or `plan_rename`, and never modify external library sources/stubs.
3. **Regression-gated changes:** Every bug fix or feature MUST come with a targeted regression test and MUST pass `./scripts/run-regression.sh`.

**Explicit non-goals (do NOT add these):**
- Never invoke `gradle` / `kotlinc` / JVM synchronously during LSP `initialize` or query handling.
- Do not sacrifice startup or query latency to chase full compiler diagnostics.

---

## 2. Workspace Layout (8-Crate Strict DAG)

```
knav-cli  ──► knav-lsp ──► knav-resolve ──► knav-index ──┬──► knav-project
                                                         ├──► knav-android
                                                         ├──► knav-binary
                                                         └──► knav-syntax
```

| Crate | Path | Responsibility |
| --- | --- | --- |
| `knav-project` | `crates/knav-project` | Tier-0 static Gradle discovery (`gradle_static.rs`: Kotlin & Groovy DSL, `libs.versions.toml` with out-of-order sections + `[bundles]`, `projects.*` accessors, `includeBuild`, namespaces), Tier-1 `.knav/project.json` loader (`json_model.rs`), Android SDK & Gradle cache JAR/AAR discovery (`sdk.rs`), and precomputed O(1) `module_ranks`. |
| `knav-android` | `crates/knav-android` | Parallel `roxmltree` + filesystem indexer for `res/` (`strings`, `colors`, `drawables`, `layouts`/`@+id`, `dimens`, `styles`, etc.) with UTF-8-safe preview truncation and strict/non-transitive namespace lookup. |
| `knav-binary` | `crates/knav-binary` | Pure-Rust JVMS Ch. 4 `.class` bytecode reader, Kotlin `@Metadata` BitEncoding + protobuf decoder (`kotlin_meta.rs`), `.jar`/`.aar` (`classes.jar`) indexer with `postcard` disk cache (`CACHE_FORMAT_VERSION`), and `*-sources.jar` / Kotlin stub materializer. |
| `knav-syntax` | `crates/knav-syntax` | Parallel Tree-sitter CST extractors (`kotlin.rs` using `brokk-tree-sitter-kotlin`, `java.rs` using `tree-sitter-java`) emitting `ParsedFileSummary` (`decls`, `occurrences`, `locals`, `smart_casts`, `has_non_ascii`). |
| `knav-index` | `crates/knav-index` | `WorkspaceIndex` holding `files`, `path_to_file`, `fqn_to_decls`, `name_to_decls`, `pkg_to_decls`, `extension_by_name`, `members_by_parent`, `subtypes_by_super`, O(1) `FxHashSet<FileId>` inverted posting lists (`ident_to_files`, `alias_to_files`), persistent `.knav/cache/workspace_files.bin` (`WORKSPACE_CACHE_VERSION`), `canonicalize_best_effort`, and incremental `update_file`/`remove_file`. |
| `knav-resolve` | `crates/knav-resolve` | `ResolveMode::{Lenient, Strict}` semantic resolver (`resolve.rs`), `TypeExpr` generic parser/formatter/substitutor + stdlib reactive steps (`types.rs`), semantically verified `find_references`, `find_implementations`, `call_hierarchy_*`, `type_hierarchy_*`, `can_rename_at`, `plan_rename` (`references.rs`), and `hover_at`/`inlay_hints` (`hover.rs`). |
| `knav-lsp` | `crates/knav-lsp` | Transport-independent `LspEngine` + `lsp-server` stdio loop (`lib.rs`), URI codec (`uri.rs`), bidirectional UTF-16↔UTF-8 codec + `LineIndex` (`utf16.rs`), E2E tests (`tests/lsp_e2e.rs`), and adversarial regression suite (`tests/adversarial_regressions.rs`). |
| `knav-cli` | `crates/knav-cli` | `knav` CLI binary (`serve`, `--stdio`, `inspect`, `index`, `stats`, `bench --gate`, `verify`, `gen-synth`). |

---

## 3. Critical Architectural Invariants (DO NOT BREAK)

1. **`ResolveMode::Lenient` vs `ResolveMode::Strict`:**
   - `Lenient` is ONLY for interactive go-to-definition and hover (may use global name fallbacks when a receiver type is opaque).
   - `Strict` MUST be used for `findReferences`, `callHierarchy`, `can_rename_at` (`prepareRename`), and `plan_rename` (`rename`). It NEVER guesses across unrelated types.
2. **`prepareRename` and `rename` MUST share `can_rename_at`:**
   - Both `LspEngine::handle_prepare_rename` and `plan_rename` call `knav_resolve::can_rename_at`. Never duplicate admissibility checks between them.
   - Rename MUST reject: external/binary symbols, `AndroidResource`, implicit lambda `it` (`lb.is_implicit`), import-alias usages (`occ.name != target_orig_name`), shared overloaded `ImportRef`s, and Kotlin/Java hard keywords.
   - `plan_rename` MUST emit strictly sorted, deduplicated, non-overlapping `RenameEdit`s.
3. **Primary constructor `val`/`var` single identity:**
   - Primary constructor `val`/`var` properties are registered ONLY as `DeclKind::Property` members (NEVER as duplicate `LocalBinding`s). Internal uses, external `obj.prop` accesses, AND `Cls(prop = ...)` `NamedArg` sites all resolve to the same `ResolvedTarget::WorkspaceDecl(prop_did)`.
   - Non-`val`/`var` primary ctor params, function params, and secondary ctor params are `LocalBinding`s; cross-file `NamedArg` sites resolve to `ResolvedTarget::NamedParam` and are included by `find_references_for_local` / `plan_rename`.
4. **Smart casts MUST NOT hijack symbol identity:**
   - `when (x) { is Sub -> ... }` and `if (x is Sub) { ... }` record `SmartCast` entries on `ParsedFileSummary` (NOT synthetic `LocalBinding`s). Type inference checks `find_smart_cast`, while go-to-definition, `find_references`, and `plan_rename` on `x` still resolve to the true declaration of `x`.
5. **External library isolation (`is_external`) & deletion lifecycle (`is_deleted`):**
   - Files outside `project.root` or inside `.knav/cache` or `$ANDROID_HOME/sources` are marked `is_external = true` and NEVER inserted into workspace lookup maps (`fqn_to_decls`, `ident_to_files`, `search_symbols`, etc.).
   - `remove_file` sets `is_deleted = true` and removes from lookup tables so `rebuild_tables` NEVER resurrects deleted files.
   - Always use `canonicalize_best_effort(path)` (NOT raw `std::fs::canonicalize`) so unsaved new files and already-deleted files resolve symlinks like macOS `/var` → `/private/var`.
6. **O(1) ASCII fast-path for LSP UTF-16 mapping:**
   - `ParsedFileSummary.has_non_ascii` is computed once at parse time.
   - When `!has_non_ascii`, `lsp_pos_to_utf8` and `span_to_lsp_range` MUST return immediately in O(1) with ZERO disk reads.
   - For non-ASCII files, batch handlers (`documentSymbol`, `references`, `workspace/symbol`, `rename`, `inlayHint`) MUST use `utf16::LineIndex` cached per file per request so conversion is O(N) instead of O(N×L).
7. **Disk cache versioning (MANDATORY on schema changes):**
   - If you change ANY serialized struct in `knav-syntax::model` (`ParsedFileSummary`, `DeclSummary`, `LocalBinding`, `SmartCast`, `IdentOccurrence`, `InitExprHint`), you MUST bump `WORKSPACE_CACHE_VERSION` in `crates/knav-index/src/lib.rs`.
   - If you change ANY serialized struct in `knav-binary` (`BinaryClass`, `BinaryMember`, `JarCacheFile`), you MUST bump `CACHE_FORMAT_VERSION` in `crates/knav-binary/src/lib.rs`.
   - Failing to bump cache versions causes stale `.knav/cache/*.bin` files to fail deserialization or silently serve outdated metadata.

---

## 4. Hard-Won Gotchas & Subtle Quirks

### macOS Apple Silicon (ARM64) Binary Reinstall
Never overwrite an already-executed binary in place with `cp` on macOS ARM64 — the kernel caches the vnode's code signature and immediately `SIGKILL`s the overwritten binary on next launch!
**Always unlink first:**
```bash
rm -f "$HOME/.local/bin/knav" /opt/homebrew/bin/knav
cp target/release/knav "$HOME/.local/bin/knav"
cp target/release/knav /opt/homebrew/bin/knav
chmod +x "$HOME/.local/bin/knav" /opt/homebrew/bin/knav
```

### `brokk-tree-sitter-kotlin` CST Quirks
- **`directly_assignable_expression`**: LHS of `obj.prop = x` and `obj.prop += x` is NOT `navigation_expression`; it is `directly_assignable_expression` with `navigation_suffix` children.
- **`function_value_parameter` wraps `parameter`**: When walking parameter type/default refs in `walk_fn_params_refs`, you MUST recurse into nested `"parameter"` nodes to skip the parameter's `simple_identifier` — otherwise you emit a duplicate `OccKind::SimpleRef` at the exact same span as `OccKind::DeclName`!
- **`interpolated_identifier`**: Inside `"Hello $name"`, `interpolated_identifier` is a leaf token whose text is `"name"` (without `$`), with NO child `simple_identifier`.
- **Local vs member `property_declaration`**: Use the CST parent (`!matches!(parent.kind(), "source_file" | "class_body" | "enum_class_body")`), NOT `enclosing.kind.is_type()`, so `init { val tmp = 1 }` is local while `enum_entry` body members stay declarations.

### Kotlin `@Metadata` Protobuf (`crates/knav-binary/src/kotlin_meta.rs`)
Official `org.jetbrains.kotlin.metadata` (`metadata.proto`) field numbers are easy to get wrong — double-check against Kotlin's `metadata.proto` before editing:
- `Function` / `Property`: `old_flags = 1`, `name = 2` (NOT `6`!), `return_type = 3`, `return_type_id = 9`, `receiver_type = 5`, `receiver_type_id = 10` (on `Property`), `value_parameter = 6` (on `Function`).
- `Type`: `argument = 2`, `nullable = 3`, `class_name = 6`, `type_parameter_name = 9`.
- Kotlin `FileFacade` classes frequently have overloaded extension functions/properties (e.g. `Int.dp`, `Float.dp`, `Double.dp`) — always store overloads as `Vec<...>` and match by receiver type!

### `lsp-server` 0.10 & `lsp-types` 0.97 Quirks
- Always call `drop(connection);` before `io_threads.join()?;` in `run_stdio_server`, otherwise `io_threads.join()` deadlocks after `shutdown`/`exit`.
- `lsp-server` 0.10's `Response` uses `response_result: Result<Value, ResponseError>`.
- `lsp-types` 0.97's `ServerCapabilities` lacks `type_hierarchy_provider`, so `LspEngine::server_capabilities_json()` injects `"typeHierarchyProvider": true` directly into the serialized JSON object.

### Gradle Cache & AndroidX KMP AARs
- AndroidX KMP artifacts in `~/.gradle/caches/modules-2/files-2.1` often store bytecode as unversioned `runtime.aar` / `material3.aar` / `ui.aar` inside versioned directories. `knav-project/src/sdk.rs` handles this — do not assume AAR filenames always contain a version number.

---

## 5. Development & Verification Workflow

### Fast inner loop
```bash
cargo test --workspace                                      # All unit, E2E, and adversarial tests
cargo test -p knav-lsp --test adversarial_regressions       # Adversarial regression suite
cargo test -p knav-syntax                                   # Tree-sitter extractor unit tests
cargo test -p knav-resolve                                  # Multi-module resolution tests
```

### Full 5-stage regression gate (REQUIRED before finishing any task)
```bash
./scripts/run-regression.sh
```
This builds release, runs all tests, verifies `benchmarks/nowinandroid_ground_truth.json`, enforces `benchmarks/nowinandroid_gate.json`, generates a 250-module synthetic monorepo in `.bench/synth250`, and enforces `benchmarks/synth250_gate.json`.

### Live stdio LSP smoke test
You can talk directly to `knav serve` over stdio with JSON-RPC `Content-Length` framing to reproduce editor issues on `.bench/nowinandroid` or any temp workspace.

### Where to add new tests
- Syntax extraction edge cases → `crates/knav-syntax/src/lib.rs`
- Multi-module resolution / type inference → `crates/knav-resolve/src/lib.rs`
- End-to-end LSP flows, rename safety, protocol compliance, adversarial regressions → `crates/knav-lsp/tests/adversarial_regressions.rs`
- Real-world Android/Compose ground-truth assertions → `benchmarks/nowinandroid_ground_truth.json`

# AGENTS.md — Engineering Guide for Future Agents & Contributors

This document is the authoritative onboarding, invariants, and handoff guide for any AI coding agent or human contributor working on **`knav`**. Read this end-to-end before modifying code, alongside:
- [`docs/HANDOFF_LOOP.md`](docs/HANDOFF_LOOP.md) — Current iteration state, traps, and **mandatory Pi / `subq-savant` (`thinking: high`) swarm policy**.
- [`docs/SWARM_WORK_QUEUE.md`](docs/SWARM_WORK_QUEUE.md) — Pre-sliced, file-locked atomic Work Packages (`WP-*`) for `#482`–`#493` across cheaper worker swarms and `subq-savant (high)`.
- [`docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`](docs/AUTONOMOUS_AUDIT_PLAYBOOK.md) — Mechanical 7-lens Staff audit methodology for recurring gap & Kotlin/Android ecosystem trend discovery.

---

## 1. Mission & Non-Negotiable Principles

`knav` is a **zero-JVM**, pure-Rust Language Server (LSP 3.17) and Zed syntax-highlighting suite for multi-module **Kotlin, Jetpack Compose, Java, and Android** codebases (100s of modules) targeting **Zed** and **Neovim**.

**Core priorities:**
1. **Speed & low memory:** Sub-second cold startup, <100 ms warm startup, sub-millisecond median navigation/hover/reference latency, zero Gradle daemon wait.
2. **Semantic safety for refactoring & references:** Never silently corrupt code on `rename`, never emit overlapping `TextEdit`s, never cross unrelated types or ambiguous overloads in `findReferences` or `plan_rename`, and never modify external library sources/stubs.
3. **Regression-gated changes:** Every bug fix or feature MUST come with a targeted regression test and MUST pass `./scripts/run-regression.sh` with zero compiler warnings.

**Explicit non-goals (do NOT add these):**
- Never invoke `gradle` / `kotlinc` / JVM synchronously during LSP `initialize` or query handling.
- Do not sacrifice startup or query latency to chase full compiler diagnostics.
- Never weaken Zed's Workspace Trust settings (do NOT set `trust_all_worktrees` in editor configs).

---

## 2. Workspace Layout (8-Crate Strict DAG + Editor Assets)

```
knav-cli  ──► knav-lsp ──► knav-resolve ──► knav-index ──┬──► knav-project
                                                         ├──► knav-android
                                                         ├──► knav-binary
                                                         └──► knav-syntax
```

| Component | Path | Responsibility |
| --- | --- | --- |
| `knav-project` | `crates/knav-project` | Tier-0 static Gradle discovery (`gradle_static.rs`: Kotlin & Groovy DSL, `libs.versions.toml` with quoted brackets/hashes + out-of-order sections + `[bundles]`, `projects.*` accessors, `includeBuild`, namespaces), Tier-1 `.knav/project.json` loader (`json_model.rs`), Android SDK & Gradle cache JAR/AAR discovery (`sdk.rs`, excluding KMP metadata-only `-all.jar` archives and selecting largest primary JAR deterministically), and precomputed O(1) `module_ranks`. |
| `knav-android` | `crates/knav-android` | Parallel `roxmltree` + filesystem indexer for `res/` (`strings`, `colors`, `drawables`, `layouts`/`@+id`, `dimens`, `styles`, etc.) with UTF-8-safe preview truncation, strict/non-transitive namespace lookup, and live `didSave`/`didChangeWatchedFiles` XML re-indexing. |
| `knav-binary` | `crates/knav-binary` | Pure-Rust JVMS Ch. 4 `.class` bytecode reader (`classfile.rs`), Kotlin `@Metadata` BitEncoding + protobuf decoder (`kotlin_meta.rs`, decoding `ValueParameter` names/defaults/value-class types, `Constructor` params, `param_count` for overload scoring, `FileFacade` top-level/extension functions & properties, AND non-static member extensions like `RowScope.weight` / `BoxScope.align`), `.jar`/`.aar` (`classes.jar`) indexer with `postcard` disk cache (`CACHE_FORMAT_VERSION = 24`), O(log N) prefix indexes (`sorted_classes`, `sorted_facade_members`), `lookup_member_extensions_on`, and `*-sources.jar` / Kotlin stub materializer. |
| `knav-syntax` | `crates/knav-syntax` | Parallel Tree-sitter CST extractors (`kotlin.rs` using `brokk-tree-sitter-kotlin`, `java.rs` using `tree-sitter-java`) emitting `ParsedFileSummary` (`decls`, `occurrences`, `locals`, `smart_casts`, `has_non_ascii`), plus compile-time validation test `zed_kotlin_highlights_query_compiles_cleanly` for `editors/zed-extension/languages/kotlin/highlights.scm`. |
| `knav-index` | `crates/knav-index` | `WorkspaceIndex` holding `files`, `path_to_file`, `fqn_to_decls`, `name_to_decls`, `pkg_to_decls`, `extension_by_name`, `members_by_parent`, `subtypes_by_super` (including import-aliased & typealias supertypes), O(1) `FxHashSet<FileId>` inverted posting lists (`ident_to_files`, `alias_to_files`), persistent `.knav/cache/workspace_files.bin` (`WORKSPACE_CACHE_VERSION = 26`) and `.knav/cache/android_res.bin` (`ANDROID_RES_CACHE_VERSION`), `canonicalize_best_effort`, and clean incremental `update_file`/`remove_file` (with full cleanup in `remove_file_from_tables`). |
| `knav-resolve` | `crates/knav-resolve` | `ResolveMode::{Lenient, Strict}` semantic resolver (`resolve.rs`), `TypeExpr` arrow-safe generic parser/formatter/substitutor + stdlib reactive steps (`types.rs`), semantically verified `find_references`, `find_implementations`, `call_hierarchy_{incoming,outgoing}`, `type_hierarchy_{supertypes,subtypes}`, KMP `expect`/`actual` unification, shared `can_rename_at`, `plan_rename` (`references.rs`), `hover_at`/`inlay_hints_with_source` (inferred types + positional param hints, `hover.rs`), `complete_at` autocomplete engine (fuzzy/camelCase, type-position, expected-type, trailing-lambda & `override` stubs, `completion.rs`), `signature_help_at` (`signature_help.rs`), `code_actions_at` (auto-import & implement missing members, `code_actions.rs`), and LSP 3.17 `collect_semantic_tokens` (`semantic_tokens.rs`). |
| `knav-lsp` | `crates/knav-lsp` | Transport-independent `LspEngine` + `lsp-server` stdio loop (`lib.rs`, including `completion`, `signatureHelp`, `codeAction`, and `inlayHint`), URI codec (`uri.rs`), bidirectional UTF-16↔UTF-8 codec + `LineIndex` (`utf16.rs`), E2E tests (`tests/lsp_e2e.rs`), and the 138-test adversarial/LSP regression suite (`tests/adversarial_regressions.rs`). |
| `knav-cli` | `crates/knav-cli` | `knav` CLI binary (`serve`, `--stdio`, `inspect`, `index`, `stats`, `bench --gate`, `verify`, `gen-synth`). |
| Zed Extension & Highlighting | `editors/zed-extension/`, `editors/zed/`, `scripts/install-zed-highlights.sh` | Upgraded Tree-sitter `highlights.scm` (Kotlin + Gradle KTS), `semantic_token_rules.json` (Jetpack Compose `@Composable` magenta/pink, `suspend`, extensions, Android `R.*`, mutable `var` underline, `@Deprecated` strikethrough, smart casts, named args), and installer script into Zed's installed extensions directory. |

---

## 3. Critical Architectural Invariants (DO NOT BREAK)

### 3.1 Dual Resolution Modes (`ResolveMode::Lenient` vs `ResolveMode::Strict`)
- **`Lenient`** is ONLY for interactive go-to-definition (`textDocument/definition`), `typeDefinition`, and `hover`: may fall back globally when a receiver type is opaque, and jumps to `operator fun invoke` on callable property/local invocations.
- **`Strict`** MUST be used for:
  - `find_references` (both cursor resolution AND workspace occurrence verification)
  - `can_rename_at` (`prepareRename`) & `plan_rename` (`rename`)
  - `call_hierarchy_{incoming,outgoing}` & `type_hierarchy_{supertypes,subtypes}`
  - `collect_semantic_tokens` (prevents false-positive highlighting on unresolved symbols)
- In `Strict` mode:
  - Never perform global workspace-wide fallback across unrelated types/packages.
  - Preserve `LocalVar` / `Property` identity on `operator fun invoke` calls (`localGreeter("a")` stays bound to `localGreeter` so `references`/`rename` unify cleanly; `resolve_named_arg_target` still resolves `invoke` on `LocalVar`/`Property` for named arguments like `g(greeting = "hi")`).
  - Only match extensions that are in enclosing dispatch scope, explicitly/wildcard imported, same-package, or implicit Kotlin stdlib (the single default-import list in `crates/knav-resolve/src/imports.rs`).

### 3.2 Rename Safety & `prepareRename` / `rename` Parity
- Both `LspEngine::handle_prepare_rename` and `plan_rename` call **`knav_resolve::can_rename_at`**. Never duplicate admissibility checks between them.
- `can_rename_at` MUST reject:
  1. External/binary symbols (`BinarySymbol` or `file.is_external`) and `AndroidResource`.
  2. Implicit lambda parameter `it` (`lb.is_implicit`), synthesized `data class` `.copy(...)`, and import-alias usages (`occ.name != target_orig_name`).
  3. Kotlin and Java hard keywords (`is_hard_keyword`).
  4. **Overlapping-arity function overloads** (`has_same_arity_sibling_overload` using `arity_range` accounting for default parameters & `vararg`/`...` spread parameters) across:
     - Same class / companion (except identical-signature class-vs-companion pairs like `Tok.reset()` vs `Tok.Companion.reset()`, which never collide)
     - Supertype & subtype hierarchies (including diamond / multi-interface hierarchies via bidirectional fixed-point BFS in `collect_override_family`)
     - Member vs extension on the receiver hierarchy
     - Subtype/supertype extension receivers & generic-erased/nullable receivers (`receivers_may_collide` resolves workspace `DeclId`s first so distinct named companions like `Alpha.Factory` vs `Beta.Factory` do NOT falsely collide)
     - Cross-package extensions (`extension_by_name`) and cross-package co-imported non-extension top-level/object functions (`file_brings_decl_in_unqualified_scope`)
     - `Outer` vs `inner class Inner` member extensions (`hosts_can_share_dispatch_scope`)
  5. **Overloaded functions (even distinct-arity)** when:
     - Cursor is on `OccKind::ImportRef` or `OccKind::CallableRef`
     - ANY `OccKind::CallableRef` (`::bar`, `Foo::bar`) in the workspace resolves to ANY overload in the overload set (not just the target overload!)
     - Any caller relies on a shared explicit `import pkg.fn` or `import pkg.Obj.fn` (top-level, `object`/`companion` methods, or extensions)
  6. **Same-FQN type + factory function pairs** (`class Person(...)` + `fun Person(...)`) when renaming from a shared `ImportRef`, when constructor/factory arities overlap, or when a cross-package caller relies on shared `import pkg.Person`.
  7. **Overloaded function parameter renames** (`check_param_overload_collision`) when an overlapping-arity sibling overload shares the parameter name and ambiguous `NamedArg` call sites exist.
- Override parameter unification (`find_references_for_local`) MUST match strictly by parameter index (`fd.params.get(pi).filter(|p| p.name == name)`) — never fall back to scanning by name at a different parameter position (swapped override parameters!).
- `plan_rename` MUST emit strictly sorted, deduplicated, non-overlapping `RenameEdit`s.

### 3.3 Arity-Aware Resolution & Priority Ordering
- `resolve_fqn_target` takes `(..., arg_count: Option<u16>, types_only: bool)`: pass `occ.arg_count` from call sites (`resolve_qualified` Step 1, `resolve_unqualified_expr` Steps 3 & 5) and `types_only = true` from `resolve_type_target_with_mode`.
- `pick_best_decl` sorts by `(arity, mod_rank, gen_rank)` — exact arity ALWAYS beats closer module rank.
- `resolve_extension_by_name` sorts by `(arity_penalty > 0, !in_dispatch, match_rank, !imported, !same_pkg, vis_rank, arity_penalty)` — exact arity ALWAYS beats subtype specificity or dispatch scope.
- `resolve_qualified` Step 2, `resolve_unqualified_expr` Steps 2a/2b, and `resolve_member_on_type_ex` ONLY short-circuit on a workspace member when `arg_count_penalty == 0`; otherwise they retain it as a fallback and check extensions first.
- Member extensions (`md.receiver_type.is_some()`) are NEVER returned as regular class members in `lookup_member_in_workspace_type_ex` or `lookup_member_in_binary_type`, and are kept strictly separate from regular methods in `collect_override_family` (`receiver_types_override_compatible`).

### 3.4 Primary Constructor, Scoping & Smart Casts
- **Primary constructor `val`/`var` single identity:** Registered ONLY as `DeclKind::Property` members (never duplicate `LocalBinding`s). Internal uses, external `obj.prop`, and `Cls(prop = ...)` `NamedArg` sites all resolve to the same `WorkspaceDecl(prop_did)`.
- **Non-`val`/`var` primary constructor parameters:** Stored as `LocalBinding` with `allowed_spans` whitelisting ONLY `primary_constructor`, `delegation_specifier`s, `anonymous_initializer` (`init` blocks), and member `property_declaration` initializers/delegates (explicitly excluding `getter`/`setter`, `secondary_constructor`, member methods, and nested classes). Anonymous objects inside property initializers / `init` blocks inherit visibility automatically via byte containment.
- **Smart casts:** `when (x) { is Sub -> ... }`, `if (x is Sub) { ... }`, `if (x !is Sub) return`, and `x is Sub && ...` record `SmartCast` spans (never synthetic `LocalBinding`s). `active_smart_cast` validates `OccKind::SimpleRef` + empty qualifier chain + declaration precedes smart-cast scope so inner shadowing bindings and `holder.state` are never mis-narrowed. `resolve_type_definition` checks `active_smart_cast` first.
- **Nested vs `inner` class boundaries:** `enclosing_instance_type_chain` stops at non-`inner` nested classes and `companion object`s (while continuing through `EnumEntry` anonymous bodies). `enclosing_extension_receiver` stops at type/anonymous-object boundaries. `Base.Companion` is NOT inherited on type-qualified `Sub.make()` (`!static_only || curr == type_decl`).

### 3.5 Binary Dependencies & Jetpack Compose Member Extensions
- `sdk.rs` excludes KMP metadata-only `-all.jar` archives (`is_auxiliary_jar`) and picks the largest primary `.jar` deterministically so `kotlin-stdlib-X.Y.Z.jar` is never shadowed by `kotlin-stdlib-X.Y.Z-all.jar`.
- Cached `kotlin-compiler-embeddable`, `intellij-core` and `hamcrest-core` JARs are seeded only for projects that import their packages (`detect_scoped_imports` scans `import` lines in module source dirs), and only a filtered subset is materialized: imported types first, then the package alphabetically up to `MAX_SCOPED_CLASSES_PER_JAR`. Eagerly indexing the full JARs doubles the binary index and fails the startup/RSS gate (#144, #145, #146).
- `knav-binary` decodes BOTH static `FileFacade` extensions AND non-static member extensions (`RowScope.weight`, `BoxScope.align`, `ColumnScope.weight`, `LazyItemScope.animateItem`).
- `resolve_binary_extension` checks `enclosing_binary_dispatch_scopes(idx, file_id, from_enclosing, at_byte, mode)` FIRST:
  1. Enclosing trailing-lambda receiver scopes covering `at_byte` (Jetpack Compose layout/lazy/animation builders `Row`/`Column`/`Box`/`BoxWithConstraints`/`FlowRow`/`FlowColumn`/`LazyColumn`/`LazyRow`/`LazyVerticalGrid`/`item`/`items`/`AnimatedVisibility`/etc., `x.apply`/`x.run`, AND workspace functions with receiver-lambda parameters like `fun MyRow(content: RowScope.() -> Unit)`).
  2. Enclosing extension function receiver (`@Composable fun RowScope.Demo()`).
  3. Binary supertypes of enclosing workspace classes (`class MyScope : RowScope`).

### 3.6 Incremental Lifecycle, External Isolation & UTF-16 Fast Path
- **External library isolation (`is_external`):** Files outside `project.root` or under `.knav/cache` or `$ANDROID_HOME/sources` are never inserted into workspace lookup tables and cannot be renamed.
- **Deletion & edit cleanup:** `remove_file_from_tables` removes every decl, occurrence, import alias, and typealias key cleanly (preventing dangling `DeclId` panics after file deletes/shrinks); `remove_file` sets `is_deleted = true` so `rebuild_tables` never resurrects tombstones.
- **Symlink safety:** Always use `canonicalize_best_effort(path)` (never raw `std::fs::canonicalize`) so unsaved new files, deleted files, and macOS `/var` → `/private/var` symlinks match reliably (including Android XML `didSave`).
- **O(1) ASCII fast-path:** When `!ParsedFileSummary.has_non_ascii`, `lsp_pos_to_utf8` and `span_to_lsp_range` return in O(1) with zero disk reads. For non-ASCII files, batch handlers cache `utf16::LineIndex` per file per request.
- **Interner ownership (`Symbol` / `QualifierChain`, #212):** the interner is process-global and file-refcounted. `retain_summary_symbols` runs exactly once when a summary enters a `WorkspaceIndex`; `release_summary_symbols` runs exactly once when it is re-parsed, removed, or the index is dropped. Keep an `InternGuard` alive across every parse/deserialize → retain pair so a slot cannot be recycled before its summary registers. Slots are recycled at zero, so never hold a `Symbol`/`QualifierChain` handle across an index mutation or rebuild: `as_str`/`as_slice` are bounds-checked and return `""`/`&[]` once a handle has been recycled.
- **Disk cache versioning (MANDATORY on schema/extractor changes):**
  - Bump **`WORKSPACE_CACHE_VERSION`** (currently **`53`**) in `crates/knav-index/src/lib.rs` whenever ANY serialized struct in `knav-syntax::model` OR the syntax extraction output changes. `load_file_cache` reads the version header BEFORE decoding any entry (a rejected cache must never intern symbols) and also rejects trailing bytes (`postcard::take_from_bytes`), so a layout mismatch can never silently decode (#223).
  - Source cache validation trusts the cached stat stamp `(size, mtime, ctime, inode)` only when the platform provides ctime/inode AND the timestamps are sub-second. On coarse-timestamp filesystems a same-size rewrite inside one tick is invisible to the stamp, so validation falls back to the content hash; summaries decoded but not reused (changed/deleted files, trailing-byte rejection) release their interned symbols. Never re-introduce a full-file hash on the trusted warm path (#142, #221).
  - Bump **`ANDROID_RES_CACHE_VERSION`** (currently **`11`**) in `crates/knav-index/src/lib.rs` whenever `ResourceEntry` / `ResourceReference`, the `.knav/cache/android_res.bin` manifest layout, or the set of indexed resources changes. The cached Android resource index is reused only when the `(path, module, namespace, stat stamp, content hash when the stamp is untrusted)` manifest of every `res/**` file and adjacent `AndroidManifest.xml` is unchanged.
  - Bump **`CACHE_FORMAT_VERSION`** (currently **`41`**) in `crates/knav-binary/src/lib.rs` whenever ANY serialized struct in `knav-binary` OR bytecode/metadata decoding changes.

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

### Zed `highlights.scm` Validation
- **Never trust a visual read of Tree-sitter `.scm` queries alone!** Tree-sitter structural errors (like `(primary_constructor "constructor" @keyword)` where `"constructor"` is inside a child node, not a direct child) fail silently or disable highlighting in Zed.
- Always run `cargo test -p knav-syntax zed_kotlin_highlights_query_compiles_cleanly` (compiles `editors/zed-extension/languages/kotlin/highlights.scm` against `brokk-tree-sitter-kotlin` via `tree_sitter::Query::new`), and reinstall Zed assets via `./scripts/install-zed-highlights.sh`.
- `editors/zed/settings.json` sets `"semantic_tokens": "combined"` + `semantic_token_rules` so Tree-sitter handles keywords/strings/comments while `knav` overlays `@Composable`, `suspend`, `extension`, `androidResource`, `mutable`, `deprecated`, `smartCast`, `namedArgument`, and `defaultLibrary`.

### `brokk-tree-sitter-kotlin` & `tree-sitter-java` CST Quirks
- **`directly_assignable_expression`**: LHS of `obj.prop = x` and `obj.prop += x` is NOT `navigation_expression`; it is `directly_assignable_expression` with `navigation_suffix` children.
- **`function_value_parameter` wraps `parameter`**: Recurse into `"parameter"` in `walk_fn_params_refs` to skip the parameter's `simple_identifier` — otherwise you emit a duplicate `OccKind::SimpleRef` on top of `OccKind::DeclName`.
- **`interpolated_identifier`**: Inside `"Hello $name"`, leaf token text is `"name"` (without `$`), with no child `simple_identifier`.
- **Local vs member `property_declaration`**: Use the CST parent (`!matches!(parent.kind(), "source_file" | "class_body" | "enum_class_body")`), NOT `enclosing.kind.is_type()`.
- **Annotations with use-site targets & getters**: `@get:Composable`, `@get:Deprecated("...")`, and `val x: Int @Composable get() = ...` must strip the `@<target>:` prefix (`annotation_simple_name`) AND inspect child `getter` modifiers/annotations in `handle_property`.
- **Java `argument_list` comments**: `named_child_count()` in `tree-sitter-java` counts `line_comment` and `block_comment` nodes! Always use `count_java_args` to ignore comments.
- **Java `enum_constant` bodies**: Must walk children of `enum_constant` with `Some(decl_idx)` so overrides and helper calls inside enum constant anonymous bodies are indexed.
- **`ImportRef` emission**: Emit `OccKind::ImportRef` on the final segment of non-wildcard imports and on uppercase (type-like) intermediate/wildcard qualifiers (`Outer` in `import a.Outer.Inner` / `import a.Outer.*`), NEVER on lowercase package segments (`com`, `google`, `androidx`), which otherwise add ~16k unresolved occurrences and bloat `ident_to_files`.
- **Function arrows in `TypeExpr`**: `->` contains `>`! Both `split_top_level_args` and `find_matching_angle` in `crates/knav-resolve/src/types.rs` (and `strip_type_args` in `kotlin.rs`) MUST ignore `>` immediately preceded by `-` so `Map<(Int) -> Unit, Item>` and `Outer<Int>.Inner` parse intact.

### Kotlin `@Metadata` Protobuf (`crates/knav-binary/src/kotlin_meta.rs`)
Double-check field numbers against official `org.jetbrains.kotlin.metadata` (`metadata.proto`):
- `Function` / `Property`: `old_flags = 1`, `name = 2` (NOT `6`!), `return_type = 3`, `return_type_id = 7` (`Function`) / `9` (`Property`), `receiver_type = 5`, `receiver_type_id = 8` (`Function`) / `10` (`Property`), `value_parameter = 6` (`Function`).
- `Package` / `Class`: `type_table = 30` (NEVER `7`).
- `ValueParameter`: `type = 3`, `vararg_element_type = 4` (message), `type_id = 5` (varint), `vararg_element_type_id = 6`.
- `Property`: `getter_flags = 7`, `setter_flags = 8` (field `14` is `annotation`, NOT setter flags).
- `Type`: `argument = 2`, `nullable = 3`, `class_name = 6`, `type_parameter_name = 9`.
- `FileFacade` overloads (e.g. `Int.dp`, `Float.dp`, `Double.dp`) and `k=4` multi-file facades: always store overloads as `Vec<...>` and score by `(arity_diff, recv_rank)`; never synthesize a `Composer` receiver on top-level `@Composable val` properties.

### `lsp-server` 0.10 & `lsp-types` 0.97 Quirks
- Always call `drop(connection);` before `io_threads.join()?;` in `run_stdio_server`, otherwise `io_threads.join()` deadlocks after `shutdown`/`exit`.
- `lsp-types` 0.97 lacks `type_hierarchy_provider` on `ServerCapabilities`, so `LspEngine::server_capabilities_json()` injects `"typeHierarchyProvider": true` directly into the serialized JSON object.

---

## 5. Known Boundaries & High-Value Future Work

`knav` has passed many adversarial review rounds and an autonomous audit loop. It now has **1250 tests**, a KNAV Score of **88.06** on `nowinandroid` (Strict 86.75) and **100.00** on `synth250`, honest completion top-1 of **63.75%** (NIA) / **77.75%** (synth), and a warm index of ~182 ms (NIA, gate 250). If you pick this repo up later, here are the highest-leverage next improvements:

1. **Binary lambda-receiver decoding in `kotlin_meta.rs`:**
   - Currently `enclosing_binary_dispatch_scopes` in `crates/knav-resolve/src/resolve.rs` maps standard Compose DSL builders (`Row`, `Column`, `Box`, `LazyColumn`, `AnimatedVisibility`, etc.) plus workspace receiver-lambda functions and `apply`/`run`.
   - Extending `parse_function_proto` in `crates/knav-binary/src/kotlin_meta.rs` to decode `ValueParameter` types (specifically `kotlin.FunctionN` receiver annotations / first type argument on `@ExtensionFunctionType` parameters) would automatically discover *arbitrary* third-party binary DSL scopes (e.g., Accompanist, Ktor, custom design-system `MyRow(content: RowScope.() -> Unit)` inside prebuilt AARs) without a static name table. (Remember to bump `CACHE_FORMAT_VERSION`!)
2. **Type-directed overload disambiguation:**
   - Overload resolution is currently arity + receiver + visibility/module based (no argument expression type inference for distinguishing `foo(Int)` vs `foo(String)` of the same arity). `can_rename_at` intentionally refuses ambiguous same-arity renames for safety. Adding lightweight literal/expression argument type matching in `arg_type_penalty` would improve go-to-definition precision on same-arity overloads and unlock safe same-arity renames when all call sites are unambiguously typed.
3. **Kotlin `with(receiver) { ... }` scope receiver inference:**
   - `x.apply { ... }` and `x.run { ... }` already propagate `x` into `enclosing_binary_dispatch_scopes`; propagating `with(x) { ... }` (1st call argument) and workspace-type lambda receivers (`fun withHost(block: Host.() -> Unit)`) into unqualified member lookup would further boost Compose/DSL accuracy.
4. **Remaining ~15% unresolved occurrences on `nowinandroid`:**
   - Run `knav stats .bench/nowinandroid` to inspect the live top unresolved symbols (typically generated Hilt/Dagger/Protobuf/BuildConfig/Room symbols not built yet, third-party binary DSL lambda receivers, or complex multi-step chained generics).
5. **Android XML resource rename & Gradle KTS semantic tokens:**
   - `R.*` navigation, hover, and `findReferences` work today; `can_rename_at` intentionally defers XML resource rename until safe cross-XML/Kotlin/Java rename edits are added.
6. **klib / KMP metadata:** `knav-binary` indexes JVM `.class`/`.jar`/`.aar` bytecode only, not Kotlin/Native or klib metadata. KMP projects are supported through their JVM artifacts; klib-only dependencies are a known limitation (decided 2026-12-11) and klib-heavy corpus repos are not added until it is lifted.
7. **Build systems:** Gradle (Kotlin & Groovy DSL, `gradle_static.rs`) and Bazel (`bazel_static.rs`) static discovery are supported. Maven project discovery is out of scope (decided 2026-12-11). `pom.xml` files are still parsed for *artifact* metadata in `sdk.rs`.

---

## 6. Development & Verification Workflow

### Fast inner loop
```bash
cargo test --workspace                                      # All 1250 unit, E2E, completion, and adversarial tests
cargo test -p knav-lsp --test adversarial_regressions       # 138-test adversarial & completion regression suite
cargo test -p knav-syntax                                   # Tree-sitter extractors + Zed highlights.scm query compile test
cargo test -p knav-resolve                                  # Multi-module resolution tests
cargo test -p knav-binary                                   # Bytecode + Kotlin @Metadata + stdlib/android.jar tests
```

### Real-world 12-repo corpus suite (Circuit, Metro, CatchUp, Coil, OkHttp, NowInAndroid, Arrow, Detekt, SQLDelight, DuckDuckGo, Thunderbird, NewPipe)
```bash
./scripts/bench-corpus.sh                  # Auto-clones into gitignored .bench/corpus/ and enforces benchmarks/corpus/*_gate.json
./scripts/bench-corpus.sh circuit metro    # Run a subset of repos
```

### Full 5-stage regression gate (REQUIRED before finishing any task)
```bash
./scripts/run-regression.sh
```
Stages:
1. `cargo test --workspace` (zero warnings, all tests pass)
2. `cargo build --release`
3. `.bench/nowinandroid` ground-truth verification (9/9) + performance/accuracy gate (`benchmarks/nowinandroid_gate.json`) + **ratchet** (`benchmarks/baseline/nowinandroid.json`)
4. Generate 250-module synthetic Compose/Java/Android monorepo in `.bench/synth250`
5. `.bench/synth250` ground-truth verification (13/13) + scale gate (`benchmarks/synth250_gate.json`) + **ratchet** (`benchmarks/baseline/synth250.json`)

### Benchmark & ratchet (the forcing function)
`knav bench` reports four scored buckets (`types`, `calls`, `members`, `named_args`), the
**KNAV Score** (their equal-weight mean), the bottleneck (their min), completion top1/top5/MRR,
and named correctness invariants (`I1`-`I5`). The headline is never the legacy micro-averaged
`resolution_pct` - that field is kept only for the old gate files.

- `benchmarks/baseline/<repo>.json` is the recorded baseline. `--ratchet <baseline>` fails on
  any regression (bucket -0.25pp, score -0.25, completion -2pp, MRR -0.02, or losing a single
  invariant pass).
- `benchmarks/targets.json` is the target ladder; every check prints the gap table and the
  next target.
- After a real improvement: `knav bench <root> --queries 250 --ratchet <baseline> --update`.
  `--update` is monotone and refuses to lower a number without `--force` - never use
  `--force` without a written reason in the commit message.
- Never edit a baseline by hand; never delete an invariant from the report to make the
  ratchet pass. If an invariant is genuinely wrong, fix it in `bench.rs` with a test.
- Corpus repos are pinned in `benchmarks/corpus.lock.json`; ground truth and baselines are
  only valid for those revisions.
- Full reference: [`benchmarks/README.md`](benchmarks/README.md).

### Progress graph (README)
`docs/progress.jsonl` is the recorded KNAV Score history (one JSON object per measurement).
`python3 scripts/update-progress.py` renders it into `docs/assets/knav-progress.svg` and the
README block between the `progress:start` / `progress:end` markers. After each iteration:
`python3 scripts/update-progress.py --append --nia <score> --note "<wave>"` (a lower score
needs `--allow-down`), then commit the data, the SVG and the README together. Never hand-edit
the generated block; `--check` reports when it is stale.

### Reinstalling binaries & Zed highlights locally (macOS ARM64)
```bash
rm -f "$HOME/.local/bin/knav" /opt/homebrew/bin/knav
cp target/release/knav "$HOME/.local/bin/knav"
cp target/release/knav /opt/homebrew/bin/knav
chmod +x "$HOME/.local/bin/knav" /opt/homebrew/bin/knav
./scripts/install-zed-highlights.sh   # whenever editors/zed-extension/ changes
```

### Where to add new tests
- Syntax extraction & Zed `highlights.scm` validation → `crates/knav-syntax/src/lib.rs`
- Bytecode / Kotlin `@Metadata` / stdlib JAR decoding → `crates/knav-binary/src/lib.rs`
- Gradle / TOML discovery → `crates/knav-project/src/gradle_static.rs`
- Multi-module resolution / type inference → `crates/knav-resolve/src/lib.rs`
- End-to-end LSP flows, rename safety, semantic tokens, protocol compliance, adversarial regressions → `crates/knav-lsp/tests/adversarial_regressions.rs`
- Real-world Android/Compose ground-truth assertions → `benchmarks/nowinandroid_ground_truth.json`

# `knav` Architecture & Extension Guide

`knav` is organized as an 8-crate Rust workspace with strict one-way dependencies plus Zed/Neovim editor integrations so every layer can be developed, tested, and benchmarked independently:

```
knav-cli  ──► knav-lsp ──► knav-resolve ──► knav-index ──┬──► knav-project
                                                         ├──► knav-android
                                                         ├──► knav-binary
                                                         └──► knav-syntax
```

For contributor invariants, rename safety rules, Tree-sitter CST quirks, cache versioning rules, macOS ARM64 reinstall gotchas, and future-work roadmap, see **[`AGENTS.md`](../AGENTS.md)**.

---

## Crate Responsibilities

### 1. `knav-project`
Two-speed Gradle & Android workspace discovery:
- **Tier 0 (`gradle_static.rs`)**: Parallel static parsing of `settings.gradle(.kts)`, `includeBuild`, `libs.versions.toml` (handling quoted brackets/hashes, version ranges, out-of-order `[versions]`/`[libraries]`/`[bundles]`), `build.gradle(.kts)` (Groovy & Kotlin DSL including type-safe `projects.*` accessors), Android namespaces, and `build/generated/`.
- **Tier 1 (`json_model.rs`)**: Loads `.knav/project.json` exported by `scripts/knav-export.init.gradle` when present for exact transitive classpaths.
- **SDK & Libraries (`sdk.rs`)**: Discovers `$ANDROID_HOME/platforms/android-*/android.jar`, SDK sources, and cached `~/.gradle/caches` JARs/AARs (including AndroidX KMP `-android`/`-jvm` AARs, excluding metadata-only `-all.jar` archives and deterministically selecting the primary largest JAR).
- **Visibility Graph (`lib.rs`)**: Precomputes O(1) `module_ranks` for transitive module dependency ranking during symbol disambiguation.

### 2. `knav-android`
Parallel `roxmltree` + filesystem indexer for Android `res/` directories (`values/*.xml`, `drawable*`, `layout*` `@+id`, `color*`, `raw*`, etc.). Stores file, line/col, namespace, and UTF-8-safe value previews for hover, supports strict (non-transitive `R`) and module-ordered lookup, and re-indexes live on XML `didSave` / `didChangeWatchedFiles` (symlink-safe).

### 3. `knav-binary`
Pure-Rust binary dependency indexer (`CACHE_FORMAT_VERSION = 18`):
- JVMS Ch. 4 `.class` reader (`classfile.rs`) extracting class hierarchy, fields, methods, descriptors, and `@kotlin.Metadata` annotations.
- Kotlin `@Metadata` BitEncoding + protobuf decoder (`kotlin_meta.rs`) recovering Kotlin signatures, `ValueParameter` names/default flags/value-class types (`Dp`, `Color`, `TextUnit`), `Constructor` parameters, `param_count` for overload scoring, `suspend` modifiers, `@Composable` detection, extension receivers, nullable types, `FileFacade` top-level/extension functions & properties, AND non-static member extensions (`RowScope.weight`, `BoxScope.align`, `LazyItemScope.animateItem`).
- `.jar` and `.aar` (`classes.jar`) scanner with persistent `postcard` disk caching (`.knav/cache/jars/`).
- `lookup_member_extensions_on(owner_fqn, name)` walking binary supertypes/interfaces for dispatch-scoped binary member extensions.
- On-demand definition materializer that extracts matching files from `*-sources.jar` or `$ANDROID_HOME/sources`, falling back to clean synthesized Kotlin signature stubs.

### 4. `knav-syntax`
Parallel Tree-sitter CST extractors (`brokk-tree-sitter-kotlin` + `tree-sitter-java`) producing compact, serializable `ParsedFileSummary` records:
- Imports (exact, aliased, wildcard, static; emitting `ImportRef` on final segments and uppercase type-like intermediate/wildcard qualifiers)
- Nested declarations with modifiers (`@Composable` including `@get:Composable` and `@Composable get()`, `suspend`, `override`, `sealed`, `data`, `inner`, `const`, `var`, `@Deprecated`/`@get:Deprecated`, visibility), KDoc, type parameters, parameters (`has_default`, `is_vararg` / Java `spread_parameter`), unannotated property & expression-bodied function `init_hint`, and `strip_type_args` preserving nested generic supertypes (`Outer<Int>.Inner` → `Outer.Inner`)
- Lexically scoped `LocalBinding`s (`val`/`var`, destructured components via `InitExprHint::DestructuredComponent`, function/ctor/lambda/catch/setter/for-loop params, `visible_from_byte` anti-self-shadowing, `is_implicit` flag for lambda `it`, and `allowed_spans` whitelisting exact primary-ctor non-`val`/`var` parameter scopes)
- Non-destructive `SmartCast` scopes (`when (x) { is Sub -> ... }`, `if (x is Sub) { ... }`, `if (x !is Sub) return`, `x is Sub && ...`)
- Context-tagged `IdentOccurrence`s (`DeclName`, `TypeRef`, `SupertypeRef`, `AnnotationRef`, `ImportRef`, `Call`, `MemberCall`, `MemberAccess`, `CallableRef`, `SimpleRef`, `NamedArg`) including `directly_assignable_expression`, `infix_expression`, `callable_reference`, `this@Label`, `super<Type>`, Java `Outer.this` / scoped types / enum constant bodies / comment-free `count_java_args`, and `$ident` string templates
- `has_non_ascii` flag enabling O(1) zero-disk-read LSP position mapping on ASCII files

### 5. `knav-index`
In-memory workspace graph + persistent cache (`.knav/cache/workspace_files.bin`, `WORKSPACE_CACHE_VERSION = 16`):
- Fast lookup maps (`fqn_to_decls`, `name_to_decls`, `pkg_to_decls`, `extension_by_name`, `members_by_parent`, `subtypes_by_super` including import-aliased & typealias supertypes)
- O(1) `FxHashSet<FileId>` inverted posting lists (`ident_to_files`, `alias_to_files`) for sub-millisecond workspace-wide reference pre-filtering
- Strict `is_external` isolation (extracted library sources/stubs never pollute workspace symbol or rename tables) and `is_deleted` tombstones
- `canonicalize_best_effort` for macOS symlink-safe unsaved/deleted file tracking
- Sub-millisecond incremental `update_file()` and `remove_file()` with complete table cleanup in `remove_file_from_tables`

### 6. `knav-resolve`
Semantic navigation, type inference, references, hover, semantic tokens, and safe refactoring:
- **`types.rs`**: Arrow-safe `TypeExpr` parser (`Map<(Int) -> Unit, Item>`, `Outer<Int>.Inner`), recursive generic `substitute()`, canonical `format()`, and Kotlin/Compose/Coroutines reactive stdlib steps (`StateFlow`, `collectAsState`, `stateIn`, `List`, `Map`, `Lazy`, etc.).
- **`resolve.rs`**: Dual-mode (`ResolveMode::Lenient` vs `Strict`) resolver supporting arity-first `pick_best_decl` / `resolve_extension_by_name` / `resolve_fqn_target`, lexical shadowing, primary-ctor `allowed_spans`, visibility enforcement (`private`/`internal`/`protected` with `TypeAlias`-aware `is_subtype_of`), Java bean getters, binary `.Companion` & named companion extensions, `enclosing_binary_dispatch_scopes` for Jetpack Compose member extensions (`RowScope.weight`, `BoxScope.align`, `LazyItemScope.animateItem`), `typealias` expansion with generics, destructuring (`Pair`/`Triple`/`data class`/`componentN`), multi-parameter generic substitution, `SmartCast` narrowing (including `typeDefinition`), unannotated property & expression-bodied function inference (`infer_decl_type`), multi-supertype `super` / `super<T>` / `this@Outer` / `enum entry` overrides, and unified primary-ctor `val`/`var` + `NamedArg` resolution (through `TypeAlias` and `operator fun invoke`).
- **`references.rs`**: Parallel, strictly verified `find_references`, bidirectional fixed-point BFS `collect_override_family`, override-family aware `find_implementations`, `call_hierarchy_{incoming,outgoing}` (including `CallableRef`), `type_hierarchy_{supertypes,subtypes}` (including typealiases & enum entries), shared `can_rename_at` admissibility check (overload/callable-ref/shared-import/factory/parameter guards), and strictly non-overlapping `plan_rename`.
- **`hover.rs`**: Markdown hover formatter (inferred member types, Kotlin `@Metadata` binary signatures, smart-cast annotations, KDoc, module path, library coordinates, XML previews) and `inlay_hints_with_source` (inferred local types + positional call parameter-name hints).
- **`completion.rs`**: Incomplete-code cursor scanner + fuzzy/camelCase ranked `complete_at` engine supporting type-position filtering, expected-type enum/sealed/local boosting, dot/member/cast chains, supertypes, smart casts, Compose dispatch-scoped extensions (`RowScope.weight`, `BoxScope.align`), workspace & binary extensions with auto-import `additionalTextEdits`, Android `R.*` & `R.string.*`, Kotlin named arguments (workspace + binary `@Metadata` + Java `@interface` annotations), trailing-lambda & `override` stub snippets, `@Annotation`, package-first `import`, and O(log N) binary prefix lookups.
- **`signature_help.rs`**: `signature_help_at` multi-overload tooltip engine for workspace functions/constructors and binary `@Metadata` APIs with positional & out-of-order named-argument active parameter highlighting.
- **`code_actions.rs`**: `code_actions_at` quick-fixes for auto-importing unresolved symbols (`Import <fqn>`) and implementing missing workspace/binary interface & abstract members (`Implement missing members (N)`).
- **`semantic_tokens.rs`**: LSP 3.17 `textDocument/semanticTokens/full` emitter using `ResolveMode::Strict` with custom Kotlin/Android/Compose modifiers (`composable`, `extension`, `androidResource`, `mutable`, `smartCast`, `namedArgument`, `async`, `deprecated`, `defaultLibrary`, etc.).

### 7. `knav-lsp`
LSP 3.17 server (`LspEngine` + `lsp-server` stdio transport):
- O(1) ASCII fast-path and request-scoped cached `utf16::LineIndex` for non-ASCII files
- Full `semanticTokens/full` delta encoding with UTF-16 lengths
- Strict JSON-RPC compliance (`RequestId` preservation on invalid params, `MethodNotFound` for unsupported methods, top-level `typeHierarchyProvider`, clean shutdown without deadlock)
- Full `didOpen` / `didChange` / `didSave` / `didClose` (disk restore) / `didChangeWatchedFiles` lifecycle (including live Android XML updates)

### 8. `knav-cli`
Command-line interface (`serve`, `--stdio`, `inspect`, `index`, `stats`, `bench --gate`, `verify`, `gen-synth`).

### 9. Editor Integrations & Zed Syntax Highlighting
- **`editors/zed-extension/`**: Upgraded Tree-sitter `highlights.scm` (compile-tested by `knav-syntax`) for Kotlin & Gradle KTS plus `semantic_token_rules.json` styling `@Composable`, `suspend`, extensions, Android `R.*`, mutable `var`, `@Deprecated`, smart casts, and named arguments.
- **`scripts/install-zed-highlights.sh`**: Installs the upgraded `highlights.scm` into Zed's local extension cache.
- **`editors/zed/` & `editors/neovim/`**: Ready-to-use `settings.json`, Android Studio-style `keymap.json`, and Neovim `knav.lua`.

---

## Adding Features Without Regressing

1. Read and follow every invariant in [`AGENTS.md`](../AGENTS.md) (especially `ResolveMode::Strict`, overload/rename safety, and cache version bumps).
2. Add targeted unit/regression tests in `knav-syntax`, `knav-binary`, `knav-resolve`, or `crates/knav-lsp/tests/adversarial_regressions.rs`.
3. If fixing a real Android/Compose edge case, add a concrete assertion to `benchmarks/nowinandroid_ground_truth.json`.
4. Run `./scripts/run-regression.sh` and confirm all 5 stages pass with zero warnings.
5. On macOS ARM64, always `rm -f` before `cp` when reinstalling `/opt/homebrew/bin/knav` and `~/.local/bin/knav`.

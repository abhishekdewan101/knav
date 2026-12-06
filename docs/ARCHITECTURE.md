# `knav` Architecture & Extension Guide

`knav` is organized as an 8-crate Rust workspace with strict one-way dependencies so every layer can be developed, tested, and benchmarked independently:

```
knav-cli  ──► knav-lsp ──► knav-resolve ──► knav-index ──┬──► knav-project
                                                         ├──► knav-android
                                                         ├──► knav-binary
                                                         └──► knav-syntax
```

For contributor invariants, Tree-sitter CST quirks, cache versioning rules, and operational gotchas, see [`AGENTS.md`](../AGENTS.md).

---

## Crate Responsibilities

### 1. `knav-project`
Two-speed Gradle & Android workspace discovery:
- **Tier 0 (`gradle_static.rs`)**: Parallel static parsing of `settings.gradle(.kts)`, `includeBuild`, `libs.versions.toml` (handling out-of-order `[versions]`/`[libraries]`/`[bundles]`), `build.gradle(.kts)` (Groovy & Kotlin DSL including type-safe `projects.*` accessors), Android namespaces, and `build/generated/`.
- **Tier 1 (`json_model.rs`)**: Loads `.knav/project.json` exported by `scripts/knav-export.init.gradle` when present for exact transitive classpaths.
- **SDK & Libraries (`sdk.rs`)**: Discovers `$ANDROID_HOME/platforms/android-*/android.jar`, SDK sources, and cached `~/.gradle/caches` JARs/AARs (including AndroidX KMP `-android`/`-jvm` AARs).
- **Visibility Graph (`lib.rs`)**: Precomputes O(1) `module_ranks` for transitive module dependency ranking during symbol disambiguation.

### 2. `knav-android`
Parallel `roxmltree` + filesystem indexer for Android `res/` directories (`values/*.xml`, `drawable*`, `layout*` `@+id`, `color*`, `raw*`, etc.). Stores file, line/col, namespace, and UTF-8-safe value previews for hover and supports both strict (non-transitive `R`) and module-ordered lookup.

### 3. `knav-binary`
Pure-Rust binary dependency indexer:
- JVMS Ch. 4 `.class` reader extracting class hierarchy, fields, methods, descriptors, and `@kotlin.Metadata` annotations.
- Kotlin `@Metadata` BitEncoding + protobuf decoder (`kotlin_meta.rs`) recovering Kotlin signatures, `suspend` modifiers, extension receivers, nullable types, and `FileFacade` top-level functions/properties (preserving all overloads).
- `.jar` and `.aar` (`classes.jar`) scanner with persistent `postcard` disk caching (`.knav/cache/jars/`).
- On-demand definition materializer that extracts matching files from `*-sources.jar` or `$ANDROID_HOME/sources`, falling back to clean synthesized Kotlin signature stubs.

### 4. `knav-syntax`
Parallel Tree-sitter CST extractors (`brokk-tree-sitter-kotlin` + `tree-sitter-java`) producing compact, serializable `ParsedFileSummary` records:
- Imports (exact, aliased, wildcard, static)
- Nested declarations with modifiers (`@Composable`, `suspend`, `override`, `sealed`, `data`, visibility), KDoc, type parameters, parameters, and unannotated property `init_hint`
- Lexically scoped `LocalBinding`s (`val`/`var`, function/ctor/lambda/catch/setter/for-loop params, `visible_from_byte` anti-self-shadowing, `is_implicit` flag for lambda `it`)
- Non-destructive `SmartCast` scopes (`when (x) { is Sub -> ... }`, `if (x is Sub) { ... }`)
- Context-tagged `IdentOccurrence`s (`DeclName`, `TypeRef`, `SupertypeRef`, `AnnotationRef`, `ImportRef`, `Call`, `MemberCall`, `MemberAccess`, `SimpleRef`, `NamedArg`) including `directly_assignable_expression`, `infix_expression`, `callable_reference`, `this@Label`, `super<Type>`, and `$ident` string templates
- `has_non_ascii` flag enabling O(1) zero-disk-read LSP position mapping on ASCII files

### 5. `knav-index`
In-memory workspace graph + persistent cache (`.knav/cache/workspace_files.bin`):
- Fast lookup maps (`fqn_to_decls`, `name_to_decls`, `pkg_to_decls`, `extension_by_name`, `members_by_parent`, `subtypes_by_super`)
- O(1) `FxHashSet<FileId>` inverted posting lists (`ident_to_files`, `alias_to_files`) for sub-millisecond workspace-wide reference pre-filtering
- Strict `is_external` isolation (extracted library sources/stubs never pollute workspace symbol or rename tables) and `is_deleted` tombstones
- `canonicalize_best_effort` for macOS symlink-safe unsaved/deleted file tracking
- Sub-millisecond incremental `update_file()` and `remove_file()`

### 6. `knav-resolve`
Semantic navigation, type inference, references, hover, and safe refactoring:
- **`types.rs`**: `TypeExpr` parser, recursive generic `substitute()`, canonical `format()`, and Kotlin/Compose/Coroutines reactive stdlib steps (`StateFlow`, `collectAsState`, `stateIn`, `List`, `Map`, `Lazy`, etc.).
- **`resolve.rs`**: Dual-mode (`ResolveMode::Lenient` vs `Strict`) resolver supporting lexical shadowing, visibility enforcement (`private`/`internal`/`protected`), Java bean getters, binary `.Companion` objects, `typealias` expansion with generics, multi-parameter generic substitution, `SmartCast` narrowing, unannotated property inference (`infer_decl_type`), multi-supertype `super` / `super<T>` / `this@Outer`, and unified primary-ctor `val`/`var` + `NamedArg` resolution.
- **`references.rs`**: Parallel, semantically verified `find_references`, override-family aware `find_implementations`, `call_hierarchy_{incoming,outgoing}`, `type_hierarchy_{supertypes,subtypes}`, shared `can_rename_at` admissibility check, and strictly non-overlapping `plan_rename`.
- **`hover.rs`**: Markdown hover formatter (with inferred member types, smart-cast annotations, KDoc, module path, library info, XML previews) and `inlay_hints`.

### 7. `knav-lsp`
LSP 3.17 server (`LspEngine` + `lsp-server` stdio transport):
- O(1) ASCII fast-path and request-scoped cached `utf16::LineIndex` for non-ASCII files
- Strict JSON-RPC compliance (`RequestId` preservation on invalid params, `MethodNotFound` for unsupported methods, top-level `typeHierarchyProvider`, clean shutdown without deadlock)
- Full `didOpen` / `didChange` / `didSave` / `didClose` (disk restore) / `didChangeWatchedFiles` lifecycle

### 8. `knav-cli`
Command-line interface (`serve`, `inspect`, `index`, `stats`, `bench --gate`, `verify`, `gen-synth`).

---

## Adding Features Without Regressing

1. Follow all invariants in [`AGENTS.md`](../AGENTS.md) (especially `ResolveMode::Strict` and cache version bumps).
2. Add targeted unit/regression tests in `knav-syntax`, `knav-resolve`, or `crates/knav-lsp/tests/adversarial_regressions.rs`.
3. If fixing a real Android/Compose edge case, add a concrete assertion to `benchmarks/nowinandroid_ground_truth.json`.
4. Run `./scripts/run-regression.sh` and confirm all 5 stages pass.

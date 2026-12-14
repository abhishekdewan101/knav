# Swarm Work Queue: Atomic Work Packages for `#482`–`#493` (`#408` & `#430`)

This document decomposes the Staff Architectural, Coverage, and Metrics Audit (`#482`–`#493`, plus loop-blockers `#408` and `#430`) into **24 atomic, file-locked, test-first Work Packages (`WP-0.1` through `WP-5.4`)** organized into **6 dependency-ordered waves**.

It is engineered specifically for a **two-tier multi-agent swarm**:
- **Pi Orchestrator + `subq-savant` (ALWAYS configured on `high` effort / `thinking: high`):**
  - Acts as **Wave Planner**, executes `[Tier: subq-savant (high)]` packages involving subtle cross-function invariants, and runs a **mandatory Adversarial Red-Team Diff Review** on every cheaper worker's commit before merging to `improvements-vN`.
- **Swarm of Cheaper Worker Agents (`[Tier: Swarm Worker]`):**
  - Execute self-contained, single-file-cluster work packages in isolated git worktrees (`isolation: "worktree"`), following the exact `file:line` entry points, cache-bump instructions, and failing-first test recipes below.

---

## Global Swarm Rules (Read Before Dispatching Any Worker)

1. **Max 4 Concurrent Worktrees per Wave, Disjoint File Locks Only:**
   - Every wave below (`Wave 0` .. `Wave 5`) has **at most 4 packages** whose **Exclusive File Locks do NOT overlap**. Never run two workers touching the same `.rs` file in the same wave (prevents rebase test loss like `1921be4`).
   - Note: Within a single crate (e.g., `bench.rs` in Wave 0 or `resolve.rs` in Wave 3), packages touching the **same** file are marked **`[SERIALIZE WITHIN FILE]`** — run them sequentially or assign them as one combined branch to a single `subq-savant (high)` worktree!
2. **Per-Worktree Target Isolation & Process Hygiene:**
   - Pass `isolation: "worktree"` on every write subagent and set an isolated `CARGO_TARGET_DIR` (or run `cargo clean` before final gate builds).
   - Check `pgrep -fl knav` before running any perf benchmark or gate.
3. **Mandatory Worker Prompt Contract:**
   - Step 1: Write the failing regression test specified in the `WP-*` card first and confirm it fails (`cargo test -p <crate> <test_name>`).
   - Step 2: Implement the minimal fix inside the **Exclusive File Lock** only (plus struct-literal defaults in tests if a struct field was added).
   - Step 3: Bump cache version constants if specified on the card.
   - Step 4: Run `cargo test --workspace` (zero compiler warnings) and commit on branch `fix/vN-<wp-id>-<slug>`.
4. **Mandatory `subq-savant (high effort)` Red-Team Gate Before Merge:**
   - Verify commit exists (`git cat-file -t <sha>`).
   - Have `subq-savant` (`thinking: high`, read-only) audit `git show <sha>` against `AGENTS.md` §3 (`Strict` isolation, `can_rename_at` safety, UTF-16 safety, cache-bump check, `Big-O` bound) before `git merge --ff-only`.

---

## Wave 0 — Fix the Yardstick First (`#491`, `#492`, `#493`, unblocking `#430` & `#408`)

> **Why Wave 0 Runs First:** Fixing completion target leakage (`#491`), `Strict` vs `Lenient` scoring (`#492`), and stable anchor-replay ratchets (`#492`) immediately unblocks `#430` (Metro corpus deadlock) and `#408` (Kotlin `a.b[i] = v` indexing suffix) and gives Waves 1–5 honest benchmarks.
> *(Note: `WP-0.1`, `WP-0.2`, and `WP-0.3` all edit `crates/knav-cli/src/bench.rs` — either execute `WP-0.1 -> WP-0.2 -> WP-0.3` serially in one `subq-savant (high)` worktree while `WP-0.4` runs in parallel, or run in two sub-waves!)*

### `WP-0.1` — Pin `nowinandroid` in `run-regression.sh` & Harden `synth.rs` Non-ASCII / Negative Controls (`#493`)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#493](https://github.com/abhishekdewan101/knav/issues/493)
- **Exclusive File Lock:** `scripts/run-regression.sh`, `crates/knav-cli/src/synth.rs`
- **Cache Bump:** None
- **Exact Pointers:**
  - `scripts/run-regression.sh:18-26` currently `git clone`s `nowinandroid` at floating `HEAD` instead of checking out the pinned SHA from `benchmarks/corpus.lock.json` (compare `pin_repo` in `scripts/bench-corpus.sh:74-97`).
  - `crates/knav-cli/src/synth.rs:264-340`: generated modules emit 100% ASCII text and 100% resolvable symbols, making invariants `I4_negative_control` and `I5_utf16_position_roundtrip` vacuously `0/0` on `synth250`.
- **Implementation & Test-First Recipe:**
  1. Add a unit test in `synth.rs` asserting `generate_synthetic_monorepo` produces at least 5 files with non-ASCII UTF-8 comments/strings preceding identifiers (`has_non_ascii == true`) and controlled unresolved negative-control identifiers (e.g., inside an unimported helper stub excluded from scored regressions or checked by `I4`) without breaking existing ground-truth cases.
  2. Update `scripts/run-regression.sh` to parse `nowinandroid`'s SHA from `benchmarks/corpus.lock.json` (`python3` or `jq`/`sed` matching `bench-corpus.sh`) and `git checkout` that exact commit when cloning/verifying `.bench/nowinandroid`.
- **Verify:** `cargo test -p knav-cli` && `bash -n scripts/run-regression.sh`.

### `WP-0.2` — Leakage-Free Completion Benchmark & Stratified Trigger Modes (`#491`) `[SERIALIZE ON bench.rs]`
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#491](https://github.com/abhishekdewan101/knav/issues/491)
- **Exclusive File Lock:** `crates/knav-cli/src/bench.rs`
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-cli/src/bench.rs:1282-1344` passes untruncated `&content` to `complete_at(&engine.index, f.id, &content, occ.span.start_line, occ.span.start_col + prefix_len)`, allowing `identifier_around` (`completion.rs:248`) and `in_named_arg_name_slot` (`completion.rs:250`) to peek past the cursor and force `match_rank = 0`.
- **Implementation & Test-First Recipe:**
  1. Write a helper `truncate_for_typing_completion(content: &str, occ: &IdentOccurrence, prefix_len: usize) -> String` in `bench.rs` that strips from `occ.span.start_byte + prefix_len` through `occ.span.end_byte` (and for `OccKind::NamedArg`, strips through `= <value_prefix>` up to `,`, `)`, or `\n` so `=` is not leaked past the cursor), plus unit tests verifying `identifier_around` at the truncated cursor sees **only** the typed prefix (`len == prefix_len`) and `in_named_arg_name_slot` is `false` when `=` has not been typed yet.
  2. Group `completion_points` by `FileId`, apply `engine.index.update_file(&f.path, &truncated)` before calling `complete_at`, and restore `engine.index.update_file(&f.path, &original_content)` once per file afterward so incomplete-CST recovery is genuinely exercised.
  3. Add a `zero_prefix_member` (`expr.|`, `prefix_len = 0` on `MemberCall`/`MemberAccess`) sub-metric in `CompletionStats` (`#[serde(default)]` for backwards JSON compatibility).
- **Verify:** `cargo test -p knav-cli`.

### `WP-0.3` — Dual `Strict` + `Lenient` Buckets, Unfiltered Divergence, & Paired-Anchor Ratchet (`#492`) `[SERIALIZE ON bench.rs]`
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#492](https://github.com/abhishekdewan101/knav/issues/492) (unblocks [#430](https://github.com/abhishekdewan101/knav/issues/430) and [#408](https://github.com/abhishekdewan101/knav/issues/408))
- **Exclusive File Lock:** `crates/knav-cli/src/bench.rs`
- **Cache Bump:** None
- **Exact Pointers:**
  - `bench.rs:558-613` (`compute_resolution_stats`), `bench.rs:747-915` (`sample_occurrences` flat `[0..total)` Floyd sampler), `bench.rs:1085-1102, 1552-1563` (`lenient_strict_divergence` pre-filtered to `0`), `bench.rs:2008-2375` (`compare_ratchet`, `check_ratchet`, `update_baseline`).
- **Implementation & Test-First Recipe:**
  1. In `compute_resolution_stats`, compute `strict_buckets: Option<BucketSet>`, `strict_knav_score: Option<f64>`, `lenient_only_count: usize`, and `lenient_strict_target_mismatch: usize` across the **full population** (`#[serde(default)]` on deserialization so existing baseline JSONs load cleanly).
  2. Persist `completion_anchors: Vec<SampleId>` and `correctness_anchors: Vec<SampleId>` (`#[serde(default)]`) in `BenchmarkReport` and replace flat `[0..total)` Floyd sampling with deterministic bottom-k FNV-1a/SplitMix64 hashing per `(rel_path, line, col, kind, name)` stratified across buckets.
  3. In `check_ratchet` / `update_baseline`:
     - When `baseline.completion_anchors` is non-empty and fingerprints differ because new AST occurrences were added (`#408`), run **paired replay** over all baseline anchors still present in the repo (`shared_ratio >= 0.95`) and pass if paired score did not regress beyond tolerance!
     - Allow `lenient` bucket re-anchoring on `--update` without `--force` **if and only if** `strict_buckets` did not decrease on any bucket and `lenient_only_count` decreased (proving only `Lenient` false positives were removed — unblocking `#430`!).
  4. Add hermetic unit tests in `bench.rs` proving both the precision-fix ratchet rule (`#430`) and the AST-addition paired-anchor rule (`#408`).
- **Verify:** `cargo test -p knav-cli`.

### `WP-0.4` — Realistic `didChange` Benchmarks, Keystroke Handler Latencies, 3-Point RSS & `I1`–`I5` Hardening (`#493` + `#408` Redo)
- **Tier:** `Swarm Worker` (for `kotlin.rs` `#408` redo) + `subq-savant (high)` (for `bench.rs` phase after `WP-0.3`)
- **Parent Issues:** [#493](https://github.com/abhishekdewan101/knav/issues/493), [#408](https://github.com/abhishekdewan101/knav/issues/408), [#430](https://github.com/abhishekdewan101/knav/issues/430)
- **Exclusive File Lock:** `crates/knav-syntax/src/kotlin.rs` (`#408` `indexing_suffix` on `directly_assignable_expression` LHS + bump `WORKSPACE_CACHE_VERSION` in `crates/knav-index/src/lib.rs`), followed by `bench.rs` + baseline re-record (`scripts/record-baselines.sh`).
- **Exact Pointers:**
  - `bench.rs:1052-1067` (capture `cold_peak_rss_mb` before `drop(cold_idx)` and `post_churn_rss_mb` after 200 identifier-changing `handle_did_change` edits), `bench.rs:1254-1270` (benchmark both `incremental_body_edit` and `incremental_decl_edit` via `LspEngine::handle_did_change`, plus `semantic_tokens`, `inlay_hint`, `code_action`, `signature_help` latency summaries), `bench.rs:1810-1837, 2120` (wire `I5` through `LspEngine::span_to_lsp_range` / `handle_definition` on non-ASCII spans and fail `0/0` vacuous invariants when `covered == 0`).
  - Re-apply `#408` (`indexing_suffix` walk in `kotlin.rs` `handle_nav_expr`), re-record baselines cleanly under the new v2 paired-anchor & leakage-free harness, and close `#408` and `#430` with measured evidence!

---

## Wave 1 — Universal Android Build, BOM/`.module` & Active Variant Isolation (`#482`, `#483`)

> **All 4 packages in Wave 1 have disjoint file locks (or crisp sequential split between `knav-project` and downstream `knav-index`/`knav-resolve`).** Run `WP-1.1` and `WP-1.2` first (or merge `knav-project` model additions), then `WP-1.3` and `WP-1.4` in parallel!

### `WP-1.1` — `platform()` BOM Constraint Pre-Resolution & Deterministic `api`-Prioritized Transitive POMs (`#482` Part A)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#482](https://github.com/abhishekdewan101/knav/issues/482)
- **Exclusive File Lock:** `crates/knav-project/src/sdk.rs`, `crates/knav-project/src/gradle_static.rs` (lines `1480-1560, 3200-3230` BOM coord extraction only)
- **Cache Bump:** None
- **Exact Pointers:**
  - `gradle_static.rs:1486-1551` (`collect_dependency_coords`): detect `platform(...)` and `enforcedPlatform(...)` calls (including catalog `libs.*` aliases) and record `bom_coordinates: Vec<(String, String, String)>`.
  - `sdk.rs:1396-1501, 1595-1645, 1996-2019`: open BOM `.pom` files directly from `~/.gradle/caches` / `~/.m2/repository` **without** requiring `find_artifact_files` to find a `.jar`/`.aar` first; recursively resolve `<parent>` POMs and `<scope>import</scope>` `<dependencyManagement>` entries into a `(group, artifact) -> version` map applied whenever `version_opt.is_none()`.
  - Sort seed coordinates lexicographically before BFS enqueueing (eliminating `FxHashMap` non-determinism at `sdk.rs:1401`) and prioritize `<scope>compile</scope>` (`api`) transitive edges up to `hop < 4` ahead of `<scope>runtime</scope>` edges.
- **Test-First Recipe:** Fake Gradle cache test with `compose-bom:2024.09.00` pinning `material3` to `1.3.0` while `1.4.0-alpha04` is also cached -> asserts `1.3.0` is chosen deterministically, and a 3-hop `compile`-scoped chain resolves past 64 `runtime` decoys.
- **Verify:** `cargo test -p knav-project`.

### `WP-1.2` — Lightweight `serde_json` Gradle `.module` Metadata Resolver (`#482` Part B) `[RUN AFTER OR WITH WP-1.1 IN sdk.rs]`
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#482](https://github.com/abhishekdewan101/knav/issues/482)
- **Exclusive File Lock:** `crates/knav-project/src/sdk.rs` (new `gradle_module_meta` submodule / helpers)
- **Cache Bump:** None
- **Exact Pointers:**
  - `sdk.rs:1411-1423` currently hardcodes `[format!("{artifact}-android"), format!("{artifact}-jvm"), format!("{artifact}-desktop"), artifact]` regardless of whether the workspace/module is Android or pure-JVM.
- **Implementation & Test-First Recipe:**
  1. Write unit tests with real Gradle Module Metadata v1.1 JSON fixtures (`variants[].attributes` with `org.jetbrains.kotlin.platform.type`, `org.gradle.jvm.environment`, `org.gradle.usage = "java-api"`, `available-at`, `files`, and `dependencyConstraints`).
  2. Parse `<artifact>-<version>.module` via `serde_json`: select `android` / `androidJvm` variants only when resolving for Android modules, and `standard-jvm` / `jvm` variants for pure-JVM modules (following `available-at` redirects and feeding `dependencyConstraints` into the BOM constraint map). Fall back to suffix probing only when no `.module` file exists, ordering `-jvm` before `-android` when `!has_android_module`.
- **Verify:** `cargo test -p knav-project`.

### `WP-1.3` — Active Android Variant Model, AGP Source-Set Hierarchy & `generated_source_root` Expansion (`#483` Part A)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#483](https://github.com/abhishekdewan101/knav/issues/483)
- **Exclusive File Lock:** `crates/knav-project/src/lib.rs`, `crates/knav-project/src/gradle_static.rs` (lines `1290-1330, 1840-2375`), `crates/knav-project/src/json_model.rs`, `scripts/knav-export.init.gradle`
- **Cache Bump:** None
- **Exact Pointers:**
  - `gradle_static.rs:1944-1993, 2174-2209, 2324-2370` & `scripts/knav-export.init.gradle:56-104, 185-190`.
- **Implementation & Test-First Recipe:**
  1. Parse `buildTypes`, `flavorDimensions`, and `productFlavors` in `gradle_static.rs`; compute a deterministic `active_variant` per Android module (default: `<firstFlavorPerDimension>Debug`, or `debug` when unflavored, overridable via `KNAV_ANDROID_VARIANT` / `.knav/project.json`).
  2. Wire AGP `depends_on` edges (`<flavor><BuildType> -> <flavor> -> main` and `<flavor><BuildType> -> <buildType> -> main`) and **exclude inactive sibling flavors/buildTypes** (e.g., `release` and `paid` when active variant is `freeDebug`) from `Main` source sets and `build/generated/<tool>/<inactiveVariant>/` discovery!
  3. Expand `generated_source_root` (`gradle_static.rs:2330-2339`) with `databindingbaseclasssourceout`, `navigationargs`, `proto`, `aidlsourceoutputdir`, `ksp`, and `sqldelight`, and raise `WalkDir::new(&gen_root).max_depth(10)` (`:2177`) to `max_depth(20)`.
  4. Scope `buildConfigField` / `resValue` extraction by active variant precedence (`variant > flavor > buildType > defaultConfig`).
- **Verify:** `cargo test -p knav-project`.

### `WP-1.4` — Variant-Aware Source-Set Ranking in `knav-resolve` & Unbuilt Navigation SafeArgs Synthesis (`#483` Part B)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#483](https://github.com/abhishekdewan101/knav/issues/483)
- **Exclusive File Lock:** `crates/knav-index/src/lib.rs` (`synthesize_android_binaries`), `crates/knav-android/src/lib.rs` (navigation XML parser)
- **Cache Bump:** Bump `ANDROID_RES_CACHE_VERSION` (`crates/knav-index/src/lib.rs:162`) if `AndroidResourceIndex` serialized structs change.
- **Exact Pointers:**
  - `crates/knav-index/src/lib.rs:1306-1535` (`synthesize_android_binaries`).
- **Implementation & Test-First Recipe:**
  1. Add a lightweight `res/navigation/*.xml` parser in `knav-android` extracting `<fragment>` / `<dialog>` destinations (`android:id`, `android:name`), `<action>` entries (`android:id`, `app:destination`), and `<argument>` tags (`android:name`, `app:argType`, `android:defaultValue`).
  2. When no generated SafeArgs classes exist on disk for a destination, synthesize `<DestSimpleName>Directions` (companion action methods returning `NavDirections`) and `<DestSimpleName>Args` (properties + `fromBundle`/`fromSavedStateHandle`) in `synthesize_android_binaries` following the `BuildConfig` / `ViewBinding` pattern.
- **Verify:** `cargo test -p knav-android -p knav-index`.

---

## Wave 2 — Real-Time LSP Responsiveness, `$/cancelRequest` & Fault-Tolerant Keystroke Indexing (`#487`, `#488`)

> **All 4 packages in Wave 2 touch completely disjoint files and can run 4-way in parallel!**

### `WP-2.1` — `$/cancelRequest` Queue Coalescing, Cancellation Tokens & Background Startup Progress (`#487` Part A)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#487](https://github.com/abhishekdewan101/knav/issues/487)
- **Exclusive File Lock:** `crates/knav-lsp/src/lib.rs`
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-lsp/src/lib.rs:2065-2186` (`run_stdio_server`, `main_loop`, `dispatch_notification`).
- **Implementation & Test-First Recipe:**
  1. Write an E2E test in `crates/knav-lsp/tests/lsp_e2e.rs` (or unit test on message loop) sending 10 queued read requests + `$/cancelRequest` notifications for the first 9 + `didChange` + `completion`, asserting the 9 cancelled requests immediately return JSON-RPC error `-32800` (`ErrorCode::RequestCancelled`) without running `dispatch_request`!
  2. In `main_loop`, drain all immediately available messages (`try_recv`) from `connection.receiver` into a local inbox buffer before dispatching the next request:
     - Process `$/cancelRequest` immediately by marking cancelled `RequestId`s and replying `-32800` for any queued request matching that ID.
     - Apply pending `didOpen`/`didChange`/`didSave`/`didClose` notifications **before** running surviving read requests so queries always observe the latest buffer state and consecutive `didChange` events on the same URI coalesce cleanly.
  3. Emit `window/workDoneProgress/create` + `$/progress` (`Begin` / `End`) around `open_engine` startup indexing when `init_params.capabilities.window.work_done_progress == Some(true)`.
- **Verify:** `cargo test -p knav-lsp`.

### `WP-2.2` — Range-Bounded `textDocument/semanticTokens/range` (`#487` Part B)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#487](https://github.com/abhishekdewan101/knav/issues/487)
- **Exclusive File Lock:** `crates/knav-resolve/src/semantic_tokens.rs` (+ 5-line call update in `crates/knav-lsp/src/lib.rs:1758-1780` after `WP-2.1` merges)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-resolve/src/semantic_tokens.rs:78-165` (`collect_semantic_tokens`) & `crates/knav-lsp/src/lib.rs:1758-1780` (`handle_semantic_tokens_range`).
- **Implementation & Test-First Recipe:**
  1. Add `collect_semantic_tokens_in_range(idx: &WorkspaceIndex, file_id: FileId, start_line: u32, end_line: u32) -> Vec<SemanticTokenItem>` in `semantic_tokens.rs` that skips `decls` and `occurrences` outside `[start_line, end_line]` **before** invoking `resolve_occurrence_with_mode` or `active_smart_cast`.
  2. Write a unit test asserting `collect_semantic_tokens_in_range` produces the exact same slice of tokens as filtering `collect_semantic_tokens` while resolving zero occurrences outside `[start_line, end_line]`.
- **Verify:** `cargo test -p knav-resolve`.

### `WP-2.3` — `"ERROR"`-Resilient Kotlin CST Extraction & Incremental Tree-sitter Re-Parsing (`#488` Part A)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#488](https://github.com/abhishekdewan101/knav/issues/488)
- **Exclusive File Lock:** `crates/knav-syntax/src/kotlin.rs`, `crates/knav-syntax/src/java.rs`, `crates/knav-syntax/src/lib.rs`
- **Cache Bump:** Bump `WORKSPACE_CACHE_VERSION` (`+1` in `crates/knav-index/src/lib.rs:144`) because CST extraction output on error-containing files changes!
- **Exact Pointers:**
  - `crates/knav-syntax/src/kotlin.rs:625, 803, 907, 960, 1006, 1136, 1241, 1393-1396`.
- **Implementation & Test-First Recipe:**
  1. Write a failing test in `crates/knav-syntax/src/lib.rs`: parse a Kotlin class with 5 member properties where property #1 is incomplete (`class Repo(val api: Api) { val broken = api.\n val healthy: String = "ok"\n fun load() { val u = api. } }`) and assert `healthy` is extracted in `summary.decls` as `DeclKind::Property` (not evicted to `locals`!) and `u` is extracted in `summary.locals`.
  2. In `handle_property` (`kotlin.rs:1393-1396`), walk `node.parent()` upward past any `"ERROR"` wrapper nodes (`first_non_error_ancestor`) before checking `matches!(p.kind(), "source_file" | "class_body" | "enum_class_body")`.
  3. In `handle_class` (`:803`), `handle_object` (`:907`), `handle_type_alias` (`:1006`), and `handle_function` (`:1241`), recurse `self.walk_node(child, Some(decl_idx))` when `child.kind() == "ERROR"` instead of dropping it via `_ => {}`, and walk body children even if `name_node.is_none()`.
- **Verify:** `cargo test -p knav-syntax`.

### `WP-2.4` — Eliminate $O(D_{\text{file}} \cdot N_{\text{ws}})$ `CompletionIndex` `Vec` Memmoves on Declaration Edits (`#488` Part B)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#488](https://github.com/abhishekdewan101/knav/issues/488)
- **Exclusive File Lock:** `crates/knav-index/src/lib.rs` (`CompletionIndex` lines `480-796`, `remove_file_from_tables` / `insert_file_into_tables` lines `2110-2365`)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-index/src/lib.rs:542-585, 723-795`: `remove_decl` and `insert_decl` do per-decl `binary_search` + `Vec::remove` / `Vec::insert` on 100k+-element `name_chars` and `name_bigrams` postings plus linear `self.types.retain` per declaration.
- **Implementation & Test-First Recipe:**
  1. Write a unit test in `crates/knav-index/src/lib.rs` verifying exact `CompletionIndex` parity (`names`, `name_bigrams`, `name_chars`, `types`, `annotations`, `extensions`, `fqns`, `pkg_names`) between a fresh `rebuild_from` and a sequence of 20 declaration-adding/renaming/removing `update_file` + `remove_file` calls, plus a micro-timing assertion on 50k synthetic decls.
  2. Introduce a lightweight tombstoned/dirty-file overlay on `CompletionIndex` (e.g., `dirty_files: FxHashSet<FileId>` + `overlay_Shard: Box<CompletionShard>` holding only modified files' postings, filtering out `dirty_files` from base postings during lookup and compacting into base when `dirty_files.len() >= 32`), OR batch-diff only the *changed* `(name, kind, fqn, is_extension)` declarations between `old.summary.decls` and `new.summary.decls` (so editing 1 method signature in a 60-declaration file updates **1** `DeclId` instead of removing and re-inserting all 60 declarations, combined with bitset/roaring postings for `name_chars`/`types`).
- **Verify:** `cargo test -p knav-index -p knav-resolve`.

---

## Wave 3 — Binary Metadata, Kotlin 2.x Generic Inference & Java SAM Interop (`#484`, `#485`, `#486`)

> **File-Lock Grouping for Wave 3:**
> - `WP-3.1` locks `crates/knav-binary/src/kotlin_meta.rs` + `crates/knav-resolve/src/types.rs`
> - `WP-3.2` locks `crates/knav-syntax/src/kotlin.rs` + `crates/knav-syntax/src/model.rs`
> - `WP-3.3` locks `crates/knav-syntax/src/java.rs` + `crates/knav-resolve/src/references.rs`
> - `WP-3.4` locks `crates/knav-resolve/src/resolve.rs` (runs alongside or immediately after `WP-3.1`–`WP-3.3` model hooks!)

### `WP-3.1` — Decode Plain Binary `kotlin.FunctionN` Callbacks (`#484` Part B)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#484](https://github.com/abhishekdewan101/knav/issues/484)
- **Exclusive File Lock:** `crates/knav-binary/src/kotlin_meta.rs`, `crates/knav-binary/src/lib.rs` (constant bump + test), `crates/knav-resolve/src/types.rs`
- **Cache Bump:** **MANDATORY** — Bump `CACHE_FORMAT_VERSION` (`+1` in `crates/knav-binary/src/lib.rs:756`)!
- **Exact Pointers:**
  - `crates/knav-binary/src/kotlin_meta.rs:1452-1507` (`parse_type_proto_impl` line `1460` restricts `(is_suspend_fn || is_plain_fn)` arrow formatting to `(is_extension_fn || susp || context_param_count > 0)`).
  - `crates/knav-resolve/src/types.rs:275-312, 830-841` (`function_param_type`, `function_return_type`, `find_function_param_open_paren`).
- **Implementation & Test-First Recipe:**
  1. Write unit tests in `kotlin_meta.rs` and `types.rs`: a protobuf `kotlin/Function1<kotlin/String, kotlin/Unit>` (non-extension, non-suspend, 0 context params) formats as `(kotlin.String) -> kotlin.Unit` (and nullable `((kotlin.String) -> kotlin.Unit)?`), AND `TypeExpr::parse("kotlin.Function2<Int, String, Boolean>").function_param_type(1)` returns `Some("String")` (for Java `.class` `Signature` fallbacks).
  2. Remove `&& (is_extension_fn || susp || context_param_count > 0)` at `kotlin_meta.rs:1460` (guarding `args.len() >= 1`), teach `TypeExpr::function_param_type` / `function_return_type` to handle `FunctionN<...>` / `kotlin.FunctionN<...>`, and bump `CACHE_FORMAT_VERSION`.
- **Verify:** `cargo test -p knav-binary -p knav-resolve`.

### `WP-3.2` — CST Extraction for Lambda Destructuring `{ (a, b) -> }`, Lambda Return Hints, Explicit Context Receivers, Kotlin 2.1 `when` Guards & `@JvmOverloads`/`fun interface` (`#484`, `#485`, `#486` Syntax Layer)
- **Tier:** `subq-savant (high)`
- **Parent Issues:** [#484](https://github.com/abhishekdewan101/knav/issues/484), [#485](https://github.com/abhishekdewan101/knav/issues/485), [#486](https://github.com/abhishekdewan101/knav/issues/486)
- **Exclusive File Lock:** `crates/knav-syntax/src/model.rs`, `crates/knav-syntax/src/kotlin.rs` (+ `WORKSPACE_CACHE_VERSION` bump in `crates/knav-index/src/lib.rs:144`)
- **Cache Bump:** **MANDATORY** — Bump `WORKSPACE_CACHE_VERSION` (`+1` in `crates/knav-index/src/lib.rs:144`)!
- **Exact Pointers:**
  - `kotlin.rs:2869-2909` (`handle_lambda` `multi_variable_declaration` increments `pidx` per destructured component instead of wrapping `DestructuredComponent { inner: Box::new(LambdaParam { param_index: pidx, .. }), index: comp_idx }` and incrementing `pidx` once).
  - `kotlin.rs:1909-1945` (`extract_when_entry_smart_cast` excludes `guard_condition` child span) & `kotlin.rs:291-449` (`"destructuring_declaration"` standalone arm).
  - `kotlin.rs:3176-3245` (`extract_context_params`: record explicit context-receiver type strings on `DeclSummary` e.g. `context_receivers: Vec<String>` so `resolve.rs` no longer guesses from pre-name `TypeRef`s).
  - `model.rs:967-992` (`DeclModifiers`: add `is_jvm_overloads`, `is_fun_interface`, `has_custom_getter`; add `return_hint: Option<Box<ArgTypeHint>>` to `ArgTypeHint::Lambda`).
- **Verify:** `cargo test --workspace` (fixing any `DeclSummary` / `DeclModifiers` / `ArgTypeHint::Lambda` struct literals in tests).

### `WP-3.3` — Java `var` Overload Hints, Wildcard Static Facade References & Disjoint-Type Overload Rename Unblocking (`#486` Java/References Layer)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#486](https://github.com/abhishekdewan101/knav/issues/486)
- **Exclusive File Lock:** `crates/knav-syntax/src/java.rs`, `crates/knav-resolve/src/references.rs`
- **Cache Bump:** Bump `WORKSPACE_CACHE_VERSION` (`+1` if not already bumped in the same wave).
- **Exact Pointers:**
  - `crates/knav-syntax/src/java.rs:1915-1939, 2544-2575` (`java_local_type_hint` returns `ArgTypeHint::Unknown` when `declared_type` is `None`, ignoring `lb.init_hint`).
  - `crates/knav-resolve/src/references.rs:1643-1692` (`static_import_brings_member` line `1659` skips `imp.is_wildcard`, missing `import static com.pkg.UtilKt.*;` callers of Kotlin top-level functions!).
  - `crates/knav-resolve/src/references.rs:2029-2103` (`find_implementations_for_decl` SAM lambda hook) & `5820-5829` (`has_same_arity_sibling_overload`: allow rename when sibling parameter types are provably disjoint primitive/final types and all call sites Strict-resolve unambiguously).
- **Verify:** `cargo test -p knav-syntax -p knav-resolve`.

### `WP-3.4` — Outermost-First Nested Binary DSL Scopes, Multi-Step Generic Call Refinement & Java SAM / `@JvmOverloads` Resolution (`#484`, `#485`, `#486` Resolver Layer)
- **Tier:** `subq-savant (high)`
- **Parent Issues:** [#484](https://github.com/abhishekdewan101/knav/issues/484), [#485](https://github.com/abhishekdewan101/knav/issues/485), [#486](https://github.com/abhishekdewan101/knav/issues/486)
- **Exclusive File Lock:** `crates/knav-resolve/src/resolve.rs`, `crates/knav-resolve/src/signature_help.rs`
- **Cache Bump:** None (consumes `WP-3.1` & `WP-3.2` fields)
- **Exact Pointers:**
  - **Nested DSLs (`#484`):** `resolve.rs:9045-9260` (`enclosing_lambda_receiver_types_matching` -> iterate enclosing lambdas **outermost-first** passing accumulated outer receiver `TypeExpr`s explicitly instead of aborting on thread-local re-entrancy, and substitute generic receiver-lambda params); `resolve.rs:10222-10269` (`collect_context_receiver_types` -> read `d.context_receivers` instead of scanning `occ.span.start_byte < d.name_span.start_byte`).
  - **Generic Chains & Binary `componentN()` (`#485`):** `resolve.rs:5145-5149` (use `d.name_span.end_byte` instead of `full_span.end_byte - 1` for expression-body functions); `resolve.rs:2218-2226` & `3818` (run `refine_generic_call_result` across multi-segment chains); `resolve.rs:4518-4533` (evaluate `ArgTypeHint::Lambda { return_hint }`); `resolve.rs:6012-6057` (`extract_destructured_component_type` lookup of `component{N}()` on `BinarySymbol`).
  - **Java SAM, `@JvmOverloads` & Wildcard Static Facades (`#486`):** Add `resolve_sam_method` into `lambda_param_type_for_target` (`:9893, :9961`) and `lambda_param_penalty` (`:11444`); enforce `is_jvm_overloads` on Java call sites in `arg_count_penalty` (`:11785`) + Java `signature_help.rs`; match wildcard static imports against `idx.facade_to_files` in `resolve_unqualified_expr_inner` Step 5 (`:3102`).
- **Verify:** `cargo test --workspace`.

---

## Wave 4 — Monorepo Query Pruning, Request-Scoped Memoization & Lazy `codeAction` (`#489`)

> **All 4 packages touch disjoint files across `knav-project`/`references.rs`, `completion.rs`, `code_actions.rs`, and `resolve.rs`/`hover.rs`!**

### `WP-4.1` — `all_reverse_dependents` Module-Cone Pruning in `find_references` (`#489` Part A)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#489](https://github.com/abhishekdewan101/knav/issues/489)
- **Exclusive File Lock:** `crates/knav-project/src/lib.rs` (`finalize_graphs`), `crates/knav-resolve/src/references.rs` (`reference_search`, `find_references_for_local`)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-project/src/lib.rs:417, 433, 459-466` (add `all_reverse_dependents: Vec<FxHashSet<ModuleId>>` including `dep.is_test` edges!).
  - `crates/knav-resolve/src/references.rs:1085-1113, 1311-1318`: prune `Public` / `Protected` candidate files to `family_modules ∪ all_reverse_dependents(family_modules)` (under `ModelTier::StaticZeroGradle`, keep a lightweight fallback retaining files whose imports or `package` reference any `family_decls` package so incomplete dynamic Gradle scripts never lose recall).
- **Test-First Recipe:** On a 10-module DAG fixture (`app -> featureA -> core`, plus 7 unrelated `featureB..H` modules all mentioning `UiState`), assert `find_references` on `featureA.UiState` inspects **only** `featureA` and `app` (including `featureA`'s `test` source set) and visits 0 files in `featureB..H`.
- **Verify:** `cargo test -p knav-project -p knav-resolve`.

### `WP-4.2` — Indexed Type/Annotation Completion & Receiver-Bucketed Workspace Extensions (`#489` Part B)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#489](https://github.com/abhishekdewan101/knav/issues/489)
- **Exclusive File Lock:** `crates/knav-resolve/src/completion.rs` (+ `extensions_by_receiver` map on `CompletionIndex` in `crates/knav-index/src/lib.rs`)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-resolve/src/completion.rs:6587-6603` (`complete_type_position` -> use `for_each_matching_decl` filtered by `d.kind.is_type()` when `prefix.len() >= 2`), `4247-4255` (`complete_annotation` -> same with `DeclKind::AnnotationClass`), and `2301-2320, 4000-4056` (`collect_extensions_for_type` -> query `completion_index.extensions_by_receiver` + `generic_extensions` when `prefix.is_empty()`).
- **Verify:** `cargo test -p knav-index -p knav-resolve`.

### `WP-4.3` — Filter `codeAction` Collectors by `context.only` & Defer `Safe Delete` to `codeAction/resolve` (`#489` Part C)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#489](https://github.com/abhishekdewan101/knav/issues/489)
- **Exclusive File Lock:** `crates/knav-resolve/src/code_actions.rs`, `crates/knav-lsp/src/lib.rs` (`handle_code_action` / `codeAction/resolve`)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-resolve/src/code_actions.rs:85-135, 2599-2694` & `crates/knav-lsp/src/lib.rs:395-415, 1625-1680`.
- **Implementation & Test-First Recipe:**
  1. Thread `only: Option<&[CodeActionKind]>` into `code_actions_at_with_overlays` so `QuickFix`-only or `SourceOrganizeImports`-only requests skip `collect_implement_members_action` and `collect_safe_delete_action` completely.
  2. Advertise `resolve_provider: Some(true)` on `CodeActionOptions` when client supports `codeAction.resolveSupport` (`edit`), returning a lightweight unresolved `"Safe delete '...'"` `CodeAction` with `data: { uri, line, character, kind: "safeDelete" }` on passive cursor moves and computing `plan_safe_delete` (`find_references_for_decl`) inside `codeAction/resolve` (preserving eager fallback when client lacks `resolveSupport` AND explicitly asks for `Refactor` or has `< 500` workspace files).
- **Verify:** `cargo test -p knav-resolve -p knav-lsp`.

### `WP-4.4` — Request-Scoped `ResolveSessionGuard` Type-Inference Memoization & Zero-IO `has_custom_getter` (`#489` Part D)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#489](https://github.com/abhishekdewan101/knav/issues/489)
- **Exclusive File Lock:** `crates/knav-resolve/src/resolve.rs`, `crates/knav-resolve/src/hover.rs`, `crates/knav-resolve/src/semantic_tokens.rs`
- **Cache Bump:** None (uses `has_custom_getter` added in `WP-3.2`)
- **Exact Pointers:**
  - `resolve.rs:29-78` (`ImplicitReceiverCacheGuard`), `resolve.rs:5118, 5213-5222, 5660, 7972`, `semantic_tokens.rs:78`, `hover.rs:759, 806`.
- **Implementation & Test-First Recipe:**
  1. Replace `property_has_custom_getter`'s runtime `text_overlays` clone / `std::fs::read_to_string` (`resolve.rs:5213-5222`) with `d.modifiers.has_custom_getter`.
  2. Extend `ImplicitReceiverCacheGuard` into `ResolveSessionGuard` caching `(DeclId, ResolveMode) -> Option<TypeExpr>`, `(FileId, u32, ResolveMode) -> Option<TypeExpr>` (local binding types), and `DeclId -> Vec<String>` (`collect_binary_supertypes`), entering the guard at the top of `collect_semantic_tokens*`, `inlay_hints*`, `complete_at`, `find_references*`, and `hover_at`.
- **Verify:** `cargo test -p knav-resolve -p knav-lsp`.

---

## Wave 5 — Warm-Cache Memory, Classpath Isolation, Interner Reclamation & Live Build Reload (`#490`)

### `WP-5.1` — String-Table Per-JAR Disk Cache Preserving `Arc<str>` Sharing on Warm Startup (`#490` Part A)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#490](https://github.com/abhishekdewan101/knav/issues/490)
- **Exclusive File Lock:** `crates/knav-binary/src/lib.rs`
- **Cache Bump:** **MANDATORY** — Bump `CACHE_FORMAT_VERSION` (`+1` in `crates/knav-binary/src/lib.rs:756`)!
- **Exact Pointers:**
  - `crates/knav-binary/src/lib.rs:1661-1694` (`read_cached_jar`), `2113-2152` (`write_cached_jar`), `3093-3125` (`intern_member_strings`).
- **Implementation & Test-First Recipe:**
  1. Write a failing test in `crates/knav-binary/src/lib.rs`: index a JAR with 2 methods returning `"kotlin.String"`, write it via `write_cached_jar`, load it back via `read_cached_jar`, and assert `Arc::ptr_eq(&loaded[0].members[0].return_type, &loaded[0].members[1].return_type)`! (Today this fails because `postcard` deserializes two separate `Arc<str>` allocations.)
  2. Encode an explicit per-JAR `strings: Vec<&str>` table + `u32` string IDs in `CachedJarData` (or pass a cross-JAR shared `FxHashSet<Arc<str>>` pool during `read_cached_jar` deserialization via custom `serde::DeserializeSeed`) so warm startup shares **one** `Arc<str>` per unique type/name across the entire `BinaryIndex`!
- **Verify:** `cargo test -p knav-binary`.

### `WP-5.2` — `Box<[Symbol]>` Qualifier Chains & Quiescent `RETIRED_SYMBOLS` Reclamation (`#490` Part B)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#490](https://github.com/abhishekdewan101/knav/issues/490)
- **Exclusive File Lock:** `crates/knav-syntax/src/model.rs`, `crates/knav-syntax/tests/interner_reclaim.rs`
- **Cache Bump:** None (wire `reclaim_retired_at_quiescence()` call between synchronous messages in `knav-lsp`)
- **Exact Pointers:**
  - `crates/knav-syntax/src/model.rs:85-86, 155-183, 484-520`.
- **Implementation & Test-First Recipe:**
  1. Add `pub fn reclaim_retired_if_quiescent()` that frees `RETIRED_SYMBOLS` and `RETIRED_CHAINS` heap allocations when `IN_FLIGHT.load(Ordering::Acquire) == 0` and the caller guarantees no transient `Symbol`/`QualifierChain` handles are held outside retained `WorkspaceIndex` summaries (e.g., at top of synchronous `main_loop` turn every 256 edits or on workspace reload).
  2. Add a test in `tests/interner_reclaim.rs` performing 2,000 identifier-mutating parse/retain/release cycles followed by `reclaim_retired_if_quiescent()`, asserting `retired_symbol_count() == 0`.
- **Verify:** `cargo test -p knav-syntax`.

### `WP-5.3` — Per-Module `JarId` Classpath Isolation (`#490` Part C)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#490](https://github.com/abhishekdewan101/knav/issues/490)
- **Exclusive File Lock:** `crates/knav-project/src/gradle_static.rs` (`ModuleInfo.libraries`), `crates/knav-index/src/lib.rs` (module-to-`JarId` bitset), `crates/knav-binary/src/lib.rs` (`BinaryIndex` multi-version retention)
- **Cache Bump:** None
- **Implementation & Test-First Recipe:**
  1. Populate per-module resolved `LibraryEntry` lists on `ModuleInfo.libraries` (including transitive `api` module dependencies and gating `gradle-api` JARs strictly to `BuildScript` / `buildSrc` / `build-logic` modules!).
  2. Compute `module_jars: Vec<BitSet>` on `WorkspaceIndex` and prioritize/filter `BinaryIndex` class lookups by the querying file's module `JarId` set so `:build-logic` or conflicting JAR versions never leak into `:app`.
- **Verify:** `cargo test --workspace`.

### `WP-5.4` — Live `WorkspaceModel` Reload on `didChangeWatchedFiles` (`*.versions.toml`, `build.gradle*`, `.knav/project.json`) (`#490` Part D)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#490](https://github.com/abhishekdewan101/knav/issues/490)
- **Exclusive File Lock:** `crates/knav-lsp/src/lib.rs` (`watched_files_registration_request`, `handle_watched_files`), `crates/knav-index/src/lib.rs` (`reload_project_model`)
- **Cache Bump:** None
- **Exact Pointers:**
  - `crates/knav-lsp/src/lib.rs:317-355, 801-896`.
- **Implementation & Test-First Recipe:**
  1. Register watchers for `"**/build.gradle"`, `"**/settings.gradle"`, `"**/*.versions.toml"`, `"**/BUILD"`, `"**/BUILD.bazel"`, `"**/MODULE.bazel"`, and `"**/.knav/project.json"`.
  2. When a watched batch contains any build script, version catalog, or `project.json` change, run `WorkspaceIndex::reload_project_model`: re-discover `WorkspaceModel`, keep unchanged `IndexedFile` summaries and unchanged `BinaryIndex` JARs in place, walk any newly added module source dirs, regenerate virtual `libs.*` / Gradle DSL files, and recompute `visible_modules` / `module_ranks` / `all_reverse_dependents`.
  3. Write an E2E test in `crates/knav-lsp/tests/lsp_e2e.rs` modifying `gradle/libs.versions.toml` + `settings.gradle.kts` via `workspace/didChangeWatchedFiles` and asserting the new `libs.*` accessor and new module symbol resolve immediately without restarting `LspEngine`.
- **Verify:** `cargo test -p knav-lsp -p knav-index`.

---

## Post-Wave 5 — Continuous Autonomous Audit & Corpus Expansion Loop

Once `Wave 0` through `Wave 5` are merged and baselines re-recorded:
1. Execute an **Autonomous Audit Wave** following [`docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`](./AUTONOMOUS_AUDIT_PLAYBOOK.md) (using `subq-savant` on **high effort**).
2. Onboard the next Android project archetypes (Navigation SafeArgs showcase, mixed Java/Kotlin legacy app, Compose Multiplatform app, multi-variant pre-built KSP/Hilt snapshot, and offline K2 differential oracle truth tables) and repeat the `Audit -> Decompose into WP-* -> 4-Worktree Swarm -> Red-Team Gate` cycle!

---

## Wave 6 — Post-Wave-0 Oracle Findings (`#494`, `#495`)

> Filed by the hardened I1/I2 oracles that landed in Wave 0. Triage first: each case is either a real resolver gap or an over-permissive oracle, and the fix must never be "delete the check".

### `WP-6.1` — I1 Local-Binding Definition/Text Mismatch Triage (`#494`)
- **Tier:** `subq-savant (high)`
- **Parent Issue:** [#494](https://github.com/abhishekdewan101/knav/issues/494)
- **Exclusive File Lock:** `crates/knav-resolve/src/resolve.rs`, `crates/knav-cli/src/bench.rs` (I1 oracle only)
- **Exact Pointers:** `Feature164Screen.kt:28:18` `factory` (`def_ok=false`), `CacheTest.kt:475:27` `it` (`text_ok=false`), `Player.java:1611:28` `ErrorInfo` (`def_ok=false`).
- **Verify:** `cargo test -p knav-resolve -p knav-cli`.

### `WP-6.2` — I2 Strict False-Negative Triage (`#495`)
- **Tier:** `Swarm Worker`
- **Parent Issue:** [#495](https://github.com/abhishekdewan101/knav/issues/495)
- **Exclusive File Lock:** `crates/knav-resolve/src/references.rs`
- **Exact Pointers:** okhttp `build` 7 / `headers` 1 / `protocols` 19, metro `optionalKeys` 2, circuit `headerResId` 1.
- **Verify:** `cargo test -p knav-resolve`.

---

## Wave 7 - Post-Wave-5 Staff Audit Findings (`#497`-`#503`)

> Produced by the Autonomous Audit Wave that ran after Wave 5 (7 lenses, 2 scouts, every claim re-verified against source). Same swarm rules as above: 4 worktrees max, disjoint Exclusive File Locks, failing test first, Red-Team gate before merge.

| WP | Issue | Tier | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- | --- |
| `WP-7.1` | #497 | subq-savant (high) | `crates/knav-cli/src/bench.rs`, `benchmarks/*_gate.json` | None |
| `WP-7.2` | #498 | Swarm Worker | `benchmarks/*_gate.json`, `benchmarks/corpus/*_gate.json` (`[SERIALIZE ON gate JSON with WP-7.1]`) | None |
| `WP-7.3` | #499 | subq-savant (high) | `crates/knav-lsp/src/lib.rs`, `tests/lsp_e2e.rs` | None |
| `WP-7.4` | #500 | Swarm Worker | `crates/knav-lsp/src/lib.rs` (`[SERIALIZE ON knav-lsp with WP-7.3]`) | None |
| `WP-7.5` | #501 | subq-savant (high) | `crates/knav-resolve/src/resolve.rs` | None |
| `WP-7.6` | #502 | subq-savant (high) | `crates/knav-binary/src/{kotlin_meta.rs,lib.rs}`, `crates/knav-resolve/src/resolve.rs` (`[SERIALIZE ON resolve.rs with WP-7.5]`) | `CACHE_FORMAT_VERSION` +1 |
| `WP-7.7` | #503 | subq-savant (high) | `crates/knav-binary/src/lib.rs`, `crates/knav-index/src/lib.rs` (`[SERIALIZE ON knav-binary with WP-7.6]`) | None |

- **`WP-7.1`** Ratchet and gate the Strict buckets (`strict_score`, `strict_buckets`, `lenient_only_count`, `lenient_strict_target_mismatch`) with Strict-monotone comparison; a Lenient-only fallback must FAIL.
- **`WP-7.2`** Populate the v3 gate keys (handler p95s, `incremental_decl_edit`, cold-peak/post-churn RSS, `min_invariant_rate`) from the recorded baselines with headroom, never raising an existing floor.
- **`WP-7.3`** `CancellationRegistry` so an in-flight request observes `$/cancelRequest` at loop boundaries and returns `-32800`.
- **`WP-7.4`** Remove the `< 500` files heuristic: defer Safe Delete to `codeAction/resolve`, or bound the eager path by estimated work.
- **`WP-7.5`** Gate the stdlib fast path on the resolved FQN (or the absence of a workspace decl), not the simple name.
- **`WP-7.6`** Store `context_receiver_types` on `BinaryMember`/`BinaryClass` and feed it into `enclosing_binary_dispatch_scopes`.
- **`WP-7.7`** Thread the `JarScope` explicitly instead of a never-cleared thread-local set by `get_file`.

---

## Wave 10 - Autocomplete & Dot-Menu Curve (`#508`-`#512`)

> Sliced from the read-only autocomplete diagnostic sweep (5 code-verified findings, 4 hypotheses refuted). **All packages lock `crates/knav-resolve/src/completion.rs`, so they are strictly serialized** - run one at a time or hand the whole wave to one `subq-savant (high)` worktree.

| WP | Issue | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-10.1` | #508 + #512 | `crates/knav-resolve/src/completion.rs` | None |
| `WP-10.2` | #509 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-10.3` | #510 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-10.4` | #511 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |

Each package must be measured before/after with `knav bench <repo> --queries 250` on nowinandroid and synth250; a package that does not raise top1 (or `zero_prefix_member_pct`) is reverted rather than kept.

---

## Wave 11 - Autocomplete Recall & Dot-Menu (`#513`-`#518`)

> Sliced from the read-only completion-recall audit. `WP-11.1`-`WP-11.5` all lock `crates/knav-resolve/src/completion.rs` and are **strictly serialized**; `WP-11.6` is independent (`knav-project`).

| WP | Issue | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-11.1` | #513 | `crates/knav-resolve/src/completion.rs` | None |
| `WP-11.2` | #514 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-11.3` | #515 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-11.4` | #516 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-11.5` | #517 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-11.6` | #518 | `crates/knav-project/src/{sdk.rs,gradle_static.rs}` | None |

- **`WP-11.1`** Remove the early `return` that makes the workspace auto-import path dead for member extensions with an out-of-scope owner (~10 LOC).
- **`WP-11.2`** Empty-prefix `expr.` ranking (in-file/popularity/expected type) and a larger member page while `is_incomplete` stays true.
- **`WP-11.3`** Name-index fallback when the receiver type cannot be inferred.
- **`WP-11.4`** Emit sub-package candidates for package qualifiers.
- **`WP-11.5`** Type-position 1-char prefix gate and bare labels (qualification in `detail`).
- **`WP-11.6`** Discover `testImplementation` / `androidTestImplementation` / BOM-managed versions and lockfile coordinates (the measured 55.1% recall lever).

---

## Wave 12 - Completion Correctness Audit (`#519`-`#523`)

> Sliced from the read-only post-Wave-11 completion audit. `WP-12.1`-`WP-12.4` lock `crates/knav-resolve/src/completion.rs` and are **strictly serialized**.

| WP | Issue(s) | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-12.1` | #519 + #521 | `crates/knav-resolve/src/completion.rs` | None |
| `WP-12.2` | #520 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-12.3` | #523 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |
| `WP-12.4` | #522 | `crates/knav-resolve/src/completion.rs` (`[SERIALIZE]`) | None |

- **`WP-12.1`** Fix the `u8` overflow in `rank*100 + tier` (match quality inverted) and the saturated published `sortText`.
- **`WP-12.2`** Pair a bare nested-subtype label with its own auto-import, not the outer type's.
- **`WP-12.3`** Gate the name-index receiver fallback on a non-empty (ideally 2-char) prefix.
- **`WP-12.4`** Dedup sub-package candidates by kind, not only by label.

---

## Wave 13 - LSP Protocol & Concurrency Audit (`#524`-`#528`)

> Sliced from the read-only LSP-layer audit. All packages lock `crates/knav-lsp/src/lib.rs` and are **strictly serialized**.

| WP | Issue | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-13.1` | #524 | `crates/knav-lsp/src/lib.rs` + `tests/lsp_e2e.rs` | None |
| `WP-13.2` | #525 | `crates/knav-lsp/src/lib.rs` (`[SERIALIZE]`) | None |
| `WP-13.3` | #526 | `crates/knav-lsp/src/lib.rs` (`[SERIALIZE]`) | None |
| `WP-13.4` | #527 | `crates/knav-lsp/src/lib.rs` (`[SERIALIZE]`) | None |
| `WP-13.5` | #528 | `crates/knav-lsp/src/lib.rs` (`[SERIALIZE]`) | None |

- **`WP-13.1`** Apply document notifications only up to each queued request (no reordering across a request).
- **`WP-13.2`** Decide and implement the real in-flight cancellation story (poll the channel from the token, run handlers off the reader thread, or honestly downgrade and rename the test).
- **`WP-13.3`** Refresh synthesis when a deleted tree removed Android resources.
- **`WP-13.4`** Thread the cancel token into rename / `codeAction/resolve` / hierarchy handlers and budget the resolve path.
- **`WP-13.5`** Only extend the diagnostics debounce deadline on document-notification batches.

---

## Wave 14 - Index / Binary / Interner Lifecycle Audit (`#529`-`#534`)

> Sliced from the read-only index/binary/interner audit. Cache-version discipline was verified clean for all three caches; these are the structural findings.

| WP | Issue | Exclusive File Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-14.1` | #529 | `crates/knav-binary/src/lib.rs` | None |
| `WP-14.2` | #530 | `crates/knav-binary/src/lib.rs` (`[SERIALIZE]`) | None |
| `WP-14.3` | #531 | `crates/knav-syntax/src/model.rs` (+ `tests/interner_reclaim.rs`) | None |
| `WP-14.4` | #532 | `crates/knav-index/src/lib.rs` | None |
| `WP-14.5` | #533 | `crates/knav-index/src/lib.rs` + `crates/knav-resolve/src/references.rs` (`[SERIALIZE]`) | None |
| `WP-14.6` | #534 | `crates/knav-index/src/lib.rs` (`[SERIALIZE]`) | None |

- **`WP-14.1`** Builtin/synthesized classes must not outrank real JAR classes under a scope (rank 0 -> last).
- **`WP-14.2`** Keep every typealias version per `JarId` in `by_fqn_all`.
- **`WP-14.3`** Make `retired_symbol` sound against quiescent reclamation (no `&str` after unlock).
- **`WP-14.4`** Release interned names of discarded warm-cache summaries.
- **`WP-14.5`** RAII / explicit `JarScope` installation (no cross-file or rayon leakage).
- **`WP-14.6`** Invalidate the scope fast-path key when `module_jars` is rebuilt (ABA).

---

## Wave 19 - Artifact-Resolution Audit (`#554`-`#559`)

> Sliced from the read-only Gradle/artifact-resolution audit. Every package locks `crates/knav-project/src/sdk.rs` (some also `gradle_static.rs`) and they are **strictly serialized** on `sdk.rs`.

| WP | Issue | Lock | Cache Bump |
| --- | --- | --- | --- |
| `WP-19.1` | #555 | `sdk.rs` | None |
| `WP-19.2` | #554 | `sdk.rs`, `gradle_static.rs` (`[SERIALIZE]`) | None |
| `WP-19.3` | #556 | `sdk.rs` (`[SERIALIZE]`) | None |
| `WP-19.4` | #557 | `sdk.rs`, `gradle_static.rs` (`[SERIALIZE]`) | None |
| `WP-19.5` | #559 | `sdk.rs` (`[SERIALIZE]`) | None |
| `WP-19.6` | #558 | `sdk.rs` (`[SERIALIZE]`) | None |

- **`WP-19.1`** Report a substituted version separately from resolved.
- **`WP-19.2`** Exclude BOM/platform coordinates from the library resolution counts.
- **`WP-19.3`** Keep every declared version per `group:artifact`.
- **`WP-19.4`** `enforcedPlatform` overrides `platform`.
- **`WP-19.5`** Record malformed POM/`.module` parses instead of silently skipping.
- **`WP-19.6`** Deterministic artifact selection inside a version directory.

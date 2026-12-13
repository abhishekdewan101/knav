# Autonomous Staff Audit Playbook (Self-Sustaining Gap & Trend Discovery Loop)

This playbook captures the exact **Staff Systems & Compiler Engineering methodology** used to uncover deep architectural, Android/Kotlin coverage, and benchmark-integrity gaps (`#482`–`#493`) after 65 iterations of standard micro-bug sweeps had plateaued.

It is written as a **mechanical, repeatable Standard Operating Procedure (SOP)** so that **Pi** (orchestrating **`subq-savant` on high effort / `thinking: high`**) alongside a swarm of cheaper read-only scouts and worktree fix agents can run Staff-grade audits autonomously on a regular schedule — continually adapting `knav` to real-world Android projects and evolving Kotlin/AGP/Compose releases.

---

## 1. Why Standard Sweeps Plateau (And How This Playbook Breaks Through)

Standard code-reading sweeps read one file at a time (`kotlin.rs`, `hover.rs`, `java.rs`) looking for local edge cases. After ~50 iterations, local sweeps hit a wall for three reasons:
1. **Yardstick Blindness (Goodhart's Law):** Agents optimize whatever `knav bench` scores. If `knav bench` leaks answers past the cursor (`#491`), rewards `Lenient` guesses (`#492`), or benchmarks an EOF comment as an "incremental edit" (`#493`), agents cannot see real user pain — and precision fixes get blocked by the monotone ratchet (`#430`, `#408`).
2. **Cross-Crate Seam Blindness:** Producer crates (`knav-project`, `knav-binary`, `knav-syntax`) build rich structures (`reverse_dependents`, `source_set_distance`, `ModuleInfo.libraries`, per-JAR `Arc<str>` pools) that consumer crates (`knav-index`, `knav-resolve`, `knav-lsp`) either never call or silently lose across `postcard` disk serialization.
3. **Lab-vs-Wild Android Drift:** Testing 12 clean, unbuilt git checkouts misses how commercial Android apps actually live on developer machines: multi-flavor `freeDebug`/`paidRelease` trees, both `debug` and `release` `build/generated/` folders present simultaneously, `platform(compose-bom)` + `.module` metadata redirects in a multi-project `~/.gradle/caches`, broken mid-keystroke syntax (`val x = api.`), and evolving Kotlin 2.x / Compose / AGP idioms.

**The Core Rule:** Never rely on unstructured "go read crate X and find bugs" prompts alone. Run the **7 Mechanical Discovery Lenses** below across crate boundaries, anchored against external ground truth.

---

## 2. When to Fire an Autonomous Audit Wave (Trigger Cadence)

Pi should automatically pause normal fix waves and trigger a full **Autonomous Audit Wave** whenever **any** of these four triggers fires:

1. **Iteration Cadence Trigger:** Every **10 fix iterations** (e.g., iterations 75, 85, 95...) or once all `P1` packages in [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md) are drained.
2. **Score Plateau / Ratchet Deadlock Trigger:** Whenever `Strict` bucket recall or `KNAV Score` moves `< +0.15` across 3 consecutive fix waves, or whenever a valid correctness fix is blocked by `--ratchet`.
3. **Ecosystem Release Trigger (Monthly / Upstream Watch):** Whenever a new minor/major version ships for:
   - **Kotlin / K2** (`2.1.x`, `2.2.x`, `2.3.x+`) or `brokk-tree-sitter-kotlin` / `tree-sitter-java`
   - **Android Gradle Plugin (AGP) / Gradle** (`8.x`, `9.x`) or **KSP**
   - **Jetpack Compose / Compose Multiplatform / AndroidX Navigation / Hilt / Room**
   - **Zed / VS Code / LSP 3.17–3.18** or **JetBrains `Kotlin/kotlin-lsp`**
4. **New Corpus Archetype Onboarding Trigger:** Whenever adding a new Android repository to `benchmarks/corpus.lock.json` whose `Strict` bottleneck bucket is `< 85%`.

---

## 3. Multi-Agent Audit Topology (`Pi` + `subq-savant` High Effort + Cheaper Scouts)

Never burn the orchestrator's primary context window doing raw file dumps or broad greps. Use a **2-tier hierarchy**:

- **Quality Gate & Lead Synthesizer (`subq-savant`, effort/thinking: `high`):**
  - Owns audit planning, skeptical verification of every scout claim against actual `file:line` source, deduplication against open/closed GitHub issues, issue filing, and decomposition into atomic Work Packages (`WP-*`) in [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md).
- **Parallel Read-Only Scouts (4–5 parallel agents — use `subq-savant` `thinking: high` for deep cross-crate reasoning, or pair cheaper high-context scouts for mechanical scripts with a `subq-savant` `thinking: high` verifier):**
  1. **Scout A — Deduplication & State Mapper:** Pulls all open + last 150 closed GitHub issues, recent commits, and live `knav stats` / `knav bench` bottleneck reports.
  2. **Scout B — Yardstick & Differential Oracle Auditor (`category: metrics`):** Audits `bench.rs`, `synth.rs`, `verify`, baselines, gates, and diffs `knav` against offline Gradle (`knav-export.init.gradle`) and Kotlin compiler (`kotlinc`/K2) truth.
  3. **Scout C — Android Build, Variants, Codegen & Binary Metadata Auditor (`category: coverage` - L1/L2):** Audits `knav-project`, `knav-android`, `knav-binary`, and `knav-index` synthesis across the 10 Android project archetypes.
  4. **Scout D — Kotlin 2.x, Compose DSL, Type Inference & Java Interop Auditor (`category: coverage` - L3 + Ecosystem Trends):** Audits `knav-syntax` and `knav-resolve` + runs grammar/release-note drift checks for new Kotlin/Compose/Java features.
  5. **Scout E — Concurrency, Incremental Keystroke & Memory Scale Auditor (`category: architecture` - L4):** Audits `knav-lsp`, `knav-index`, `knav-syntax/src/model.rs`, and `knav-binary` scaling at 250–1,000 modules and rapid edit-cancel loops.

> **Workspace Safety Rule:** Always run audit scouts against a clean read-only clone or detached worktree tracking `origin/main` so concurrent fix worktrees are never disturbed.

---

## 4. The 7 Mechanical Gap-Discovery Lenses (Run These Every Audit)

Lower-tier agents achieve Staff-level discovery when they execute concrete, falsifiable checks instead of vague reading. Require scouts to run these **7 lenses**:

### Lens 1: Audit the Yardstick & Goodhart Vectors (`bench.rs` -> Handler Trace)
For every metric in `crates/knav-cli/src/bench.rs`, trace the exact buffer state and function call into `knav-lsp` / `knav-resolve` / `knav-index`:
- **Lookahead / Target Leakage Check:** At the simulated cursor `(line, col)`, does `source_text` still contain bytes *after* the cursor from the ground-truth token (e.g., `identifier_around`, `in_named_arg_name_slot`, closing delimiters)? Does `engine.index` hold the *truncated* CST via `handle_did_change` or the pre-parsed *complete* file?
- **False-Positive Reward Check:** Compare `ResolveMode::Strict` vs `ResolveMode::Lenient` across the **entire unfiltered occurrence population** (never pre-filter on `Strict == Some(_)`!). Where `Lenient` returns `Some(target)` and `Strict` returns `None`, sample 30 cases and manually inspect whether `target` is actually the right declaration or a wrong-class name collision.
- **Fast-Path Bypass Check:** Does `incremental_edit` mutate declaration headers, imports, and XML resources through `LspEngine::handle_did_change`, or does it hit `can_reuse_table_postings` 100% of the time?
- **Vacuous Pass Check:** Scan `benchmarks/baseline/*.json` for any invariant with `covered == 0` or `total == 0`, any gate file missing p95 thresholds for active LSP capabilities (`ServerCapabilities`), and any script (`run-regression.sh`, `bench-corpus.sh`) not pinning `corpus.lock.json`.

### Lens 2: Hunt Cross-Crate "Dead Plumbing" & Cold/Warm Cache Asymmetry
Run mechanical producer-consumer checks across the 8-crate DAG:
1. **Unused Public Fields & Methods Check:**
   ```bash
   # List public methods/fields in producer crates and count call sites in consumer crates:
   rg -n "pub fn ([a-zA-Z0-9_]+)" crates/knav-{project,android,binary,syntax}/src
   ```
   Verify every computed graph or field (e.g., `reverse_dependents`, `source_set_distance`, `ModuleInfo.libraries`, `is_deprecated`, `ArgTypeHint` variants, `InitExprHint` variants) actually has consumers in `knav-index`, `knav-resolve`, and `knav-lsp`!
2. **Cold-Index vs. Warm-Cache (`postcard`) Symmetry Check:**
   Compare what `build_from_model` / `index_jar_or_aar` constructs in memory on a **cold** run against what `load_file_cache` / `read_cached_jar` / `load_android_res_cache` reconstructs on a **warm** `postcard::take_from_bytes` run:
   - Are `Arc<str>` pools still shared (`Arc::ptr_eq`) after `postcard` deserialization, or duplicated per field?
   - Are sorting invariants (`push_sorted` vs `.push`) identical between `rebuild_tables` and incremental `update_file`?
   - Are cache version constants (`WORKSPACE_CACHE_VERSION`, `CACHE_FORMAT_VERSION`, `ANDROID_RES_CACHE_VERSION`) bumped for every schema/extractor change?

### Lens 3: The Hardcoded Allowlist Smell Test
Search the resolver, binary decoder, and project scanner for hardcoded library/function string tables:
```bash
rg -n 'matches!\(.*".*"\s*\||' crates/knav-{resolve,syntax,project,binary}/src
```
Whenever you find a static name list (e.g., `"Row" | "Column" | "LazyColumn"`, `"remember" | "mutableStateOf"`, `"Pair" | "Triple"`, `"-android"`, `"kapt"`):
- Ask: **"Why wasn't this solved from general `@Metadata` / `.class` / `.module` / `TypeExpr` data?"**
- Construct a 2-level test case using a **custom third-party library name not in the list** (e.g., `CustomScaffold { innerPadding -> ... }`, `myGraph { subGraph { destination { ... } } }`, `customStateOf(repo.fetch())`) and trace whether resolution collapses!

### Lens 4: Automated Grammar & Bytecode Metadata Drift Diff (Catching Kotlin 2.x & Java Changes)
Whenever Kotlin, Java, or Tree-sitter grammars evolve, run a mechanical CST node-kind diff instead of guessing missing syntax:
```bash
# Compare node kinds supported by brokk-tree-sitter-kotlin / tree-sitter-java against handled arms:
rg -o '"[a-z_]+"' crates/knav-syntax/src/kotlin.rs | sort -u > /tmp/handled_kt_nodes.txt
rg -o '"[a-z_]+"' crates/knav-syntax/src/java.rs   | sort -u > /tmp/handled_java_nodes.txt
```
Cross-check against `brokk-tree-sitter-kotlin`'s `node-types.json` (in Cargo's `~/.cargo/registry/src/.../brokk-tree-sitter-kotlin-*/src/node-types.json`) and `org.jetbrains.kotlin.metadata` (`metadata.proto` field numbers in `crates/knav-binary/src/kotlin_meta.rs`):
- Every named declaration, expression, pattern, guard, modifier, or type node present in `node-types.json` but absent from `kotlin.rs` / `java.rs` is an immediate, concrete syntax-coverage candidate (this immediately catches Kotlin 2.1 `guard_condition`, Kotlin 2.2 `destructuring_declaration` / `backing_field`, context parameters, Java 21+ pattern/switch constructs, etc.).

### Lens 5: The 4-State Real-World Android Project Lifecycle Test
Test how `knav` behaves on an Android project across all **four** states real developers hit daily:
1. **State U (Fresh `git clone`, Unbuilt):** No `build/` directory exists. Do `R.*`, `BuildConfig`, `ViewBinding`/`DataBinding`, Compose `Res`, and `res/navigation/*.xml` SafeArgs resolve cleanly without false-positive guesses?
2. **State B (Multi-Variant Built: `./gradlew assembleDebug assembleRelease`):** Both `debug` and `release` (plus product flavors `free`/`paid` or `demo`/`prod`) exist under `src/` and `build/generated/{ksp,source/kapt,hilt,source/navigation-args}/`. Do duplicate FQNs pollute `fqn_to_decls` and break `Strict` resolution, `findReferences`, or `plan_rename`?
3. **State C (Dirty Multi-Project `~/.gradle/caches`):** Multiple versions of Compose/OkHttp/Coroutines exist in `~/.gradle/caches`, and the project uses `implementation(platform(libs.androidx.compose.bom))` with versionless deps and KMP `.module` redirects. Does `sdk.rs` pick the BOM-pinned version and matching platform (`-android` vs `-jvm`), and traverse 3-hop `api` dependencies?
4. **State E (Mid-Keystroke Broken Buffer + `git checkout` Branch Switch):** Insert `val x = repo.` or an unclosed `{` inside a 50-member class and edit `gradle/libs.versions.toml` + `build.gradle.kts`. Do surviving sibling properties stay in `WorkspaceIndex` despite Tree-sitter `"ERROR"` nodes, and does `didChangeWatchedFiles` refresh the project graph without restarting `knav`?

### Lens 6: Keystroke & Passive-Cursor Asymptotic (`Big-O`) Audit
List every LSP method advertised in `LspEngine::server_capabilities_json()` (`crates/knav-lsp/src/lib.rs`) and write its worst-case runtime complexity in terms of:
- $N_{\text{decls}}$ (total workspace declarations: target $250{,}000+$),
- $F_{\text{files}}$ (total workspace files: target $10{,}000+$),
- $M_{\text{modules}}$ (total modules: target $500+$),
- $O_{\text{file}}$ (occurrences in the open file: target $3{,}000+$).

Flag as **`P1` `[Architecture]`** any path where:
- `didChange`, `completion`, `hover`, `signatureHelp`, `semanticTokens/range`, or passive `codeAction` scales linearly with $N_{\text{decls}}$ or $F_{\text{files}}$ (e.g., `Vec::remove` on global postings, linear scans of `completion_index.types`, or running `plan_safe_delete` workspace reference scans before `codeAction/resolve`);
- Whole-file requests (`semanticTokens/full`, `inlayHint`, `organizeImports`) re-run recursive type inference per occurrence without a request-scoped memoization table or clone file strings / read disk inside inner loops;
- `main_loop` cannot abort superseded work on `$/cancelRequest` within `< 2 ms`.

### Lens 7: Kotlin, Android & Editor Ecosystem Trend Radar
During every scheduled monthly / 10-iteration audit, dispatch one scout (with web search / upstream repo inspection if available, plus local corpus `knav stats` unresolved-symbol frequency analysis) to check:
1. **Kotlin Release Roadmap (`kotlinlang.org/docs/whatsnew*.html`):** Context parameters evolution, guard conditions, multi-dollar string interpolation (`$$"..."`), non-local `break`/`continue`, explicit backing fields, name-based destructuring, value classes, K2 `@Metadata` version bumps (`2.1`, `2.2`, `2.3`).
2. **Android & Jetpack Ecosystem Shifts:**
   - AGP 8.x/9.x DSL changes (new `androidComponents`, `kotlin` built-in AGP support, namespace-only manifests, declarative Gradle `.dcl` / isolated projects).
   - Jetpack Compose & Navigation trends (`@Serializable` type-safe Navigation routes, `SharedTransitionScope`, `LookaheadScope`, Material3 adaptive layouts, Compose Multiplatform `Res` qualifiers).
   - Codegen dominance shifts: KAPT -> **KSP2** output directories, Dagger/Anvil -> **Metro** / **Kotlin-Inject** / **Hilt**, Protobuf -> **Wire** / **Proto DataStore**, Room KMP.
3. **Top Unresolved Corpus Histogram (`knav stats <repo>`):** Run `knav stats` across all pinned corpus repos, aggregate the **Top 50 unresolved symbol names and absent import packages**, and distinguish missing cache artifacts (`L1`) vs. missing synthetic codegen (`L2`) vs. resolver inference gaps (`L3`).
4. **LSP Competitor & Client Surface Parity:** Check `Kotlin/kotlin-lsp`, `fwcd/kotlin-language-server`, Zed Kotlin extension (`highlights.scm`, `semantic_token_rules.json`, runnable tasks), and VS Code / Neovim client capabilities for high-value UX features coherent with `knav`'s zero-JVM mission (e.g., opt-in lightweight syntax/unresolved-import diagnostics, `codeAction/resolve`, `workspace/diagnostic`, `inlayHint/resolve`).

---

## 5. Copy-Paste Subagent Prompt Template for Periodic Audits

When **Pi** runs an Autonomous Audit Wave, invoke **`subq-savant` with `thinking: high`** for the parallel scouts and lead quality gate using this prompt structure:

```markdown
Role: You are the [Coverage | Architecture | Metrics & Ecosystem] Auditor for `knav` (pure-Rust, zero-JVM Kotlin/Android LSP).
Read-only exploration ONLY on a clean checkout of `origin/main`.

Before auditing:
1. Read `AGENTS.md` (§1 Non-Goals, §3 Invariants) and `docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`.
2. Deduplicate against ALL open issues and the last 100 closed issues (`gh issue list --state all --limit 150`). Never re-file intentional non-goals (no runtime JVM/kotlinc/Gradle daemon) or already-tracked issues.

Execute Lenses [1..7 assigned to your pillar] from `docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`:
- Quote exact `file:line` ranges, function/struct names, and code snippets for every claim.
- Provide a concrete reproduction snippet or corpus measurement (`nowinandroid`, `metro`, `circuit`, `duckduckgo`, `synth250`).
- Quantify real-world Android/Kotlin user impact or asymptotic degradation at 250+ modules / 250k+ decls.
- Propose a concrete pure-Rust architectural fix (noting trade-offs and any required `WORKSPACE_CACHE_VERSION` / `CACHE_FORMAT_VERSION` / `ANDROID_RES_CACHE_VERSION` bumps).

Return ONLY your top 3–5 highest-leverage, code-verified findings. Discard style nitpicks and speculative refactors.
```

---

## 6. Skeptical Synthesis & Swarm Decomposition Gate (Mandatory Before Filing)

The Lead Orchestrator (`subq-savant` on **high effort**) MUST treat all scout reports as **untrusted hypotheses** until passing these 4 checks:

1. **Direct Source Verification:** Open every cited `file:line` on `origin/main` yourself. Verify the caller/callee control flow (scouts frequently misread helper functions or miss an outer guard 30 lines above). If any part of a claim is inaccurate, correct or discard it — **zero hallucinations**.
2. **Leverage Filter (6–12 Issues Max per Audit):** Reject minor polish if structural bottlenecks exist. Rank surviving findings by `(user_pain * android_repo_prevalence * metric_unlock)`.
3. **Mandatory Issue Quality Standard:** File on GitHub with existing priority + domain labels (`P0`/`P1`/`P2` + `android`/`gradle`/`binary-metadata`/`performance`/`lsp`/`autocomplete`/`bug`) and category title prefix (`[Coverage]`, `[Architecture]`, or `[Metrics]`), containing:
   - `## Problem & Evidence` (exact `file:line` + code snippet)
   - `## Impact`
   - `## Proposed Direction` (with trade-offs + cache bump callouts)
   - `## Acceptance Criteria / Verification` (specific unit/E2E test + benchmark delta)
4. **Decompose for Cheaper Swarm Workers:** Never hand a multi-crate architectural issue directly to a cheap worker agent! Immediately slice each filed epic into **1–3 atomic, file-disjoint Work Packages (`WP-*`, <= 250 LOC changed, 1–2 files locked, failing-test-first recipe)** and append them to [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md).

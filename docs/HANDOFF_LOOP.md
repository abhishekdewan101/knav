# Handoff: Improvement Loop (resume here)

Read this first, then `AGENTS.md`, `docs/SWARM_WORK_QUEUE.md`, `docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`,
`benchmarks/README.md` and `docs/IMPROVEMENT_LOOP.md` (the running memory: decisions, progress log, lessons).

## Mandatory Model & Swarm Policy (Pi Orchestrator)

- **Always use `subq-savant` on HIGH effort (`thinking: high` / effort: `high`)** whenever spawning subagents for:
  1. Wave planning, triage, and adversarial Red-Team diff verification before merging any worker branch;
  2. Complex `[Tier: subq-savant (high)]` work packages in [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md);
  3. Scheduled Autonomous Audit Waves per [`docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`](./AUTONOMOUS_AUDIT_PLAYBOOK.md).
- **Cheaper Worker Swarm Execution:** Delegate `[Tier: Swarm Worker]` packages from [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md) in parallel waves (max 4 concurrent subagents, `isolation: "worktree"`, strictly disjoint **Exclusive File Locks**), and **gate every worker commit through a read-only `subq-savant` (`thinking: high`) Red-Team review** before merging into `improvements-vN`.
- **Recurring Autonomous Audits:** Fire a full Staff Audit Wave following [`docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`](./AUTONOMOUS_AUDIT_PLAYBOOK.md) every **10 fix iterations**, whenever scores plateau (`< +0.15` across 3 waves), or on new Kotlin/AGP/Compose releases.

## State at handoff (2026-12-13, 11:30 PM close-out)

- `main` = `ac7e810`. Working tree clean (only the untracked `.pi/` session dir).
- All 24 queued WPs plus Waves 7-21 are merged. No agent is running and the only git worktree is the main checkout.
- Warm startup with the full 179-library Maven cache is verified at **193.4 ms** (cold 1292.8 ms, RSS 341 MB) with
  `GRADLE_USER_HOME=.bench/maven-cache-full`; the `WorkspaceModel` disk cache is in
  `crates/knav-project/src/model_cache.rs`. The default-cache warm index is ~134 ms.
- Wave 21 re-anchored the remaining 10 corpus baselines: the recorded 12-app completion Top-1 is now
  **56.35%** (was 52.94% recorded / 56.48% live before the sync). `scripts/update-progress.py --check` is clean.
- `scripts/warm-corpus-deps.py` fills a Gradle modules cache from Maven metadata without running Gradle
  (`GRADLE_USER_HOME=.bench/maven-cache`), and `expr.` dot-menu misses are now sampled in the bench report
  (`sample_zero_prefix_misses`) so #511 can be tuned from data instead of guessed ordering.
- Last verified by the loop at `064e9c7`: `./scripts/run-regression.sh` **PASSED** (ground truth NIA 9/9,
  synth 19/19) and `./scripts/bench-corpus.sh` **12/12** (gate + ratchet). The gate is re-run in
  every wave before its work is pushed; see `docs/IMPROVEMENT_LOOP.md` for the last recorded result.
- Headline numbers: NIA KNAV Score **88.06**, synth **100.00**; honest completion top1 **63.25%** NIA / **77.75%** synth (12-app avg 56.31%); warm index ~134 ms NIA (gate 250) and ~215 ms synth (gate 400); with the full Maven cache the NIA score is **94.37** and dot-menu hit rate **28.2%**.
- Cache versions: `WORKSPACE_CACHE_VERSION` 56, `CACHE_FORMAT_VERSION` 41, `ANDROID_RES_CACHE_VERSION` 11. Bump the matching one whenever its crate's serialized output changes (AGENTS.md §3.6).
- Open issues: **#250** (tracking), **#493** (ground-truth expansion needs human-reviewed anchors), **#511** (dot-menu hit rate 23.3% on the default cache / **28.2%** with the full 179-lib cache after binding binary-extension receivers and infix call chains; the remaining misses are ~40% receiver-inference failures with an empty menu, ~37% ranking misses, ~3% wrong receiver type). **#518** is closed by `e15430c`: the model cache takes warm startup from ~413 ms to ~182 ms with the full 179-library warmed cache (145 ms on the default cache).
- **Unmerged leftover branches** (pre-existing, not from this session's queue - inspect before deleting):
  - `fix/v56-indexing-suffix` (1 commit: the #408 uniqueness test, superseded by the merged fix)
  - `fix/v66-gradle-android` (1 commit: "Fix Gradle and Android variants")
  - `fix/v66-interop-inference` (1 commit: Java var hints and method type args, #486 - its content may be superseded by the merged Wave 3 work)
- Known gaps documented rather than hidden: I2 sits at ~97.9% because most remaining sites own a symbol in an unavailable artifact or are compiler-synthesized (reaching 99.5% would need a Strict-forbidden global fallback); the 72% completion target was bounded by the top5 ceiling.

## Known P2 backlog (7-lens audit waves 2-3)

All P0/P1 findings from the first two audit waves are fixed and pushed. The remaining
verified P2s are tracked here until they are fixed:

- `expr.` extension reservation only raises the raw cap; the final page truncation can still
  drop the in-scope extension it was meant to protect. - **verified fixed** (`9a6a829` enforces
  the reservation after ranking; `reserved_extension_slots_survive_the_final_page_truncation`).
- A partially decoded `workspace_files.bin` entry can leave its already-interned symbols at
  refcount 0 (bounded leak on a corrupt cache only). - **verified fixed** (`load_file_cache`
  retains then releases every decoded entry; `69a7fe4`).
- Tombstoned files are never compacted, so `files` grows across reloads (memory only). -
  **still true by design**: `FileId`s are stable identities, so compaction is deferred; only
  the virtual-file tail is dropped on reload (`knav-index/src/lib.rs`).
- Bench rename/signature-help p95 is computed from cycled duplicate queries. - **verified
  fixed** (`ed3236b`; the loops never cycle, they probe each eligible position once).
- Invariant suppression is keyed on the correctness sample while I4/I5 use the flat sample. -
  **verified fixed** (`5019f48`; `suppressed_invariants` lists I1-I3 and I4/I5 separately).
- VS Code Windows command lookup can append `PATHEXT` twice; installer checksum
  verification is skipped when the manifest lacks the archive. - **verified fixed**
  (`6e1c1f9`, `c0c79f0`).

## Audit loop state (wave 5 complete: 1 dry wave)

- Audit waves 3 and 4 are complete: all confirmed P0/P1 findings are fixed (see the P2
  backlog above, now drained except the by-design tombstone note). Wave 4 produced a P1, so
  the two-consecutive-dry-wave stop condition was not met.
- Wave 5 (this pass) re-ran the lenses against `ac7e810`: no P0/P1 survived verification. The
  only new finding is a P2 coverage gap -- an infix initializer (`val p = key to value`) had no
  type hint at all and a binary extension whose declared receiver is its own type parameter
  (`fun <A, B> A.to(that: B)`) never bound `A` from the receiver. Both are fixed here; the
  remaining `B` binding needs argument refinement on non-root chain calls.
  Wave 5 is therefore dry wave 1 of 2.
- `#511` dot-menu: with the full Maven cache it is **28.2%** (29/103) after this wave (was
  23.3%). The misses are ~40% empty menus (receiver inference failed), ~37% ranking and ~3%
  wrong receiver type; the next attempt should target receiver inference, not the comparator.

## Wave 74 (relay-resumed, measurement enabler for #511)

- `bench --json` now records the **site** of every sampled `expr.|` miss as
  `<Kind>:<name> at <repo-relative path>:<line> (prefix=., rank=N, top=[...])` instead of a
  bare symbol name. `format_zero_prefix_miss` is unit-tested; the path is stripped against
  both `root` and its canonical form because indexed paths are canonical while `root` is
  usually relative. No metric moved (NIA top1 64.75, dot-menu 28.16%, KNAV Score 88.06), so no
  baseline was re-anchored.
- Verified miss sites on `nowinandroid` (full Maven cache) worth the next receiver-inference
  wave, in rough order of leverage:
  1. `MainActivity.kt:168-169` -- `var themeSettings by mutableStateOf(ThemeSettings(...))`
     inside `onCreate`: a delegated local captured by the `setContent {}` lambda loses its
     type (the workspace-only `delegated_state_completes_the_argument_type_members` case
     passes, so this is the binary `androidx.compose.runtime.getValue` extension path).
  2. `NiaApp.kt:183` -- `TOP_LEVEL_NAV_ITEMS.forEach { (navKey, navItem) -> navItem.iconTextId }`:
     `mapOf(...)` returns a **raw** `Map` (the builtin has no type parameters), so
     `Map.Entry<K, V>` cannot be built and the destructured value type is lost. `mapOf` also
     has no parameter types in the builtin table, and `to` returns a raw `Pair`, so argument
     refinement cannot bind `K`/`V` either.
  3. `NiaApp.kt:269` -- `appState.navigationState.toEntries(entryProvider)`: empty menu on an
     explicitly imported workspace extension, i.e. the receiver chain lost its type.
  4. `NiaApplication.kt:68` -- `StrictMode.setThreadPolicy(...)` ranks **8th** (after
     `ThreadPolicy`, `VmPolicy`, `getVmPolicy`, `setVmPolicy`, `noteSlowCall`): a comparator
     or member-order issue, not inference.
  5. `SnackbarScreenshotTests.kt:111` -- `getTopics()` ranks 6th below `apply/takeIf/also/...`,
     i.e. universal-scope extensions outrank a real receiver member.
- Relay arming: this wave ran as a subagent and the context has no scheduling/relay tool
  (`paseo schedule create` also needs a running paseo daemon, and the relay chain lives under
  `.pi/subagent-schedules` in the Pi harness), so Wave 75 could not be armed from here. The
  orchestrator must re-arm the next relay.
- `./scripts/run-regression.sh` was not run for this wave (the change is benchmark-report
  only and cannot move a score); `cargo test --workspace` is green with zero warnings.

## Scheduled close-out (2026-12-13)

- **11:30 PM PST today**: subq-savant model access is cut off at midnight. At 11:30 PM: stop
  launching new packages, verify/merge every in-flight agent branch, run
  `./scripts/run-regression.sh` + `./scripts/bench-corpus.sh`, push `main`, and record any
  branch that is still unmerged here so the next agent does not have to pick up in-progress work.
- A one-shot scheduled reminder agent is queued in the session for that time.

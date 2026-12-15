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

- `main` = `064e9c7`. Working tree clean (only the untracked `.pi/` session dir). The
  `preserve/release-6caec64` branch holds a release-prep commit that this OAuth token could
  not push (missing `workflow` scope for `.github/workflows/release.yml`).
- All 24 queued WPs plus Waves 7-21 are merged. No agent is running and the only git worktree is the main checkout.
- Warm startup with the full 179-library Maven cache is ~225 ms (stamp ~65 ms), and
  ~145 ms on the default cache; the `WorkspaceModel` disk cache is in `crates/knav-project/src/model_cache.rs`.
- Wave 21 re-anchored the remaining 10 corpus baselines: the recorded 12-app completion Top-1 is now
  **56.35%** (was 52.94% recorded / 56.48% live before the sync). `scripts/update-progress.py --check` is clean.
- `scripts/warm-corpus-deps.py` fills a Gradle modules cache from Maven metadata without running Gradle
  (`GRADLE_USER_HOME=.bench/maven-cache`), and `expr.` dot-menu misses are now sampled in the bench report
  (`sample_zero_prefix_misses`) so #511 can be tuned from data instead of guessed ordering.
- Verified at this commit: `./scripts/run-regression.sh` **PASSED** (ground truth NIA 9/9, synth 19/19) and `./scripts/bench-corpus.sh` **12/12** (gate + ratchet).
- Headline numbers: NIA KNAV Score **88.06**, synth **100.00**; honest completion top1 **63.25%** NIA / **77.75%** synth (12-app avg 56.31%); warm index ~110-145 ms NIA (gate 250) and ~215 ms synth (gate 400) after the stamp-validated `WorkspaceModel` cache.
- Cache versions: `WORKSPACE_CACHE_VERSION` 55, `CACHE_FORMAT_VERSION` 41, `ANDROID_RES_CACHE_VERSION` 11. Bump the matching one whenever its crate's serialized output changes (AGENTS.md §3.6).
- Open issues: **#250** (tracking), **#493** (ground-truth expansion needs human-reviewed anchors), **#511** (dot-menu ranking still 23.3% on NIA; popularity/tier and in-file experiments both regressed, so it needs lookahead or better receiver inference). **#518** is closed by `e15430c`: the model cache takes warm startup from ~413 ms to ~182 ms with the full 179-library warmed cache (145 ms on the default cache).
- **Unmerged leftover branches** (pre-existing, not from this session's queue - inspect before deleting):
  - `fix/v56-indexing-suffix` (1 commit: the #408 uniqueness test, superseded by the merged fix)
  - `fix/v66-gradle-android` (1 commit: "Fix Gradle and Android variants")
  - `fix/v66-interop-inference` (1 commit: Java var hints and method type args, #486 - its content may be superseded by the merged Wave 3 work)
- Known gaps documented rather than hidden: I2 sits at ~97.9% because most remaining sites own a symbol in an unavailable artifact or are compiler-synthesized (reaching 99.5% would need a Strict-forbidden global fallback); the 72% completion target was bounded by the top5 ceiling.

## Known P2 backlog (7-lens audit waves 2-3)

All P0/P1 findings from the first two audit waves are fixed and pushed. The remaining
verified P2s are tracked here until they are fixed:

- `expr.` extension reservation only raises the raw cap; the final page truncation can still
  drop the in-scope extension it was meant to protect.
- A partially decoded `workspace_files.bin` entry can leave its already-interned symbols at
  refcount 0 (bounded leak on a corrupt cache only).
- Tombstoned files are never compacted, so `files` grows across reloads (memory only).
- Bench rename/signature-help p95 is computed from cycled duplicate queries.
- Invariant suppression is keyed on the correctness sample while I4/I5 use the flat sample.
- VS Code Windows command lookup can append `PATHEXT` twice; installer checksum
  verification is skipped when the manifest lacks the archive.

## Audit loop state (wave 5 running)

- Audit waves 3 and 4 are complete: all confirmed P0/P1 findings are fixed (see the P2
  backlog above for what remains). Wave 4 still produced a P1, so the two-consecutive-dry-wave
  stop condition is not met yet; wave 5 is the next convergence check.
- `#511` dot-menu remains at 23.3% on NIA. Every ordering experiment so far (popularity before
  tier, dropping in-file promotion) regressed it, so the next attempt needs chain lookahead or
  better receiver inference rather than another comparator tweak.

## Scheduled close-out (2026-12-13)

- **11:30 PM PST today**: subq-savant model access is cut off at midnight. At 11:30 PM: stop
  launching new packages, verify/merge every in-flight agent branch, run
  `./scripts/run-regression.sh` + `./scripts/bench-corpus.sh`, push `main`, and record any
  branch that is still unmerged here so the next agent does not have to pick up in-progress work.
- A one-shot scheduled reminder agent is queued in the session for that time.

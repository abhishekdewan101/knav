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

## State at handoff (2026-12-13, after the audit-and-fix loop)

- `main` = `c03e2d0` (+ docs), **pushed to origin**. The 24-package queue AND sixteen
  audit-driven follow-up waves are merged.
- Live scores: NowInAndroid **88.06**, synth250 **100.00**. `./scripts/run-regression.sh`
  PASSED (ground truth NIA 9/9, synth 19/19) and `./scripts/bench-corpus.sh` is
  **12/12 green** (gate + ratchet).
- Honest autocomplete yardstick (buffer truncated at the cursor, bottom-k anchors):
  NIA top1 **57.2%** (was 43.25), synth **66.0%** (was 45.25), `expr.` dot-menu
  **~40.8%** combined (was 14.2).
- Warm startup: NIA ~190 ms (gate 250), synth ~213 ms (gate 400) after the #496 work.
- Cache versions: `WORKSPACE_CACHE_VERSION` 53, `CACHE_FORMAT_VERSION` 41,
  `ANDROID_RES_CACHE_VERSION` 10. `CACHE_FORMAT_VERSION` and `WORKSPACE_CACHE_VERSION`
  MUST be bumped whenever their crates change - see AGENTS.md §3.6.
- Remaining open work: **#250** (tracking), **#493** (ground-truth expansion needs
  human-reviewed anchors), **#518** (blocked: the local Gradle cache lacks the test
  artifacts that would move the metric).
- Lesson reinforced this session: every ratchet failure was real. Bisect before re-anchoring;
  five genuine regressions (`.module` classes, `FunctionN` members, `JarScope` filtering,
  sqldelight calls, `u8` sort overflow) were found that way, and each re-anchor has a written
  reason in its commit message.
- VS Code extension lives in `editors/vscode-extension` (verified against real VS Code 1.150:
  multi-root integration test 4 passing, VSIX packaged and installed).

## Traps added this session (in addition to the list below)

- Subagents launched WITHOUT `isolation: "worktree"` share this checkout and switch branches
  under each other. Always pass isolation for write agents, or steer them to never touch git
  branch state and to stage only their own files by explicit path.
- A capped background run leaves the real `knav` child alive if you kill only the bash wrapper:
  check `ps aux | grep knav` (load average 73 was two stray `stats` processes) before trusting
  any latency/RSS number.
- The completion sampler is occurrence-weighted: adding one correct occurrence redraws the
  whole 400-query sample and can look like a completion regression. Replay the old query
  positions before believing it (#408).
- `knav bench` deletes `.knav/cache`, so every bench is cold; a first warm run after cold can
  still pay a one-time cache migration - measure the second warm run.


## Loop protocol

1. **Sweep**: up to 4 read-only investigator agents over disjoint areas; they file issues
   (dedupe against open AND closed issues, one priority + one area label, evidence required).
2. **Triage**: cluster issues by FILE. One agent per file cluster per wave, max 4 agents.
3. **Fix wave**: each agent runs with `isolation: "worktree"`, its own branch
   `fix/vN-<slug>`, and a self-contained prompt: reproduce first -> fix -> regression test ->
   `cargo test -p <crate>` -> commit.
4. **Verify**: `git cat-file -t <sha>` for EVERY reported commit (agents have fabricated commits).
5. **Merge serially**: `git rebase improvements-vN <branch>` then `--ff-only` into the
   integration branch. Resolve conflicts yourself; never drop a regression test.
6. **Gate**: full `cargo clean`, then `./scripts/run-regression.sh` and
   `./scripts/bench-corpus.sh`.
7. **If a ratchet refuses**: bisect by checking out commits (remember the target-dir caveat),
   classify regression vs correctness, then fix or revert WITH an issue comment. NEVER lower a
   baseline or gate floor; `--force` needs a written reason.
8. **Record**: append to `docs/IMPROVEMENT_LOOP.md`, append the measured score to
   `docs/progress.jsonl` and run `python3 scripts/update-progress.py` (the README progress
   graph is generated from it; never hand-edit the block), and comment on #250. **Push to
   origin regularly** - the whole session once lived only on this machine.

## Known traps (hard-won)

- **Build poisoning**: switching commits in one target dir (and sharing `CARGO_TARGET_DIR` with
  worktrees) can produce stale rlibs. `cargo clean` (FULL) is the only reliable cure, and a
  clean build is the only trustworthy perf measurement.
- **Kill by process group**: a timed-out bench/test can leave `knav` processes spinning at
  300% CPU for hours (load average 60 was self-inflicted) and poison every perf number. Check
  `ps aux | grep knav` before believing a perf regression.
- **Perf gates are absolute and boundary-sensitive** (NIA warm 250 ms, DDG warm 1600 ms, DDG
  refs p95 15 ms). Re-measure a spike before believing it; never change the threshold. If
  unmodified `main` fails too, it is environmental: park the merge branch, retry later, or
  optimize for real (that is how warm went 253 -> 155 ms).
- **Cross-crate fallout**: adding a field to a shared struct (`BinaryClass`, `WorkspaceModel`,
  `IdentOccurrence`) breaks struct literals in OTHER crates' tests. `cargo test --workspace`
  before the gate; fix the literals (`field: None` / `Default::default()`).
- **Cache bumps are mandatory** for serialized-struct or extractor changes:
  `WORKSPACE_CACHE_VERSION` (now 45), `CACHE_FORMAT_VERSION` (now 38),
  `ANDROID_RES_CACHE_VERSION` (now 9).
- **Over-broad fixes are common**: merge -> ratchet fails -> revert with evidence -> narrow redo
  next wave (recent: #277/#279, #314, #283 filtering, #338 perf).
- A correctness fix can LOWER a bucket rate (wrong bindings removed): bisect, classify, never
  paper over.
- `knav bench` deletes `.knav/cache`, so every bench run is cold.
- macOS ARM64: `rm -f` a binary before copying it.
- Baseline re-record only on a sample-set change or a genuine rise; always diff old vs new;
  monotone `--update`, never `--force` without a written reason.

## Product decisions recorded (2026-12-11)

In `docs/IMPROVEMENT_LOOP.md` ("Decisions") and `AGENTS.md` 5.6/5.7:
- klib/KMP metadata: **known limitation** (no klib-heavy corpus repos until lifted).
- Build systems: **Bazel only**; Maven project discovery is out of scope.
- `.kts`: indexed for navigation, **excluded from scored buckets and sampling** in `bench`.

## The 5-workstream compatibility plan

- Wave 0 survey: DONE (ktor, SmsForwarder, PeopleInSpace, rules_kotlin - survey-only, no new
  gated repos because dependency availability dominates their scores).
- DONE: #234 measurement fix, `.kts` indexing, Bazel v1 (+ validation against rules_kotlin),
  dependency-availability diagnostic, KMP hierarchical source sets.
- Remaining: the dependency-resolution slice (BOM/`platform()` version fill), generated-source
  compatibility, gating new corpus repos once availability is high, klib if ever lifted.

## Next Waves (Execute `docs/SWARM_WORK_QUEUE.md` in Order)

Do NOT run random micro-sweeps while `#482`–`#493` are open. Execute the pre-sliced, file-locked work packages in [`docs/SWARM_WORK_QUEUE.md`](./SWARM_WORK_QUEUE.md) in strict wave order:

1. **Wave 0 (`WP-0.1`..`WP-0.4` — `#491`, `#492`, `#493`):** Fix completion target leakage, add `Strict` bucket scoring + persisted paired-anchor ratchets (unblocking `#430` Metro and `#408` Kotlin `indexing_suffix`), add realistic `didChange`/handler p95 & 3-point RSS telemetry, pin `nowinandroid` in `run-regression.sh`, re-record baselines, and close `#408` + `#430`.
2. **Wave 1 (`WP-1.1`..`WP-1.4` — `#482`, `#483`):** `platform()` BOM version pinning, Gradle `.module` metadata resolver, active Android flavor/buildType isolation + `build/generated/<activeVariant>` dedup, and Navigation SafeArgs synthesis.
3. **Wave 2 (`WP-2.1`..`WP-2.4` — `#487`, `#488`):** `$/cancelRequest` queue coalescing & progress, range-bounded `semanticTokens/range`, `"ERROR"`-resilient Kotlin CST recovery, and dirty-overlay/diffed `CompletionIndex` updates.
4. **Wave 3 (`WP-3.1`..`WP-3.4` — `#484`, `#485`, `#486`):** Plain binary `FunctionN` callbacks, outermost-first nested binary DSL scopes, explicit context receivers, multi-step generic call chains, `{ (a, b) -> }` lambda destructuring + binary `componentN()`, Kotlin 2.1 `when` guards, and Java SAM / `@JvmOverloads` / `var` / wildcard-facade interop.
5. **Wave 4 (`WP-4.1`..`WP-4.4` — `#489`):** `all_reverse_dependents` module-cone pruning in `find_references`, indexed type/extension completion, `codeAction` `context.only` + lazy `codeAction/resolve` Safe Delete, and request-scoped `ResolveSessionGuard` memoization.
6. **Wave 5 (`WP-5.1`..`WP-5.4` — `#490`):** String-table warm JAR cache (`Arc<str>` sharing), quiescent `RETIRED_SYMBOLS` reclamation, per-module `JarId` classpaths, and live `WorkspaceModel` reload on watched build/catalog files.
7. **Post-Wave 5 Audit Loop:** Trigger a fresh Staff Audit Wave via [`docs/AUTONOMOUS_AUDIT_PLAYBOOK.md`](./AUTONOMOUS_AUDIT_PLAYBOOK.md) using `subq-savant` (`thinking: high`), decompose findings into new `WP-*` cards, and repeat.

## Scheduled close-out (2026-12-13)

- **11:30 PM PST today**: subq-savant model access is cut off at midnight. At 11:30 PM: stop
  launching new packages, verify/merge every in-flight agent branch, run
  `./scripts/run-regression.sh` + `./scripts/bench-corpus.sh`, push `main`, and record any
  branch that is still unmerged here so the next agent does not have to pick up in-progress work.
- A one-shot scheduled reminder agent is queued in the session for that time.

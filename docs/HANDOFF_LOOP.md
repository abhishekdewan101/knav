# Handoff: Improvement Loop (resume here)

Read this first, then `AGENTS.md`, `benchmarks/README.md` and `docs/IMPROVEMENT_LOOP.md`.
This file is the trigger point for the next round; the loop doc is the running memory.

## State at handoff (2026-12-10)

- Branch `main` = `9c06892`, **164 commits ahead of `origin/main` and NOT pushed**.
- 23 improvement iterations merged; working tree clean; every gate green:
  - `./scripts/run-regression.sh` PASSED (NowInAndroid verify 9/9, synth250 verify 19/19)
  - `./scripts/bench-corpus.sh` PASSED (12/12 corpus repos, gate + ratchet, perf ratchet on)
- Scores: NowInAndroid **87.52**, synth250 **100.00**, corpus mean **85.18** (loop start 83.34).
  Completion top1 on NowInAndroid 84.0; Arrow references p95 ~5 ms.
- 4 open issues: #135/#136 (`.kts` indexing, blocked), #234 (reverted fix), #250 (tracking).

## kotlin-lsp learning track (complete)

Reference: https://github.com/Kotlin/kotlin-lsp, cloned at `.bench/kotlin-lsp` (gitignored).
Its server is IntelliJ-based and mostly closed-source, so we learn from its FEATURE SURFACE
and client integration, not its internals. Six gaps were filed and all six merged:

| issue | item | status |
| --- | --- | --- |
| #244 | incremental text sync (was FULL-only) | merged |
| #245 | folding ranges | merged |
| #246 | semantic-token range requests | merged |
| #247 | KDoc as Markdown in hover/completion/signature help | merged |
| #248 | workspace symbol `Class.member` / qualified queries | merged |
| #249 | safe-delete code action | merged |

NOT copied (AGENTS.md non-goals): the IntelliJ inspection engine and full compiler
diagnostics - knav stays zero-JVM and latency-first. Re-compare when kotlin-lsp ships
new features.

## Protocol (per iteration)

1. Pick <=4 packages from the queue with DISJOINT files; launch in one message with
   `isolation: "worktree"`, one branch `fix/vN-<issue>-<slug>` each.
2. Verify every reported commit with `git cat-file -t <sha>` before trusting it
   (three agents have reported commits that did not exist).
3. Rebase + `--ff-only` merge serially; resolve conflicts yourself; never drop a
   regression test.
4. `cargo clean` (FULL, not `-p`) then `cargo test --workspace`; then
   `./scripts/run-regression.sh` and `./scripts/bench-corpus.sh`.
5. If a ratchet refuses: bisect by checking out commits (same target dir), classify
   regression vs correctness, then fix or revert WITH an issue comment.
   NEVER lower a baseline or gate floor. `--force` needs a written reason.
6. Re-record baselines only when the sample set changed (`./scripts/record-baselines.sh`)
   and always diff old vs new metrics before accepting.
7. Merge to main, close issues, append to the loop doc and #250.

## Known traps

- Sharing `CARGO_TARGET_DIR` between the main checkout and worktrees poisons
  fingerprints (stale rlibs: `cargo build` fails while `cargo build -p X` succeeds).
  A full `cargo clean` is the only reliable cure; use a separate target dir for bisects.
- Perf ratchet: sub-ms latency noise needs the absolute floor; single-sample `max` is
  not ratcheted; cold-index spikes happen (metro is consistently ~2000 ms vs a 2500 ms
  ceiling but once recorded 3478 ms - re-run before believing it).
- Symlink `.bench` into each worktree; never let two agents touch the same files.
- `knav bench` deletes `.knav/cache`, so every run is a cold index.
- macOS ARM64: `rm -f` a binary before copying it.

## Suggested first wave for the next round

The score-driving backlog is drained, so start with a fresh 4-agent sweep over
references/members/types/calls, then fix what it files. The sweep workflow script used
in this session is `/tmp/knav-sweep/issue-sweep.js` (machine-local; recreate from the
loop doc if absent).

Two open decisions:
- #135/#136: either scope build-script occurrences out of the scored buckets (explicit
  product decision, document it) or leave blocked.
- #234: needs a TypeRef package-segment cleanup that does not perturb completion
  ranking (the first attempt dropped coil top1 88.00 -> 84.75 on an unchanged sample).

Weakest measured areas: calls 77.1% (95.6k unresolved), members 82.6% (130.7k),
types 90.1%. detekt types 58.7 is dependency availability (7250/7283 absent jars),
not a resolver defect (#258).

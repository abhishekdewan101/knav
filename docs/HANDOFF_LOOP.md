# Handoff: Improvement Loop (resume here)

Read this first, then `AGENTS.md`, `benchmarks/README.md` and `docs/IMPROVEMENT_LOOP.md`
(the running memory: decisions, progress log, lessons).

## State at handoff (2026-12-11)

- `main` = `14a4bf4`, **pushed to origin** (no local-only work).
- 52 loop iterations recorded by the end of the session; every merged wave passed
  `./scripts/run-regression.sh` AND `./scripts/bench-corpus.sh` before merging.
- Live scores: NowInAndroid **87.83**, synth250 **100.00**, every corpus repo improved in the
  last measurement (metro 86.01, arrow 84.91, coil 94.75, circuit 85.47, ddg 88.59, ...).
  The stored baselines are slightly behind (NIA 87.71) because the last monotone re-record was
  aborted: nothing is broken (the ratchet passes on the old baselines), the recent gains are
  just not locked in. Re-record when you want them locked.
- Open issues: **#250** (tracking) only. Queue drained.
- Startup: NIA cold ~1.5 s, warm ~0.16-0.18 s (warm was ~253 ms before this session's work).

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
  `WORKSPACE_CACHE_VERSION` (now 42), `CACHE_FORMAT_VERSION` (now 30),
  `ANDROID_RES_CACHE_VERSION` (now 5).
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

## Suggested next wave

Queue is empty: run a fresh 4-area sweep (e.g. metadata round 2, stdlib round 2, android-res
round 3, references round 3), triage, and continue. Optionally re-record baselines first to
lock in the recent gains.

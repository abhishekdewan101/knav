# Handoff: benchmark rework + issue sweep (2026-12-10)

You are taking over a task in `/Users/adewan/Documents/workspace/knav`, a pure-Rust,
zero-JVM Kotlin/Android LSP. Read this whole document before acting. Then read
`AGENTS.md`, `benchmarks/README.md`, and `docs/BENCHMARK_REWORK_PLAN.md`.

Git: branch `main`, clean working tree. The benchmark rework is **committed and
validated**: `./scripts/run-regression.sh` and `./scripts/bench-corpus.sh` both pass (12/12
corpus repos). `git log --oneline` shows the `bench:` commits on top of `79ee8cf`. The
handoff document itself may be one commit newer than the benchmark commit.

## Mission

1. Run the staggered 20-agent issue sweep (section 5) - **4 agents per wave, wait for each
   wave to finish before the next.** Never launch 20 at once: the user was rate-limited and
   explicitly asked for staggering.
2. Re-audit GitHub issues afterwards (section 7).
3. Fix the final issue set on a new branch `improvements-v3`, again spread across staggered
   subagents, one branch per subagent, merging into `improvements-v3` (section 6).
4. Run a 10-subagent adversarial review of `improvements-v3` and fix confirmed findings
   before merging to `main` (section 6).
5. Run the full regression gate and report (section 8).

Section 4 lists the validation commands; they already pass on main, re-run them only if you
change the benchmark.

## 1. What the benchmark now is (already implemented)

`knav bench` reports four scored resolution buckets plus a summary score, completion
quality, correctness invariants, and perf latencies.

- Buckets: `types` (TypeRef/SupertypeRef/AnnotationRef), `calls` (Call), `members`
  (MemberCall/MemberAccess/CallableRef), `named_args` (NamedArg). `refs` and `imports` are
  reported but not scored. Occurrences resolving to locals/type params are excluded from
  bucket rates.
- `KNAV Score` = equal-weight mean of the four bucket rates. `Bottleneck` = their minimum.
  The score is display-only; each bucket is gated individually.
- Legacy `resolution_pct` is unchanged (micro-average over all occurrences) and is still
  what the old gate keys enforce.
- Sampling: SplitMix64, `--seed` (default 0), uniform over eligible occurrences, recorded as
  `sample_fingerprint` / `completion_fingerprint` / `correctness_fingerprint`.
- Completion is sampled over all eligible occurrences whether or not they resolve (an
  unresolved occurrence is a miss), and reports top1/top5/any/MRR.
- Invariants (hard gate, named IDs, recorded as pass counts):
  `I1_strict_definition_roundtrip`, `I2_reference_completeness`, `I3_rename_contract`,
  `I4_negative_control`, `I5_utf16_position_roundtrip`.
- `knav bench ... --ratchet <baseline.json>` fails on any regression (bucket -0.25pp,
  score -0.25, completion top1/top5 -2pp, MRR -0.02, legacy -0.25pp, or losing one invariant
  pass). `--update` records a new baseline and is monotone (refuses to lower without
  `--force`). `--targets <targets.json>` prints the gap table and the next target.
  `--perf-ratchet` optionally includes noisy perf comparisons. Baselines carry a machine
  fingerprint and refuse cross-machine comparison unless `--allow-machine-mismatch`.
- `benchmarks/targets.json` is the target ladder. `benchmarks/baseline/<repo>.json` holds
  recorded baselines for all 12 corpus repos + synth250.

## 2. Files changed in that commit

```
 M AGENTS.md                              # benchmark/ratchet workflow section
 M Cargo.lock                             # tempfile dev-dep for knav-cli
 M README.md                              # corpus table regenerated from baselines
 M benchmarks/*_gate.json, corpus/*.json   # new bucket/top1/MRR floors, corrected top5 floors
 M crates/knav-cli/Cargo.toml              # [dev-dependencies] tempfile
 M crates/knav-cli/src/bench.rs            # the whole new benchmark (buckets, sampling,
                                          #   invariants, ratchet, targets, tests)
 M crates/knav-cli/src/main.rs             # CLI flags + human-readable output
 M crates/knav-cli/src/synth.rs            # Compose stubs, anchor-based ground truth, 13 cases
 M scripts/bench-corpus.sh                # corpus pinning + conditional ratchet
 M scripts/run-regression.sh              # ratchet stages for nowinandroid + synth250
?? benchmarks/README.md
?? benchmarks/baseline/                   # 13 recorded baselines
?? benchmarks/corpus.lock.json           # pinned corpus commits
?? benchmarks/targets.json
?? docs/BENCHMARK_REWORK_PLAN.md
?? scripts/record-baselines.sh
```

## 3. Recorded baselines (KNAV Score / bottleneck)

```
synth250 100.00 types 100 | coil 92.73 members 86.6 | duckduckgo 87.62 calls 75.0
thunderbird 87.52 calls 78.0 | nowinandroid 86.49 members 79.2 | catchup 85.87 members 81.3
circuit 83.58 members 73.8 | okhttp 83.38 calls 68.4 | newpipe 80.09 members 75.0
metro 78.91 types 71.2 | arrow 78.55 members 70.2 | detekt 69.61 types 44.4
sqldelight 69.10 members 65.3
```

Invariant failures already recorded (do not "fix" the benchmark to hide them):
- synth250 I2 27/60: constructor-property references incomplete (e.g. `repo`), and
  `this@Label` references missing.
- synth250 I1 59/60: `helper.badge` (Kotlin property access to Java `getBadge()`) defines
  correctly but is absent from findReferences.
- arrow I2 48/60: `Either` references missing (hit cap reached).
- okhttp I1/I2 58/60, sqldelight I2 56/60, metro I2 58/60, coil I1/I2 59/60.
- #164: arrow references p95 32.5 ms / max 564 ms. The arrow gate ceiling is a 40 ms
  debt ceiling, not a target - do not treat it as acceptable latency.

## 4. Validate before doing anything else

```bash
cd /Users/adewan/Documents/workspace/knav
cargo test --workspace            # must be green with zero warnings
cargo build --release
./target/release/knav bench .bench/nowinandroid --queries 250 \
  --gate benchmarks/nowinandroid_gate.json \
  --ratchet benchmarks/baseline/nowinandroid.json --targets benchmarks/targets.json
./target/release/knav bench .bench/synth250 --queries 250 \
  --gate benchmarks/synth250_gate.json \
  --ratchet benchmarks/baseline/synth250.json --targets benchmarks/targets.json
./target/release/knav verify .bench/nowinandroid benchmarks/nowinandroid_ground_truth.json
./target/release/knav verify .bench/synth250 .bench/synth250/ground_truth.json
```

Both ratchets must print `Ratchet PASSED` and the gap table. If a ratchet fails, treat it as
a real regression: investigate, do not edit the baseline by hand. `--update` only after a
genuine improvement, and never with `--force` unless you document why.

Note: `knav bench` deletes `.knav/cache` on every run (cold measurement), so repeated runs
are slow but deterministic.

## 5. The staggered 20-agent issue sweep

Goal: each agent investigates one sub-area and files 1-4 concrete GitHub issues (or nothing
if it finds nothing solid). `gh` is authenticated as `abhishekdewan101` with `repo` scope.
Repo: `abhishekdewan101/knav`.

**Staggering rules (mandatory):**
- Launch at most **4 agents per wave** in a single message.
- Wait until every agent in the wave has completed (you get completion notifications) before
  launching the next wave.
- Do not retry a failed wave immediately; check for rate-limit errors and back off.
- If agents are already running from a previous attempt, let them finish first and check for
  new issues before relaunching.

**Standard prompt preamble for every sweep agent (paste into each):**

> You are one of several agents sweeping /Users/adewan/Documents/workspace/knav, a pure-Rust
> zero-JVM Kotlin/Android LSP. Goal: find real, concrete capability gaps in YOUR sub-area and
> file high-quality GitHub issues. Other agents share this machine, so be light.
>
> Context: `knav bench` reports four scored buckets (types, calls, members, named_args), a
> KNAV Score, completion top1/top5/MRR, and invariants I1-I5. Baselines are in
> benchmarks/baseline/*.json. Docs: benchmarks/README.md and docs/BENCHMARK_REWORK_PLAN.md.
> Corpus checkouts: .bench/corpus/<repo>, .bench/nowinandroid, .bench/synth250.
>
> Rules:
> - READ-ONLY repo: do not edit files, baselines, or issues.
> - Do NOT run cargo build/test/bench. At most ONE prebuilt `target/release/knav` command.
> - Dedupe first: `gh issue list --state all --limit 200 --search "<keywords>"`. If an
>   existing issue covers it, `gh issue comment N` with new evidence instead of a duplicate.
> - File 1-4 issues max, only with concrete evidence (file:line, expected vs actual, repro).
>   If nothing solid, file nothing and say so.
> - Labels: bug, P0, P1, P2, performance, autocomplete, binary-metadata, lsp, gradle,
>   android, zed, documentation. Add one priority + one area label.
> - Title: `[area] concise specific claim`. Body: ## Symptom / ## Repro / ## Expected /
>   ## Actual / ## Evidence (file:line) / ## Suggested direction.
> - Never file vague issues ("improve X"). Return filed issue numbers+titles and unfiled
>   findings.
>
> YOUR SUB-AREA: <one of the 20 below>

**The 20 sub-areas (wave order matters):**

Wave 1
1. references completeness - confirmed: `this@Label` refs missing (nowinandroid
   SyncUtilities.kt:35), Java accessor property access missing (synth250
   Feature0Screen.kt:19 `helper.badge`), constructor-param refs incomplete (synth I2 27/60).
   Trace `crates/knav-resolve/src/references.rs`. Dedupe #108 #109 #115-119 #143 #147.
2. member/extension dispatch (members bucket) - worst on arrow 70.2, sqldelight 65.3,
   circuit 73.8, newpipe 75.0, nowinandroid 79.2. Trace `resolve_extension_by_name`,
   `lookup_member_in_*`, `enclosing_binary_dispatch_scopes`, `infer_root_segment_type`.
   Dedupe #22 #57 #104 #105 #106 #161.
3. type-reference resolution (types bucket) - worst on detekt 44.4, metro 71.2,
   sqldelight 68.2. Read `top_unresolved` in the baseline JSONs, trace
   `resolve_type_target_with_mode` and `TypeExpr` substitution. Dedupe #51 #59 #113 #131 #162.
4. call/overload selection (calls bucket) - worst on okhttp 68.4, duckduckgo 75.0,
   circuit 75.5, sqldelight 72.9. Trace `pick_best_decl`, `resolve_qualified`,
   `resolve_unqualified_expr`, `arg_count`. Dedupe #88 #128 #130 #149 #150 #151.

Wave 2
5. completion ranking (top1/MRR) - top1 32.8 arrow, 48.8 metro, 49.8 catchup, 51.8 newpipe
   while top5 is much higher. Trace `CandidateCollector`/`sort_priority` in
   `crates/knav-resolve/src/completion.rs`. Dedupe #155 #156 #94-97.
6. completion coverage/cursor context - `any` 77.2 circuit, 73.8 arrow. Trace
   `classify_cursor_context`, `complete_member`, `complete_named_args`, expected-type
   inference, string-literal receivers, smart casts, override stubs. Dedupe #26-28 #94-98 #137.
7. rename safety/coverage - read AGENTS.md 3.2 and `can_rename_at`/`plan_rename`/
   `check_param_overload_collision`/`collect_override_family`. Dedupe #103 #107 #108 #109
   #112 #117 #148.
8. named arguments - `named_args` bucket (nowinandroid 90.8, arrow 84.5; synth has zero,
   a fixture coverage hole). Trace `resolve_named_arg_target`. Dedupe #19 #28 #129.

Wave 3
9. Kotlin @Metadata decoding - `crates/knav-binary/src/kotlin_meta.rs`, AGENTS.md section 4
   proto field numbers. Dedupe #9 #128 #130 #132 #133 #162. Any schema change requires
   bumping `CACHE_FORMAT_VERSION` (report it, do not change it).
10. stdlib builtins/facades - synthetic `<kotlin-builtins>` stubs, facade lookup, default
    imports. Dedupe #47 #54 #88 #130 #150 #151 #159.
11. binary dependency discovery/seeding - `crates/knav-project/src/sdk.rs` and
    `crates/knav-binary`. Dedupe #144 #145 #146 #150 #151 #159 #162. Cross-check
    `top_unresolved` against `~/.gradle/caches`.
12. Gradle KTS indexing/DSL - `.kts` files are never indexed (#135), no semantic tokens
    (#136), no `libs.*` accessors (#137), Gradle Kotlin DSL jars missing (#158). Find NEW
    distinct gaps: plugin block aliases, settings accessors, convention plugins, buildSrc.

Wave 4
13. workspace discovery/source sets - compare baseline module/file counts with what each repo
    declares. Dedupe #8 #45 #99 #100.
14. Android resources - `crates/knav-android` + R/BuildConfig/ViewBinding synthesis in
    `knav-index`. Dedupe #43 #147 #148 #152 #153 #154 #160.
15. Java interop - `crates/knav-syntax/src/java.rs` and Java paths in resolve. Dedupe #102
    #163; `helper.badge` references is a confirmed new lead.
16. KMP expect/actual + typealias - `expand_typealias`, KMP unification. Dedupe #59 #117
    #118 #162.

Wave 5
17. incremental indexing, overlays, cache correctness - `update_file`/`remove_file`/
    `rebuild_tables`/disk cache + `open_docs` overlay paths. Dedupe #73 #138 #139.
18. performance/memory - use the p50/p95/RSS numbers in the baselines, then hot paths in
    index/references/completion/resolve/binary. Dedupe #24 #25 #125 #126 #127 #142 #143.
19. hover / inlay hints / signature help - `hover.rs`, `signature_help.rs`. Dedupe #75-79
    #85 #87 #90-93.
20. semantic tokens / code actions - `semantic_tokens.rs`, `code_actions.rs`. Dedupe #30
    #31 #80-84 #86 #89 #136.

Optional: the new invariants already found concrete defects - consider filing those first
(they are listed in section 3) so they are not lost.

## 6. Fix phase: `improvements-v3` + adversarial review

Only start after the sweep is done and the final issue set is filed.

### 6.1 Branch setup

```bash
cd /Users/adewan/Documents/workspace/knav
git checkout main && git pull --ff-only
git checkout -b improvements-v3
```

`main` must contain the benchmark commit (section 2). All fix work lands on
`improvements-v3`; `main` is untouched until the review gate passes.

### 6.2 Staggered fix subagents (one branch each)

Pick the highest-value final issues and assign **one issue (or one tight cluster) per
subagent**. Stagger again: **at most 4 fix subagents per wave**, wait for the wave to merge
before the next. Each subagent gets its own branch off the latest `improvements-v3`:

- Branch name: `fix/v3-<issue-number>-<short-slug>` (e.g. `fix/v3-163-file-facade`).
- Work in a git worktree (`isolation: "worktree"` when launching, or `git worktree add`)
  so parallel agents never touch the same files.
- Reproduce the issue first (failing test or a concrete command), then fix it, then add a
  targeted regression test. Follow AGENTS.md invariants; never weaken rename/reference
  safety to make a test pass.
- Run the targeted tests (`cargo test -p <crate> <filter>`) plus `cargo test --workspace`
  for the crate(s) touched. Zero warnings.
- Commit with `fix(<area>): ... (#N)`.
- Merge into `improvements-v3` with `git rebase improvements-v3` then
  `git checkout improvements-v3 && git merge --ff-only <branch>`. The orchestrator
  serializes merges; on conflict, rebase the fix branch on the new `improvements-v3` and
  resolve in favour of both changes (never drop a regression test).
- If an issue turns out to be invalid or already fixed, do not force a change: comment on
  the issue with evidence and close it.
- Every merge must keep `cargo test --workspace` green on `improvements-v3`.

After each wave: `cargo test --workspace` on `improvements-v3`, then launch the next wave.

### 6.3 10-subagent adversarial review of `improvements-v3`

Once all fixes are merged, launch **10 review subagents in one wave** (this is the one place
concurrency is intentional, but still back off if rate-limited), each with a distinct lens,
all read-only against the `improvements-v3` diff vs `main`:

1. Correctness/regressions in resolution logic.
2. Rename/reference safety (AGENTS.md 3.2) - no new overlapping or cross-type edits.
3. Index/cache lifecycle, `WORKSPACE_CACHE_VERSION` / `CACHE_FORMAT_VERSION` bumps.
4. UTF-8/UTF-16 and non-ASCII position handling.
5. Concurrency/incremental edits, overlays, didChange ordering.
6. Performance/memory regressions (use the p50/p95/RSS baselines).
7. Benchmark integrity - did any fix game a metric, weaken a gate, or edit a baseline?
8. Test quality - are the new tests actually failing before the fix?
9. Binary/@Metadata decoding correctness.
10. API/LSP protocol compliance + docs/AGENTS.md drift.

Each reviewer returns findings with severity, file:line, and a concrete repro. Do not let
reviewers edit code. Triage their findings into: confirmed (fix in another staggered wave),
false positive (record why), or follow-up issue.

### 6.4 Merge gate

Only merge `improvements-v3` to `main` when:
- every confirmed review finding is fixed or explicitly deferred with an issue,
- `./scripts/run-regression.sh` passes on `improvements-v3`,
- `./scripts/bench-corpus.sh` passes (gate + ratchet) on `improvements-v3`,
- the KNAV Score on nowinandroid and synth250 is >= the baseline (ratchet PASS),
- no baseline or gate floor was lowered (diff the `benchmarks/` directory against `main`).

Merge with `git checkout main && git merge --no-ff improvements-v3`, then re-run the
regression gate on `main`.

## 7. Re-audit issues afterwards

- `gh issue list --state open --limit 200`; close issues that no longer fit the code, are
  duplicates, or were fixed by this work, each with a one-line evidence comment.
- Do not close an issue just to make a number look better. If an issue is half-fixed, keep it
  open and update its body/comment.
- Three were already closed in this session: #140 (synth fixture), #141 (member/call buckets),
  #157 (completion top1/MRR gating).

## 8. Final verification and report

```bash
cargo test --workspace
cargo build --release
./scripts/run-regression.sh          # 5 stages: tests, release build, NIA verify+gate+ratchet,
                                     # synth generation, synth verify+gate+ratchet
./scripts/bench-corpus.sh            # all 12 corpus repos: pin + gate + ratchet
```

Run these on `improvements-v3` before the merge and again on `main` after it. Then report:
what changed, the new baselines, which issues were filed/closed, the adversarial-review
findings and their disposition, and what is still red (with evidence).

## 9. Hard rules / gotchas

- Never lower a baseline or a gate floor to make a check pass. `--force` needs a written
  reason in the commit message.
- Never edit `benchmarks/baseline/*.json` by hand.
- Ground truth and baselines are only valid for the pinned commits in
  `benchmarks/corpus.lock.json`.
- Cache version bumps: `WORKSPACE_CACHE_VERSION` (knav-index) and `CACHE_FORMAT_VERSION`
  (knav-binary) are mandatory if any serialized struct or extractor output changes.
- macOS ARM64: never overwrite an already-executed binary with `cp`; `rm -f` first.
- `knav bench` deletes `.knav/cache`, so each run is a full cold index.
- If a check is flaky, fix the measurement (more samples, median of runs) - not the threshold.
- Stagger every subagent launch: max 4 per wave (the 10-reviewer wave is the only exception),
  and back off on rate limits instead of retrying immediately.
- Never merge `improvements-v3` into `main` before the 10-subagent adversarial review gate
  (section 6.4) and a green `run-regression.sh` + `bench-corpus.sh` on the branch.
- One subagent per branch. Never let two fix subagents share a worktree or branch.

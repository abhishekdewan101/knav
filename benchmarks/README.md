# Benchmark & Ratchet

This directory is the project's memory of how good `knav` is. The benchmark is not just a
pass/fail gate: every run is compared against a recorded baseline and the gap to a target
ladder is printed. The ratchet only moves up.

## What is measured

`knav bench <root> --queries 250` reports four independent dimensions.

### 1. Resolution buckets (`knav stats` shows the same data)

Every non-`DeclName` occurrence is classified into a bucket and resolved in **Lenient**
mode (the same mode as go-to-definition):

| Bucket | Occurrence kinds | In the score? |
| --- | --- | --- |
| `types` | TypeRef, SupertypeRef, AnnotationRef | yes |
| `calls` | Call | yes |
| `members` | MemberCall, MemberAccess, CallableRef | yes |
| `named_args` | NamedArg | yes |
| `refs` | SimpleRef and everything else | reported only |
| `imports` | ImportRef | reported only |

Occurrences that resolve to a local variable or type parameter are excluded from bucket
rates entirely: they are trivially resolved and would drown out the hard cases.

### Dependency availability (reported, never scored)

A bucket miss can mean two very different things: the resolver failed, or the symbol's
dependency is simply not indexed for this workspace (its jar is not in the local Gradle
cache). The report separates them: `dependency_unavailable` (per bucket, plus the most
frequent absent import owners) counts unresolved occurrences whose explicit import owner
is absent from **both** the workspace index and the `BinaryIndex`. An occurrence whose
owner is indexed is never counted there - it stays a plain unresolved miss. The bucket
rates and the KNAV Score are unchanged by this diagnostic; it only explains them.

```
Deps:      unavailable (reported only, not scored): types=7250, calls=2998, ...
           | top: org.junit.jupiter.api 7073, org.assertj.core.api.Assertions 2859, ...
```

This field is stored in the baseline report, so a low bucket with high dependency gaps
is not misread as a resolver defect. It is not gated and never adjusts a bucket rate.

The legacy `resolution_pct` (micro-average over every occurrence, including imports and
locals) is still reported and gated by the old gate files. It is kept unchanged for
compatibility; it is *not* the number to optimize.

### 2. KNAV Score

```
KNAV Score = mean(types%, calls%, members%, named_args%)   # equal weight
Bottleneck = min(types%, calls%, members%, named_args%)
```

The score is a summary, not a gate. Every bucket is gated separately, and the bottleneck
names the next hole. Empty buckets are excluded from the mean (and listed in
`contributing_buckets`), so a fixture with no named arguments does not get a free 0 or a
free 100.

### 3. Completion

Completion is measured on a uniform sample of eligible occurrences **whether or not they
resolve**. The expected label is the occurrence name itself (or `name =` for named
arguments); an unresolved occurrence is a miss, not a skipped query. An earlier version
only sampled occurrences that already resolved, which scored the resolver on an easier
population exactly where it was weakest.

Reported: `top1`, `top5`, `any`, `MRR` and p50/p95 latency. `top1`, `top5` and `MRR` are
gated (`min_completion_top1_pct`, `min_completion_mrr`).

### 4. Correctness invariants

Named, deterministic checks (Strict resolution) over a sampled set of declarations:

| ID | Meaning |
| --- | --- |
| `I1_strict_definition_roundtrip` | Strict(occ)=D implies definition(occ) lands on a declaration of D's override family and occ is in `find_references(D)`. Lenient/Strict divergence is reported, never failed. |
| `I2_reference_completeness` | Independent oracle: raw-text word-boundary hits of the name in candidate files that Strict-resolve into D's family must all be in `find_references(D)`. |
| `I3_rename_contract` | Every `plan_rename` edit is inside `find_references(D)`; every uncovered reference is explainable (external file, import alias, accessor, overlap); edit old/new text is consistent. |
| `I4_negative_control` | An unresolved occurrence must never appear in a sampled declaration's references. |
| `I5_utf16_position_roundtrip` | UTF-8 byte columns convert to UTF-16 and back on non-ASCII files. |

Invariants are a hard gate, not part of the score. Per-ID pass counts are recorded in the
baseline and the ratchet forbids losing a pass. Hit caps and other limits are written into
the `notes` field, never silently dropped.

## The ratchet (forcing function)

```bash
# First time / after a deliberate improvement:
knav bench .bench/nowinandroid --queries 250 \
  --ratchet benchmarks/baseline/nowinandroid.json --update

# Check (what run-regression.sh and bench-corpus.sh do):
knav bench .bench/nowinandroid --queries 250 \
  --ratchet benchmarks/baseline/nowinandroid.json \
  --targets benchmarks/targets.json
```

`--ratchet` fails when any of these regress beyond tolerance:

| Metric | Tolerance |
| --- | --- |
| KNAV Score | 0.25 |
| each scored bucket | 0.25 pp |
| completion top1 / top5 / any | 2.0 pp |
| completion MRR | 0.02 |
| legacy resolution | 0.25 pp |
| invariant failures | 0 (a single new failure fails; pass counts are not compared because the check total moves with resolution) |
| invariant coverage | at most a 4x shrink (a total that collapses toward zero fails even with zero failures) |

`--update` is monotone: it refuses to lower a number unless `--force` is passed, so the
baseline can only ratchet upward. The guard applies to performance metrics too, and to a
re-record with a new sample fingerprint: changing the sample set is not a license to
ratchet down. It also refuses to compare or update across machines
(`--allow-machine-mismatch` overrides) and refuses to compare against a baseline recorded
with a different sample set (the sample fingerprint changed: re-record).

On a successful check the gap table is printed:

```
KNAV Score 86.49 (baseline 86.49, target 92.00)   bottleneck: members 79.22 (target 90.00)
  types        89.48 (+0.00, target 93.00)
  ...
Next target: members (79.22 -> 90.00)
```

`benchmarks/targets.json` holds the target ladder. `scripts/record-baselines.sh` refreshes
baselines; `scripts/bench-corpus.sh` checks the whole corpus.

## Reproducibility

- Sampling is a seeded SplitMix64 uniform sample (`--seed`, default 0). The report records a
  `sample_fingerprint` for the accuracy, completion and correctness samples.
- Corpus repositories are pinned to commits in `corpus.lock.json`. Ground-truth positions
  and baselines are only valid for those revisions.
- Binary dependencies come from the local Gradle cache
  (`GRADLE_USER_HOME/caches/modules-2/files-2.1`); the corpus script never runs Gradle, so a
  machine with fewer cached jars resolves fewer symbols. Check `dependency_unavailable` in
  the report before reading a low bucket as a resolver regression, and do not compare
  buckets across machines with different caches.
- Latency numbers are machine-specific. The blocking ratchet compares accuracy and
  correctness only; performance regressions are enforced by the absolute gate files and by
  `--perf-ratchet` (enabled in `scripts/run-regression.sh`), which also guards `--update`.
- `scripts/warm-corpus-deps.py` fills a cache without running Gradle: it asks
  `knav stats --json` which declared/transitive coordinates are missing and downloads their
  POMs, `.module` metadata and artifacts from Google Maven / Maven Central into
  `.bench/maven-cache` (Gradle's `modules-2/files-2.1` layout, SHA-1 directories). Point
  `GRADLE_USER_HOME` at that directory when benchmarking:
  `GRADLE_USER_HOME=.bench/maven-cache ./scripts/bench-corpus.sh coil`. Nothing in the
  project's build scripts is executed, so this is safe for untrusted corpus checkouts.
- Ground-truth cases may use a byte `anchor` (text + occurrence + offset) instead of
  line/column, so unrelated upstream edits do not silently move an assertion.

## Files

```
benchmarks/
  nowinandroid_gate.json      absolute perf/accuracy ceilings
  synth250_gate.json
  corpus/<repo>_gate.json
  nowinandroid_ground_truth.json
  corpus.lock.json            pinned revisions
  targets.json                target ladder
  baseline/<repo>.json        recorded ratchet baselines
```

## Known limits

- Resolution counts a target as found, not necessarily correct. Correctness comes from the
  invariants and ground-truth suites.
- The I2 oracle only scans candidate files that the inverted index already associates with
  the name (plus files of returned references); it validates resolution/family/visibility,
  not index completeness. Scans are capped at 50 files / 500 hits per sample and note when
  truncated.
- There is no blind adjudication of inherently unresolvable occurrences (generated code,
  unindexed jars). Top unresolved names are reported so a human can decide.
- Perf percentiles are gated with `n >= 200` samples; smaller sets gate p50.

# Benchmark Rework Plan (v2, reviewed)

Status: final design after five adversarial reviews (metrics, invariants, perf, repo fit,
external practice). Executing.
Owner: pi agent session, 2026-12-10. Git state: 79ee8cf.

## 1. Measured baseline (79ee8cf, release binary)

`./target/release/knav bench <root> --queries 250`:

| Root | Legacy accuracy | types | calls | members | comp top1 | comp top5 | cold / warm | RSS |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `.bench/nowinandroid` | 86.73% (23780/27417) | 89.6% | 86.9% | 79.2% | 67.5% | 93.3% | 1181.6 / 221.1 ms | 191.3 MB |
| `.bench/synth250` | 98.49% (12999/13198) | 100% | **20.1%** | 100% | 41.7% | 100.0% | 433.6 / 160.5 ms | 125.4 MB |

Ground truth: NowInAndroid 9/9, synth250 7/7.
Top unresolved on NowInAndroid: `onNodeWithText` 91, `setContent` 65, `NavKey` 52,
`SingletonComponent` 44, `createAndroidComposeRule` 44. On synth250: `stringResource` 199
(the fixture bug, issue #140).

The legacy headline is a coverage rate, micro-averaged over every occurrence; synth250 shows
98.49% while two thirds of call sites are unresolved. That is the number this rework replaces.

## 2. Review outcomes (what changed from v1)

Accepted:
- **Do not gate on a hand-weighted composite.** Weights are unvalidated and Goodhartable
  (HELM precedent). Gate on orthogonal per-bucket floors; show a summary number for humans.
- **Never condition accuracy on resolution.** Sampling only occurrences that already resolve
  scores the tool on an easier population exactly where it is weakest.
- **Round-trip is not correctness.** Definition (Lenient) and references (Strict) use
  different modes, and references accept the whole override family. Pin the sample to
  Strict, compare family-relative, and add an independent completeness oracle.
- **Reference precision as written is tautological** (it re-runs the same filter). Replace
  with an independent text-scan oracle.
- **Rename invariant must allowlist deliberate drops** (external files, import aliases,
  JvmName accessors, overlap-dropped edits), otherwise it is red on day one.
- **`ru_maxrss` is a process-lifetime peak**, dominated by the cold index; normalize units
  per OS (macOS bytes, Linux KiB) and report it separately from warm resident RSS.
- **Sampling positions are wrong on non-ASCII files**: `TextSpan.start_col` is a UTF-8 byte
  column but is passed as an LSP UTF-16 `Position`. Fix before using samples in invariants.
- **Do not change the meaning of `resolution_pct` under the existing gates.** Keep it
  byte-for-byte as a legacy field; add buckets alongside. Retire it only when the ratchet
  replaces `--gate`.
- **Ratchet tolerances must respect noise.** Bucket rates use the full occurrence
  population (tight); completion uses ~400 samples; invariants are deterministic counts.
- **Perf must not be mixed into the blocking accuracy ratchet.** Separate concerns.

Rejected / adjusted:
- A single cross-repo absolute score is not meaningful. Per-repo ratchets; corpus aggregate
  is a paired delta vs baseline, never presented as absolute capability.
- Pinning corpus clones to commits is added (ground truth line drift otherwise).

## 3. Metric design (final)

### 3.1 Buckets

Every non-`DeclName` occurrence is classified once:

| Bucket | Kinds | Gated |
| --- | --- | --- |
| `types` | TypeRef, SupertypeRef, AnnotationRef | yes |
| `calls` | Call | yes |
| `members` | MemberCall, MemberAccess, CallableRef | yes |
| `named_args` | NamedArg | yes |
| `refs` | SimpleRef and every other kind | reported |
| `imports` | ImportRef | excluded from score |
| locals (target class) | LocalVar / TypeParam targets | excluded from score |

Each bucket records `{total, resolved, pct}`. Bucket rates come from the full population,
not a sample. Resolution mode for buckets stays **Lenient** (matches `handle_definition`);
invariants use **Strict**. This is documented in the report.

### 3.2 Headline number

```
KNAV Score   = mean(types%, calls%, members%, named_args%)   # equal-weight capability index
Bottleneck   = min(types%, calls%, members%, named_args%)
```

No arbitrary cross-dimension weights. The score is display-only; **every bucket is gated
individually**, and the bottleneck names the next hole. Completion and correctness are
separate gated dimensions. Weights/semantics carry `score_version: 1`.

### 3.3 Sampling

- SplitMix64, `--seed 0`, uniform over all eligible occurrences (occurrence-weighted, the
  population the headline describes), files visited in sorted path order.
- Samples are recorded as IDs `(relative path, line, utf16 col, kind, name)`; the report
  stores a `sample_fingerprint` (FNV-1a over the sorted IDs) for each of the completion and
  correctness samples.
- Ratchet refuses to compare when the fingerprint differs ("baseline stale, re-record").
- Completion: eligible occurrences of MemberAccess/MemberCall/NamedArg/AnnotationRef/Call/
  TypeRef/SimpleRef with ASCII name length >= 2, **regardless of whether they resolve**.
  Expected label = `name` (or `name =` for NamedArg). An unresolved occurrence is simply a
  miss. Budget min(queries * 2, 400).
- Correctness: uniform sample of occurrences whose **Strict** target is a `WorkspaceDecl`,
  capped at 60.

### 3.4 Invariants (hard gate, named IDs, deterministic)

- `I1_strict_definition_roundtrip`: for Strict(occ) = D, `definition(occ)` must be inside
  `family(D)` and `occ` must appear in `find_references_for_decl(D, false)`.
  Lenient/Strict divergence is reported, never failed.
- `I2_reference_completeness`: independent oracle. Scan the target's file text for
  word-boundary occurrences of the target name and import-alias names; Strict-resolve each;
  every hit resolving into `family(D)` must be in `find_references_for_decl(D, true)`.
- `I3_rename_contract`: for renameable samples, every edit span must be inside
  `find_references_for_decl(D, true)`; every uncovered reference must be classified into
  `{import alias, external file, JvmName accessor, overlap-dropped}`; any unclassified drop
  fails. Each edit's old text must equal the old name/accessor text and `new_text` must
  encode the new name. Rename from a reference site must produce the same edit set as from
  the declaration.
- `I4_negative_control`: an unresolved sampled occurrence must not appear in any sampled
  `D`'s references.
- `I5_utf16_range`: every returned LSP location, decoded with a standalone UTF-16 encoder,
  must equal the raw occurrence span it came from.
- Invariants are not part of the score. Per-ID pass counts are recorded; the ratchet forbids
  losing a pass. A quarantine allowlist may only shrink.

### 3.5 Performance

- `rss_mb`: warm resident RSS measured **immediately after the warm index**, before any
  mutating phase (today it is taken at the end).
- Peak RSS was descoped: `ru_maxrss` is a process-lifetime high-water mark dominated by the
  cold index (the warm number would be unmeasurable), and it needs a `libc` dependency.
  The honest warm-resident RSS, measured right after the warm index, is what is gated.
- One discarded warmup pass over the query set before timing.
- p95 is gated only for sets with n >= 200 (definition, references raised to 200); smaller
  sets gate p50. All percentiles are still reported.
- Cold/warm and latency ratchet: **not** in the blocking accuracy ratchet; the existing
  absolute gate files keep enforcing perf. A separate `--perf-ratchet` reports deltas.
- Baselines record a machine fingerprint (arch, OS, CPU brand, rustc, profile); a mismatch
  refuses comparison unless `--allow-machine-mismatch`.

## 4. Baseline, ratchet and target ladder (the forcing function)

`benchmarks/baseline/<repo>.json` records the full report plus `score_version`, bucket
rates, per-invariant pass counts, sample fingerprints, machine fingerprint and date.
`benchmarks/targets.json` holds per-repo targets.

```
knav bench <root> --queries 250 --ratchet benchmarks/baseline/<repo>.json
knav bench <root> --queries 250 --ratchet benchmarks/baseline/<repo>.json --update
```

Fails when any gated metric drops below baseline: bucket -0.25pp, score -0.25, completion
top1/top5/MRR -2.0pp, an invariant loses a pass, legacy accuracy -0.25pp. `--update` is
monotone: it refuses to lower a value without `--force`, so the ratchet never regresses.

On every run it prints the gap table:

```
KNAV Score 74.20 (baseline 74.20, target 80.00)   bottleneck: members 72.00 (target 85)
  types 88.10 (+0.00, target 92)  calls 81.40 (+0.00, target 90)
  members 72.00 (+0.00, target 85)  named_args 55.30 (+0.00, target 70)
  completion top1 67.5 (target 75)  top5 93.3  MRR 0.79
  invariants I1 58/60  I2 51/60  I3 40/60  I4 60/60  I5 60/60
Next target: members (72.00 -> 85.00)
```

`scripts/ratchet.sh [--update] [repo...]` runs all repos. `scripts/run-regression.sh` runs
the ratchet for NowInAndroid and synth250 after the existing gate.

## 5. Work items

| ID | Work | Files |
| --- | --- | --- |
| B0 | Synth fixture: local `stringResource` stub (#140), regenerate; anchor-based ground truth | `crates/knav-cli/src/synth.rs` |
| B1 | Buckets, seeded uniform sampling, UTF-16 sample positions, completion on all eligible occurrences + MRR, hover presence, warm RSS ordering, peak RSS | `crates/knav-cli/src/bench.rs` |
| B2 | Gate schema v2: new fields optional/defaulted; legacy `resolution_pct` untouched | `bench.rs`, `benchmarks/**` |
| B3 | Invariants I1-I5 with named IDs | `bench.rs` |
| B4 | `--ratchet` / `--update` / `--perf-ratchet` / machine fingerprint; baselines; targets | `bench.rs`, `main.rs`, `scripts/` |
| B5 | Expand ground truth, NowInAndroid and synth250, anchored not line-based | `benchmarks/*.json`, `synth.rs` |
| B6 | Pin corpus clones to commits | `benchmarks/corpus.lock.json`, `scripts/bench-corpus.sh` |
| B7 | Docs: `benchmarks/README.md`, `AGENTS.md`, `README.md` | docs |
| B8 | Unit tests: score determinism, sampling stability, ratchet rejection, gate back-compat, invariants | `bench.rs`, `synth.rs` |
| B9 | Run full corpus + synth, record baselines | `.bench/`, `benchmarks/baseline/` |
| B10 | Audit GitHub issues against the new benchmark; close stale; 20-agent sweep files new ones | GitHub |

## 6. Risks

- Legacy gates must keep passing: new fields are additive, `resolution_pct` is unchanged.
- Invariants may expose pre-existing defects: record reality as baseline, quarantine with a
  shrinking allowlist, file issues instead of silently passing.
- Perf noise: excluded from the blocking ratchet; absolute gates remain.
- Runtime: rescanning for the oracle is capped; invariants share one cap.

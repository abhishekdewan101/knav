use anyhow::{bail, Context, Result};
use knav_index::{BuildOptions, DeclId, FileId, WorkspaceIndex};
use knav_lsp::{path_to_uri, LspEngine};
use knav_resolve::{
    complete_at, find_references_for_decl, plan_rename, resolve_at_with_mode, resolve_occurrence,
    resolve_occurrence_with_mode, ResolveMode, ResolvedTarget,
};
use knav_syntax::{
    DeclKind, IdentOccurrence, ImportDecl, OccKind, ParsedFileSummary, SourceLanguage, Symbol,
    TextSpan,
};
use lsp_types::*;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

// ---------------------------------------------------------------------------
// Metric types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct BucketStat {
    pub total: usize,
    pub resolved: usize,
    pub pct: f64,
}

impl BucketStat {
    fn finish(&mut self) {
        self.pct = if self.total == 0 {
            0.0
        } else {
            round2((self.resolved as f64 / self.total as f64) * 100.0)
        };
    }
}

/// Fixed bucket order, shared by the parallel accumulation and the score.
pub const BUCKET_NAMES: [&str; 6] = ["types", "calls", "members", "named_args", "refs", "imports"];

/// Scored bucket for an occurrence, or `None` when it is reported but not scored.
///
/// Package qualifier segments of dotted type names (`com`/`probe` in `com.probe.Dog`)
/// stay `TypeRef` so resolution and sampling are byte-for-byte identical, but they are
/// permanent misses by construction and must not drag the `types` bucket down (#234).
fn bucket_index(occ: &IdentOccurrence) -> Option<usize> {
    if occ.qualifier_segment {
        return None;
    }
    match occ.kind {
        OccKind::DeclName => None,
        OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef => Some(0),
        OccKind::Call => Some(1),
        OccKind::MemberCall | OccKind::MemberAccess | OccKind::CallableRef => Some(2),
        OccKind::NamedArg => Some(3),
        OccKind::ImportRef => Some(5),
        OccKind::SimpleRef => Some(4),
    }
}

/// Accuracy sample predicate: every non-declaration occurrence, scored or not.
fn accuracy_sampleable(o: &IdentOccurrence) -> bool {
    o.kind != OccKind::DeclName
}

/// Completion sample predicate: unchanged by scoring, so qualifier segments are sampled too.
fn completion_sampleable(o: &IdentOccurrence) -> bool {
    matches!(
        o.kind,
        OccKind::MemberAccess
            | OccKind::MemberCall
            | OccKind::NamedArg
            | OccKind::AnnotationRef
            | OccKind::Call
            | OccKind::TypeRef
            | OccKind::SimpleRef
    ) && o.name.len() >= 2
        && o.name.is_ascii()
}

/// Largest UTF-8 code point boundary at or before `i`.
fn floor_char_boundary(s: &str, i: usize) -> usize {
    let mut i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Truncate `content` at the cursor a developer actually has while typing, so the completion
/// benchmark can no longer read the ground-truth token that follows it (#491).
///
/// `knav-resolve`'s `identifier_around` and `in_named_arg_name_slot` both scan *forward* from
/// the cursor. With the full buffer they see the rest of the answer (and the `name =`
/// separator), which forces the expected label to rank first: the benchmark was measuring a
/// copy of the answer, not completion. The cursor is `occ.span.start_byte + prefix_len`
/// (byte based, like `TextSpan`); the cut is moved back to a code point boundary so a
/// multi-byte character is never split.
fn truncate_for_typing_completion(
    content: &str,
    occ: &IdentOccurrence,
    prefix_len: usize,
) -> String {
    let start = floor_char_boundary(content, occ.span.start_byte as usize);
    let mut cut = start.saturating_add(prefix_len).min(content.len());
    cut = floor_char_boundary(content, cut);
    if occ.kind == OccKind::NamedArg {
        // The `name =` separator (and the value after it) must not be visible past the
        // cursor either. Cutting at the cursor already drops it for any prefix inside the
        // name; this clamp also holds when the prefix runs past the name into the value.
        let mut i = start;
        while let Some(ch) = content[i..].chars().next() {
            if !(ch.is_alphanumeric() || ch == '_') {
                break;
            }
            i += ch.len_utf8();
        }
        while let Some(ch) = content[i..].chars().next() {
            if !ch.is_whitespace() {
                break;
            }
            i += ch.len_utf8();
        }
        if content[i..].starts_with('=')
            && !matches!(content[i + 1..].chars().next(), Some('=') | Some('>'))
        {
            cut = cut.min(i);
        }
    }
    content[..cut].to_string()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BucketSet {
    pub types: BucketStat,
    pub calls: BucketStat,
    pub members: BucketStat,
    pub named_args: BucketStat,
    pub refs: BucketStat,
    pub imports: BucketStat,
}

impl BucketSet {
    fn from_array(a: &[BucketStat; 6]) -> Self {
        Self {
            types: a[0],
            calls: a[1],
            members: a[2],
            named_args: a[3],
            refs: a[4],
            imports: a[5],
        }
    }

    pub fn get(&self, name: &str) -> Option<f64> {
        Some(match name {
            "types" => self.types.pct,
            "calls" => self.calls.pct,
            "members" => self.members.pct,
            "named_args" => self.named_args.pct,
            "refs" => self.refs.pct,
            "imports" => self.imports.pct,
            _ => return None,
        })
    }

    fn scored(&self) -> Vec<(&'static str, f64, usize)> {
        let all = [
            (BUCKET_NAMES[0], self.types),
            (BUCKET_NAMES[1], self.calls),
            (BUCKET_NAMES[2], self.members),
            (BUCKET_NAMES[3], self.named_args),
        ];
        all.into_iter()
            .map(|(n, s)| (n, s.pct, s.total))
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreSummary {
    pub score_version: u32,
    /// Equal-weight mean of the scored buckets that have at least one occurrence.
    pub knav_score: f64,
    /// Minimum scored bucket rate: the next hole to attack.
    pub bottleneck: f64,
    pub bottleneck_bucket: String,
    pub contributing_buckets: Vec<String>,
}

impl Default for ScoreSummary {
    fn default() -> Self {
        Self {
            score_version: 1,
            knav_score: 0.0,
            bottleneck: 0.0,
            bottleneck_bucket: "none".to_string(),
            contributing_buckets: Vec::new(),
        }
    }
}

fn score_from_buckets(b: &BucketSet) -> ScoreSummary {
    let items: Vec<(&str, f64)> = b
        .scored()
        .into_iter()
        .filter(|(_, _, n)| *n > 0)
        .map(|(n, p, _)| (n, p))
        .collect();
    let score = if items.is_empty() {
        0.0
    } else {
        items.iter().map(|(_, p)| p).sum::<f64>() / items.len() as f64
    };
    let (bb, bp) = items
        .iter()
        .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(n, p)| (n.to_string(), *p))
        .unwrap_or_else(|| ("none".to_string(), 0.0));
    ScoreSummary {
        score_version: 1,
        knav_score: round2(score),
        bottleneck: round2(bp),
        bottleneck_bucket: bb,
        contributing_buckets: items.iter().map(|(n, _)| n.to_string()).collect(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionStats {
    // Legacy, micro-averaged coverage over every non-DeclName occurrence (imports and
    // locals included). Unchanged on purpose: existing gate files enforce it.
    pub total_occurrences: usize,
    pub resolved_total: usize,
    pub resolution_pct: f64,
    pub workspace_hits: usize,
    pub local_hits: usize,
    pub binary_hits: usize,
    pub android_res_hits: usize,
    pub type_refs_total: usize,
    pub type_refs_resolved: usize,
    pub calls_total: usize,
    pub calls_resolved: usize,
    pub member_refs_total: usize,
    pub member_refs_resolved: usize,
    pub top_unresolved: Vec<(String, usize)>,
    // New: per-kind buckets. Rates are Lenient-mode (matches go-to-definition).
    #[serde(default)]
    pub buckets: BucketSet,
    #[serde(default)]
    pub score: Option<ScoreSummary>,
    // Strict-mode mirror of `buckets`/`score` over the full unfiltered population (#492).
    // `buckets`/`score` stay Lenient so existing gate files keep their exact meaning.
    #[serde(default)]
    pub strict_buckets: Option<BucketSet>,
    #[serde(default)]
    pub strict_knav_score: Option<f64>,
    #[serde(default)]
    pub strict_bottleneck: Option<f64>,
    #[serde(default)]
    pub strict_bottleneck_bucket: Option<String>,
    /// Lenient returned a target while Strict returned none: a Lenient-only false positive.
    #[serde(default)]
    pub lenient_only_count: usize,
    /// Both modes returned a target, but a different one: real disagreement (never a hit).
    #[serde(default)]
    pub lenient_strict_target_mismatch: usize,
    /// Environment diagnostic: unresolved occurrences whose explicit import owner is
    /// provably absent from both the workspace and binary indexes. Reported, never scored.
    #[serde(default)]
    pub dependency_unavailable: DependencyGap,
}

/// Unresolved occurrences attributable to a dependency that is not indexed for this
/// workspace (#258): the imported owner package/class is absent from the workspace index
/// *and* the `BinaryIndex`, so no resolver could have found it. Kept out of the scored
/// buckets on purpose - it explains a low bucket, it does not raise it - and never hides
/// a miss whose owner is indexed (those stay plain unresolved).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DependencyGap {
    /// Missing-dependency misses per bucket name (`types`, `calls`, ...).
    pub by_bucket: BTreeMap<String, usize>,
    /// Most frequent absent import owners (`org.junit.jupiter.api`, ...), descending.
    pub top_missing_packages: Vec<(String, usize)>,
}

impl DependencyGap {
    pub fn total(&self) -> usize {
        self.by_bucket.values().sum()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencySummary {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl Default for LatencySummary {
    fn default() -> Self {
        Self {
            count: 0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
        }
    }
}

/// Below this many samples a p95 is effectively the second-largest observation (with
/// n = 20 it is the 19th of 20), so one scheduler hiccup flips it and a genuine tail
/// regression can hide behind a fast outlier. Gates and the perf ratchet compare p50 for
/// smaller sets instead; every percentile is still reported (#541).
pub const MIN_SAMPLES_FOR_P95: usize = 200;

impl LatencySummary {
    /// The percentile a gate should trust for this sample count, as `(label, value)`.
    pub fn gated_percentile(&self) -> (&'static str, f64) {
        if self.count < MIN_SAMPLES_FOR_P95 {
            ("p50", self.p50_ms)
        } else {
            ("p95", self.p95_ms)
        }
    }

    /// Why [`Self::gated_percentile`] fell back to p50, for a gate failure message.
    pub fn sample_note(&self) -> String {
        if self.count < MIN_SAMPLES_FOR_P95 {
            format!(" (n={} < {MIN_SAMPLES_FOR_P95})", self.count)
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompletionStats {
    pub queries: usize,
    pub top1_hits: usize,
    pub top5_hits: usize,
    pub any_hits: usize,
    pub top1_pct: f64,
    pub top5_pct: f64,
    pub any_pct: f64,
    #[serde(default)]
    pub mrr: f64,
    pub latency: LatencySummary,
    #[serde(default)]
    pub sample_misses: Vec<String>,
    /// Exact 1-based rank histogram for the top5: `rank_histogram[i]` counts queries whose
    /// expected label was found at rank `i + 1`.
    #[serde(default)]
    pub rank_histogram: [usize; 5],
    /// Bounded sample of top1 misses that were still in the top5, e.g.
    /// `MemberCall:x (prefix=x, rank=3)`, so the top1-vs-top5 gap is attributable.
    #[serde(default)]
    pub sample_rank_misses: Vec<String>,
    /// `expr.|` trigger mode: member completions re-queried with an empty prefix, counting
    /// how many ranked the expected member first. `zero_prefix_member_queries` is the
    /// denominator (`MemberCall`/`MemberAccess` points). `#[serde(default)]` keeps older
    /// baseline JSON files deserializable.
    #[serde(default)]
    pub zero_prefix_member: usize,
    #[serde(default)]
    pub zero_prefix_member_queries: usize,
    #[serde(default)]
    pub zero_prefix_member_pct: f64,
    /// Bounded sample of `expr.|` misses with the 1-based rank the expected member got
    /// (`0` = absent), so a dot-menu ranking change is attributable (#511).
    #[serde(default)]
    pub sample_zero_prefix_misses: Vec<String>,
}

/// Rank attribution for completion queries.
///
/// `top5_hits - top1_hits` used to be a bare counter: a rank-2..5 hit left no trace, so
/// every baseline had `top5_hits == any_hits` with no evidence for the gap. This keeps an
/// exact 1-based rank histogram plus a bounded sample of the misses that were still
/// inside the top5, which makes a ranking change attributable to specific labels.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionRankStats {
    /// `rank_histogram[i]` = queries whose expected label was found at 1-based rank `i + 1`.
    pub rank_histogram: [usize; 5],
    /// Bounded `Kind:expected (prefix=p, rank=N)` samples for ranks 2..=5.
    pub sample_rank_misses: Vec<String>,
}

impl CompletionRankStats {
    /// Maximum number of rank-miss samples kept; the histogram is always exact.
    pub const MAX_SAMPLES: usize = 15;

    /// Record one query outcome. `pos` is the 0-based index of the expected label in the
    /// completion list, or `None` for a total miss (not a ranking error).
    pub fn record(&mut self, kind: OccKind, expected: &str, prefix: &str, pos: Option<usize>) {
        let Some(pos) = pos.filter(|p| *p < self.rank_histogram.len()) else {
            return;
        };
        self.rank_histogram[pos] += 1;
        if pos > 0 && self.sample_rank_misses.len() < Self::MAX_SAMPLES {
            self.sample_rank_misses.push(format!(
                "{kind:?}:{expected} (prefix={prefix}, rank={})",
                pos + 1
            ));
        }
    }

    /// Queries found at ranks 2..=5: the size of the top1-vs-top5 gap.
    #[cfg(test)]
    pub fn rank_misses(&self) -> usize {
        self.rank_histogram[1..].iter().sum()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvariantStat {
    pub id: String,
    pub passed: usize,
    pub total: usize,
    /// Checks that actually inspected an oracle hit. A check that ran on an empty oracle
    /// (e.g. I2 with no candidate hits) is a vacuous pass: `total` grows, `covered` does not.
    #[serde(default)]
    pub covered: usize,
    #[serde(default)]
    pub failures: Vec<String>,
    #[serde(default)]
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvariantReport {
    pub invariants: Vec<InvariantStat>,
    /// Lenient/Strict disagreement on sampled occurrences (reported, never failed).
    #[serde(default)]
    pub lenient_strict_divergence: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub root: String,
    pub modules: usize,
    pub files: usize,
    pub decls: usize,
    pub binary_classes: usize,
    pub android_resources: usize,
    pub cold_index_ms: f64,
    pub warm_index_ms: f64,
    /// Warm resident RSS, measured right after the warm index and before any query.
    /// `None` when the measurement failed: never a fabricated `0.0`.
    #[serde(default)]
    pub rss_mb: Option<f64>,
    /// Peak resident RSS of the cold index (the OS high-water mark, `getrusage(2)`
    /// `ru_maxrss`, sampled BEFORE the cold index is dropped). The old harness discarded
    /// the cold index and then sampled once, so the peak was never recorded (#493).
    #[serde(default)]
    pub cold_peak_rss_mb: Option<f64>,
    /// The 3-point name for the warm resident measurement also reported as `rss_mb`
    /// (kept for gate/back-compat).
    #[serde(default)]
    pub warm_rss_mb: Option<f64>,
    /// Resident RSS after 200 identifier-mutating `didChange` edits: retired interner slots
    /// and stale table postings accumulate here, which a single warm sample cannot see.
    #[serde(default)]
    pub post_churn_rss_mb: Option<f64>,
    /// `post_churn_rss_mb - warm_rss_mb` (`None` when either sample is unavailable).
    #[serde(default)]
    pub rss_delta_mb: Option<f64>,
    pub resolution: ResolutionStats,
    /// Declared Maven coordinates and where each was satisfied (Gradle cache / mavenLocal).
    /// Reported only: it is never scored and never changes a bucket rate.
    #[serde(default)]
    pub artifact_resolution: knav_project::sdk::ArtifactResolution,
    pub completion: CompletionStats,
    pub definition: LatencySummary,
    pub references: LatencySummary,
    pub hover: LatencySummary,
    pub workspace_symbol: LatencySummary,
    pub document_symbol: LatencySummary,
    /// Kept under the old name for baseline compatibility: the body-edit summary
    /// (`incremental_body_edit`, driven through `LspEngine::handle_did_change`).
    pub incremental_edit: LatencySummary,
    /// Declaration-renaming `didChange` (decl + one use), which mutates `decls`/`occurrences`
    /// and therefore the posting tables and the completion index (#493).
    #[serde(default)]
    pub incremental_decl_edit: LatencySummary,
    /// `textDocument/semanticTokens/full`, fired on every keystroke by editors.
    #[serde(default)]
    pub semantic_tokens: LatencySummary,
    #[serde(default)]
    pub inlay_hint: LatencySummary,
    #[serde(default)]
    pub code_action: LatencySummary,
    #[serde(default)]
    pub signature_help: LatencySummary,
    /// `prepareRename` + `rename` for one request (they are never timed apart).
    #[serde(default)]
    pub rename: LatencySummary,
    #[serde(default)]
    pub invariants: InvariantReport,
    #[serde(default)]
    pub seed: u64,
    #[serde(default)]
    pub sample_fingerprint: String,
    #[serde(default)]
    pub completion_fingerprint: String,
    #[serde(default)]
    pub correctness_fingerprint: String,
    /// Concrete completion anchors selected by bottom-k identity hashing (#492). Empty in
    /// old baselines: those keep ratcheting under the fingerprint rules.
    #[serde(default)]
    pub completion_anchors: Vec<SampleId>,
    #[serde(default)]
    pub correctness_anchors: Vec<SampleId>,
    /// Parallel to `completion_anchors`: 0 = expected label missed, N = 1-based rank.
    /// Used for the paired-anchor replay when the sample fingerprint moved (#408).
    #[serde(default)]
    pub completion_anchor_ranks: Vec<u8>,
    #[serde(default)]
    pub machine: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegressionThresholds {
    pub max_cold_index_ms: Option<f64>,
    pub max_warm_index_ms: Option<f64>,
    pub max_rss_mb: Option<f64>,
    pub min_resolution_pct: Option<f64>,
    pub max_def_p95_ms: Option<f64>,
    pub max_refs_p95_ms: Option<f64>,
    pub max_hover_p95_ms: Option<f64>,
    pub max_edit_p95_ms: Option<f64>,
    pub min_completion_top5_pct: Option<f64>,
    pub max_completion_p95_ms: Option<f64>,
    // v2 (all optional: existing gate files stay valid)
    #[serde(default)]
    pub min_score: Option<f64>,
    #[serde(default)]
    pub min_types_pct: Option<f64>,
    #[serde(default)]
    pub min_calls_pct: Option<f64>,
    #[serde(default)]
    pub min_members_pct: Option<f64>,
    #[serde(default)]
    pub min_named_args_pct: Option<f64>,
    // v4 Strict-mode floors (#497). Strict is the refactoring-safe measurement, so a
    // Lenient-only improvement must never raise the gate while Strict recall drops.
    // All optional so old gate files keep their exact meaning.
    #[serde(default)]
    pub min_strict_score: Option<f64>,
    #[serde(default)]
    pub min_strict_types_pct: Option<f64>,
    #[serde(default)]
    pub min_strict_calls_pct: Option<f64>,
    #[serde(default)]
    pub min_strict_members_pct: Option<f64>,
    #[serde(default)]
    pub min_strict_named_args_pct: Option<f64>,
    #[serde(default)]
    pub min_completion_top1_pct: Option<f64>,
    #[serde(default)]
    pub min_completion_mrr: Option<f64>,
    #[serde(default)]
    pub min_invariant_rate: Option<f64>,
    /// Minimum fraction (0..1) of an invariant's checks that must have examined an oracle
    /// hit. When set, an invariant with `covered == 0` always fails: a 60/60 pass against an
    /// empty oracle proves nothing (#493). Kept out of `compare_ratchet` so old baselines
    /// stay ratchetable.
    #[serde(default)]
    pub min_invariant_coverage: Option<f64>,
    // v3 keystroke handlers + 3-point RSS (#493). All optional so old gate files stay valid.
    #[serde(default)]
    pub max_semantic_tokens_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_inlay_hint_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_code_action_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_signature_help_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_rename_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_workspace_symbol_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_document_symbol_p95_ms: Option<f64>,
    #[serde(default)]
    pub max_cold_peak_rss_mb: Option<f64>,
    #[serde(default)]
    pub max_post_churn_rss_mb: Option<f64>,
}

impl RegressionThresholds {
    /// True when the gate configures no threshold at all. Such a gate can never fail, so it
    /// must be rejected instead of printing PASSED after a full benchmark run (#456).
    pub fn is_empty(&self) -> bool {
        self.max_cold_index_ms.is_none()
            && self.max_warm_index_ms.is_none()
            && self.max_rss_mb.is_none()
            && self.min_resolution_pct.is_none()
            && self.max_def_p95_ms.is_none()
            && self.max_refs_p95_ms.is_none()
            && self.max_hover_p95_ms.is_none()
            && self.max_edit_p95_ms.is_none()
            && self.min_completion_top5_pct.is_none()
            && self.max_completion_p95_ms.is_none()
            && self.min_score.is_none()
            && self.min_types_pct.is_none()
            && self.min_calls_pct.is_none()
            && self.min_members_pct.is_none()
            && self.min_named_args_pct.is_none()
            && self.min_strict_score.is_none()
            && self.min_strict_types_pct.is_none()
            && self.min_strict_calls_pct.is_none()
            && self.min_strict_members_pct.is_none()
            && self.min_strict_named_args_pct.is_none()
            && self.min_completion_top1_pct.is_none()
            && self.min_completion_mrr.is_none()
            && self.min_invariant_rate.is_none()
            && self.min_invariant_coverage.is_none()
            && self.max_semantic_tokens_p95_ms.is_none()
            && self.max_inlay_hint_p95_ms.is_none()
            && self.max_code_action_p95_ms.is_none()
            && self.max_signature_help_p95_ms.is_none()
            && self.max_rename_p95_ms.is_none()
            && self.max_workspace_symbol_p95_ms.is_none()
            && self.max_document_symbol_p95_ms.is_none()
            && self.max_cold_peak_rss_mb.is_none()
            && self.max_post_churn_rss_mb.is_none()
    }
}

/// Read and validate a `--gate` file. Unknown keys are rejected by
/// [`RegressionThresholds`]'s `deny_unknown_fields`, and an all-None gate is an error: a
/// typo must never silently weaken the CI gate (#456).
pub fn load_gate(path: &Path) -> Result<RegressionThresholds> {
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("reading regression gate {}", path.display()))?;
    let thresholds: RegressionThresholds = serde_json::from_str(&raw)
        .with_context(|| format!("parsing regression gate {}", path.display()))?;
    if thresholds.is_empty() {
        bail!(
            "regression gate {} defines no thresholds (a typo would silently disable it)",
            path.display()
        );
    }
    Ok(thresholds)
}

// ---------------------------------------------------------------------------
// Resolution statistics
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FileStats {
    total: usize,
    resolved: usize,
    ws: usize,
    loc: usize,
    bin: usize,
    ares: usize,
    ty_t: usize,
    ty_r: usize,
    call_t: usize,
    call_r: usize,
    mem_t: usize,
    mem_r: usize,
    buckets: [BucketStat; 6],
    /// Strict-mode mirror of `buckets` over the full (unfiltered) occurrence population.
    strict_buckets: [BucketStat; 6],
    /// Lenient resolved but Strict did not: a Lenient-only false positive (#430).
    lenient_only: usize,
    /// Both modes resolved, but to a different target: a real disagreement, not a hit.
    target_mismatch: usize,
    unres: FxHashMap<String, usize>,
    /// Missing-dependency misses per bucket index.
    dep: [usize; 6],
    dep_pkgs: FxHashMap<String, usize>,
}

/// Import owner (the imported path without its final segment) for an explicit import
/// that binds `name`, when *every* such import owner is provably absent. Returns `None`
/// when the name has no explicit import, or when any matching owner is indexed: a
/// resolvable miss must stay a plain unresolved occurrence.
fn missing_dependency_owner(
    imports: &[ImportDecl],
    name: &str,
    owner_available: &impl Fn(&str) -> bool,
) -> Option<String> {
    let mut matched = false;
    let mut owner = None;
    for imp in imports {
        if imp.is_wildcard {
            continue;
        }
        let last = imp.path.rsplit('.').next().unwrap_or(imp.path.as_str());
        let binds_name = match imp.alias.as_deref() {
            Some(alias) => alias == name,
            None => last == name,
        };
        if !binds_name {
            continue;
        }
        matched = true;
        let Some((owner_path, _)) = imp.path.rsplit_once('.') else {
            return None;
        };
        if owner_available(owner_path) {
            return None;
        }
        owner.get_or_insert_with(|| owner_path.to_string());
    }
    if matched {
        owner
    } else {
        None
    }
}

/// `ResolvedTarget` deliberately exposes no `PartialEq` (it carries full resource entries),
/// so identity is compared through `Debug`. The discriminant check first keeps the common
/// cross-kind mismatch allocation-free.
fn targets_differ(a: &ResolvedTarget, b: &ResolvedTarget) -> bool {
    if std::mem::discriminant(a) != std::mem::discriminant(b) {
        return true;
    }
    format!("{a:?}") != format!("{b:?}")
}

pub fn compute_resolution_stats(idx: &WorkspaceIndex, index_binaries: bool) -> ResolutionStats {
    // Dependency availability (#258): an import owner counts as indexed when the
    // workspace declares it as a package or FQN, or the binary index knows it as a
    // package, class, typealias or facade package. Only owners absent from ALL of
    // these are classified as a missing dependency.
    let ws_packages: FxHashSet<&str> = idx
        .files
        .iter()
        .map(|f| f.summary.package.as_str())
        .filter(|p| !p.is_empty())
        .collect();
    let owner_available = |owner: &str| {
        ws_packages.contains(owner)
            || idx.fqn_to_decls.contains_key(owner)
            || idx.binary.by_fqn.contains_key(owner)
            || idx.binary.typealiases.contains_key(owner)
            || idx.binary.by_package.contains_key(owner)
            || idx.binary.facade_by_package.contains_key(owner)
            || idx.binary.subpackages.contains_key(owner)
    };

    let per_file: Vec<FileStats> = idx
        .files
        .par_iter()
        .map(|f| {
            let mut s = FileStats::default();
            // Gradle build scripts are indexed for navigation but are not part of the scored
            // measurement (#135, #136): their DSL symbols cannot resolve without a daemon.
            if idx.is_build_script(f.id) {
                return s;
            }
            for occ in &f.summary.occurrences {
                if occ.kind == OccKind::DeclName {
                    continue;
                }
                s.total += 1;
                match occ.kind {
                    OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef => {
                        s.ty_t += 1
                    }
                    OccKind::Call => s.call_t += 1,
                    OccKind::MemberCall | OccKind::MemberAccess | OccKind::CallableRef => {
                        s.mem_t += 1
                    }
                    _ => {}
                }

                let target = resolve_occurrence(idx, f.id, occ);
                // Dual-mode scoring (#492): the same occurrence is also resolved in
                // Strict mode. The Lenient pass above stays byte-for-byte identical so the
                // existing gate files and `buckets`/`score` keep their meaning; Strict is a
                // parallel measurement over the FULL population (never pre-filtered).
                let strict_target =
                    resolve_occurrence_with_mode(idx, f.id, occ, ResolveMode::Strict);
                match (&target, &strict_target) {
                    (Some(_), None) => s.lenient_only += 1,
                    (Some(a), Some(b)) if targets_differ(a, b) => s.target_mismatch += 1,
                    _ => {}
                }
                // Misflagging guard: a package qualifier is never a type, so it must never
                // resolve to a workspace or binary type. If it does, the segment was a real
                // type-like qualifier and must stay scored.
                debug_assert!(
                    !occ.qualifier_segment
                        || !matches!(
                            &target,
                            Some(
                                ResolvedTarget::WorkspaceDecl(_)
                                    | ResolvedTarget::BinarySymbol { .. }
                            )
                        ),
                    "qualifier segment `{}` at {} resolved to a type",
                    occ.name,
                    occ.span.start_byte
                );
                let is_local = matches!(
                    &target,
                    Some(ResolvedTarget::LocalVar { .. }) | Some(ResolvedTarget::TypeParam { .. })
                );
                let is_local_strict = matches!(
                    &strict_target,
                    Some(ResolvedTarget::LocalVar { .. }) | Some(ResolvedTarget::TypeParam { .. })
                );
                let bi = bucket_index(occ);
                if let Some(bi) = bi {
                    if !is_local {
                        s.buckets[bi].total += 1;
                    }
                    if !is_local_strict {
                        s.strict_buckets[bi].total += 1;
                    }
                }

                if let Some(target) = target {
                    s.resolved += 1;
                    match occ.kind {
                        OccKind::TypeRef
                        | OccKind::SupertypeRef
                        | OccKind::AnnotationRef => s.ty_r += 1,
                        OccKind::Call => s.call_r += 1,
                        OccKind::MemberCall | OccKind::MemberAccess | OccKind::CallableRef => {
                            s.mem_r += 1
                        }
                        _ => {}
                    }
                    match target {
                        ResolvedTarget::WorkspaceDecl(_)
                        | ResolvedTarget::NamedParam { .. }
                        | ResolvedTarget::FileFacade { .. } => s.ws += 1,
                        ResolvedTarget::LocalVar { .. } | ResolvedTarget::TypeParam { .. } => {
                            s.loc += 1
                        }
                        ResolvedTarget::BinarySymbol { .. } => s.bin += 1,
                        ResolvedTarget::AndroidResource { .. }
                        | ResolvedTarget::AndroidNamespace { .. } => s.ares += 1,
                    }
                    if let Some(bi) = bi {
                        if !is_local {
                            s.buckets[bi].resolved += 1;
                        }
                    }
                } else {
                    *s.unres.entry(occ.name.to_string()).or_insert(0) += 1;
                    if let Some(bi) = bi {
                        // With --no-binaries the BinaryIndex is deliberately empty, so every
                        // jar-satisfied import owner would look absent and inflate this
                        // diagnostic ~5x. It is not measured in that mode (#456).
                        if index_binaries {
                            if let Some(owner) = missing_dependency_owner(
                                &f.summary.imports,
                                &occ.name.to_string(),
                                &owner_available,
                            ) {
                                s.dep[bi] += 1;
                                *s.dep_pkgs.entry(owner).or_insert(0) += 1;
                            }
                        }
                    }
                }
                if strict_target.is_some() {
                    if let Some(bi) = bi {
                        if !is_local_strict {
                            s.strict_buckets[bi].resolved += 1;
                        }
                    }
                }
            }
            s
        })
        .collect();

    let mut agg = FileStats::default();
    for s in per_file {
        agg.total += s.total;
        agg.resolved += s.resolved;
        agg.ws += s.ws;
        agg.loc += s.loc;
        agg.bin += s.bin;
        agg.ares += s.ares;
        agg.ty_t += s.ty_t;
        agg.ty_r += s.ty_r;
        agg.call_t += s.call_t;
        agg.call_r += s.call_r;
        agg.mem_t += s.mem_t;
        agg.mem_r += s.mem_r;
        agg.lenient_only += s.lenient_only;
        agg.target_mismatch += s.target_mismatch;
        for i in 0..6 {
            agg.buckets[i].total += s.buckets[i].total;
            agg.buckets[i].resolved += s.buckets[i].resolved;
            agg.strict_buckets[i].total += s.strict_buckets[i].total;
            agg.strict_buckets[i].resolved += s.strict_buckets[i].resolved;
        }
        for (k, v) in s.unres {
            *agg.unres.entry(k).or_insert(0) += v;
        }
        for i in 0..6 {
            agg.dep[i] += s.dep[i];
        }
        for (k, v) in s.dep_pkgs {
            *agg.dep_pkgs.entry(k).or_insert(0) += v;
        }
    }

    for b in agg.buckets.iter_mut() {
        b.finish();
    }
    for b in agg.strict_buckets.iter_mut() {
        b.finish();
    }
    let buckets = BucketSet::from_array(&agg.buckets);
    let strict_buckets = BucketSet::from_array(&agg.strict_buckets);
    let strict_score = score_from_buckets(&strict_buckets);

    let mut top_unresolved: Vec<(String, usize)> = agg.unres.into_iter().collect();
    top_unresolved.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top_unresolved.truncate(20);

    let mut dep_by_bucket = BTreeMap::new();
    for i in 0..6 {
        if agg.dep[i] > 0 {
            dep_by_bucket.insert(BUCKET_NAMES[i].to_string(), agg.dep[i]);
        }
    }
    let mut dep_pkgs: Vec<(String, usize)> = agg.dep_pkgs.into_iter().collect();
    dep_pkgs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    dep_pkgs.truncate(20);
    let dependency_unavailable = DependencyGap {
        by_bucket: dep_by_bucket,
        top_missing_packages: dep_pkgs,
    };

    let pct = if agg.total == 0 {
        // An empty workspace resolves nothing: 0%, consistent with BucketStat::finish and
        // completion's pct(). 100% here let a broken/empty index pass min_resolution_pct.
        0.0
    } else {
        (agg.resolved as f64 / agg.total as f64) * 100.0
    };

    ResolutionStats {
        total_occurrences: agg.total,
        resolved_total: agg.resolved,
        resolution_pct: round2(pct),
        workspace_hits: agg.ws,
        local_hits: agg.loc,
        binary_hits: agg.bin,
        android_res_hits: agg.ares,
        type_refs_total: agg.ty_t,
        type_refs_resolved: agg.ty_r,
        calls_total: agg.call_t,
        calls_resolved: agg.call_r,
        member_refs_total: agg.mem_t,
        member_refs_resolved: agg.mem_r,
        top_unresolved,
        score: Some(score_from_buckets(&buckets)),
        buckets,
        strict_buckets: Some(strict_buckets),
        strict_knav_score: Some(strict_score.knav_score),
        strict_bottleneck: Some(strict_score.bottleneck),
        strict_bottleneck_bucket: Some(strict_score.bottleneck_bucket),
        lenient_only_count: agg.lenient_only,
        lenient_strict_target_mismatch: agg.target_mismatch,
        dependency_unavailable,
    }
}

// ---------------------------------------------------------------------------
// Deterministic sampling
// ---------------------------------------------------------------------------

/// SplitMix64: tiny, fast, fully deterministic PRNG (not a hash).
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    pub fn below(&mut self, n: usize) -> usize {
        if n <= 1 {
            return 0;
        }
        (self.next_u64() % n as u64) as usize
    }
}

/// Floyd's algorithm: k distinct uniform indices from 0..total, deterministic for a seed.
pub fn sample_indices(total: usize, k: usize, rng: &mut SplitMix64) -> Vec<usize> {
    let k = k.min(total);
    if k == 0 {
        return Vec::new();
    }
    let mut chosen = std::collections::BTreeSet::new();
    for j in (total - k)..total {
        let t = rng.below(j + 1);
        if !chosen.insert(t) {
            chosen.insert(j);
        }
    }
    chosen.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SampleId {
    pub path: String,
    /// Display metadata only: never part of the anchor hash (#539).
    pub line: u32,
    /// Display metadata only: never part of the anchor hash (#539).
    pub col: u32,
    pub kind: String,
    pub name: String,
    /// Ordinal among same-`(path, kind, name)` occurrences in byte order (#539).
    ///
    /// `None` marks a baseline recorded before this field existed: those anchors are
    /// paired under the legacy line/column identity, so old baselines keep exactly the
    /// behavior they had before the stable identity landed.
    #[serde(default)]
    pub ordinal: Option<u32>,
}

pub fn sample_fingerprint(ids: &[SampleId]) -> String {
    let mut sorted: Vec<&SampleId> = ids.iter().collect();
    sorted.sort();
    // FNV-1a 64 over the canonical rendering.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for id in sorted {
        let s = format!(
            "{}:{}:{}:{}:{}\n",
            id.path, id.line, id.col, id.kind, id.name
        );
        for b in s.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
    }
    format!("{h:016x}")
}

/// Stable anchor hash for bottom-k sampling (#492/#539): FNV-1a over the identity tuple
/// `(rel_path, kind, name, ordinal)`, finalized with SplitMix64(seed).
///
/// Line and column are deliberately absent: they are display metadata that moves when any
/// edit lands above the occurrence. Including them renumbered every anchor below the edit
/// and collapsed the paired shared ratio (#539).
///
/// The hash depends only on the occurrence's identity, never on its flat index in
/// `[0..total)`. Adding occurrences therefore cannot renumber the existing ones: the
/// bottom-k set only changes when a new anchor hashes below the current k-th anchor.
pub fn sample_anchor_hash(seed: u64, id: &SampleId) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    let mut eat = |bytes: &[u8]| {
        for b in bytes {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100_0000_01b3);
        }
        // Field separator so adjacent fields cannot collide by concatenation.
        h ^= 0xff;
        h = h.wrapping_mul(0x100_0000_01b3);
    };
    eat(id.path.as_bytes());
    eat(id.kind.as_bytes());
    eat(id.name.as_bytes());
    eat(&id.ordinal.unwrap_or(0).to_le_bytes());
    SplitMix64::new(seed ^ h).next_u64()
}

/// Ordinal of every occurrence among same-`(kind, name)` occurrences in the file, ordered
/// by byte offset (#539). Combined with `(rel_path, kind, name)` this distinguishes
/// duplicate names without depending on line/column.
fn file_anchor_ordinals(idx: &WorkspaceIndex, file: usize) -> Vec<u32> {
    let occs = &idx.files[file].summary.occurrences;
    let mut order: Vec<usize> = (0..occs.len()).collect();
    order.sort_by_key(|&i| (occs[i].span.start_byte, i));
    let mut counts: FxHashMap<(OccKind, Symbol), u32> = FxHashMap::default();
    let mut out = vec![0u32; occs.len()];
    for i in order {
        let c = counts.entry((occs[i].kind, occs[i].name)).or_insert(0);
        out[i] = *c;
        *c += 1;
    }
    out
}

/// Per-file ordinal cache: sampling walks every occurrence, so recomputing the ordinal
/// vector per occurrence would be quadratic in the file size.
#[derive(Default)]
struct OrdinalCache {
    per_file: FxHashMap<usize, Vec<u32>>,
}

impl OrdinalCache {
    fn ordinals(&mut self, idx: &WorkspaceIndex, file: usize) -> &[u32] {
        self.per_file
            .entry(file)
            .or_insert_with(|| file_anchor_ordinals(idx, file))
    }
}

fn anchor_id(
    idx: &WorkspaceIndex,
    root: &Path,
    file: usize,
    occ_index: usize,
    ordinal: u32,
) -> SampleId {
    let occ = &idx.files[file].summary.occurrences[occ_index];
    SampleId {
        path: rel_path(root, &idx.files[file].path),
        line: occ.span.start_line,
        col: occ.span.start_col,
        kind: format!("{:?}", occ.kind),
        name: occ.name.to_string(),
        ordinal: Some(ordinal),
    }
}

fn anchor_hash(seed: u64, id: &SampleId) -> u64 {
    sample_anchor_hash(seed, id)
}

/// Bottom-k selection: keep the `k` smallest `(hash, SampleId)` keys.
///
/// Sorting by the full key (hash, then identity) makes ties deterministic, and the result
/// is independent of the input order (a permutation yields the same set).
fn bottom_k_by_anchor<T>(mut items: Vec<(u64, SampleId, T)>, k: usize) -> Vec<T> {
    if k == 0 || items.is_empty() {
        return Vec::new();
    }
    let cmp = |a: &(u64, SampleId, T), b: &(u64, SampleId, T)| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1));
    if items.len() > k {
        items.select_nth_unstable_by(k, cmp);
        items.truncate(k);
    }
    items.sort_by(cmp);
    items.into_iter().map(|(_, _, v)| v).collect()
}


#[derive(Debug, Clone, Copy)]
struct SamplePoint {
    file: usize,
    occ: usize,
}

fn sorted_file_order(idx: &WorkspaceIndex) -> Vec<usize> {
    let mut v: Vec<usize> = (0..idx.files.len()).collect();
    v.sort_by(|&a, &b| idx.files[a].path.cmp(&idx.files[b].path));
    v
}

/// Uniform sample (occurrence-weighted) over every occurrence matching `pred`.
fn sample_occurrences(
    idx: &WorkspaceIndex,
    order: &[usize],
    k: usize,
    seed: u64,
    pred: impl Fn(&knav_syntax::IdentOccurrence) -> bool,
) -> Vec<SamplePoint> {
    let mut counts = Vec::with_capacity(order.len());
    let mut total = 0usize;
    for &fi in order {
        // Build scripts are excluded from every sampler so admitting them cannot move a
        // sample fingerprint or dilute the `.kt` measurement (#135, #136).
        let c = if idx.is_build_script(idx.files[fi].id) {
            0
        } else {
            idx.files[fi]
                .summary
                .occurrences
                .iter()
                .filter(|o| pred(o))
                .count()
        };
        counts.push(c);
        total += c;
    }
    if total == 0 {
        return Vec::new();
    }
    let mut prefix = Vec::with_capacity(order.len() + 1);
    prefix.push(0usize);
    for c in &counts {
        prefix.push(prefix.last().unwrap() + c);
    }
    let mut rng = SplitMix64::new(seed);
    let picks = sample_indices(total, k, &mut rng);
    let mut out = Vec::with_capacity(picks.len());
    for t in picks {
        let fi = prefix.partition_point(|&p| p <= t) - 1;
        let nth = t - prefix[fi];
        let file = order[fi];
        if let Some((oi, _)) = idx.files[file]
            .summary
            .occurrences
            .iter()
            .enumerate()
            .filter(|(_, o)| pred(o))
            .nth(nth)
        {
            out.push(SamplePoint { file, occ: oi });
        }
    }
    out
}

/// Bottom-k anchored occurrence sample (#492): same eligible population as
/// `sample_occurrences`, but selection is by stable identity hash instead of a flat
/// `[0..total)` index. A new occurrence can only displace the current k-th anchor, so the
/// pre-existing anchors survive an AST addition (paired-anchor replay, #408).
fn sample_occurrences_anchored(
    idx: &WorkspaceIndex,
    root: &Path,
    order: &[usize],
    k: usize,
    seed: u64,
    pred: impl Fn(&IdentOccurrence) -> bool,
) -> Vec<SamplePoint> {
    let mut cands: Vec<(u64, SampleId, SamplePoint)> = Vec::new();
    let mut ordinals = OrdinalCache::default();
    for &fi in order {
        if idx.is_build_script(idx.files[fi].id) {
            continue;
        }
        let ords = ordinals.ordinals(idx, fi);
        for (oi, occ) in idx.files[fi].summary.occurrences.iter().enumerate() {
            if !pred(occ) {
                continue;
            }
            let id = anchor_id(idx, root, fi, oi, ords[oi]);
            let h = anchor_hash(seed, &id);
            cands.push((h, id, SamplePoint { file: fi, occ: oi }));
        }
    }
    bottom_k_by_anchor(cands, k)
}

/// Bottom-k re-selection of an already sampled point set, used to make the correctness
/// sample stable across AST additions as well.
fn bottom_k_points(
    idx: &WorkspaceIndex,
    root: &Path,
    points: Vec<SamplePoint>,
    k: usize,
    seed: u64,
) -> Vec<SamplePoint> {
    let mut ordinals = OrdinalCache::default();
    let cands: Vec<(u64, SampleId, SamplePoint)> = points
        .into_iter()
        .filter_map(|p| {
            idx.files[p.file].summary.occurrences.get(p.occ)?;
            let ordinal = ordinals.ordinals(idx, p.file)[p.occ];
            let id = anchor_id(idx, root, p.file, p.occ, ordinal);
            Some((anchor_hash(seed, &id), id, p))
        })
        .collect();
    bottom_k_by_anchor(cands, k)
}

/// Uniform sample over declarations (name spans), for reference/rename queries.
fn sample_decls(idx: &WorkspaceIndex, order: &[usize], k: usize, seed: u64) -> Vec<(usize, usize)> {
    let counts: Vec<usize> = order
        .iter()
        .map(|&fi| {
            if idx.is_build_script(idx.files[fi].id) {
                0
            } else {
                idx.files[fi].summary.decls.len()
            }
        })
        .collect();
    let total: usize = counts.iter().sum();
    if total == 0 {
        return Vec::new();
    }
    let mut prefix = Vec::with_capacity(order.len() + 1);
    prefix.push(0usize);
    for c in &counts {
        prefix.push(prefix.last().unwrap() + c);
    }
    let mut rng = SplitMix64::new(seed);
    sample_indices(total, k, &mut rng)
        .into_iter()
        .map(|t| {
            let fi = prefix.partition_point(|&p| p <= t) - 1;
            (order[fi], t - prefix[fi])
        })
        .collect()
}

/// Reservoir-sample up to `k` qualifying items from `pool` with the seeded RNG.
///
/// Retained for tests only: the correctness sample now uses bottom-k anchor selection
/// (#492) so an AST addition cannot renumber it.
#[cfg(test)]
fn reservoir_sample_qualifying<T: Copy>(
    pool: impl IntoIterator<Item = T>,
    k: usize,
    rng: &mut SplitMix64,
    qualify: impl Fn(&T) -> bool,
) -> Vec<T> {
    let mut out: Vec<T> = Vec::with_capacity(k);
    let mut seen = 0usize;
    for item in pool {
        if !qualify(&item) {
            continue;
        }
        seen += 1;
        if out.len() < k {
            out.push(item);
        } else {
            let j = rng.below(seen);
            if j < k {
                out[j] = item;
            }
        }
    }
    out
}

fn sample_ids(idx: &WorkspaceIndex, root: &Path, points: &[SamplePoint]) -> Vec<SampleId> {
    let mut ordinals = OrdinalCache::default();
    points
        .iter()
        .filter_map(|p| {
            let f = &idx.files[p.file];
            let occ = f.summary.occurrences.get(p.occ)?;
            let ordinal = ordinals.ordinals(idx, p.file)[p.occ];
            Some(SampleId {
                path: rel_path(root, &f.path),
                line: occ.span.start_line,
                col: occ.span.start_col,
                kind: format!("{:?}", occ.kind),
                name: occ.name.to_string(),
                ordinal: Some(ordinal),
            })
        })
        .collect()
}

fn rel_path(root: &Path, p: &Path) -> String {
    // Canonicalize the root so sample IDs (and therefore fingerprints) do not depend
    // on whether the caller spelled the workspace path as `.bench/x` or an absolute path.
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    p.strip_prefix(&root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}

// ---------------------------------------------------------------------------
// UTF-16 position handling (TextSpan columns are UTF-8 byte columns)
// ---------------------------------------------------------------------------

type LineCache = FxHashMap<FileId, Option<knav_lsp::utf16::LineIndex>>;

fn file_text_cached(
    idx: &WorkspaceIndex,
    fid: FileId,
    cache: &mut FxHashMap<FileId, Option<String>>,
) -> Option<String> {
    if let Some(v) = cache.get(&fid) {
        return v.clone();
    }
    let text = idx
        .get_file(fid)
        .and_then(|f| std::fs::read_to_string(&f.path).ok());
    if cache.len() > 2000 {
        // Bound memory: invariants only reuse text within a short window.
        cache.clear();
    }
    cache.insert(fid, text.clone());
    text
}

fn line_index_cached<'a>(
    idx: &WorkspaceIndex,
    fid: FileId,
    cache: &'a mut LineCache,
) -> Option<&'a knav_lsp::utf16::LineIndex> {
    if !cache.contains_key(&fid) {
        let text = idx
            .get_file(fid)
            .and_then(|f| std::fs::read_to_string(&f.path).ok())
            .map(knav_lsp::utf16::LineIndex::new);
        cache.insert(fid, text);
    }
    cache.get(&fid).and_then(|v| v.as_ref())
}

/// UTF-8 byte column -> LSP UTF-16 position.
fn lsp_position(
    idx: &WorkspaceIndex,
    fid: FileId,
    line: u32,
    byte_col: u32,
    cache: &mut LineCache,
) -> Position {
    if idx.get_file(fid).map_or(true, |f| !f.summary.has_non_ascii) {
        return Position::new(line, byte_col);
    }
    match line_index_cached(idx, fid, cache) {
        Some(li) => Position::new(line, li.utf8_to_utf16(line, byte_col)),
        None => Position::new(line, byte_col),
    }
}

fn span_range(
    idx: &WorkspaceIndex,
    fid: FileId,
    span: TextSpan,
    cache: &mut LineCache,
) -> Range {
    Range::new(
        lsp_position(idx, fid, span.start_line, span.start_col, cache),
        lsp_position(idx, fid, span.end_line, span.end_col, cache),
    )
}

/// Independent UTF-16 encoder used by invariant I5 (does not share code with the LSP layer).
fn standalone_utf16_col(line: &str, utf8_col: u32) -> u32 {
    let mut bytes = 0usize;
    let mut units = 0u32;
    for ch in line.chars() {
        if bytes >= utf8_col as usize {
            break;
        }
        bytes += ch.len_utf8();
        units += ch.len_utf16() as u32;
    }
    units
}

// ---------------------------------------------------------------------------
// Realistic `didChange` sampling (#493)
// ---------------------------------------------------------------------------

/// One range replacement against a buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
struct BufferEdit {
    span: TextSpan,
    replacement: String,
}

/// Deterministic file sample stratified by size: `per_stratum` files from the smallest
/// third, the middle third and the top decile.
///
/// `take(100)` used to sample whatever order the index happened to hold, which is
/// dominated by tiny generated files and never exercises a large module. Strata make the
/// edit phase representative and stay reproducible via the seeded shuffle.
fn stratified_file_sample(sizes: &[(usize, u64)], per_stratum: usize, seed: u64) -> Vec<usize> {
    if sizes.is_empty() || per_stratum == 0 {
        return Vec::new();
    }
    let mut sorted = sizes.to_vec();
    sorted.sort_by_key(|&(idx, len)| (len, idx));
    let n = sorted.len();
    let small_end = ((n as f64) / 3.0).ceil() as usize;
    let median_end = (((n as f64) * 2.0) / 3.0).ceil() as usize;
    let top_start = ((n as f64) * 0.9).floor() as usize;
    let strata = [
        (0usize, small_end.clamp(0, n)),
        (small_end.min(n), median_end.clamp(0, n)),
        (top_start.min(n), n),
    ];
    let mut out = Vec::new();
    let mut seen = FxHashSet::default();
    for (si, (start, end)) in strata.iter().enumerate() {
        let pool: Vec<usize> = (*start..*end).collect();
        if pool.is_empty() {
            continue;
        }
        let mut rng = SplitMix64::new(
            seed ^ (si as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15),
        );
        for p in sample_indices(pool.len(), per_stratum.min(pool.len()), &mut rng) {
            let idx = sorted[pool[p]].0;
            if seen.insert(idx) {
                out.push(idx);
            }
        }
    }
    out
}

/// Body edit: wrap an expression inside an existing function body. Declarations are
/// unchanged but occurrences are not, so the file is genuinely re-parsed and the posting
/// tables are genuinely rebuilt.
fn prepare_body_edit(summary: &ParsedFileSummary) -> Option<BufferEdit> {
    let fn_decls: FxHashSet<u32> = summary
        .decls
        .iter()
        .enumerate()
        .filter(|(_, d)| d.kind == DeclKind::Function)
        .map(|(i, _)| i as u32)
        .collect();
    let occ = summary.occurrences.iter().find(|o| {
        matches!(
            o.kind,
            OccKind::SimpleRef | OccKind::Call | OccKind::MemberCall | OccKind::MemberAccess
        ) && o.enclosing_decl.is_some_and(|d| fn_decls.contains(&d))
    })?;
    let name = occ.name.as_str();
    let replacement = match summary.language {
        SourceLanguage::Kotlin => format!("run {{ {name} }}"),
        SourceLanguage::Java => format!("java.util.Objects.requireNonNull({name})"),
    };
    Some(BufferEdit {
        span: occ.span,
        replacement,
    })
}

/// Declaration edit: rename a declaration and one of its uses when the file has one. This
/// changes `decls` and `occurrences`, so `remove_file_from_tables`/`insert_file_into_tables`,
/// the completion index and the Android XML re-synthesis all run instead of the
/// zero-mutation fast path.
fn prepare_decl_edit(summary: &ParsedFileSummary) -> Option<Vec<BufferEdit>> {
    let decl = summary.decls.iter().find(|d| {
        d.name.len() >= 3
            && d.name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && d
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
    })?;
    let new_name = format!("{}Renamed", decl.name);
    let mut edits = vec![BufferEdit {
        span: decl.name_span,
        replacement: new_name.clone(),
    }];
    if let Some(use_occ) = summary.occurrences.iter().find(|o| {
        o.kind != OccKind::DeclName
            && o.span.start_byte != decl.name_span.start_byte
            && o.name.as_str() == decl.name
    }) {
        edits.push(BufferEdit {
            span: use_occ.span,
            replacement: new_name,
        });
    }
    // Descending byte order: applying the later range first keeps every earlier offset
    // valid even though the replacement changes the buffer length (LSP applies the changes
    // of one event in the order given).
    edits.sort_by_key(|e| std::cmp::Reverse(e.span.start_byte));
    Some(edits)
}

/// First `res/values/*.xml` file under `root` (bounded, deterministic walk). Used by the
/// Android XML edit phase: the workspace index holds source files, not resource XML, so the
/// path has to come from the filesystem.
fn find_android_values_xml(root: &Path) -> Option<PathBuf> {
    fn walk(dir: &Path, depth: usize) -> Option<PathBuf> {
        if depth > 8 {
            return None;
        }
        let mut subdirs = Vec::new();
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') || name == "build" || name == "target" {
                continue;
            }
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            if name == "values"
                && path
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "res")
            {
                let mut xmls: Vec<PathBuf> = std::fs::read_dir(&path)
                    .ok()?
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| p.extension().is_some_and(|e| e == "xml"))
                    .collect();
                xmls.sort();
                if let Some(first) = xmls.into_iter().next() {
                    return Some(first);
                }
            }
            subdirs.push(path);
        }
        subdirs.sort();
        subdirs.into_iter().find_map(|d| walk(&d, depth + 1))
    }
    walk(root, 0)
}

/// Same-length identifier for churn edit `i`: the length never changes, so the edited span
/// stays valid across 200 successive edits without re-reading the summary.
fn churn_name(i: usize, len: usize) -> String {
    let mut s = format!("k{i}");
    while s.len() < len {
        s.push('0');
    }
    s.truncate(len.max(1));
    s
}

/// UTF-16 LSP range for a byte-span, using an independent line lookup over `text`.
fn span_to_utf16_range(text: &str, span: TextSpan) -> Range {
    let pos = |line: u32, col: u32| {
        Position::new(
            line,
            knav_lsp::utf16::nth_line(text, line)
                .map(|l| knav_lsp::utf16::utf8_to_utf16_col(l, col))
                .unwrap_or(col),
        )
    };
    Range::new(
        pos(span.start_line, span.start_col),
        pos(span.end_line, span.end_col),
    )
}

/// Apply one buffer edit through the real `didChange` handler and time just the handler.
/// The buffer is restored with a full replacement afterwards, outside the timed region.
fn time_did_change(
    engine: &mut LspEngine,
    uri: &Uri,
    base_text: &str,
    edits: &[BufferEdit],
    version: &mut i32,
    times: &mut Vec<f64>,
) {
    let changes: Vec<TextDocumentContentChangeEvent> = edits
        .iter()
        .map(|e| TextDocumentContentChangeEvent {
            range: Some(span_to_utf16_range(base_text, e.span)),
            range_length: None,
            text: e.replacement.clone(),
        })
        .collect();
    *version += 1;
    let t = Instant::now();
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: *version,
        },
        content_changes: changes,
    });
    times.push(t.elapsed().as_secs_f64() * 1000.0);
    *version += 1;
    engine.handle_did_change(DidChangeTextDocumentParams {
        text_document: VersionedTextDocumentIdentifier {
            uri: uri.clone(),
            version: *version,
        },
        content_changes: vec![TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: base_text.to_string(),
        }],
    });
}

// ---------------------------------------------------------------------------
// Main benchmark
// ---------------------------------------------------------------------------

pub fn run_benchmark(
    root: &Path,
    queries: usize,
    index_binaries: bool,
    static_only: bool,
    seed: u64,
) -> Result<BenchmarkReport> {
    // 1. Cold index (clear disk cache first so we measure true cold start)
    let cache_dir = root.join(".knav/cache");
    if let Err(err) = std::fs::remove_dir_all(&cache_dir) {
        // A failed removal would silently turn the "cold" measurement into a warm one.
        if cache_dir.exists() {
            return Err(anyhow::anyhow!(
                "cannot clear {} for a cold measurement: {err}",
                cache_dir.display()
            ));
        }
    }

    let t_cold = Instant::now();
    let cold_idx = WorkspaceIndex::build(
        root,
        BuildOptions {
            use_disk_cache: true,
            index_binaries,
            static_project_only: static_only,
        },
    )?;
    let cold_index_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    // Sample the OS high-water mark BEFORE the cold index is dropped: `ru_maxrss` never
    // shrinks, so this is the only point where the cold peak is still attributable.
    let cold_peak_rss_mb = peak_rss_mb();
    drop(cold_idx);

    // 2. Warm index (loads from persistent `.knav/cache`)
    let t_warm = Instant::now();
    let warm_idx = WorkspaceIndex::build(
        root,
        BuildOptions {
            use_disk_cache: true,
            index_binaries,
            static_project_only: static_only,
        },
    )?;
    let warm_index_ms = t_warm.elapsed().as_secs_f64() * 1000.0;

    // Warm resident RSS: measured before any query or mutation phase.
    let rss_mb = current_rss_mb();
    let warm_rss_mb = rss_mb;

    let resolution = compute_resolution_stats(&warm_idx, index_binaries);
    let artifact_resolution = warm_idx.project.artifact_resolution.clone();
    let stats = warm_idx.last_stats.clone();

    // ---- sampling (before the index moves into the engine) ----
    let order = sorted_file_order(&warm_idx);
    let accuracy_points = sample_occurrences(
        &warm_idx,
        &order,
        queries,
        seed ^ 0xA11CE,
        accuracy_sampleable,
    );
    let completion_points = sample_occurrences_anchored(
        &warm_idx,
        root,
        &order,
        (queries * 2).clamp(50, 400),
        seed ^ 0xC0B1E7,
        completion_sampleable,
    );
    let decl_points = sample_decls(&warm_idx, &order, queries.min(200), seed ^ 0xDEC1);
    let correctness_points = {
        let pool = sample_occurrences_anchored(
            &warm_idx,
            root,
            &order,
            600,
            seed ^ 0x5EED0,
            accuracy_sampleable,
        );
        let qualifying: Vec<SamplePoint> = pool
            .into_iter()
            .filter(|p| {
                let f = &warm_idx.files[p.file];
                let occ = &f.summary.occurrences[p.occ];
                matches!(
                    resolve_occurrence_with_mode(&warm_idx, f.id, occ, ResolveMode::Strict),
                    Some(ResolvedTarget::WorkspaceDecl(_))
                )
            })
            .collect();
        bottom_k_points(&warm_idx, root, qualifying, 60, seed ^ 0x5EED)
    };
    // I1 extended coverage (#493): non-workspace targets are sampled separately so the
    // workspace-only sample that feeds I2/I3/I4 keeps its coverage and ratchet anchors.
    let i1_target_points = {
        let pool = sample_occurrences_anchored(
            &warm_idx,
            root,
            &order,
            800,
            seed ^ 0x11A2,
            accuracy_sampleable,
        );
        let mut supported: Vec<SamplePoint> = Vec::new();
        let mut unsupported: Vec<SamplePoint> = Vec::new();
        for p in pool {
            let f = &warm_idx.files[p.file];
            let occ = &f.summary.occurrences[p.occ];
            match resolve_occurrence_with_mode(&warm_idx, f.id, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(_)) | None => {}
                Some(
                    ResolvedTarget::BinarySymbol { .. }
                    | ResolvedTarget::LocalVar { .. }
                    | ResolvedTarget::AndroidResource { .. },
                ) => supported.push(p),
                Some(_) => unsupported.push(p),
            }
        }
        let mut points = bottom_k_points(&warm_idx, root, supported, 60, seed ^ 0x11A2B);
        // A few unsupported kinds are carried along only so the report can say *which*
        // oracle is missing instead of silently dropping them (#493).
        points.extend(bottom_k_points(
            &warm_idx,
            root,
            unsupported,
            10,
            seed ^ 0x11A2C,
        ));
        points
    };

    // Concrete anchor identities (#492). Persisted so a later run can replay the paired
    // sample instead of bailing on any fingerprint mismatch caused by an AST addition.
    let completion_anchors = sample_ids(&warm_idx, root, &completion_points);
    let correctness_anchors = sample_ids(&warm_idx, root, &correctness_points);
    let sample_fp = sample_fingerprint(&sample_ids(&warm_idx, root, &accuracy_points));
    let completion_fp = sample_fingerprint(&completion_anchors);
    let correctness_fp = sample_fingerprint(&correctness_anchors);

    let mut engine = LspEngine::from_index(warm_idx);

    // ---- latency phases ----
    let mut line_cache: LineCache = FxHashMap::default();

    // Build LSP query sets once, then warm up on the identical set before timing.
    let def_queries: Vec<(Uri, Position)> = accuracy_points
        .iter()
        .filter_map(|p| {
            let f = &engine.index.files[p.file];
            let occ = f.summary.occurrences.get(p.occ)?;
            let uri = path_to_uri(&f.path)?;
            Some((
                uri,
                lsp_position(
                    &engine.index,
                    f.id,
                    occ.span.start_line,
                    occ.span.start_col,
                    &mut line_cache,
                ),
            ))
        })
        .collect();

    let hover_queries = def_queries.clone();

    let ref_queries: Vec<(Uri, Position)> = decl_points
        .iter()
        .filter_map(|(fi, di)| {
            let f = engine.index.files.get(*fi)?;
            let d = f.summary.decls.get(*di)?;
            let uri = path_to_uri(&f.path)?;
            Some((
                uri,
                lsp_position(
                    &engine.index,
                    f.id,
                    d.name_span.start_line,
                    d.name_span.start_col,
                    &mut line_cache,
                ),
            ))
        })
        .collect();

    // Warmup pass over the identical query sets (discarded).
    for (uri, pos) in def_queries.iter().take(50) {
        let _ = engine.handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
    }
    for (uri, pos) in ref_queries.iter().take(20) {
        let _ = engine.handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        });
    }

    let mut def_times = Vec::with_capacity(def_queries.len());
    for (uri, pos) in &def_queries {
        let t = Instant::now();
        let _ = engine.handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        def_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let mut hover_times = Vec::with_capacity(hover_queries.len());
    for (uri, pos) in &hover_queries {
        let t = Instant::now();
        let _ = engine.handle_hover(HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
        });
        hover_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let mut ref_times = Vec::with_capacity(ref_queries.len());
    for (uri, pos) in &ref_queries {
        let t = Instant::now();
        let _ = engine.handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: ReferenceContext {
                include_declaration: true,
            },
        });
        ref_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Every accuracy point is a sample: with --queries 250 that is 250 workspace-symbol
    // queries, comfortably above the 200-sample p95 minimum (#541).
    let mut wsym_times = Vec::new();
    for (_, _, q) in accuracy_points.iter().filter_map(|p| {
        let f = &engine.index.files[p.file];
        let occ = f.summary.occurrences.get(p.occ)?;
        Some((p.file, p.occ, occ.name.to_string()))
    }) {
        let prefix: String = q.chars().take(4).collect();
        let t = Instant::now();
        let _ = engine.handle_workspace_symbol(WorkspaceSymbolParams {
            query: prefix,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        wsym_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let mut dsym_times = Vec::new();
    for (fi, _) in decl_points.iter().take(100) {
        let Some(f) = engine.index.files.get(*fi) else {
            continue;
        };
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        let t = Instant::now();
        let _ = engine.handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        dsym_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Keystroke / cursor-move handlers (#493): editors fire semantic tokens, inlay hints and
    // code actions while typing, and prepareRename+rename when a rename starts. They were
    // completely untimed, so a latency regression there was invisible. Every sample goes
    // through the public `LspEngine::handle_*` entry point, never an internal helper.
    // Every distinct file that owns a sampled declaration, not the first 20: 20 samples
    // made the "p95" the second-largest observation (#541).
    let handler_files: Vec<usize> = {
        let mut seen = FxHashSet::default();
        decl_points
            .iter()
            .filter(|(fi, _)| seen.insert(*fi))
            .map(|(fi, _)| *fi)
            .collect()
    };
    let mut handler_targets: Vec<(Uri, u32)> = Vec::new();
    for fi in &handler_files {
        let Some(f) = engine.index.files.get(*fi) else {
            continue;
        };
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        // Counted outside the timed region: the handler itself must not pay for our setup.
        let last_line = std::fs::read_to_string(&f.path)
            .map(|t| t.lines().count().saturating_sub(1) as u32)
            .unwrap_or(0);
        handler_targets.push((uri, last_line));
    }
    let mut sem_times = Vec::new();
    let mut inlay_times = Vec::new();
    for (uri, last_line) in &handler_targets {
        let t = Instant::now();
        let _ = engine.handle_semantic_tokens_full(SemanticTokensParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        sem_times.push(t.elapsed().as_secs_f64() * 1000.0);
        let t = Instant::now();
        let _ = engine.handle_inlay_hints(InlayHintParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: Range::new(Position::new(0, 0), Position::new(*last_line, 0)),
            work_done_progress_params: Default::default(),
        });
        inlay_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let mut ca_queries: Vec<(Uri, Range)> = Vec::new();
    let mut rename_queries: Vec<(Uri, Position)> = Vec::new();
    for (fi, di) in &decl_points {
        let Some(f) = engine.index.files.get(*fi) else {
            continue;
        };
        let Some(d) = f.summary.decls.get(*di) else {
            continue;
        };
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        let range = span_range(&engine.index, f.id, d.name_span, &mut line_cache);
        ca_queries.push((uri.clone(), range));
        rename_queries.push((uri.clone(), range.start));
        // Quick fixes (auto-import, unused import, safe delete) are offered at reference
        // positions, not only at declaration names.
        for occ in f.summary.occurrences.iter().take(8) {
            let occ_range = span_range(&engine.index, f.id, occ.span, &mut line_cache);
            ca_queries.push((uri.clone(), occ_range));
        }
    }

    let mut ca_times = Vec::new();
    // A modern editor (Zed/Neovim) advertises code-action literal support. Without it the
    // handler drops every suggestion and the phase would measure an empty response.
    engine.set_client_capabilities(ClientCapabilities {
        text_document: Some(TextDocumentClientCapabilities {
            code_action: Some(CodeActionClientCapabilities {
                code_action_literal_support: Some(CodeActionLiteralSupport {
                    code_action_kind: CodeActionKindLiteralSupport {
                        value_set: vec![
                            "quickfix".to_string(),
                            "refactor".to_string(),
                            "source.organizeImports".to_string(),
                        ],
                    },
                }),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    });
    for (uri, range) in ca_queries.iter().take(400) {
        if ca_times.len() >= 40 {
            break;
        }
        let params = CodeActionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            range: *range,
            context: CodeActionContext {
                diagnostics: vec![],
                only: None,
                trigger_kind: None,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        };
        // Probe untimed: an empty response is an early return, not a handler latency.
        if engine
            .handle_code_action(params.clone())
            .map_or(true, |r| r.is_empty())
        {
            continue;
        }
        let t = Instant::now();
        let _ = engine.handle_code_action(params);
        ca_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }
    engine.set_client_capabilities(ClientCapabilities::default());

    // Rename is the most expensive handler, so 30 samples was both noisy and slow to
    // grow: probe every eligible position once (untimed), then cycle over them until the
    // 200-sample p95 minimum or the eligible set is exhausted (#541).
    let rename_eligible: Vec<(Uri, Position)> = rename_queries
        .iter()
        .filter(|(uri, pos)| {
            engine
                .handle_prepare_rename(TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: *pos,
                })
                .is_some()
        })
        .cloned()
        .collect();
    let mut rename_times = Vec::new();
    // Never cycle: a p95 built from duplicate observations is the max in disguise.
    for i in 0..MIN_SAMPLES_FOR_P95.min(rename_eligible.len()) {
        let Some((uri, pos)) = rename_eligible.get(i % rename_eligible.len().max(1)) else {
            break;
        };
        let tp = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position: *pos,
        };
        let t = Instant::now();
        let _ = engine.handle_prepare_rename(tp.clone());
        let _ = engine.handle_rename(RenameParams {
            text_document_position: tp,
            new_name: "knavBenchRenamed".to_string(),
            work_done_progress_params: Default::default(),
        });
        rename_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    let mut sig_queries: Vec<(Uri, Position)> = Vec::new();
    for (fi, _) in &decl_points {
        let Some(f) = engine.index.files.get(*fi) else {
            continue;
        };
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        let text = std::fs::read_to_string(&f.path).ok();
        for occ in f
            .summary
            .occurrences
            .iter()
            .filter(|o| o.kind == OccKind::Call)
            .take(2)
        {
            // The cursor has to sit inside the argument list: right after the `(` that
            // follows the callee, not on the callee itself.
            let (mut line, mut col) = (occ.span.end_line, occ.span.end_col);
            if let Some(t) = &text {
                if let Some(rel) = t
                    .get(occ.span.end_byte as usize..)
                    .and_then(|rest| rest.find('('))
                {
                    let (l, c) = byte_to_line_col(t, occ.span.end_byte as usize + rel + 1);
                    line = l;
                    col = c;
                }
            }
            sig_queries.push((
                uri.clone(),
                lsp_position(&engine.index, f.id, line, col, &mut line_cache),
            ));
        }
    }
    // Same 200-sample rule as rename: probe eligibility untimed, then cycle (#541).
    let sig_eligible: Vec<(Uri, Position)> = sig_queries
        .iter()
        .filter(|(uri, pos)| {
            engine
                .handle_signature_help(SignatureHelpParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: *pos,
                    },
                    work_done_progress_params: Default::default(),
                    context: None,
                })
                .is_some()
        })
        .cloned()
        .collect();
    let mut sig_times = Vec::new();
    for i in 0..MIN_SAMPLES_FOR_P95.min(sig_eligible.len()) {
        let Some((uri, pos)) = sig_eligible.get(i % sig_eligible.len().max(1)) else {
            break;
        };
        let params = SignatureHelpParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position: *pos,
            },
            work_done_progress_params: Default::default(),
            context: None,
        };
        let t = Instant::now();
        let _ = engine.handle_signature_help(params);
        sig_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Incremental edits through the real `didChange` handler. Mutating, so they run after
    // every read-only latency phase. Files are stratified by size instead of `take(100)`:
    // the index order is dominated by tiny generated files (#493).
    let mut edit_version = 0i32;
    let edit_candidates: Vec<(usize, u64)> = engine
        .index
        .files
        .iter()
        .filter(|f| {
            matches!(
                f.summary.language,
                SourceLanguage::Kotlin | SourceLanguage::Java
            ) && !f.is_external
        })
        .filter_map(|f| {
            std::fs::metadata(&f.path).ok().map(|m| (f.id.0 as usize, m.len()))
        })
        .collect();
    let edit_files = stratified_file_sample(&edit_candidates, 4, seed ^ 0xED17);

    let mut body_edit_times = Vec::new();
    let mut decl_edit_times = Vec::new();
    for fi in &edit_files {
        let Some(f) = engine.index.files.get(*fi) else {
            continue;
        };
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        let Some(content) = std::fs::read_to_string(&f.path).ok() else {
            continue;
        };
        let body = prepare_body_edit(&f.summary);
        let decl = prepare_decl_edit(&f.summary);
        if let Some(edit) = body {
            time_did_change(
                &mut engine,
                &uri,
                &content,
                &[edit],
                &mut edit_version,
                &mut body_edit_times,
            );
        }
        if let Some(edits) = decl {
            time_did_change(
                &mut engine,
                &uri,
                &content,
                &edits,
                &mut edit_version,
                &mut decl_edit_times,
            );
        }
    }

    // Android XML resource edit (only when the workspace has `res/` files): a
    // `didChange` on `res/values/*.xml` re-synthesises the Android resource index, which
    // the source-only edit loop never exercised.
    if let Some((path, content)) = find_android_values_xml(root).and_then(|p| {
        let text = std::fs::read_to_string(&p).ok()?;
        text.contains("</resources>").then_some((p, text))
    }) {
        if let Some(uri) = path_to_uri(&path) {
            if let Some(insert_at) = content.rfind("</resources>") {
                let before = &content[..insert_at];
                let line = before.matches('\n').count() as u32;
                let col = before
                    .rsplit('\n')
                    .next()
                    .map(|l| l.encode_utf16().count() as u32)
                    .unwrap_or(0);
                edit_version += 1;
                let t = Instant::now();
                engine.handle_did_change(DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier {
                        uri: uri.clone(),
                        version: edit_version,
                    },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: Some(Range::new(Position::new(line, col), Position::new(line, col))),
                        range_length: None,
                        text: "<string name=\"knav_bench_edit\">x</string>\n".to_string(),
                    }],
                });
                decl_edit_times.push(t.elapsed().as_secs_f64() * 1000.0);
                edit_version += 1;
                engine.handle_did_change(DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier {
                        uri,
                        version: edit_version,
                    },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: content,
                    }],
                });
            }
        }
    }

    // ---- completion: every eligible occurrence counts, resolved or not ----
    //
    // The buffer is truncated at the cursor (#491): with the full text, `identifier_around`
    // and `in_named_arg_name_slot` read the ground-truth token after the cursor and force the
    // expected label to the top. Each file is truncated per query and restored exactly once
    // afterwards, so incomplete-CST recovery is genuinely exercised and the index is back to
    // its original state before the invariant phase.
    let mut comp_times = Vec::with_capacity(completion_points.len());
    let mut comp_top1 = 0usize;
    let mut comp_top5 = 0usize;
    let mut comp_any = 0usize;
    let mut comp_total = 0usize;
    let mut comp_recip_rank = 0.0f64;
    let mut zero_prefix_member = 0usize;
    let mut zero_prefix_member_queries = 0usize;
    let mut sample_zero_prefix_misses: Vec<String> = Vec::new();
    let mut sample_misses = Vec::new();
    let mut ranks = CompletionRankStats::default();
    let mut completion_anchor_ranks = vec![0u8; completion_points.len()];
    let mut content_cache: FxHashMap<FileId, Option<String>> = FxHashMap::default();

    // Group query points by file so a single restore covers every truncated query in it.
    let mut groups: Vec<(FileId, PathBuf, String, Vec<usize>)> = Vec::new();
    let mut group_of: FxHashMap<FileId, usize> = FxHashMap::default();
    for (qi, p) in completion_points.iter().enumerate() {
        let f = &engine.index.files[p.file];
        let Some(content) = file_text_cached(&engine.index, f.id, &mut content_cache) else {
            continue;
        };
        let gi = *group_of.entry(f.id).or_insert_with(|| {
            groups.push((f.id, f.path.clone(), content, Vec::new()));
            groups.len() - 1
        });
        groups[gi].3.push(qi);
    }
    // Deterministic order: `FxHashMap` iteration order is not.
    groups.sort_by_key(|g| g.0);

    struct TypedQuery {
        qi: usize,
        truncated: String,
        zero_prefix: Option<String>,
        line: u32,
        col: u32,
        zero_col: u32,
        name: String,
        kind: OccKind,
    }

    // `f.path` is canonical while `root` may be relative: strip either spelling so the
    // sampled miss sites read as repo-relative paths (#511).
    let root_canon = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    for (fid, path, original, points) in &groups {
        // Read-only: precompute every truncated buffer while the file summary still matches
        // `original` (occurrence indices shift as soon as the file is re-parsed).
        let mut queries: Vec<TypedQuery> = Vec::with_capacity(points.len());
        for &qi in points {
            let p = &completion_points[qi];
            let Some(occ) = engine.index.files[p.file].summary.occurrences.get(p.occ) else {
                continue;
            };
            let prefix_len = (occ.name.len() / 2).clamp(1, 3);
            let zero_prefix = matches!(occ.kind, OccKind::MemberCall | OccKind::MemberAccess)
                .then(|| truncate_for_typing_completion(original, occ, 0));
            queries.push(TypedQuery {
                qi,
                truncated: truncate_for_typing_completion(original, occ, prefix_len),
                zero_prefix,
                line: occ.span.start_line,
                col: occ.span.start_col + prefix_len as u32,
                zero_col: occ.span.start_col,
                name: occ.name.to_string(),
                kind: occ.kind,
            });
        }

        // Mutating: the index holds the truncated text while `complete_at` runs, so what is
        // measured is the parser's error recovery (unclosed blocks, dangling receivers), not
        // a lookup against the answer.
        for q in &queries {
            let _ = engine.index.update_file(path, &q.truncated);
            let prefix_len = (q.name.len() / 2).clamp(1, 3);
            let expected = if q.kind == OccKind::NamedArg {
                format!("{} =", q.name)
            } else {
                q.name.clone()
            };
            // complete_at takes a UTF-8 byte column and the name is ASCII, so this is exact.
            let t = Instant::now();
            let res = complete_at(&engine.index, *fid, &q.truncated, q.line, q.col);
            comp_times.push(t.elapsed().as_secs_f64() * 1000.0);
            comp_total += 1;
            if let Some(pos) = res.items.iter().position(|c| c.label == expected) {
                comp_any += 1;
                comp_recip_rank += 1.0 / (pos as f64 + 1.0);
                if pos < 5 {
                    comp_top5 += 1;
                }
                if pos == 0 {
                    comp_top1 += 1;
                }
                ranks.record(q.kind, &expected, &q.name[..prefix_len], Some(pos));
                completion_anchor_ranks[q.qi] = (pos + 1).min(u8::MAX as usize) as u8;
            } else if sample_misses.len() < 15 {
                sample_misses.push(format!(
                    "{:?}:{} (prefix={})",
                    q.kind,
                    expected,
                    &q.name[..prefix_len]
                ));
            }
            // `expr.|` trigger mode: an empty prefix right after the receiver dot.
            if let Some(zero) = &q.zero_prefix {
                let _ = engine.index.update_file(path, zero);
                let res = complete_at(&engine.index, *fid, zero, q.line, q.zero_col);
                zero_prefix_member_queries += 1;
                if res.items.first().is_some_and(|c| c.label == q.name) {
                    zero_prefix_member += 1;
                } else if sample_zero_prefix_misses.len() < 15 {
                    let rank = res
                        .items
                        .iter()
                        .position(|c| c.label == q.name)
                        .map(|p| p + 1)
                        .unwrap_or(0);
                    let top: Vec<&str> = res
                        .items
                        .iter()
                        .take(5)
                        .map(|c| c.label.as_str())
                        .collect();
                    // Include the site so a miss can be opened and fixed: a bare symbol name
                    // is not enough to find the receiver expression that lost its type (#511).
                    let rel = path
                        .strip_prefix(root)
                        .or_else(|_| path.strip_prefix(root_canon.as_path()))
                        .unwrap_or(path);
                    sample_zero_prefix_misses.push(format_zero_prefix_miss(
                        &rel.display().to_string(),
                        q.line + 1,
                        q.kind,
                        &q.name,
                        rank,
                        &top,
                    ));
                }
            }
        }
        let _ = engine.index.update_file(path, original);
    }
    let mrr = if comp_total == 0 {
        0.0
    } else {
        comp_recip_rank / comp_total as f64
    };
    let completion = CompletionStats {
        queries: comp_total,
        top1_hits: comp_top1,
        top5_hits: comp_top5,
        any_hits: comp_any,
        top1_pct: pct(comp_top1, comp_total),
        top5_pct: pct(comp_top5, comp_total),
        any_pct: pct(comp_any, comp_total),
        mrr: round3(mrr),
        latency: summarize_latencies(&mut comp_times),
        sample_misses,
        rank_histogram: ranks.rank_histogram,
        sample_rank_misses: ranks.sample_rank_misses,
        zero_prefix_member,
        zero_prefix_member_queries,
        zero_prefix_member_pct: pct(zero_prefix_member, zero_prefix_member_queries),
        sample_zero_prefix_misses,
    };

    // ---- correctness invariants ----
    let invariants = {
        let mut inv = run_invariants(
            &mut engine,
            root,
            &accuracy_points,
            &correctness_points,
            &i1_target_points,
            &mut line_cache,
            &mut content_cache,
        );
        // Unfiltered divergence (#492): `run_invariants` only sees the correctness sample,
        // which is pre-filtered to Strict workspace hits, so its own count is always 0.
        // The full-population mismatch from `compute_resolution_stats` is the real signal.
        inv.lenient_strict_divergence = resolution.lenient_strict_target_mismatch;
        inv
    };

    // Post-churn RSS (#493): 200 identifier-mutating edits on one file. Every rename interns
    // a fresh symbol and retires the old posting, so the live set after the churn is what a
    // long editing session actually reaches; a single warm sample cannot see it.
    let mut churn_version = edit_version;
    let churn_target = edit_files.iter().copied().find_map(|fi| {
        let f = engine.index.files.get(fi)?;
        let d = f.summary.decls.iter().find(|d| {
            d.name.len() >= 4
                && d.name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
        })?;
        let uri = path_to_uri(&f.path)?;
        let content = std::fs::read_to_string(&f.path).ok()?;
        Some((uri, content, d.name_span, d.name.len()))
    });
    if let Some((uri, content, span, len)) = churn_target {
        // `churn_name` keeps the length constant, so the span stays valid across all edits.
        for i in 0..200 {
            churn_version += 1;
            engine.handle_did_change(DidChangeTextDocumentParams {
                text_document: VersionedTextDocumentIdentifier {
                    uri: uri.clone(),
                    version: churn_version,
                },
                content_changes: vec![TextDocumentContentChangeEvent {
                    range: Some(span_to_utf16_range(&content, span)),
                    range_length: None,
                    text: churn_name(i, len),
                }],
            });
        }
        churn_version += 1;
        engine.handle_did_change(DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier {
                uri,
                version: churn_version,
            },
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: content,
            }],
        });
    }
    let post_churn_rss_mb = current_rss_mb();
    let rss_delta_mb = rss_delta(warm_rss_mb, post_churn_rss_mb);

    Ok(BenchmarkReport {
        root: root.display().to_string(),
        modules: stats.module_count,
        files: stats.file_count,
        decls: stats.decl_count,
        binary_classes: stats.binary_class_count,
        android_resources: stats.android_resource_count,
        cold_index_ms: round2(cold_index_ms),
        warm_index_ms: round2(warm_index_ms),
        rss_mb: rss_mb.map(round2),
        cold_peak_rss_mb: cold_peak_rss_mb.map(round2),
        warm_rss_mb: warm_rss_mb.map(round2),
        post_churn_rss_mb: post_churn_rss_mb.map(round2),
        rss_delta_mb,
        resolution,
        artifact_resolution,
        completion,
        definition: summarize_latencies(&mut def_times),
        references: summarize_latencies(&mut ref_times),
        hover: summarize_latencies(&mut hover_times),
        workspace_symbol: summarize_latencies(&mut wsym_times),
        document_symbol: summarize_latencies(&mut dsym_times),
        incremental_edit: summarize_latencies(&mut body_edit_times),
        incremental_decl_edit: summarize_latencies(&mut decl_edit_times),
        semantic_tokens: summarize_latencies(&mut sem_times),
        inlay_hint: summarize_latencies(&mut inlay_times),
        code_action: summarize_latencies(&mut ca_times),
        signature_help: summarize_latencies(&mut sig_times),
        rename: summarize_latencies(&mut rename_times),
        invariants,
        seed,
        sample_fingerprint: sample_fp,
        completion_fingerprint: completion_fp,
        correctness_fingerprint: correctness_fp,
        completion_anchors,
        correctness_anchors,
        completion_anchor_ranks,
        machine: machine_fingerprint(),
    })
}

fn pct(hits: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        round2((hits as f64 / total as f64) * 100.0)
    }
}

/// One sampled `expr.|` miss, with the site so the receiver expression can be opened.
///
/// `rank` is 1-based (`0` = the expected member was not offered at all).
fn format_zero_prefix_miss(
    rel_path: &str,
    line: u32,
    kind: OccKind,
    name: &str,
    rank: usize,
    top: &[&str],
) -> String {
    format!(
        "{kind:?}:{name} at {rel_path}:{line} (prefix=., rank={rank}, top=[{}])",
        top.join(",")
    )
}

// ---------------------------------------------------------------------------
// Correctness invariants
// ---------------------------------------------------------------------------

const I1: &str = "I1_strict_definition_roundtrip";
const I2: &str = "I2_reference_completeness";
const I3: &str = "I3_rename_contract";
const I4: &str = "I4_negative_control";
const I5: &str = "I5_utf16_position_roundtrip";

struct InvAcc {
    id: &'static str,
    passed: usize,
    total: usize,
    covered: usize,
    failures: Vec<String>,
    notes: Vec<String>,
}

impl InvAcc {
    fn new(id: &'static str) -> Self {
        Self {
            id,
            passed: 0,
            total: 0,
            covered: 0,
            failures: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn check(&mut self, ok: bool, label: impl FnOnce() -> String) {
        self.check_covered(ok, true, label);
    }

    /// Record a check plus whether it actually examined an oracle hit. `covered` is what
    /// the ratchet compares: a vacuous 60/60 (zero hits) must not look like a full pass.
    fn check_covered(&mut self, ok: bool, covered: bool, label: impl FnOnce() -> String) {
        self.total += 1;
        if covered {
            self.covered += 1;
        }
        if ok {
            self.passed += 1;
        } else if self.failures.len() < 10 {
            self.failures.push(label());
        }
    }
}

fn same_span(a: &TextSpan, b: &TextSpan) -> bool {
    a.start_byte == b.start_byte && a.end_byte == b.end_byte
}

/// I2 family membership: a declaration is only the same declaration when both its
/// file identity and its name span match. Identical byte offsets in a different
/// module (the synthetic generator emits the same shapes everywhere) are not family.
fn family_contains(family: &FxHashSet<(FileId, TextSpan)>, file: FileId, span: TextSpan) -> bool {
    family.contains(&(file, span))
}

fn span_in(list: &[(PathBuf, TextSpan)], path: &Path, span: TextSpan) -> bool {
    list.iter().any(|(p, s)| p == path && same_span(s, &span))
}

/// Whether an LSP location is exactly the declaration site (file + name span) of `did`.
fn location_is_decl(
    idx: &WorkspaceIndex,
    did: DeclId,
    loc: &Location,
    line_cache: &mut LineCache,
) -> bool {
    let d = idx.decl(did);
    knav_lsp::uri_to_path(&loc.uri).as_deref() == Some(idx.file(did.file).path.as_path())
        && loc.range == span_range(idx, did.file, d.name_span, line_cache)
}

/// Whether `loc` is the declaration of a constructor owned by `owner`. A constructor call
/// (`new ErrorInfo(...)`) resolves Strict to the owning type so references/rename stay unified
/// with it, while the Lenient definition handler jumps to the constructor declaration (#494).
fn location_is_owned_constructor(
    idx: &WorkspaceIndex,
    owner: DeclId,
    loc: &Location,
    line_cache: &mut LineCache,
) -> bool {
    idx.file(owner.file)
        .summary
        .decls
        .iter()
        .enumerate()
        .any(|(i, cd)| {
            cd.kind == DeclKind::Constructor
                && cd.parent_idx == Some(owner.idx)
                && location_is_decl(
                    idx,
                    DeclId {
                        file: owner.file,
                        idx: i as u32,
                    },
                    loc,
                    line_cache,
                )
        })
}

/// `textDocument/definition` is the Lenient resolver by design (AGENTS.md §3.1): a call on a
/// local whose type declares `operator fun invoke` jumps to `invoke`, not to the local. That is
/// a documented Lenient redirect, so the I1 local oracle accepts it only when the returned
/// location is the real `invoke` declaration - it never drops the round-trip check (#494).
fn lenient_invoke_redirect(
    idx: &WorkspaceIndex,
    lenient: &Option<ResolvedTarget>,
    loc: &Location,
    line_cache: &mut LineCache,
) -> bool {
    match lenient {
        Some(ResolvedTarget::WorkspaceDecl(did)) => {
            let d = idx.decl(*did);
            d.kind == DeclKind::Function
                && d.name == "invoke"
                && location_is_decl(idx, *did, loc, line_cache)
        }
        _ => false,
    }
}

fn refs_contain(refs: &[knav_resolve::ReferenceLocation], path: &Path, span: TextSpan) -> bool {
    refs.iter()
        .any(|r| r.path == path && same_span(&r.span, &span))
}

fn first_definition_location(resp: GotoDefinitionResponse) -> Option<Location> {
    match resp {
        GotoDefinitionResponse::Scalar(l) => Some(l),
        GotoDefinitionResponse::Array(v) => v.into_iter().next(),
        GotoDefinitionResponse::Link(v) => v.into_iter().next().map(|l| Location {
            uri: l.target_uri,
            range: l.target_range,
        }),
    }
}

/// Drive the real `textDocument/definition` handler for one occurrence and return its first
/// location. Shared by the I1 oracles so every target kind goes through the same LSP path.
fn definition_location_at(
    engine: &mut LspEngine,
    fid: FileId,
    path: &Path,
    occ: &IdentOccurrence,
    line_cache: &mut LineCache,
) -> Option<Location> {
    let uri = path_to_uri(path)?;
    let pos = lsp_position(
        &engine.index,
        fid,
        occ.span.start_line,
        occ.span.start_col,
        line_cache,
    );
    engine
        .handle_definition(GotoDefinitionParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri },
                position: pos,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        })
        .and_then(first_definition_location)
}

fn word_boundary_hits(text: &str, name: &str) -> Vec<usize> {
    if name.is_empty() {
        return Vec::new();
    }
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = text[start..].find(name) {
        let pos = start + rel;
        let end = pos + name.len();
        let before_ok = pos == 0 || {
            let c = text[..pos].chars().next_back().unwrap_or(' ');
            !(c.is_alphanumeric() || c == '_')
        };
        let after_ok = end >= bytes.len() || {
            let c = text[end..].chars().next().unwrap_or(' ');
            !(c.is_alphanumeric() || c == '_')
        };
        if before_ok && after_ok {
            out.push(pos);
        }
        start = pos + name.len().max(1);
    }
    out
}

fn byte_to_line_col(text: &str, byte: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut last_nl = 0usize;
    for (i, b) in text.as_bytes()[..byte.min(text.len())].iter().enumerate() {
        if *b == b'\n' {
            line += 1;
            last_nl = i + 1;
        }
    }
    (line, (byte - last_nl) as u32)
}

/// `foo` -> `Foo`, used to derive Java bean accessor names.
fn capitalize_ident(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Java callers reach a Kotlin/Java property `foo` through `getFoo()` / `setFoo()` / `isFoo()`.
/// I2 searches these names too, otherwise a reference that only exists in Java is invisible
/// to the completeness oracle (#493).
fn java_accessor_names(name: &str) -> Vec<String> {
    let cap = capitalize_ident(name);
    vec![format!("get{cap}"), format!("set{cap}"), format!("is{cap}")]
}

/// Whether a candidate file can unqualifiedly name `target_name` from `target_pkg`: same
/// package, or an explicit (possibly aliased) import of the target. Wildcard imports are
/// deliberately not scope: they make almost every file a candidate and turn unrelated
/// homonyms into false I2 failures.
fn file_brings_target_in_scope(
    file_pkg: &str,
    imports: &[ImportDecl],
    target_pkg: &str,
    target_name: &str,
) -> bool {
    if file_pkg == target_pkg {
        return true;
    }
    imports.iter().any(|imp| {
        if imp.is_wildcard {
            return false;
        }
        imp.alias.as_deref() == Some(target_name)
            || imp.path == target_name
            || imp.path.ends_with(&format!(".{target_name}"))
    })
}

/// Canonical form of a rename plan: file operations plus text edits, sorted and deduped so
/// two plans can be compared independently of emission order.
fn normalize_rename_edits(edits: &[knav_resolve::RenameEdit]) -> Vec<(PathBuf, u32, u32, String)> {
    let mut out: Vec<(PathBuf, u32, u32, String)> = edits
        .iter()
        .map(|e| match &e.file_rename {
            Some((from, to)) => (
                from.clone(),
                u32::MAX,
                u32::MAX,
                format!("rename->{}", to.display()),
            ),
            None => (
                e.path.clone(),
                e.span.start_byte,
                e.span.end_byte,
                e.new_text.clone(),
            ),
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Flatten a `WorkspaceEdit` into text edits (plain `changes` plus `documentChanges`).
fn workspace_edit_text_edits(edit: &WorkspaceEdit) -> Vec<TextEdit> {
    let mut out: Vec<TextEdit> = Vec::new();
    if let Some(changes) = &edit.changes {
        for edits in changes.values() {
            out.extend(edits.iter().cloned());
        }
    }
    match &edit.document_changes {
        Some(DocumentChanges::Edits(edits)) => {
            for e in edits {
                out.extend(e.edits.iter().filter_map(|one| match one {
                    OneOf::Left(t) => Some(t.clone()),
                    OneOf::Right(a) => Some(a.text_edit.clone()),
                }));
            }
        }
        Some(DocumentChanges::Operations(ops)) => {
            for op in ops {
                if let DocumentChangeOperation::Edit(e) = op {
                    out.extend(e.edits.iter().filter_map(|one| match one {
                        OneOf::Left(t) => Some(t.clone()),
                        OneOf::Right(a) => Some(a.text_edit.clone()),
                    }));
                }
            }
        }
        None => {}
    }
    out
}

/// Independent UTF-16 sanity check of an LSP position against the file text: the position
/// must map to a char boundary and round-trip back to the same UTF-16 column.
fn utf16_position_roundtrips(text: &str, pos: Position) -> bool {
    let Some(line) = knav_lsp::utf16::nth_line(text, pos.line) else {
        return false;
    };
    let byte = knav_lsp::utf16::utf16_to_utf8_col(line, pos.character);
    line.is_char_boundary(byte as usize)
        && knav_lsp::utf16::utf8_to_utf16_col(line, byte) == pos.character
}

/// Decode LSP relative semantic-token deltas into absolute `(line, start, length)` UTF-16
/// positions and verify each token against the text without going through `LineIndex`:
/// the start must be a real UTF-16 column and `length` must land exactly on a char boundary.
/// This is what catches a wrong delta or a byte-vs-UTF-16 length (#493).
fn semantic_token_deltas_are_utf16_consistent(
    text: &str,
    data: &[SemanticToken],
) -> std::result::Result<usize, String> {
    let mut line = 0u32;
    let mut start = 0u32;
    let mut checked = 0usize;
    for (i, t) in data.iter().enumerate() {
        if i == 0 || t.delta_line > 0 {
            line += t.delta_line;
            start = t.delta_start;
        } else {
            start += t.delta_start;
        }
        let Some(line_text) = knav_lsp::utf16::nth_line(text, line) else {
            return Err(format!("token {i} on missing line {line}"));
        };
        let byte = knav_lsp::utf16::utf16_to_utf8_col(line_text, start);
        if !line_text.is_char_boundary(byte as usize) {
            return Err(format!("token {i} start {start} is not a char boundary"));
        }
        if knav_lsp::utf16::utf8_to_utf16_col(line_text, byte) != start {
            return Err(format!("token {i} start {start} does not round-trip"));
        }
        let mut units = 0u32;
        for ch in line_text[byte as usize..].chars() {
            if units == t.length {
                break;
            }
            units += ch.len_utf16() as u32;
            if units > t.length {
                return Err(format!(
                    "token {i} length {} splits a surrogate pair at {start}",
                    t.length
                ));
            }
        }
        if units != t.length {
            return Err(format!(
                "token {i} length {} exceeds the line at {start}",
                t.length
            ));
        }
        checked += 1;
    }
    Ok(checked)
}

/// I1 binary oracle: the target FQN must be reachable in the binary index and the selected
/// member (by index when present, else by name) must exist with the expected name.
fn binary_symbol_is_reachable(
    binary: &knav_binary::BinaryIndex,
    fqn: &str,
    member_name: Option<&str>,
    member_index: Option<u32>,
) -> std::result::Result<String, String> {
    let Some(cls) = binary.lookup_fqn(fqn) else {
        return Err(format!("fqn {fqn} is not in the binary index"));
    };
    match member_name {
        Some(name) => match member_index {
            Some(i) => match cls.members.get(i as usize) {
                Some(m) if m.name.as_ref() == name => Ok(name.to_string()),
                Some(m) => Err(format!(
                    "member index {i} is `{}`, expected `{name}`",
                    m.name
                )),
                None => Err(format!("member index {i} out of range on {fqn}")),
            },
            None => {
                if cls.members.iter().any(|m| m.name.as_ref() == name) {
                    Ok(name.to_string())
                } else {
                    Err(format!("member `{name}` missing from {fqn}"))
                }
            }
        },
        None => Ok(cls.simple_name.clone()),
    }
}

/// Extended I1 coverage (#493): `WorkspaceDecl` is already checked in the main loop, so
/// this verifies the other target kinds that have a hermetic oracle: binary symbols
/// (reachable FQN/member + materialized definition line), local variables (binding identity,
/// span text and definition range) and Android resources (index lookup + declaration line).
/// Kinds without a hermetic oracle are reported once instead of silently passing.
fn run_i1_extra_targets(
    engine: &mut LspEngine,
    root: &Path,
    points: &[SamplePoint],
    acc: &mut InvAcc,
    line_cache: &mut LineCache,
    content_cache: &mut FxHashMap<FileId, Option<String>>,
) {
    let mut skipped: Vec<&'static str> = Vec::new();
    for p in points {
        let Some(f) = engine.index.files.get(p.file) else {
            continue;
        };
        let Some(occ) = f.summary.occurrences.get(p.occ).cloned() else {
            continue;
        };
        let fid = f.id;
        let path = f.path.clone();
        let Some(target) =
            resolve_occurrence_with_mode(&engine.index, fid, &occ, ResolveMode::Strict)
        else {
            continue;
        };
        let prefix = format!(
            "{}:{}:{} `{}`",
            rel_path(root, &path),
            occ.span.start_line,
            occ.span.start_col,
            occ.name
        );
        match &target {
            // Already covered by the main I1 loop.
            ResolvedTarget::WorkspaceDecl(_) => {}
            ResolvedTarget::BinarySymbol {
                fqn,
                member_name,
                member_index,
            } => {
                let reachable = binary_symbol_is_reachable(
                    &engine.index.binary,
                    fqn,
                    member_name.as_deref(),
                    *member_index,
                );
                let def = definition_location_at(engine, fid, &path, &occ, line_cache);
                let def_ok = match (&reachable, &def) {
                    (Ok(expected), Some(loc)) => knav_lsp::uri_to_path(&loc.uri)
                        .and_then(|lp| std::fs::read_to_string(&lp).ok())
                        .and_then(|text| {
                            text.lines()
                                .nth(loc.range.start.line as usize)
                                .map(|line| line.contains(expected.as_str()))
                        })
                        .unwrap_or(false),
                    _ => false,
                };
                let detail = match &reachable {
                    Ok(e) => e.clone(),
                    Err(e) => e.clone(),
                };
                acc.check(reachable.is_ok() && def_ok, || {
                    format!(
                        "{prefix} binary {fqn} member={member_name:?} idx={member_index:?} reachable={detail} def_ok={def_ok}"
                    )
                });
            }
            ResolvedTarget::LocalVar {
                file,
                binding_idx,
                name,
                span,
            } => {
                let target_file = engine.index.file(*file);
                let target_path = target_file.path.clone();
                let binding = target_file.summary.locals.get(*binding_idx);
                let binding_ok = binding.is_some_and(|b| {
                    b.name == *name
                        && b.decl_span == *span
                        && b.scope_span.start_byte <= span.start_byte
                        && span.end_byte <= b.scope_span.end_byte
                });
                let text =
                    file_text_cached(&engine.index, *file, content_cache).unwrap_or_default();
                // Synthetic implicit bindings (lambda `it`, accessor `field`) have no
                // declaration token: their `decl_span` is the whole lambda/accessor scope by
                // design, so slicing it can never equal the name. For those - and only when
                // the span really is the synthetic scope span - verify the textual *use site*
                // instead. Implicit bindings with a real declaration token (Java record
                // compact-constructor parameters point at the record component) keep the
                // strict declaration-text check (#494).
                let decl_text_ok = text.get(span.start_byte as usize..span.end_byte as usize)
                    == Some(name.as_str());
                let synthetic_implicit = binding.is_some_and(|b| {
                    b.is_implicit && b.decl_span.start_byte == b.scope_span.start_byte
                        && b.decl_span.end_byte == b.scope_span.end_byte
                });
                let use_text_ok = text
                    .get(occ.span.start_byte as usize..occ.span.end_byte as usize)
                    == Some(name.as_str());
                let text_ok = decl_text_ok || (synthetic_implicit && use_text_ok);
                let loc = definition_location_at(engine, fid, &path, &occ, line_cache);
                let lenient = resolve_occurrence(&engine.index, fid, &occ);
                let direct_ok = loc.as_ref().is_some_and(|l| {
                    knav_lsp::uri_to_path(&l.uri).as_deref() == Some(target_path.as_path())
                        && l.range == span_range(&engine.index, *file, *span, line_cache)
                });
                let invoke_redirect = loc.as_ref().is_some_and(|l| {
                    lenient_invoke_redirect(&engine.index, &lenient, l, line_cache)
                });
                if invoke_redirect && !direct_ok {
                    acc.notes.push(format!(
                        "{prefix}: definition follows the documented Lenient `invoke` redirect"
                    ));
                }
                let def_ok = direct_ok || invoke_redirect;
                acc.check(binding_ok && text_ok && def_ok, || {
                    format!(
                        "{prefix} local binding={binding_idx} binding_ok={binding_ok} text_ok={text_ok} def_ok={def_ok}"
                    )
                });
            }
            ResolvedTarget::AndroidResource {
                namespace,
                kind,
                name,
                entries,
                is_kind,
            } => {
                let entries_ok = entries
                    .iter()
                    .all(|e| e.kind == *kind && (*is_kind || e.name == *name));
                let lookup_n = engine
                    .index
                    .android_res
                    .lookup(namespace.as_deref(), *kind, name, &[])
                    .len();
                let def = definition_location_at(engine, fid, &path, &occ, line_cache);
                let def_ok = if entries.is_empty() {
                    // `R.<kind>` with no indexed resource has no declaration to point at;
                    // `None` is the documented answer, not a failure.
                    *is_kind && def.is_none()
                } else {
                    def.is_some_and(|l| {
                        let Some(lp) = knav_lsp::uri_to_path(&l.uri) else {
                            return false;
                        };
                        entries
                            .iter()
                            .any(|e| e.file == lp && l.range.start.line == e.line)
                    })
                };
                let ok = entries_ok && def_ok && (*is_kind || lookup_n > 0);
                let covered = !entries.is_empty() || !*is_kind;
                acc.check_covered(ok, covered, || {
                    format!(
                        "{prefix} android {kind:?} `{name}` entries={} lookup={lookup_n} kind={is_kind} entries_ok={entries_ok} def_ok={def_ok}",
                        entries.len()
                    )
                });
            }
            ResolvedTarget::NamedParam { .. } => skipped.push("NamedParam"),
            ResolvedTarget::TypeParam { .. } => skipped.push("TypeParam"),
            ResolvedTarget::FileFacade { .. } => skipped.push("FileFacade"),
            ResolvedTarget::AndroidNamespace { .. } => skipped.push("AndroidNamespace"),
        }
    }
    skipped.sort();
    skipped.dedup();
    for kind in skipped {
        acc.notes.push(format!(
            "I1: skipped {kind} targets: no hermetic oracle wired for that kind yet"
        ));
    }
}

fn run_invariants(
    engine: &mut LspEngine,
    root: &Path,
    accuracy_points: &[SamplePoint],
    correctness_points: &[SamplePoint],
    i1_target_points: &[SamplePoint],
    line_cache: &mut LineCache,
    content_cache: &mut FxHashMap<FileId, Option<String>>,
) -> InvariantReport {
    let mut accs = vec![
        InvAcc::new(I1),
        InvAcc::new(I2),
        InvAcc::new(I3),
        InvAcc::new(I4),
        InvAcc::new(I5),
    ];
    let mut divergence = 0usize;

    // Collected reference spans for the negative control (I4).
    let mut all_ref_spans: Vec<(PathBuf, TextSpan)> = Vec::new();
    let mut unresolved_spans: Vec<(PathBuf, TextSpan)> = Vec::new();

    for (n, p) in correctness_points.iter().enumerate() {
        let f = &engine.index.files[p.file];
        let Some(occ) = f.summary.occurrences.get(p.occ).cloned() else {
            continue;
        };
        let fid = f.id;
        let path = f.path.clone();
        let ws_target = resolve_occurrence_with_mode(&engine.index, fid, &occ, ResolveMode::Strict);
        let Some(ResolvedTarget::WorkspaceDecl(d)) = ws_target else {
            continue;
        };
        let refs_all = find_references_for_decl(&engine.index, d, true);
        let refs_nd = find_references_for_decl(&engine.index, d, false);
        let family: FxHashSet<(FileId, TextSpan)> = refs_all
            .iter()
            .filter(|r| r.is_declaration)
            .filter_map(|r| r.file_id.map(|f| (f, r.span)))
            .collect();
        all_ref_spans.extend(refs_all.iter().map(|r| (r.path.clone(), r.span)));

        // Lenient/Strict divergence (reported only).
        let lenient = resolve_occurrence(&engine.index, fid, &occ);
        let diverged = match (&lenient, &ws_target) {
            (Some(ResolvedTarget::WorkspaceDecl(a)), Some(ResolvedTarget::WorkspaceDecl(b))) => {
                a != b
            }
            (None, Some(_)) => true,
            _ => false,
        };
        if diverged {
            divergence += 1;
        }

        // I1: strict round-trip, family-relative.
        {
            let loc = definition_location_at(engine, fid, &path, &occ, line_cache);
            let decl_ok = loc.as_ref().map_or(false, |l| {
                let Some(lp) = knav_lsp::uri_to_path(&l.uri) else {
                    return false;
                };
                refs_all.iter().any(|r| {
                    r.is_declaration
                        && r.path == lp
                        && r.file_id.is_some_and(|f| {
                            span_range(&engine.index, f, r.span, line_cache) == l.range
                        })
                })
            });
            // A constructor call (`new ErrorInfo(...)`) resolves Strict to the owning type so
            // references/rename stay unified with it, while the Lenient definition handler
            // jumps to the constructor declaration. Accept that only when the returned location
            // is the declaration of a constructor really owned by the Strict target (#494).
            let constructor_redirect = loc.as_ref().is_some_and(|l| {
                location_is_owned_constructor(&engine.index, d, l, line_cache)
            });
            if constructor_redirect {
                accs[0].notes.push(format!(
                    "{}:{}:{} `{}`: definition follows the documented Lenient constructor redirect",
                    rel_path(root, &path),
                    occ.span.start_line,
                    occ.span.start_col,
                    occ.name
                ));
            }
            let def_ok = decl_ok || constructor_redirect;
            let in_refs = refs_contain(&refs_nd, &path, occ.span);
            let label = format!(
                "{}:{}:{} `{}` def_ok={} in_refs={}",
                rel_path(root, &path),
                occ.span.start_line,
                occ.span.start_col,
                occ.name,
                def_ok,
                in_refs
            );
            accs[0].check(def_ok && in_refs, || label);
        }

        // I2: independent completeness oracle over candidate files.
        {
            let name = engine.index.decl(d).name.clone();
            let target_pkg = engine.index.file(d.file).summary.package.clone();
            let mut candidates: Vec<FileId> = Vec::new();
            if let Some(set) = engine.index.ident_to_files.get(&Symbol::intern(&name)) {
                candidates.extend(set.iter().copied());
            }
            // Import aliases: `import a.b.Real as Alias` puts the file in `alias_to_files`
            // under the target name, which `ident_to_files` alone misses (#493).
            if let Some(set) = engine.index.alias_to_files.get(&name) {
                candidates.extend(set.iter().copied());
            }
            for r in &refs_all {
                if let Some(f) = r.file_id {
                    candidates.push(f);
                }
            }
            candidates.push(fid);
            candidates.sort_by_key(|c| c.0);
            candidates.dedup();
            let candidate_count = candidates.len();
            let mut hits_checked = 0usize;
            let mut missing = 0usize;
            let mut missing_detail: Option<String> = None;
            let mut strict_false_negatives = 0usize;
            let mut strict_fn_detail: Option<String> = None;
            let mut truncated = false;
            'files: for fid in candidates.into_iter().take(50) {
                let Some(file) = engine.index.get_file(fid) else {
                    continue;
                };
                if file.is_external {
                    continue;
                }
                let Some(text) = file_text_cached(&engine.index, fid, content_cache) else {
                    continue;
                };
                // Java reaches properties through bean accessors; search those names only
                // in Java files so Kotlin `getFoo` methods are not mistaken for `foo` uses.
                let mut search_names = vec![name.clone()];
                if file.summary.language == SourceLanguage::Java {
                    search_names.extend(java_accessor_names(&name));
                }
                let in_scope = file_brings_target_in_scope(
                    &file.summary.package,
                    &file.summary.imports,
                    &target_pkg,
                    &name,
                );
                let mut occ_by_start: FxHashMap<u32, Vec<usize>> = FxHashMap::default();
                for (oi, o) in file.summary.occurrences.iter().enumerate() {
                    occ_by_start.entry(o.span.start_byte).or_default().push(oi);
                }
                for searched in &search_names {
                    for hit in word_boundary_hits(&text, searched) {
                        if hits_checked >= 500 {
                            truncated = true;
                            break 'files;
                        }
                        // A textual hit in a comment/string has no indexed occurrence and
                        // is not a Strict false negative: only real occurrences count.
                        let Some(ois) = occ_by_start.get(&(hit as u32)) else {
                            continue;
                        };
                        let Some(oi) = ois
                            .iter()
                            .copied()
                            .find(|&i| file.summary.occurrences[i].name.as_str() == searched)
                        else {
                            continue;
                        };
                        hits_checked += 1;
                        let hit_occ = &file.summary.occurrences[oi];
                        let (line, col) = byte_to_line_col(&text, hit);
                        match resolve_at_with_mode(
                            &engine.index,
                            fid,
                            line,
                            col,
                            ResolveMode::Strict,
                        ) {
                            Some(ResolvedTarget::WorkspaceDecl(dd)) => {
                                let dd_span = engine.index.decl(dd).name_span;
                                if family_contains(&family, dd.file, dd_span) {
                                    let hit_span = TextSpan {
                                        start_byte: hit_occ.span.start_byte,
                                        end_byte: hit_occ.span.end_byte,
                                        start_line: hit_occ.span.start_line,
                                        start_col: hit_occ.span.start_col,
                                        end_line: hit_occ.span.end_line,
                                        end_col: hit_occ.span.end_col,
                                    };
                                    if !refs_contain(
                                        &refs_all,
                                        &engine.index.file(fid).path,
                                        hit_span,
                                    ) {
                                        missing += 1;
                                        if missing_detail.is_none() {
                                            missing_detail = Some(format!(
                                                "{}:{}:{}",
                                                rel_path(root, &engine.index.file(fid).path),
                                                line,
                                                col
                                            ));
                                        }
                                    }
                                }
                            }
                            None if in_scope => {
                                // An in-scope occurrence that Strict cannot resolve is a
                                // genuine false negative, not an ignorable miss (#493).
                                strict_false_negatives += 1;
                                if strict_fn_detail.is_none() {
                                    strict_fn_detail = Some(format!(
                                        "{}:{}:{} `{}`",
                                        rel_path(root, &engine.index.file(fid).path),
                                        line,
                                        col,
                                        searched
                                    ));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            if candidate_count > 50 {
                accs[1].notes.push(format!(
                    "{}: file cap reached (50 of {} candidates) while checking `{name}`",
                    rel_path(root, &path),
                    candidate_count
                ));
            }
            if truncated {
                accs[1].notes.push(format!(
                    "{}: hit cap reached (500) while checking `{name}`",
                    rel_path(root, &path)
                ));
            }
            let label = format!(
                "{}: `{}` missing={} strict_false_negative={} checked={} first={} first_fn={}",
                rel_path(root, &path),
                name,
                missing,
                strict_false_negatives,
                hits_checked,
                missing_detail.unwrap_or_default(),
                strict_fn_detail.unwrap_or_default()
            );
            if hits_checked == 0 {
                accs[1].notes.push(format!(
                    "{}: no oracle hits for `{name}`",
                    rel_path(root, &path)
                ));
            }
            accs[1].check_covered(
                missing == 0 && strict_false_negatives == 0,
                hits_checked > 0,
                || label,
            );
        }

        // I3: rename contract on a bounded subset.
        if n < 20 {
            let name = engine.index.decl(d).name.clone();
            let new_name = format!("{name}Renamed");
            let cursor = (
                engine.index.decl(d).name_span.start_line,
                engine.index.decl(d).name_span.start_col,
            );
            match plan_rename(&engine.index, d.file, cursor.0, cursor.1, &new_name) {
                Ok(edits) => {
                    let mut unclassified = 0usize;
                    let mut uncovered = 0usize;
                    for r in &refs_all {
                        if edits
                            .iter()
                            .any(|e| e.path == r.path && same_span(&e.span, &r.span))
                        {
                            continue;
                        }
                        uncovered += 1;
                        let external = engine
                            .index
                            .file_id_for_path(&r.path)
                            .map_or(false, |fid| engine.index.file(fid).is_external);
                        let text = file_text_cached(
                            &engine.index,
                            engine.index.file_id_for_path(&r.path).unwrap_or(FileId(0)),
                            content_cache,
                        )
                        .unwrap_or_default();
                        let old = text
                            .get(r.span.start_byte as usize..r.span.end_byte as usize)
                            .unwrap_or("");
                        let overlaps_edit = edits.iter().any(|e| {
                            e.path == r.path
                                && e.span.start_byte < r.span.end_byte
                                && r.span.start_byte < e.span.end_byte
                        });
                        let classified = external || overlaps_edit || old != name;
                        if !classified {
                            unclassified += 1;
                        }
                    }
                    let mut integrity_bad = 0usize;
                    for e in &edits {
                        // A file operation (#274) carries no text span - validate it as a file
                        // rename instead of checking the (empty) text range.
                        if let Some((from, to)) = &e.file_rename {
                            if engine.index.file_id_for_path(from).is_none()
                                || engine.index.file_id_for_path(to).is_some()
                            {
                                integrity_bad += 1;
                            }
                            continue;
                        }
                        let Some(fid) = engine.index.file_id_for_path(&e.path) else {
                            integrity_bad += 1;
                            continue;
                        };
                        let text =
                            file_text_cached(&engine.index, fid, content_cache).unwrap_or_default();
                        let old = text
                            .get(e.span.start_byte as usize..e.span.end_byte as usize)
                            .unwrap_or("");
                        let old_ok = old == name
                            || old.trim_start_matches(|c: char| c.is_ascii_lowercase()) == name
                            || old
                                .to_ascii_lowercase()
                                .contains(&name.to_ascii_lowercase());
                        let new_ok = e.new_text.contains(&new_name)
                            || e.new_text
                                .to_ascii_lowercase()
                                .contains(&new_name.to_ascii_lowercase());
                        if !(old_ok && new_ok) {
                            integrity_bad += 1;
                        }
                    }
                    // The reference-site plan must equal the declaration-site plan when both
                    // succeed; a divergence means rename silently depends on the cursor (#493).
                    let mut parity = true;
                    if let Some(r) = refs_nd
                        .iter()
                        .find(|r| !r.is_declaration && r.file_id.is_some())
                    {
                        let rfid = r.file_id.expect("checked is_some");
                        match plan_rename(
                            &engine.index,
                            rfid,
                            r.span.start_line,
                            r.span.start_col,
                            &new_name,
                        ) {
                            Ok(ref_edits) => {
                                parity = normalize_rename_edits(ref_edits.as_slice())
                                    == normalize_rename_edits(edits.as_slice());
                            }
                            Err(e) => {
                                parity = true;
                                accs[2].notes.push(format!(
                                    "{}: rename from reference rejected: {e}",
                                    rel_path(root, &path)
                                ));
                            }
                        }
                    }
                    let label = format!(
                        "{}: rename `{}` edits={} uncovered={} unclassified={} integrity_bad={} parity={}",
                        rel_path(root, &path),
                        name,
                        edits.len(),
                        uncovered,
                        unclassified,
                        integrity_bad,
                        parity
                    );
                    accs[2].check(
                        !edits.is_empty() && unclassified == 0 && integrity_bad == 0 && parity,
                        || label,
                    );
                }
                Err(e) => {
                    // A rejected rename is not a silent pass: count it so a benchmark that
                    // suddenly refuses every rename is visible in the notes (#493).
                    accs[2].notes.push(format!(
                        "{}: rename `{name}` rejected: {e}",
                        rel_path(root, &path)
                    ));
                }
            }
        }
    }

    // I1 extended coverage (#493): binary/local/Android targets, bounded to the sample.
    run_i1_extra_targets(
        engine,
        root,
        i1_target_points,
        &mut accs[0],
        line_cache,
        content_cache,
    );

    // I4: unresolved sampled occurrences must not appear in any sampled declaration's refs.
    for p in accuracy_points {
        let f = &engine.index.files[p.file];
        let Some(occ) = f.summary.occurrences.get(p.occ) else {
            continue;
        };
        if resolve_occurrence_with_mode(&engine.index, f.id, occ, ResolveMode::Strict).is_none() {
            unresolved_spans.push((f.path.clone(), occ.span));
        }
    }
    for (path, span) in &unresolved_spans {
        let leaked = span_in(&all_ref_spans, path, *span);
        accs[3].check(!leaked, || {
            format!(
                "unresolved {}:{:?} appears in references",
                path.display(),
                span
            )
        });
    }

    // I5: UTF-8 byte column -> UTF-16 -> back must round-trip on every sampled position.
    // `span_to_lsp_range`/`lsp_pos_to_utf8` are private to knav-lsp, so the handler checks
    // drive the public entry points that call them: prepareRename (a bare span range),
    // rename (TextEdit ranges), references (Location ranges) and semanticTokens (deltas).
    let mut i5_handler_checks = 0usize;
    let mut i5_token_files: FxHashSet<FileId> = FxHashSet::default();
    for p in accuracy_points {
        let (fid, path, occ, has_non_ascii) = {
            let f = &engine.index.files[p.file];
            let Some(occ) = f.summary.occurrences.get(p.occ).cloned() else {
                continue;
            };
            (f.id, f.path.clone(), occ, f.summary.has_non_ascii)
        };
        if !has_non_ascii {
            continue;
        }
        let Some(text) = file_text_cached(&engine.index, fid, content_cache) else {
            continue;
        };
        let Some(line_text) = knav_lsp::utf16::nth_line(&text, occ.span.start_line) else {
            continue;
        };
        let u16col = standalone_utf16_col(line_text, occ.span.start_col);
        let back = knav_lsp::utf16::utf16_to_utf8_col(line_text, u16col);
        let end_line_text = knav_lsp::utf16::nth_line(&text, occ.span.end_line).unwrap_or("");
        let u16end = standalone_utf16_col(end_line_text, occ.span.end_col);
        let end_back = knav_lsp::utf16::utf16_to_utf8_col(end_line_text, u16end);
        accs[4].check(
            back == occ.span.start_col && end_back == occ.span.end_col,
            || {
                format!(
                    "{}:{}:{} start byte={} utf16={} back={} end byte={} utf16={} back={}",
                    rel_path(root, &path),
                    occ.span.start_line,
                    occ.span.start_col,
                    occ.span.start_col,
                    u16col,
                    back,
                    occ.span.end_col,
                    u16end,
                    end_back
                )
            },
        );

        // Handler round-trips are bounded: they are the expensive part of I5.
        if i5_handler_checks >= 20 {
            continue;
        }
        let Some(uri) = path_to_uri(&path) else {
            continue;
        };
        i5_handler_checks += 1;
        let expected = Range::new(
            Position::new(occ.span.start_line, u16col),
            Position::new(occ.span.end_line, u16end),
        );
        let position = Position::new(occ.span.start_line, u16col);
        let tdpp = TextDocumentPositionParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            position,
        };
        let prepare = engine.handle_prepare_rename(tdpp.clone());
        let prepared_range = match prepare {
            Some(PrepareRenameResponse::RangeWithPlaceholder { range, .. }) => Some(range),
            Some(PrepareRenameResponse::Range(range)) => Some(range),
            Some(PrepareRenameResponse::DefaultBehavior { .. }) => None,
            None => None,
        };
        match prepared_range {
            Some(range) => {
                accs[4].check(range == expected, || {
                    format!(
                        "{}:{}:{} prepareRename range {:?} != expected {:?}",
                        rel_path(root, &path),
                        occ.span.start_line,
                        occ.span.start_col,
                        range,
                        expected
                    )
                });
                let new_name = format!("{}Renamed", occ.name);
                match engine.handle_rename(RenameParams {
                    text_document_position: tdpp,
                    new_name,
                    work_done_progress_params: Default::default(),
                }) {
                    Ok(edit) => {
                        let edits = workspace_edit_text_edits(&edit);
                        let hit = edits.iter().find(|e| e.range.start == expected.start);
                        accs[4].check(hit.is_some_and(|e| e.range.end == expected.end), || {
                            format!(
                                "{}:{}:{} rename TextEdit missing/mismatched for {:?}",
                                rel_path(root, &path),
                                occ.span.start_line,
                                occ.span.start_col,
                                expected
                            )
                        });
                    }
                    Err(e) => accs[4].notes.push(format!(
                        "{}:{}:{} rename rejected after prepareRename: {e}",
                        rel_path(root, &path),
                        occ.span.start_line,
                        occ.span.start_col
                    )),
                }
            }
            None => accs[4].notes.push(format!(
                "{}:{}:{} not renameable, handler round-trip skipped",
                rel_path(root, &path),
                occ.span.start_line,
                occ.span.start_col
            )),
        }

        // Every Location column must decode to a char boundary and round-trip.
        if let Some(locs) = engine.handle_references(ReferenceParams {
            text_document_position: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier { uri: uri.clone() },
                position,
            },
            context: ReferenceContext {
                include_declaration: true,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }) {
            let same_file: Vec<&Location> = locs
                .iter()
                .filter(|l| knav_lsp::uri_to_path(&l.uri).as_deref() == Some(path.as_path()))
                .collect();
            let ranges_ok = same_file.iter().all(|l| {
                utf16_position_roundtrips(&text, l.range.start)
                    && utf16_position_roundtrips(&text, l.range.end)
            });
            accs[4].check(ranges_ok, || {
                format!(
                    "{}:{}:{} a reference Location range is not a UTF-16 char boundary",
                    rel_path(root, &path),
                    occ.span.start_line,
                    occ.span.start_col
                )
            });
        }

        // Semantic-token deltas are relative and easy to get wrong: validate every token
        // of the first few non-ASCII files independently of the LSP encoder.
        if i5_token_files.len() < 5 && i5_token_files.insert(fid) {
            if let Some(SemanticTokensResult::Tokens(tokens)) =
                engine.handle_semantic_tokens_full(SemanticTokensParams {
                    text_document: TextDocumentIdentifier { uri },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
            {
                match semantic_token_deltas_are_utf16_consistent(&text, &tokens.data) {
                    Ok(n) => accs[4].check(n > 0 || tokens.data.is_empty(), || {
                        format!(
                            "{}: semantic tokens decoded but no token was checked",
                            rel_path(root, &path)
                        )
                    }),
                    Err(e) => accs[4].check(false, || {
                        format!("{}: semantic token deltas: {e}", rel_path(root, &path))
                    }),
                }
            }
        }
    }

    InvariantReport {
        invariants: accs
            .into_iter()
            .map(|a| InvariantStat {
                id: a.id.to_string(),
                passed: a.passed,
                total: a.total,
                covered: a.covered,
                failures: a.failures,
                notes: a.notes,
            })
            .collect(),
        lenient_strict_divergence: divergence,
    }
}

// ---------------------------------------------------------------------------
// Gates
// ---------------------------------------------------------------------------

pub fn check_regression_gate(report: &BenchmarkReport, gate: &RegressionThresholds) -> Result<()> {
    let mut failures = Vec::new();
    // RSS is checked before the `max` closure borrows `failures`, and it fails closed:
    // an unmeasured value must never pass a memory ceiling (issue #211).
    match (report.rss_mb, gate.max_rss_mb) {
        (Some(v), Some(l)) if v > l => failures.push(format!("rss_mb {v:.2} > max {l:.2}")),
        (None, Some(l)) => failures.push(format!(
            "rss_mb unavailable (RSS measurement failed) > max {l:.2}"
        )),
        _ => {}
    }
    // 3-point RSS (#493): the cold-index peak and the post-churn live set each get their
    // own ceiling, and both fail closed when the measurement is missing.
    for (name, value, limit) in [
        (
            "cold_peak_rss_mb",
            report.cold_peak_rss_mb,
            gate.max_cold_peak_rss_mb,
        ),
        (
            "post_churn_rss_mb",
            report.post_churn_rss_mb,
            gate.max_post_churn_rss_mb,
        ),
    ] {
        match (value, limit) {
            (Some(v), Some(l)) if v > l => failures.push(format!("{name} {v:.2} > max {l:.2}")),
            (None, Some(l)) => failures.push(format!(
                "{name} unavailable (RSS measurement failed) > max {l:.2}"
            )),
            _ => {}
        }
    }
    let mut max = |name: &str, value: f64, limit: Option<f64>| {
        if let Some(l) = limit {
            if value > l {
                failures.push(format!("{name} {value:.2} > max {l:.2}"));
            }
        }
    };
    max("cold_index_ms", report.cold_index_ms, gate.max_cold_index_ms);
    max("warm_index_ms", report.warm_index_ms, gate.max_warm_index_ms);
    // A p95 from a small sample set is a max in disguise: compare p50 below 200 samples
    // and say so in the failure, so a flaky tail is never mistaken for a regression (#541).
    for (name, summary, limit) in [
        ("definition", &report.definition, gate.max_def_p95_ms),
        ("references", &report.references, gate.max_refs_p95_ms),
        ("hover", &report.hover, gate.max_hover_p95_ms),
        (
            "incremental_edit",
            &report.incremental_edit,
            gate.max_edit_p95_ms,
        ),
        (
            "completion",
            &report.completion.latency,
            gate.max_completion_p95_ms,
        ),
        (
            "semantic_tokens",
            &report.semantic_tokens,
            gate.max_semantic_tokens_p95_ms,
        ),
        ("inlay_hint", &report.inlay_hint, gate.max_inlay_hint_p95_ms),
        ("code_action", &report.code_action, gate.max_code_action_p95_ms),
        (
            "signature_help",
            &report.signature_help,
            gate.max_signature_help_p95_ms,
        ),
        ("rename", &report.rename, gate.max_rename_p95_ms),
        (
            "workspace_symbol",
            &report.workspace_symbol,
            gate.max_workspace_symbol_p95_ms,
        ),
        (
            "document_symbol",
            &report.document_symbol,
            gate.max_document_symbol_p95_ms,
        ),
    ] {
        let Some(limit) = limit else { continue };
        if summary.count == 0 {
            // A configured ceiling with no observations must fail closed: a missing
            // query class is not evidence that its latency is fine.
            failures.push(format!("{name} has no samples but max is {limit:.2}"));
            continue;
        }
        let (percentile, value) = summary.gated_percentile();
        if value > limit {
            failures.push(format!(
                "{name} {percentile}{} {value:.2} > max {limit:.2}",
                summary.sample_note()
            ));
        }
    }

    let mut min = |name: &str, value: f64, limit: Option<f64>| {
        if let Some(l) = limit {
            if value < l {
                failures.push(format!("{name} {value:.2} < min {l:.2}"));
            }
        }
    };
    min(
        "resolution_pct",
        report.resolution.resolution_pct,
        gate.min_resolution_pct,
    );
    min(
        "completion top5_pct",
        report.completion.top5_pct,
        gate.min_completion_top5_pct,
    );
    if let Some(s) = &report.resolution.score {
        min("knav_score", s.knav_score, gate.min_score);
    }
    min(
        "types_pct",
        report.resolution.buckets.types.pct,
        gate.min_types_pct,
    );
    min(
        "calls_pct",
        report.resolution.buckets.calls.pct,
        gate.min_calls_pct,
    );
    min(
        "members_pct",
        report.resolution.buckets.members.pct,
        gate.min_members_pct,
    );
    min(
        "named_args_pct",
        report.resolution.buckets.named_args.pct,
        gate.min_named_args_pct,
    );
    min(
        "completion top1_pct",
        report.completion.top1_pct,
        gate.min_completion_top1_pct,
    );
    min(
        "completion mrr",
        report.completion.mrr,
        gate.min_completion_mrr,
    );
    // Strict-mode floors (#497). They fail closed: a configured Strict floor with no
    // Strict measurement in the report is a failure, never a silent pass (same rule as
    // RSS). This is the only place a Lenient-only fallback can be caught.
    if let Some(l) = gate.min_strict_score {
        match report.resolution.strict_knav_score {
            Some(v) if v < l => {
                failures.push(format!("strict knav_score {v:.2} < min {l:.2}"))
            }
            None => failures.push(format!(
                "strict knav_score unavailable (no Strict measurement) < min {l:.2}"
            )),
            _ => {}
        }
    }
    for (name, limit) in [
        ("types", gate.min_strict_types_pct),
        ("calls", gate.min_strict_calls_pct),
        ("members", gate.min_strict_members_pct),
        ("named_args", gate.min_strict_named_args_pct),
    ] {
        let Some(l) = limit else { continue };
        match report
            .resolution
            .strict_buckets
            .as_ref()
            .and_then(|b| b.get(name))
        {
            Some(v) if v < l => failures.push(format!("strict {name}_pct {v:.2} < min {l:.2}")),
            None => failures.push(format!(
                "strict {name}_pct unavailable (no Strict measurement) < min {l:.2}"
            )),
            _ => {}
        }
    }
    if let Some(r) = gate.min_invariant_rate {
        // Fail closed: an invariant with zero checks proves nothing (it used to count as
        // 100%), and an invariant missing from the report is not a pass either.
        for id in [I1, I2, I3, I4, I5] {
            match report.invariants.invariants.iter().find(|i| i.id == id) {
                None => failures.push(format!(
                    "invariant {id} missing from report (min {r:.2}%)"
                )),
                Some(inv) if inv.total == 0 => failures.push(format!(
                    "invariant {} has no checks (0.00% < min {:.2}%)",
                    inv.id, r
                )),
                Some(inv) => {
                    let rate = inv.passed as f64 / inv.total as f64 * 100.0;
                    if rate < r {
                        failures.push(format!(
                            "invariant {} {:.2}% < min {:.2}%",
                            inv.id, rate, r
                        ));
                    }
                }
            }
        }
    }

    if let Some(min_cov) = gate.min_invariant_coverage {
        // Fail closed on a vacuous oracle: a check that never examined a hit proves
        // nothing, no matter how many times it passed (#493).
        for inv in &report.invariants.invariants {
            if inv.covered == 0 {
                failures.push(format!(
                    "invariant {} has zero oracle coverage ({} checks) < min {:.2}",
                    inv.id, inv.total, min_cov
                ));
            } else if inv.total > 0 {
                let cov = inv.covered as f64 / inv.total as f64;
                if cov < min_cov {
                    failures.push(format!(
                        "invariant {} coverage {:.2} < min {:.2}",
                        inv.id, cov, min_cov
                    ));
                }
            }
        }
    }

    if !failures.is_empty() {
        bail!("Regression gate FAILED:\n  - {}", failures.join("\n  - "));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Ratchet (baseline forcing function)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BaselineFile {
    pub format_version: u32,
    pub machine: String,
    pub report: BenchmarkReport,
}

#[derive(Debug, Clone, Default)]
pub struct RatchetOptions {
    pub allow_machine_mismatch: bool,
    pub perf: bool,
}

#[derive(Debug, Clone, Default)]
pub struct RatchetOutcome {
    pub failures: Vec<String>,
    pub improvements: Vec<String>,
    pub gap_table: String,
}

/// Flat projection of the gated metrics, so the comparison logic is testable in isolation.
#[derive(Debug, Clone, Default)]
pub struct RatchetMetrics {
    pub score: f64,
    pub buckets: Vec<(String, f64)>,
    pub completion_top1: f64,
    pub completion_top5: f64,
    pub completion_any: f64,
    pub completion_mrr: f64,
    pub legacy_resolution: f64,
    /// `(id, passed, total, covered)`: `covered` counts checks that examined an oracle hit.
    pub invariants: Vec<(String, usize, usize, usize)>,
    /// Strict-mode mirror of `score`/`buckets` (#497). `None` for a baseline recorded
    /// before the Strict measurement existed, so old baselines stay ratchetable.
    pub strict_score: Option<f64>,
    pub strict_buckets: Vec<(String, f64)>,
    /// Lenient returned a target where Strict returned none. An increase is a regression.
    pub lenient_only_count: Option<usize>,
    /// Both modes returned a target, but different ones. Tracked for attribution.
    pub lenient_strict_target_mismatch: Option<usize>,
}

pub fn ratchet_metrics(r: &BenchmarkReport) -> RatchetMetrics {
    // The Strict measurement is present as a unit: `strict_buckets` is the marker. An old
    // baseline has none, and its defaulted counters must not be mistaken for a measured 0.
    let strict = r.resolution.strict_buckets.as_ref();
    RatchetMetrics {
        score: r.resolution.score.as_ref().map_or(0.0, |s| s.knav_score),
        buckets: BUCKET_NAMES[..4]
            .iter()
            .filter_map(|n| r.resolution.buckets.get(n).map(|v| (n.to_string(), v)))
            .collect(),
        completion_top1: r.completion.top1_pct,
        completion_top5: r.completion.top5_pct,
        completion_any: r.completion.any_pct,
        completion_mrr: r.completion.mrr,
        legacy_resolution: r.resolution.resolution_pct,
        invariants: r
            .invariants
            .invariants
            .iter()
            .map(|i| (i.id.clone(), i.passed, i.total, i.covered))
            .collect(),
        strict_score: strict.and(r.resolution.strict_knav_score),
        strict_buckets: strict
            .map(|b| {
                BUCKET_NAMES[..4]
                    .iter()
                    .filter_map(|n| b.get(n).map(|v| (n.to_string(), v)))
                    .collect()
            })
            .unwrap_or_default(),
        lenient_only_count: strict.map(|_| r.resolution.lenient_only_count),
        lenient_strict_target_mismatch: strict
            .map(|_| r.resolution.lenient_strict_target_mismatch),
    }
}

pub const TOL_BUCKET: f64 = 0.25;
pub const TOL_SCORE: f64 = 0.25;
/// Strict is the refactoring-safe measurement, so a real bucket loss is quality loss. But
/// a rate is rounded to 2 decimals and one occurrence on a ~10k denominator moves it by
/// ~0.01pp: a zero tolerance fails the ratchet on a single occurrence and trains everyone
/// to reach for `--force`, which destroys the ratchet's value (#497). 0.1pp absorbs
/// rounding-scale drift while still catching a real bucket loss (many occurrences).
pub const TOL_STRICT: f64 = 0.1;
pub const TOL_COMPLETION: f64 = 2.0;
pub const TOL_MRR: f64 = 0.02;
/// Invariant totals move with resolution (I4 = unresolved occurrences), so an exact
/// coverage comparison would reject improvements. Only a collapse is a regression: the
/// oracle must retain at least a quarter of the *hits* it examined in the baseline (a
/// raw check count is not enough - I2 can run 60 checks against zero oracle hits).
/// Without this, an invariant that silently shrank to nothing still PASSed (0 failures
/// out of 0).
pub const MIN_INVARIANT_COVERAGE_RATIO: f64 = 0.25;

/// Returns the list of regressions (empty = pass) and the list of improvements.
pub fn compare_ratchet(cur: &RatchetMetrics, base: &RatchetMetrics) -> (Vec<String>, Vec<String>) {
    let mut fail = Vec::new();
    let mut imp = Vec::new();
    let mut cmp = |name: &str, c: f64, b: f64, tol: f64| {
        if c < b - tol {
            fail.push(format!("{name} {c:.2} < baseline {b:.2} (tol {tol:.2})"));
        } else if c > b + tol {
            imp.push(format!("{name} {c:.2} > baseline {b:.2}"));
        }
    };
    cmp("knav_score", cur.score, base.score, TOL_SCORE);
    for (name, b) in &base.buckets {
        if let Some((_, c)) = cur.buckets.iter().find(|(n, _)| n == name) {
            cmp(name, *c, *b, TOL_BUCKET);
        }
    }
    cmp(
        "completion top1",
        cur.completion_top1,
        base.completion_top1,
        TOL_COMPLETION,
    );
    cmp(
        "completion top5",
        cur.completion_top5,
        base.completion_top5,
        TOL_COMPLETION,
    );
    cmp(
        "completion any",
        cur.completion_any,
        base.completion_any,
        TOL_COMPLETION,
    );
    cmp(
        "completion mrr",
        cur.completion_mrr,
        base.completion_mrr,
        TOL_MRR,
    );
    cmp(
        "legacy resolution",
        cur.legacy_resolution,
        base.legacy_resolution,
        TOL_BUCKET,
    );
    // Strict-monotone (#497): compared independently of the Lenient numbers above, with a
    // rounding-scale tolerance. A Lenient-only fallback raises Lenient while Strict drops;
    // the Lenient comparison alone would call that an improvement.
    if let (Some(c), Some(b)) = (cur.strict_score, base.strict_score) {
        cmp("strict knav_score", c, b, TOL_STRICT);
    }
    for (name, b) in &base.strict_buckets {
        if let Some((_, c)) = cur.strict_buckets.iter().find(|(n, _)| n == name) {
            cmp(&format!("strict {name}"), *c, *b, TOL_STRICT);
        }
    }
    // A growing Lenient-only count is a Goodhart signal, not a regression by itself: it
    // grows whenever Lenient finds a target Strict cannot, including while Strict is
    // genuinely improving. Fail only when it grew AND Strict did not improve (#497), so a
    // change that trades Strict recall for Lenient fallbacks is still rejected. Both
    // fields are `None` on a pre-#497 baseline: keep the old behavior (no failure).
    if let (Some(c), Some(b)) = (cur.lenient_only_count, base.lenient_only_count) {
        let strict_improved = matches!(
            (cur.strict_score, base.strict_score),
            (Some(cs), Some(bs)) if cs > bs
        );
        if c > b && !strict_improved {
            fail.push(format!(
                "lenient_only_count {c} > baseline {b} (Lenient-only false positives grew without a Strict improvement)"
            ));
        } else if c < b {
            imp.push(format!("lenient_only_count {c} < baseline {b}"));
        }
    }
    if let (Some(c), Some(b)) = (
        cur.lenient_strict_target_mismatch,
        base.lenient_strict_target_mismatch,
    ) {
        if c < b {
            imp.push(format!("lenient_strict_target_mismatch {c} < baseline {b}"));
        }
    }
    // Invariants are compared by FAILURE COUNT, not raw passes: the number of checks
    // depends on how much of the workspace resolves (I4 = unresolved occurrences, I3 =
    // renameable declarations), so improving resolution shrinks the total. A raw pass
    // comparison would then reject an improvement (41/41 -> 37/37) and hide a real one.
    for (id, b_passed, b_total, b_covered) in &base.invariants {
        match cur.invariants.iter().find(|(i, _, _, _)| i == id) {
            Some((_, c_passed, c_total, c_covered)) => {
                let b_fail = b_total.saturating_sub(*b_passed);
                let c_fail = c_total.saturating_sub(*c_passed);
                // Coverage ratchet: a shrinking oracle is invisible to a failure-count
                // comparison (0/0 has no failures). Compare the checks that actually hit an
                // oracle, not the raw check count: an emptied `ident_to_files` keeps I2 at
                // 60/60 while covering nothing. Legitimate shrink is tolerated, a collapse
                // and a completely blind oracle are not.
                if *b_covered > 0
                    && (*c_covered as f64) < (*b_covered as f64) * MIN_INVARIANT_COVERAGE_RATIO
                {
                    fail.push(format!(
                        "invariant {id} coverage collapsed: {c_covered} covered < baseline {b_covered} x{MIN_INVARIANT_COVERAGE_RATIO}"
                    ));
                } else if *c_total > 0 && *c_covered == 0 {
                    fail.push(format!(
                        "invariant {id} has no oracle coverage: 0/{c_total} checks hit a candidate"
                    ));
                }
                // A vacuous invariant is not a silent pass: it is reported as a
                // warning-style improvement line so a zero-check oracle is visible in
                // the ratchet narrative even when there is nothing to fail against (#493).
                if *b_covered == 0 && *c_total == 0 {
                    imp.push(format!(
                        "invariant {id} vacuous: 0 checks and 0 oracle hits in both runs - no signal ({c_passed} passed)"
                    ));
                } else if *b_covered == 0 && *c_covered > 0 {
                    imp.push(format!(
                        "invariant {id} gained oracle coverage: {c_covered} > baseline 0"
                    ));
                }
                if c_fail > b_fail {
                    fail.push(format!(
                        "invariant {id} {c_fail} failures > baseline {b_fail} ({c_passed}/{c_total} vs {b_passed}/{b_total})"
                    ));
                } else if c_fail < b_fail {
                    imp.push(format!(
                        "invariant {id} {c_fail} failures < baseline {b_fail} ({c_passed}/{c_total} vs {b_passed}/{b_total})"
                    ));
                }
            }
            None => fail.push(format!("invariant {id} missing from current report")),
        }
    }
    (fail, imp)
}

/// Machine-noise tolerances for the opt-in performance ratchet. p95 is tighter than p50
/// because a tail blow-up is exactly what p50 hides (issue #210); max gets a wider factor
/// because a single outlier is inherently noisier than a percentile.
const PERF_INDEX_FACTOR: f64 = 2.0;
/// Absolute floors below which a ratio is noise, not a regression: sub-millisecond
/// latency jitter and a few ms of index-time variance are not actionable.
const PERF_INDEX_FLOOR_MS: f64 = 50.0;
const PERF_LATENCY_FLOOR_MS: f64 = 1.0;
const PERF_RSS_FACTOR: f64 = 1.5;
const PERF_P50_FACTOR: f64 = 2.0;
const PERF_P95_FACTOR: f64 = 1.5;
/// Re-record tolerances (#493): the ratchet may tolerate machine noise, but `--update`
/// must not silently record a slowdown the ratchet would have flagged. A +49% p95 (still
/// under the 1.5x ratchet factor) used to be written into the baseline unchallenged.
const PERF_P95_FACTOR_RECORD: f64 = 1.15;
const PERF_RSS_FACTOR_RECORD: f64 = 1.15;

/// The tolerance set used by one comparison. `RATCHET` keeps the machine-noise factors;
/// `RECORD` is stricter so re-recording a baseline cannot launder a regression.
#[derive(Debug, Clone, Copy)]
struct PerfFactors {
    index: f64,
    rss: f64,
    p50: f64,
    p95: f64,
}

impl PerfFactors {
    const RATCHET: Self = Self {
        index: PERF_INDEX_FACTOR,
        rss: PERF_RSS_FACTOR,
        p50: PERF_P50_FACTOR,
        p95: PERF_P95_FACTOR,
    };
    const RECORD: Self = Self {
        index: PERF_INDEX_FACTOR,
        rss: PERF_RSS_FACTOR_RECORD,
        p50: PERF_P50_FACTOR,
        p95: PERF_P95_FACTOR_RECORD,
    };
}

fn perf_cmp(
    failures: &mut Vec<String>,
    name: &str,
    current: f64,
    baseline: f64,
    factor: f64,
    floor: f64,
) {
    // A zero baseline means the phase produced no samples on the baseline run.
    if baseline <= 0.0 {
        return;
    }
    // Both the relative factor AND an absolute floor must be exceeded: otherwise a
    // 0.2 ms -> 0.3 ms hover jitter fails the ratchet and teaches nothing.
    if current > baseline * factor && current > baseline + floor {
        failures.push(format!(
            "{name} {current:.3} > baseline {baseline:.3} x{factor}"
        ));
    }
}

/// RSS is never compared as `0.0`: an unavailable measurement is a failure, not a pass.
fn perf_cmp_rss(
    failures: &mut Vec<String>,
    name: &str,
    current: Option<f64>,
    baseline: Option<f64>,
    factor: f64,
) {
    let Some(c) = current else {
        failures.push(format!(
            "{name} unavailable (RSS measurement failed): cannot verify memory regression"
        ));
        return;
    };
    match baseline {
        Some(b) if b > 0.0 => {
            if c > b * factor {
                failures.push(format!("{name} {c:.3} > baseline {b:.3} x{factor}"));
            }
        }
        _ => failures.push(format!(
            "{name} baseline unavailable (missing or 0): re-record with --update"
        )),
    }
}

/// Memory points added after the first baselines (#493): skipped when the baseline has no
/// measurement (an old baseline cannot be blamed for a metric it never recorded), but
/// still fail closed when the baseline HAS one and the current run cannot measure it.
fn perf_cmp_optional_rss(
    failures: &mut Vec<String>,
    name: &str,
    current: Option<f64>,
    baseline: Option<f64>,
    factor: f64,
) {
    if baseline.is_none() {
        return;
    }
    perf_cmp_rss(failures, name, current, baseline, factor);
}

/// Opt-in performance ratchet: index time, memory and p50/p95/max of every query class.
pub fn compare_perf(current: &BenchmarkReport, baseline: &BenchmarkReport) -> Vec<String> {
    compare_perf_with(current, baseline, PerfFactors::RATCHET)
}

/// The stricter re-record comparison used by [`update_baseline`]'s monotone guard (#493).
pub fn compare_perf_record(current: &BenchmarkReport, baseline: &BenchmarkReport) -> Vec<String> {
    compare_perf_with(current, baseline, PerfFactors::RECORD)
}

fn compare_perf_with(
    current: &BenchmarkReport,
    baseline: &BenchmarkReport,
    factors: PerfFactors,
) -> Vec<String> {
    let mut failures = Vec::new();
    perf_cmp(
        &mut failures,
        "cold_index_ms",
        current.cold_index_ms,
        baseline.cold_index_ms,
        factors.index,
        PERF_INDEX_FLOOR_MS,
    );
    perf_cmp(
        &mut failures,
        "warm_index_ms",
        current.warm_index_ms,
        baseline.warm_index_ms,
        factors.index,
        PERF_INDEX_FLOOR_MS,
    );
    perf_cmp_rss(&mut failures, "rss_mb", current.rss_mb, baseline.rss_mb, factors.rss);
    perf_cmp_optional_rss(
        &mut failures,
        "cold_peak_rss_mb",
        current.cold_peak_rss_mb,
        baseline.cold_peak_rss_mb,
        factors.rss,
    );
    perf_cmp_optional_rss(
        &mut failures,
        "post_churn_rss_mb",
        current.post_churn_rss_mb,
        baseline.post_churn_rss_mb,
        factors.rss,
    );

    let classes: [(&str, &LatencySummary, &LatencySummary); 13] = [
        ("definition", &current.definition, &baseline.definition),
        ("references", &current.references, &baseline.references),
        ("hover", &current.hover, &baseline.hover),
        (
            "workspace_symbol",
            &current.workspace_symbol,
            &baseline.workspace_symbol,
        ),
        (
            "document_symbol",
            &current.document_symbol,
            &baseline.document_symbol,
        ),
        (
            "incremental_edit",
            &current.incremental_edit,
            &baseline.incremental_edit,
        ),
        (
            "incremental_decl_edit",
            &current.incremental_decl_edit,
            &baseline.incremental_decl_edit,
        ),
        (
            "semantic_tokens",
            &current.semantic_tokens,
            &baseline.semantic_tokens,
        ),
        ("inlay_hint", &current.inlay_hint, &baseline.inlay_hint),
        ("code_action", &current.code_action, &baseline.code_action),
        (
            "signature_help",
            &current.signature_help,
            &baseline.signature_help,
        ),
        ("rename", &current.rename, &baseline.rename),
        (
            "completion",
            &current.completion.latency,
            &baseline.completion.latency,
        ),
    ];
    for (name, cur, base) in classes {
        if cur.count == 0 && base.count > 0 {
            // A vanished query class must not pass by reporting 0.0 ms.
            failures.push(format!(
                "{name} produced no samples (baseline {})",
                base.count
            ));
            continue;
        }
        perf_cmp(
            &mut failures,
            &format!("{name} p50"),
            cur.p50_ms,
            base.p50_ms,
            factors.p50,
            PERF_LATENCY_FLOOR_MS,
        );
        // Both sides need the documented 200-sample minimum: a noisy baseline p95 is as
        // misleading as a noisy current one. p50 above already carries small sets (#541).
        if cur.count >= MIN_SAMPLES_FOR_P95 && base.count >= MIN_SAMPLES_FOR_P95 {
            perf_cmp(
                &mut failures,
                &format!("{name} p95"),
                cur.p95_ms,
                base.p95_ms,
                factors.p95,
                PERF_LATENCY_FLOOR_MS,
            );
        }
        // `max` is a single worst-case query and is dominated by cold file reads: it is
        // reported but not ratcheted (p50/p95 carry the regression signal).
    }
    failures
}

pub fn load_baseline(path: &Path) -> Result<BaselineFile> {
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

/// Paired-anchor replay result (#492/#408): the completion score over the baseline anchors
/// that still exist in the current run, compared against the baseline score on that same
/// shared subset.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PairedReplay {
    pub shared: usize,
    pub baseline_total: usize,
    pub paired_top1: f64,
    pub baseline_top1: f64,
    pub paired_top5: f64,
    pub baseline_top5: f64,
    pub paired_any: f64,
    pub baseline_any: f64,
    pub paired_mrr: f64,
    pub baseline_mrr: f64,
}

impl PairedReplay {
    pub fn shared_ratio(&self) -> f64 {
        if self.baseline_total == 0 {
            0.0
        } else {
            self.shared as f64 / self.baseline_total as f64
        }
    }

    pub fn top1_ok(&self) -> bool {
        self.paired_top1 >= self.baseline_top1 - TOL_COMPLETION
    }

    /// Top-5 recall must not regress either: a ranking change can keep the #1 hit and
    /// still push the intended symbol out of the page.
    pub fn top5_ok(&self) -> bool {
        self.paired_top5 >= self.baseline_top5 - TOL_COMPLETION
    }

    /// `any` recall guards against a candidate disappearing from the page entirely.
    pub fn any_ok(&self) -> bool {
        self.paired_any >= self.baseline_any - TOL_COMPLETION
    }

    pub fn mrr_ok(&self) -> bool {
        self.paired_mrr >= self.baseline_mrr - TOL_MRR
    }
}

/// Identity used for paired replay (#539).
///
/// `Stable` is `(rel_path, kind, name, ordinal)`: the same tuple as the anchor hash, so a
/// line prepended above an occurrence cannot break the pairing. `Legacy` is the pre-#539
/// identity `(rel_path, line, col, kind, name)` and is only used when either side predates
/// the ordinal field, preserving the exact old-baseline behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AnchorPairKey<'a> {
    Stable {
        path: &'a str,
        kind: &'a str,
        name: &'a str,
        ordinal: u32,
    },
    Legacy {
        path: &'a str,
        line: u32,
        col: u32,
        kind: &'a str,
        name: &'a str,
    },
}

fn anchor_pair_key(id: &SampleId, legacy: bool) -> AnchorPairKey<'_> {
    if legacy {
        AnchorPairKey::Legacy {
            path: &id.path,
            line: id.line,
            col: id.col,
            kind: &id.kind,
            name: &id.name,
        }
    } else {
        AnchorPairKey::Stable {
            path: &id.path,
            kind: &id.kind,
            name: &id.name,
            ordinal: id.ordinal.unwrap_or(0),
        }
    }
}

fn pairing_is_legacy(base: &[SampleId], cur: &[SampleId]) -> bool {
    base.iter().chain(cur.iter()).any(|id| id.ordinal.is_none())
}

/// Replay the completion sample on the baseline's anchors that still exist in `cur`.
///
/// Returns `None` when either report has no anchors (old baselines) or the parallel rank
/// vectors are inconsistent: the caller must then fall back to the fingerprint bail.
pub fn paired_completion_replay(
    base: &BenchmarkReport,
    cur: &BenchmarkReport,
) -> Option<PairedReplay> {
    if base.completion_anchors.is_empty()
        || base.completion_anchor_ranks.len() != base.completion_anchors.len()
        || cur.completion_anchor_ranks.len() != cur.completion_anchors.len()
    {
        return None;
    }
    let legacy = pairing_is_legacy(&base.completion_anchors, &cur.completion_anchors);
    let cur_rank: FxHashMap<AnchorPairKey<'_>, u8> = cur
        .completion_anchors
        .iter()
        .zip(cur.completion_anchor_ranks.iter())
        .map(|(id, rank)| (anchor_pair_key(id, legacy), *rank))
        .collect();
    let mut shared = 0usize;
    let mut base_first = 0usize;
    let mut cur_first = 0usize;
    let mut base_top5 = 0usize;
    let mut cur_top5 = 0usize;
    let mut base_any = 0usize;
    let mut cur_any = 0usize;
    let mut base_rr = 0.0f64;
    let mut cur_rr = 0.0f64;
    for (id, base_rank) in base
        .completion_anchors
        .iter()
        .zip(base.completion_anchor_ranks.iter())
    {
        let Some(&cur_rank) = cur_rank.get(&anchor_pair_key(id, legacy)) else {
            continue;
        };
        shared += 1;
        if *base_rank > 0 {
            base_any += 1;
            if *base_rank == 1 {
                base_first += 1;
            }
            if *base_rank <= 5 {
                base_top5 += 1;
            }
            base_rr += 1.0 / *base_rank as f64;
        }
        if cur_rank > 0 {
            cur_any += 1;
            if cur_rank == 1 {
                cur_first += 1;
            }
            if cur_rank <= 5 {
                cur_top5 += 1;
            }
            cur_rr += 1.0 / cur_rank as f64;
        }
    }
    if shared == 0 {
        return None;
    }
    Some(PairedReplay {
        shared,
        baseline_total: base.completion_anchors.len(),
        paired_top1: pct(cur_first, shared),
        baseline_top1: pct(base_first, shared),
        paired_top5: pct(cur_top5, shared),
        baseline_top5: pct(base_top5, shared),
        paired_any: pct(cur_any, shared),
        baseline_any: pct(base_any, shared),
        paired_mrr: cur_rr / shared as f64,
        baseline_mrr: base_rr / shared as f64,
    })
}

/// Fraction of `base` anchors still present in `cur`, using the same stable identity as
/// the completion replay. `None` when the baseline has no anchors to compare against.
pub fn paired_anchor_shared_ratio(base: &[SampleId], cur: &[SampleId]) -> Option<f64> {
    if base.is_empty() {
        return None;
    }
    let legacy = pairing_is_legacy(base, cur);
    let cur_keys: FxHashSet<AnchorPairKey<'_>> = cur
        .iter()
        .map(|id| anchor_pair_key(id, legacy))
        .collect();
    let shared = base
        .iter()
        .filter(|id| cur_keys.contains(&anchor_pair_key(id, legacy)))
        .count();
    Some(shared as f64 / base.len() as f64)
}

/// Minimum fraction of baseline anchors that must still exist for a paired replay to be
/// trusted instead of treating the sample as stale.
pub const MIN_PAIRED_SHARED_RATIO: f64 = 0.95;

pub fn check_ratchet(
    report: &BenchmarkReport,
    baseline: &BaselineFile,
    opts: &RatchetOptions,
    targets: Option<&RepoTargets>,
) -> Result<RatchetOutcome> {
    if baseline.machine != report.machine && !opts.allow_machine_mismatch {
        bail!(
            "ratchet: baseline machine `{}` != current `{}`; re-record or pass --allow-machine-mismatch",
            baseline.machine,
            report.machine
        );
    }
    let mut paired_note = None;
    let mut suppress_completion = false;
    // Invariants are suppressed per sample they actually depend on: I1-I3 replay the
    // correctness sample, while I4/I5 are driven by the flat accuracy sample.
    let mut suppressed_invariants: Vec<&'static str> = Vec::new();
    let mut suppress_perf = false;
    let fingerprints_match = baseline.report.sample_fingerprint == report.sample_fingerprint
        && baseline.report.completion_fingerprint == report.completion_fingerprint
        && baseline.report.correctness_fingerprint == report.correctness_fingerprint;
    if !fingerprints_match {
        // AST-addition suppression (#408): a new occurrence renumbers the flat sample, so
        // the fingerprints move even though every pre-existing anchor is still valid. When
        // the baseline anchors survive, compare like with like instead of bailing.
        match paired_completion_replay(&baseline.report, report) {
            Some(p)
                if p.shared_ratio() >= MIN_PAIRED_SHARED_RATIO
                    && p.top1_ok()
                    && p.top5_ok()
                    && p.any_ok()
                    && p.mrr_ok() =>
            {
                paired_note = Some(format!(
                    "paired replay: {}/{} anchors shared, paired top1 {:.2} vs baseline {:.2}, top5 {:.2} vs {:.2}, any {:.2} vs {:.2}\n",
                    p.shared,
                    p.baseline_total,
                    p.paired_top1,
                    p.baseline_top1,
                    p.paired_top5,
                    p.baseline_top5,
                    p.paired_any,
                    p.baseline_any
                ));
                // The overall completion rate is not comparable across a changed sample:
                // the paired replay owns that judgment.
                suppress_completion = true;
                // #540: surviving completion anchors say nothing about the correctness
                // sample that feeds the invariants. Only compare invariants when the
                // correctness anchors are the same sample too; otherwise suppress them
                // instead of comparing across two different samples.
                let correctness_shared = paired_anchor_shared_ratio(
                    &baseline.report.correctness_anchors,
                    &report.correctness_anchors,
                );
                let correctness_paired = matches!(
                    correctness_shared,
                    Some(r) if r >= MIN_PAIRED_SHARED_RATIO
                );
                if !correctness_paired {
                    suppressed_invariants.extend(["I1", "I2", "I3"]);
                    suppress_perf = true;
                    if let Some(note) = paired_note.as_mut() {
                        note.push_str(
                            "correctness sample changed: invariants and perf not compared\n",
                        );
                    }
                }
                // Perf queries are built from the accuracy sample, whose fingerprint is
                // line/column sensitive. Even with a shared correctness sample, a moved
                // accuracy sample makes the latency numbers incomparable (#540).
                if baseline.report.sample_fingerprint != report.sample_fingerprint {
                    suppressed_invariants.extend(["I4", "I5"]);
                    suppress_perf = true;
                    if let Some(note) = paired_note.as_mut() {
                        note.push_str("accuracy sample changed: perf not compared\n");
                    }
                }
            }
            Some(p) if p.shared_ratio() >= MIN_PAIRED_SHARED_RATIO => {
                bail!(
                    "ratchet: paired replay regressed: {}/{} anchors shared, paired top1 {:.2} vs baseline {:.2}, top5 {:.2} vs {:.2}, any {:.2} vs {:.2}, paired mrr {:.3} vs baseline {:.3}",
                    p.shared,
                    p.baseline_total,
                    p.paired_top1,
                    p.baseline_top1,
                    p.paired_top5,
                    p.baseline_top5,
                    p.paired_any,
                    p.baseline_any,
                    p.paired_mrr,
                    p.baseline_mrr
                );
            }
            _ => bail!(
                "ratchet: baseline was recorded with a different sample set (stale); re-record with --update"
            ),
        }
    }

    let cur = ratchet_metrics(report);
    let base = ratchet_metrics(&baseline.report);
    let (mut failures, improvements) = compare_ratchet(&cur, &base);
    if suppress_completion {
        failures.retain(|f| !f.starts_with("completion "));
    }
    if !suppressed_invariants.is_empty() {
        failures.retain(|f| {
            let id = f.strip_prefix("invariant ").and_then(|rest| {
                rest.split(|c: char| c == ' ' || c == '_').next()
            });
            !id.is_some_and(|id| suppressed_invariants.contains(&id))
        });
    }

    let mut gap_table = format_gap_table(report, baseline, targets);
    if let Some(note) = paired_note {
        gap_table.push_str(&note);
    }
    let mut all = failures;
    if opts.perf && !suppress_perf {
        all.extend(compare_perf(report, &baseline.report));
    }
    Ok(RatchetOutcome {
        failures: all,
        improvements,
        gap_table,
    })
}

/// Render the ratchet narrative (gap table + improvement lines).
///
/// `--json` owns stdout: printing the human-readable table after the JSON report makes it
/// unparseable, so in JSON mode the narrative goes to stderr instead. The writers are
/// separate parameters so the routing is testable without capturing the process streams.
pub fn render_ratchet(
    outcome: &RatchetOutcome,
    json: bool,
    stdout: &mut impl std::io::Write,
    stderr: &mut impl std::io::Write,
) -> std::io::Result<()> {
    let out: &mut dyn std::io::Write = if json { stderr } else { stdout };
    write!(out, "{}", outcome.gap_table)?;
    for imp in &outcome.improvements {
        writeln!(out, "  IMPROVEMENT: {imp}")?;
    }
    Ok(())
}

/// Precision re-anchor (#430/#492): a Lenient bucket may be lowered on `--update` without
/// `--force` only when the Strict measurement proves the change is not a real quality loss:
/// every Strict bucket is non-decreasing AND the Lenient-only false-positive count fell.
/// Strict is the refactoring-safe mode, so this can only accept a change that removed
/// Lenient false positives, never one that lost Strict hits.
fn precision_reanchor_allowed(base: &BenchmarkReport, cur: &BenchmarkReport) -> bool {
    let (Some(base_strict), Some(cur_strict)) = (
        &base.resolution.strict_buckets,
        &cur.resolution.strict_buckets,
    ) else {
        return false;
    };
    let strict_non_decreasing = BUCKET_NAMES.iter().all(|name| {
        let c = cur_strict.get(name).unwrap_or(0.0);
        let b = base_strict.get(name).unwrap_or(0.0);
        c >= b
    });
    // The buckets imply the score, but compare it explicitly too: a missing/None score is
    // not proof that Strict held, and this re-anchor must never launder a Strict drop.
    let strict_score_non_decreasing = matches!(
        (base.resolution.strict_knav_score, cur.resolution.strict_knav_score),
        (Some(b), Some(c)) if c >= b
    );
    strict_non_decreasing
        && strict_score_non_decreasing
        && cur.resolution.lenient_only_count < base.resolution.lenient_only_count
}

/// Regressions that come from the Lenient measurement (the buckets, the derived score and
/// the legacy micro-average). Only the precision re-anchor may suppress these.
fn is_lenient_metric_regression(msg: &str) -> bool {
    let name = msg.split_whitespace().next().unwrap_or("");
    // `legacy resolution` is a two-word label, so the first token alone can never match it.
    BUCKET_NAMES[..4].contains(&name) || name == "knav_score" || msg.starts_with("legacy resolution ")
}

pub fn update_baseline(
    path: &Path,
    report: &BenchmarkReport,
    force: bool,
    allow_machine_mismatch: bool,
) -> Result<Vec<String>> {
    if report.rss_mb.is_none() {
        bail!(
            "refusing to record a baseline without a resident-memory measurement (RSS unavailable)"
        );
    }
    let existing = if path.exists() {
        Some(load_baseline(path)?)
    } else {
        None
    };
    if let Some(base) = &existing {
        if base.report.machine != report.machine && !force && !allow_machine_mismatch {
            return Err(anyhow::anyhow!(
                "refusing to update baseline recorded on `{}` from `{}` (pass --force to override)",
                base.report.machine,
                report.machine
            ));
        }
        // A different sample set means the accuracy numbers are not strictly comparable,
        // but a re-record must still never silently ratchet DOWN: the monotone guard is
        // applied unconditionally and a lower value needs --force even when the sample
        // fingerprint changed (the old code skipped the guard entirely in that case).
        let (mut regressions, _) =
            compare_ratchet(&ratchet_metrics(report), &ratchet_metrics(&base.report));
        if precision_reanchor_allowed(&base.report, report) {
            regressions.retain(|r| !is_lenient_metric_regression(r));
        }
        // Performance is part of the baseline too: a slower index or query must not be
        // recorded silently. Missing perf data in an old baseline is what this re-record
        // fixes, so only real regressions count. The strict RECORD tolerances (#493) make
        // the monotone guard tighter than the ratchet: `--update` cannot launder a +49%
        // p95 slowdown that the 1.5x ratchet would have tolerated but a reader would not.
        let mut perf = compare_perf_record(report, &base.report);
        perf.retain(|f| !f.contains("baseline unavailable"));
        if (!regressions.is_empty() || !perf.is_empty()) && !force {
            let all: Vec<String> = regressions.into_iter().chain(perf).collect();
            bail!(
                "refusing to lower the baseline (ratchet is monotone). Regressions:\n  - {}\nPass --force to override.",
                all.join("\n  - ")
            );
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = BaselineFile {
        format_version: 1,
        machine: report.machine.clone(),
        report: report.clone(),
    };
    std::fs::write(path, serde_json::to_string_pretty(&file)?)?;
    Ok(existing
        .map(|_| vec!["baseline updated".to_string()])
        .unwrap_or_default())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RepoTargets {
    #[serde(default)]
    pub score: Option<f64>,
    #[serde(default)]
    pub bottleneck: Option<f64>,
    #[serde(default)]
    pub buckets: BTreeMap<String, f64>,
    #[serde(default)]
    pub completion_top1: Option<f64>,
    #[serde(default)]
    pub completion_top5: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TargetsFile {
    #[serde(default)]
    pub repos: BTreeMap<String, RepoTargets>,
}

pub fn load_targets(path: &Path) -> Result<TargetsFile> {
    let raw = std::fs::read_to_string(path)?;
    Ok(serde_json::from_str(&raw)?)
}

pub fn repo_name(root: &Path) -> String {
    root.canonicalize()
        .ok()
        .as_deref()
        .unwrap_or(root)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "workspace".to_string())
}

fn format_gap_table(
    report: &BenchmarkReport,
    baseline: &BaselineFile,
    targets: Option<&RepoTargets>,
) -> String {
    let mut out = String::new();
    let cur = &report.resolution;
    let base = &baseline.report.resolution;
    let score = cur.score.as_ref().map_or(0.0, |s| s.knav_score);
    let base_score = base.score.as_ref().map_or(0.0, |s| s.knav_score);
    let bn = cur
        .score
        .as_ref()
        .map(|s| s.bottleneck_bucket.clone())
        .unwrap_or_else(|| "none".to_string());
    let bv = cur.score.as_ref().map_or(0.0, |s| s.bottleneck);
    let target_score = targets.and_then(|t| t.score);
    let target_bn = targets.and_then(|t| t.bottleneck);
    out.push_str(&format!(
        "KNAV Score {score:.2} (baseline {base_score:.2}, target {})   bottleneck: {bn} {bv:.2}{}\n",
        target_score.map(|t| format!("{t:.2}")).unwrap_or_else(|| "-".into()),
        target_bn.map(|t| format!(" (target {t:.2})")).unwrap_or_default()
    ));
    for name in &BUCKET_NAMES[..4] {
        let c = cur.buckets.get(name).unwrap_or(0.0);
        let b = base.buckets.get(name).unwrap_or(0.0);
        let t = targets.and_then(|t| t.buckets.get(*name));
        out.push_str(&format!(
            "  {name:<12} {c:6.2} ({:+.2}, target {})\n",
            c - b,
            t.map(|t| format!("{t:.2}")).unwrap_or_else(|| "-".into())
        ));
    }
    let t1 = targets.and_then(|t| t.completion_top1);
    let t5 = targets.and_then(|t| t.completion_top5);
    out.push_str(&format!(
        "  completion   top1 {:.1} (target {})  top5 {:.1} (target {})  MRR {:.3}\n",
        report.completion.top1_pct,
        t1.map(|t| format!("{t:.1}")).unwrap_or_else(|| "-".into()),
        report.completion.top5_pct,
        t5.map(|t| format!("{t:.1}")).unwrap_or_else(|| "-".into()),
        report.completion.mrr
    ));
    let rh = &report.completion.rank_histogram;
    out.push_str(&format!(
        "  completion   rank histogram 1-5 {}/{}/{}/{}/{}  (top1 misses in top5: {})\n",
        rh[0],
        rh[1],
        rh[2],
        rh[3],
        rh[4],
        rh[1..].iter().sum::<usize>()
    ));
    out.push_str(&format!(
        "  completion   zero-prefix member {}/{} ({:.1}%)\n",
        report.completion.zero_prefix_member,
        report.completion.zero_prefix_member_queries,
        report.completion.zero_prefix_member_pct
    ));
    if !report.completion.sample_zero_prefix_misses.is_empty() {
        out.push_str(&format!(
            "               zero-prefix misses: {}\n",
            report.completion.sample_zero_prefix_misses.join(", ")
        ));
    }
    if !report.completion.sample_rank_misses.is_empty() {
        out.push_str(&format!(
            "               rank misses: {}\n",
            report.completion.sample_rank_misses.join(", ")
        ));
    }
    let inv: Vec<String> = report
        .invariants
        .invariants
        .iter()
        .map(|i| format!("{} {}/{}", i.id, i.passed, i.total))
        .collect();
    out.push_str(&format!("  invariants   {}\n", inv.join("  ")));
    // Next target: the scored bucket farthest below its target (or the bottleneck).
    let next = BUCKET_NAMES[..4]
        .iter()
        .filter_map(|n| {
            let c = cur.buckets.get(n).unwrap_or(0.0);
            let t = targets.and_then(|t| t.buckets.get(*n))?;
            if *t > c {
                Some((*n, c, *t, t - c))
            } else {
                None
            }
        })
        .max_by(|a, b| a.3.partial_cmp(&b.3).unwrap_or(std::cmp::Ordering::Equal))
        .or_else(|| {
            if target_score.map_or(false, |t| t > score) {
                Some(("score", score, target_score.unwrap(), target_score.unwrap() - score))
            } else {
                None
            }
        });
    match next {
        Some((n, c, t, _)) => out.push_str(&format!("Next target: {n} ({c:.2} -> {t:.2})\n")),
        None => out.push_str("Next target: no target configured\n"),
    }
    out
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

pub fn machine_fingerprint() -> String {
    let mut parts = vec![
        std::env::consts::ARCH.to_string(),
        std::env::consts::OS.to_string(),
    ];
    #[cfg(target_os = "macos")]
    if let Ok(o) = std::process::Command::new("sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
    {
        if let Ok(s) = String::from_utf8(o.stdout) {
            let s = s.trim();
            if !s.is_empty() {
                parts.push(s.to_string());
            }
        }
    }
    #[cfg(target_os = "linux")]
    if let Ok(raw) = std::fs::read_to_string("/proc/cpuinfo") {
        if let Some(line) = raw.lines().find(|l| l.starts_with("model name")) {
            if let Some(v) = line.split(':').nth(1) {
                parts.push(v.trim().to_string());
            }
        }
    }
    parts.join("/")
}

fn summarize_latencies(times: &mut [f64]) -> LatencySummary {
    if times.is_empty() {
        return LatencySummary::default();
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = times.len();
    let pct = |p: f64| -> f64 {
        let idx = ((p * (n - 1) as f64).round() as usize).min(n - 1);
        round3(times[idx])
    };
    LatencySummary {
        count: n,
        p50_ms: pct(0.50),
        p95_ms: pct(0.95),
        p99_ms: pct(0.99),
        max_ms: round3(*times.last().unwrap()),
    }
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn positive_to_mb(value: f64, divisor: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then(|| value / divisor)
}

fn kb_to_mb(kb: f64) -> Option<f64> {
    positive_to_mb(kb, 1024.0)
}

#[cfg(any(unix, test))]
fn bytes_to_mb(bytes: f64) -> Option<f64> {
    positive_to_mb(bytes, 1024.0 * 1024.0)
}

/// `ru_maxrss` unit: bytes on macOS/BSD, kibibytes on Linux. A wrong unit is a silent
/// 1024x memory report, so it is a named constant with a unit test, not an inline guess.
#[cfg(all(unix, target_os = "macos"))]
const MAXRSS_IS_BYTES: bool = true;
#[cfg(all(unix, not(target_os = "macos")))]
const MAXRSS_IS_BYTES: bool = false;

#[cfg(any(unix, test))]
fn maxrss_to_mb(maxrss: f64, is_bytes: bool) -> Option<f64> {
    if is_bytes {
        bytes_to_mb(maxrss)
    } else {
        kb_to_mb(maxrss)
    }
}

/// Peak resident set size in MB: the OS high-water mark for this process.
///
/// Unlike [`current_rss_mb`] this never shrinks, so sampling it before the cold index is
/// dropped preserves the cold-index peak (#493).
#[cfg(unix)]
pub fn peak_rss_mb() -> Option<f64> {
    use std::mem::MaybeUninit;
    let mut usage = MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: `getrusage` only writes into the provided `rusage`; the pointer is valid and
    // properly aligned, and `assume_init` runs only after a successful return.
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    let usage = unsafe { usage.assume_init() };
    maxrss_to_mb(usage.ru_maxrss as f64, MAXRSS_IS_BYTES)
}

#[cfg(not(unix))]
pub fn peak_rss_mb() -> Option<f64> {
    None
}

/// Signed RSS growth between the warm and post-churn samples. `None` when either point is
/// unavailable; a negative delta (the allocator returned memory) is a real measurement and
/// is kept, not clamped to zero.
fn rss_delta(warm: Option<f64>, post_churn: Option<f64>) -> Option<f64> {
    let (w, p) = (warm?, post_churn?);
    (w.is_finite() && p.is_finite()).then(|| round2(p - w))
}

#[cfg(any(target_os = "linux", test))]
fn parse_proc_status_rss_kb(text: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kb| kb.parse::<f64>().ok())
}

fn parse_ps_rss_kb(text: &str) -> Option<f64> {
    text.trim().parse::<f64>().ok()
}

#[cfg(target_os = "macos")]
fn native_rss_mb() -> Option<f64> {
    use std::mem::MaybeUninit;
    let mut info = MaybeUninit::<libc::mach_task_basic_info_data_t>::uninit();
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    // `mach_task_self` is deprecated in favour of the `mach2` crate, but it is still the
    // correct stable C API and this avoids adding a second dependency for one call.
    #[allow(deprecated)]
    let kr = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            info.as_mut_ptr().cast(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS {
        return None;
    }
    let info = unsafe { info.assume_init() };
    bytes_to_mb(info.resident_size as f64)
}

#[cfg(target_os = "linux")]
fn native_rss_mb() -> Option<f64> {
    let raw = std::fs::read_to_string("/proc/self/status").ok()?;
    parse_proc_status_rss_kb(&raw).and_then(kb_to_mb)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn native_rss_mb() -> Option<f64> {
    None
}

fn ps_rss_mb() -> Option<f64> {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    std::str::from_utf8(&out.stdout)
        .ok()
        .and_then(parse_ps_rss_kb)
        .and_then(kb_to_mb)
}

/// Resident set size in MB, or `None` when it cannot be measured.
///
/// Never fabricates `0.0`: gates and ratchets treat `None` as a failure so a broken
/// measurement can never pass a memory ceiling (issue #211).
pub fn current_rss_mb() -> Option<f64> {
    native_rss_mb().or_else(ps_rss_mb)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_prefix_miss_samples_name_the_site_and_rank() {
        let miss = format_zero_prefix_miss(
            "app/src/main/kotlin/NiaApp.kt",
            183,
            OccKind::MemberAccess,
            "iconTextId",
            0,
            &[],
        );
        assert_eq!(
            miss,
            "MemberAccess:iconTextId at app/src/main/kotlin/NiaApp.kt:183 (prefix=., rank=0, top=[])"
        );
        let ranked = format_zero_prefix_miss(
            "MainActivity.kt",
            169,
            OccKind::MemberAccess,
            "androidTheme",
            3,
            &["colorScheme", "typography"],
        );
        assert!(ranked.ends_with("rank=3, top=[colorScheme,typography])"), "{ranked}");
        assert!(ranked.contains("MainActivity.kt:169"), "{ranked}");
    }

    #[test]
    fn splitmix_is_deterministic_and_differs_by_seed() {
        let a: Vec<u64> = {
            let mut r = SplitMix64::new(7);
            (0..8).map(|_| r.next_u64()).collect()
        };
        let b: Vec<u64> = {
            let mut r = SplitMix64::new(7);
            (0..8).map(|_| r.next_u64()).collect()
        };
        let c: Vec<u64> = {
            let mut r = SplitMix64::new(8);
            (0..8).map(|_| r.next_u64()).collect()
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn floyd_sampling_is_uniform_sized_deterministic_and_distinct() {
        let mut r = SplitMix64::new(42);
        let a = sample_indices(1000, 50, &mut r);
        let mut r = SplitMix64::new(42);
        let b = sample_indices(1000, 50, &mut r);
        assert_eq!(a, b);
        assert_eq!(a.len(), 50);
        let set: std::collections::BTreeSet<_> = a.iter().collect();
        assert_eq!(set.len(), 50);
        assert!(a.iter().all(|&i| i < 1000));
        assert_eq!(sample_indices(3, 10, &mut SplitMix64::new(1)).len(), 3);
    }

    #[test]
    fn correctness_sample_spans_files_instead_of_taking_the_first_k() {
        // 600 candidates across 6 files (100 each): the old "first 60 qualifying" took
        // only file 0. Reservoir sampling must span the pool.
        let file_of = |i: usize| i / 100;
        let mut rng = SplitMix64::new(7);
        let picked = reservoir_sample_qualifying(0..600usize, 60, &mut rng, |_| true);
        assert_eq!(picked.len(), 60);
        let files: std::collections::BTreeSet<usize> =
            picked.iter().map(|&i| file_of(i)).collect();
        assert!(files.len() >= 3, "selection stayed in the first files: {files:?}");
        assert!(picked.iter().any(|&i| i >= 300), "{picked:?}");

        // Deterministic for a seed, different for another.
        let sample = |seed| {
            let mut rng = SplitMix64::new(seed);
            reservoir_sample_qualifying(0..600usize, 60, &mut rng, |_| true)
        };
        assert_eq!(sample(7), sample(7));
        assert_ne!(sample(7), sample(8));

        // Non-qualifying items are skipped and never occupy a slot; fewer than k
        // qualifying items yields exactly those, without duplicates.
        let mut rng = SplitMix64::new(1);
        let evens = reservoir_sample_qualifying(0..10usize, 60, &mut rng, |i| i % 2 == 0);
        assert_eq!(evens.len(), 5);
        let unique: std::collections::BTreeSet<_> = evens.iter().collect();
        assert_eq!(unique.len(), 5);
    }

    fn anchor_id(i: usize) -> SampleId {
        SampleId {
            path: format!("src/f{}.kt", i % 7),
            line: i as u32,
            col: (i % 3) as u32,
            kind: "Call".into(),
            name: format!("n{i}"),
            ordinal: Some(i as u32),
        }
    }

    fn bottom_k_ids(ids: &[SampleId], k: usize, seed: u64) -> Vec<SampleId> {
        let items: Vec<(u64, SampleId, SampleId)> = ids
            .iter()
            .map(|id| {
                let h = sample_anchor_hash(seed, id);
                (h, id.clone(), id.clone())
            })
            .collect();
        bottom_k_by_anchor(items, k)
    }

    /// #492: bottom-k selection is a pure function of the anchor identity set, so a
    /// permuted input yields exactly the same anchors.
    #[test]
    fn bottom_k_anchor_sampling_is_deterministic_and_order_independent() {
        let ids: Vec<SampleId> = (0..200).map(anchor_id).collect();
        let a = bottom_k_ids(&ids, 20, 42);
        assert_eq!(a.len(), 20);
        assert_eq!(a, bottom_k_ids(&ids, 20, 42));
        // A different seed is a different sample.
        assert_ne!(a, bottom_k_ids(&ids, 20, 43));

        let mut permuted = ids.clone();
        permuted.reverse();
        permuted.swap(0, 57);
        permuted.swap(11, 130);
        assert_eq!(a, bottom_k_ids(&permuted, 20, 42));

        // Adding occurrences leaves every pre-existing anchor that still fits in k
        // untouched: this is what makes paired replay possible after an AST addition.
        let selected: FxHashSet<SampleId> = a.iter().cloned().collect();
        let hash = |id: &SampleId| sample_anchor_hash(42, id);
        let max_selected = ids
            .iter()
            .filter(|id| selected.contains(id))
            .map(hash)
            .max()
            .unwrap();
        let extra: Vec<SampleId> = (200..260)
            .map(anchor_id)
            .filter(|id| hash(id) > max_selected)
            .collect();
        assert!(!extra.is_empty(), "no above-threshold anchors to add");
        let mut grown = ids.clone();
        grown.extend(extra);
        let before: FxHashSet<SampleId> = a.iter().cloned().collect();
        let after: FxHashSet<SampleId> = bottom_k_ids(&grown, 20, 42).into_iter().collect();
        assert!(before.is_subset(&after), "bottom-k renumbered existing anchors");
    }

    /// #492/#408: a fingerprint mismatch caused by new occurrences must be judged on the
    /// paired anchors, not by bailing. A real paired top1 loss still fails.
    #[test]
    fn paired_anchor_replay_passes_ast_addition_and_fails_a_real_drop() {
        let anchors: Vec<SampleId> = (0..40).map(anchor_id).collect();
        let ranks: Vec<u8> = (0..40).map(|i| if i % 2 == 0 { 1 } else { 0 }).collect();

        let mut base = report_with(70.0, 50.0, 9);
        base.completion_anchors = anchors.clone();
        base.completion_anchor_ranks = ranks.clone();
        base.sample_fingerprint = "old".into();
        base.completion_fingerprint = "old-c".into();
        base.correctness_fingerprint = "old-k".into();
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };

        // AST addition: every baseline anchor survives, ten new (missed) occurrences push
        // the overall completion rate down, and the fingerprints all move.
        let mut cur = report_with(70.0, 50.0, 9);
        cur.completion_anchors = anchors
            .iter()
            .cloned()
            .chain((40..50).map(anchor_id))
            .collect();
        cur.completion_anchor_ranks = ranks
            .iter()
            .cloned()
            .chain(std::iter::repeat(0).take(10))
            .collect();
        cur.sample_fingerprint = "new".into();
        cur.completion_fingerprint = "new-c".into();
        cur.correctness_fingerprint = "new-k".into();
        cur.completion.top1_pct = 40.0;
        cur.completion.mrr = 0.4;

        let outcome = check_ratchet(&cur, &baseline, &RatchetOptions::default(), None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(
            outcome.gap_table.contains("paired replay: 40/40 anchors shared"),
            "{}",
            outcome.gap_table
        );

        // Genuine paired top1 drop: the shared anchors no longer rank first.
        let mut worse = cur.clone();
        worse.completion_anchor_ranks = std::iter::repeat(0u8).take(50).collect();
        let err = check_ratchet(&worse, &baseline, &RatchetOptions::default(), None).unwrap_err();
        assert!(err.to_string().contains("paired replay regressed"), "{err}");
    }

    /// A paired replay that keeps top1 and MRR but loses top-5 recall must still fail: the
    /// suppression it enables otherwise hides the regression from every completion check.
    #[test]
    fn paired_replay_rejects_a_top5_drop_even_when_top1_and_mrr_improve() {
        let anchors: Vec<SampleId> = (0..4).map(anchor_id).collect();
        let mut base = report_with(70.0, 50.0, 9);
        base.completion_anchors = anchors.clone();
        base.completion_anchor_ranks = vec![5, 5, 5, 5];
        base.sample_fingerprint = "old".into();
        base.completion_fingerprint = "old-c".into();
        base.correctness_fingerprint = "old-k".into();
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };
        let mut cur = report_with(70.0, 50.0, 9);
        cur.completion_anchors = anchors;
        // top1 stays 0, MRR rises (0.8 -> 1.67), but only 3 of 4 remain in the top 5.
        cur.completion_anchor_ranks = vec![2, 2, 2, 6];
        cur.sample_fingerprint = "new".into();
        cur.completion_fingerprint = "new-c".into();
        cur.correctness_fingerprint = "new-k".into();
        let err = check_ratchet(&cur, &baseline, &RatchetOptions::default(), None).unwrap_err();
        assert!(err.to_string().contains("paired replay regressed"), "{err}");
    }

    /// Same guard for `any`: an anchor disappearing from the page while top1/MRR improve
    /// must not be suppressed.
    #[test]
    fn paired_replay_rejects_an_any_drop_even_when_top1_and_mrr_improve() {
        let anchors: Vec<SampleId> = (0..2).map(anchor_id).collect();
        let mut base = report_with(70.0, 50.0, 9);
        base.completion_anchors = anchors.clone();
        base.completion_anchor_ranks = vec![9, 2];
        base.sample_fingerprint = "old".into();
        base.completion_fingerprint = "old-c".into();
        base.correctness_fingerprint = "old-k".into();
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };
        let mut cur = report_with(70.0, 50.0, 9);
        cur.completion_anchors = anchors;
        // top1 rises 0 -> 1 and MRR rises, but the first anchor is gone entirely.
        cur.completion_anchor_ranks = vec![0, 1];
        cur.sample_fingerprint = "new".into();
        cur.completion_fingerprint = "new-c".into();
        cur.correctness_fingerprint = "new-k".into();
        let err = check_ratchet(&cur, &baseline, &RatchetOptions::default(), None).unwrap_err();
        assert!(err.to_string().contains("paired replay regressed"), "{err}");
    }

    /// #539: line/column are display metadata; moving them must not move the anchor hash.
    #[test]
    fn anchor_hash_ignores_line_and_column_but_tracks_ordinal() {
        let a = SampleId {
            path: "src/A.kt".into(),
            line: 10,
            col: 4,
            kind: "Call".into(),
            name: "foo".into(),
            ordinal: Some(2),
        };
        let shifted = SampleId {
            line: 11,
            col: 8,
            ..a.clone()
        };
        assert_eq!(sample_anchor_hash(7, &a), sample_anchor_hash(7, &shifted));
        let next_ordinal = SampleId {
            ordinal: Some(3),
            ..a.clone()
        };
        assert_ne!(sample_anchor_hash(7, &a), sample_anchor_hash(7, &next_ordinal));
    }

    /// #539: prepending a line moves every occurrence below it, but not its identity.
    /// The paired replay must share every anchor; a genuine rank drop still fails.
    #[test]
    fn prepending_a_line_keeps_anchor_identity_and_paired_replay_passes() {
        let base_ids: Vec<SampleId> = (0..40).map(anchor_id).collect();
        let ranks: Vec<u8> = (0..40).map(|i| if i % 2 == 0 { 1 } else { 0 }).collect();

        let mut base = report_with(70.0, 50.0, 9);
        base.completion_anchors = base_ids.clone();
        base.completion_anchor_ranks = ranks.clone();
        base.correctness_anchors = base_ids.clone();
        base.sample_fingerprint = "old".into();
        base.completion_fingerprint = "old-c".into();
        base.correctness_fingerprint = "old-k".into();
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };

        // Every occurrence moved down one line: identity is unchanged.
        let shifted: Vec<SampleId> = base_ids
            .iter()
            .map(|id| SampleId {
                line: id.line + 1,
                ..id.clone()
            })
            .collect();
        let mut cur = report_with(70.0, 50.0, 9);
        cur.completion_anchors = shifted.clone();
        cur.completion_anchor_ranks = ranks.clone();
        cur.correctness_anchors = shifted;
        cur.sample_fingerprint = "new".into();
        cur.completion_fingerprint = "new-c".into();
        cur.correctness_fingerprint = "new-k".into();

        let outcome = check_ratchet(&cur, &baseline, &RatchetOptions::default(), None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(
            outcome.gap_table.contains("paired replay: 40/40 anchors shared"),
            "{}",
            outcome.gap_table
        );
        assert!(
            !outcome.gap_table.contains("correctness sample changed"),
            "{}",
            outcome.gap_table
        );

        let mut worse = cur.clone();
        worse.completion_anchor_ranks = std::iter::repeat(0u8).take(40).collect();
        let err = check_ratchet(&worse, &baseline, &RatchetOptions::default(), None).unwrap_err();
        assert!(err.to_string().contains("paired replay regressed"), "{err}");
    }

    /// #540: completion anchors can survive while the correctness sample changed. The
    /// invariants and perf must then not be compared across the two samples.
    #[test]
    fn correctness_sample_change_suppresses_invariant_and_perf_comparison() {
        let completion: Vec<SampleId> = (0..40).map(anchor_id).collect();
        let ranks: Vec<u8> = std::iter::repeat(1u8).take(40).collect();

        let mut base = report_with(70.0, 50.0, 9);
        base.completion_anchors = completion.clone();
        base.completion_anchor_ranks = ranks.clone();
        base.correctness_anchors = (100..140).map(anchor_id).collect();
        base.sample_fingerprint = "old".into();
        base.completion_fingerprint = "old-c".into();
        base.correctness_fingerprint = "old-k".into();
        base.warm_index_ms = 100.0;
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };

        // I1 would fail (0 passed vs 9) and perf would fail (1000 ms vs 100 ms) if the
        // ratchet compared them across the changed samples.
        let mut cur = report_with(70.0, 50.0, 0);
        cur.completion_anchors = completion;
        cur.completion_anchor_ranks = ranks;
        cur.correctness_anchors = (200..240).map(anchor_id).collect();
        cur.sample_fingerprint = "new".into();
        cur.completion_fingerprint = "new-c".into();
        cur.correctness_fingerprint = "new-k".into();
        cur.warm_index_ms = 1000.0;

        let opts = RatchetOptions {
            perf: true,
            ..RatchetOptions::default()
        };
        let outcome = check_ratchet(&cur, &baseline, &opts, None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
        assert!(
            outcome.gap_table.contains("correctness sample changed"),
            "{}",
            outcome.gap_table
        );
        assert!(
            outcome.gap_table.contains("accuracy sample changed"),
            "{}",
            outcome.gap_table
        );
    }

    /// #539: old baselines have no ordinal. They must deserialize (serde default) and keep
    /// pairing under the legacy line/column identity they were recorded with.
    #[test]
    fn old_baseline_without_ordinal_still_deserializes_and_pairs() {
        let raw = r#"{"path":"a.kt","line":1,"col":2,"kind":"Call","name":"x"}"#;
        let id: SampleId = serde_json::from_str(raw).unwrap();
        assert_eq!(id.ordinal, None);
        let same = SampleId { line: 1, ..id.clone() };
        let shifted = SampleId { line: 2, ..id.clone() };
        // A current-run anchor carries an ordinal; the legacy key must ignore it.
        let current = SampleId {
            ordinal: Some(7),
            ..id.clone()
        };
        assert_eq!(
            paired_anchor_shared_ratio(std::slice::from_ref(&id), std::slice::from_ref(&current)),
            Some(1.0)
        );
        assert_eq!(
            paired_anchor_shared_ratio(std::slice::from_ref(&id), std::slice::from_ref(&same)),
            Some(1.0)
        );
        assert_eq!(
            paired_anchor_shared_ratio(std::slice::from_ref(&id), std::slice::from_ref(&shifted)),
            Some(0.0)
        );
    }

    /// #539: duplicate names in one file are distinguished by their byte-order ordinal,
    /// not by line/column.
    #[test]
    fn anchor_ordinals_distinguish_duplicate_names_in_byte_order() {
        let (_dir, _root, idx) = index_one_source(
            "Ord.kt",
            "package com.ex\nfun f() { val a = 1; println(a); println(a) }\n",
        );
        let file = idx
            .files
            .iter()
            .position(|f| f.path.ends_with("Ord.kt"))
            .unwrap();
        let ords = file_anchor_ordinals(&idx, file);
        let occs = &idx.files[file].summary.occurrences;
        let uses: Vec<usize> = (0..occs.len())
            .filter(|&i| occs[i].name == "a" && occs[i].kind == OccKind::SimpleRef)
            .collect();
        assert_eq!(uses.len(), 2, "fixture must have two `a` uses");
        assert_eq!(ords[uses[0]], 0);
        assert_eq!(ords[uses[1]], 1);
    }

    fn bucket_set(pct: f64) -> BucketSet {
        let b = BucketStat {
            total: 10,
            resolved: 5,
            pct,
        };
        BucketSet {
            types: b,
            calls: b,
            members: b,
            named_args: b,
            refs: b,
            imports: b,
        }
    }

    /// #430/#492: lowering a Lenient bucket is accepted on `--update` only when Strict did
    /// not move and Lenient-only false positives actually fell.
    #[test]
    fn update_reanchors_lenient_buckets_only_for_a_proven_precision_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");

        let mut base = report_with(70.0, 50.0, 9);
        base.resolution.strict_buckets = Some(bucket_set(90.0));
        base.resolution.strict_knav_score = Some(90.0);
        base.resolution.lenient_only_count = 10;
        update_baseline(&path, &base, false, false).unwrap();

        // Removed 10 Lenient-only false positives: Lenient falls, Strict is constant.
        let mut fixed = report_with(60.0, 40.0, 9);
        fixed.resolution.strict_buckets = Some(bucket_set(90.0));
        fixed.resolution.strict_knav_score = Some(90.0);
        fixed.resolution.lenient_only_count = 0;
        update_baseline(&path, &fixed, false, false).unwrap();

        // Same Lenient drop but Strict also fell: a real loss, still refused.
        let path2 = dir.path().join("baseline2.json");
        update_baseline(&path2, &base, false, false).unwrap();
        let mut regressed = report_with(60.0, 40.0, 9);
        regressed.resolution.strict_buckets = Some(bucket_set(70.0));
        regressed.resolution.strict_knav_score = Some(70.0);
        regressed.resolution.lenient_only_count = 0;
        let err = update_baseline(&path2, &regressed, false, false).unwrap_err();
        assert!(
            err.to_string().contains("refusing to lower the baseline"),
            "{err}"
        );
    }

    /// The precision re-anchor must also cover the legacy micro-average, whose label is two
    /// words: matching only the first token silently kept it under the monotone guard.
    #[test]
    fn lenient_metric_regression_matches_the_two_word_legacy_label() {
        assert!(is_lenient_metric_regression(
            "legacy resolution 80.00 < baseline 81.00 (tol 0.25)"
        ));
        assert!(is_lenient_metric_regression("members 80.0 < baseline 81.0"));
        assert!(is_lenient_metric_regression("knav_score 80.0 < baseline 81.0"));
        assert!(!is_lenient_metric_regression(
            "completion top1 50.0 < baseline 60.0"
        ));
        assert!(!is_lenient_metric_regression("I2_cross_file 3 < baseline 1"));
    }

    #[test]
    fn i2_family_identity_includes_file_not_only_span() {
        let span = TextSpan {
            start_byte: 42,
            end_byte: 50,
            start_line: 2,
            start_col: 28,
            end_line: 2,
            end_col: 36,
        };
        let mut family = FxHashSet::default();
        family.insert((FileId(0), span));
        // Same file and span: the declaration itself.
        assert!(family_contains(&family, FileId(0), span));
        // Identical span in another file is a different declaration.
        assert!(!family_contains(&family, FileId(1), span));
        // Same file, different span is also a different declaration.
        let other = TextSpan {
            start_byte: 10,
            end_byte: 18,
            ..span
        };
        assert!(!family_contains(&family, FileId(0), other));
    }

    fn occurrence(kind: OccKind, qualifier_segment: bool) -> IdentOccurrence {
        IdentOccurrence {
            name: "probe".into(),
            span: TextSpan::default(),
            kind,
            qualifier_chain: Vec::new().into(),
            enclosing_decl: None,
            arg_count: None,
            callee_hint: None,
            qualifier_segment,
        }
    }

    /// Occurrence `name` starting at byte `start_byte` (ASCII fixture: column == byte).
    fn occ_at(kind: OccKind, name: &str, start_byte: u32) -> IdentOccurrence {
        IdentOccurrence {
            name: name.into(),
            span: TextSpan {
                start_byte,
                end_byte: start_byte + name.len() as u32,
                start_line: 0,
                start_col: start_byte,
                end_line: 0,
                end_col: start_byte + name.len() as u32,
            },
            ..occurrence(kind, false)
        }
    }

    /// Longest run of identifier bytes ending at the cursor (the prefix `complete_at` lexes).
    fn ident_run_before(text: &str, cursor: usize) -> usize {
        text[..cursor]
            .chars()
            .rev()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .map(|c| c.len_utf8())
            .sum()
    }

    #[test]
    fn truncation_leaves_only_the_typed_prefix_at_the_cursor() {
        let content = "fun use() { value.toString() }\n";
        let start = content.find("toString").unwrap() as u32;
        let occ = occ_at(OccKind::MemberCall, "toString", start);
        let prefix_len = 3usize;
        let cursor = (start as usize) + prefix_len;

        // The leak: with the full buffer `identifier_around` returns the whole word
        // (`toString`), which is the ground truth, not what the user typed.
        assert_eq!(ident_run_before(content, cursor), prefix_len);
        assert!(content[cursor..].starts_with("tring"));

        let truncated = truncate_for_typing_completion(content, &occ, prefix_len);
        assert_eq!(truncated, content[..cursor]);
        assert_eq!(truncated.len(), cursor, "buffer must end at the cursor");
        // `identifier_around` only returns a suffix when identifier bytes follow the
        // cursor; there are none left, so it sees exactly the typed prefix.
        assert_eq!(ident_run_before(&truncated, truncated.len()), prefix_len);
        assert_eq!(&truncated[..], &content[..cursor]);
    }

    #[test]
    fn truncation_hides_the_named_arg_equals_and_value() {
        let content = "fun use() { greet(greeting = \"hi\", other = 1) }\n";
        let start = content.find("greeting").unwrap() as u32;
        let occ = occ_at(OccKind::NamedArg, "greeting", start);

        // In the full buffer `in_named_arg_name_slot` sees `= ` after the name and reports
        // true, which is exactly the leaked separator.
        assert!(content[start as usize + "greeting".len()..].starts_with(" = "));

        let truncated = truncate_for_typing_completion(content, &occ, 3);
        assert_eq!(truncated, content[..start as usize + 3]);
        assert!(
            !truncated.contains('='),
            "the `=` separator leaked past the cursor: {truncated:?}"
        );
        // `in_named_arg_name_slot` requires a `=` after the identifier: with none in the
        // buffer it is false, exactly like a developer who has not typed the separator yet.

        // A prefix that runs past the name into the value never leaves the `=` visible.
        let overshoot = truncate_for_typing_completion(content, &occ, 13);
        assert!(!overshoot.contains('='), "{overshoot:?}");
        assert_eq!(overshoot, content[..start as usize + "greeting ".len()]);
    }

    #[test]
    fn truncation_never_splits_a_utf8_code_point() {
        let content = "val héllo = 1\n";
        let start = content.find('é').unwrap() as u32; // multi-byte code point
        let occ = occ_at(OccKind::SimpleRef, "héllo", start);
        // A one-byte prefix lands inside `é`: the cut backs up to the code point start.
        let truncated = truncate_for_typing_completion(content, &occ, 1);
        assert_eq!(truncated, "val h");
        assert!(content.is_char_boundary(truncated.len()));
    }

    #[test]
    fn zero_prefix_member_truncation_stops_right_after_the_receiver_dot() {
        let content = "fun use() { value.toString() }\n";
        let start = content.find("toString").unwrap() as u32;
        let occ = occ_at(OccKind::MemberCall, "toString", start);
        let truncated = truncate_for_typing_completion(content, &occ, 0);
        assert_eq!(truncated, content[..start as usize]);
        assert!(truncated.ends_with("value."), "{truncated:?}");
    }

    #[test]
    fn completion_stats_json_without_zero_prefix_member_still_deserializes() {
        // An older baseline JSON file has no zero-prefix field: it must still load.
        let json = r#"{
            "queries": 10,
            "top1_hits": 5,
            "top5_hits": 8,
            "any_hits": 9,
            "top1_pct": 50.0,
            "top5_pct": 80.0,
            "any_pct": 90.0,
            "mrr": 0.5,
            "latency": {"count": 10, "p50_ms": 0.1, "p95_ms": 0.2, "p99_ms": 0.3, "max_ms": 0.4}
        }"#;
        let stats: CompletionStats = serde_json::from_str(json).unwrap();
        assert_eq!(stats.top5_hits, 8);
        assert_eq!(stats.zero_prefix_member, 0);
        assert_eq!(stats.zero_prefix_member_queries, 0);
        assert_eq!(stats.zero_prefix_member_pct, 0.0);
    }

    #[test]
    fn truncated_named_arg_cursor_stays_in_the_named_arg_slot() {
        // `in_named_arg_name_slot` is private to knav-resolve, so the only way to observe it
        // from this crate is through its single caller: `complete_at`. This is the real
        // function, not a mirror.
        let dir = tempfile::tempdir().unwrap();
        let content = concat!(
            "package probe\n\n",
            "fun greet(greeting: String, other: Int) {}\n\n",
            "fun use() {\n    greet(greeting = 1)\n}\n",
        );
        // A minimal Gradle layout: a bare `.kt` file in the root is not a source root.
        std::fs::write(dir.path().join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(dir.path().join("app/src/main/kotlin/probe")).unwrap();
        std::fs::write(dir.path().join("app/build.gradle.kts"), "").unwrap();
        let src = dir.path().join("app/src/main/kotlin/probe/Main.kt");
        std::fs::write(&src, content).unwrap();
        let idx = WorkspaceIndex::build(
            dir.path(),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .files
            .iter()
            .find(|f| f.path.ends_with("Main.kt"))
            .expect("fixture file is indexed")
            .id;
        // `    greet(greeting = 1)` is line 5; the cursor sits after `gr` (col 12).
        let (line, col) = (5u32, 12u32);
        // The call-site `greeting`, not the parameter declaration on line 2.
        let call_site = content.rfind("greeting").unwrap();
        let trunc = truncate_for_typing_completion(
            content,
            &occ_at(OccKind::NamedArg, "greeting", call_site as u32),
            2,
        );
        assert_eq!(trunc, &content[..call_site + 2]);

        let full = complete_at(&idx, fid, content, line, col);
        let typed = complete_at(&idx, fid, &trunc, line, col);
        let rank = |r: &knav_resolve::CompletionResult| {
            r.items.iter().position(|c| c.label == "greeting =")
        };
        // The truncated cursor is the first token of the argument, which is the same
        // argument-name slot as the full buffer that still shows the `=` (#509).
        assert_eq!(rank(&full), Some(0), "the full buffer ranks the answer first");
        assert_eq!(
            rank(&typed),
            Some(0),
            "the prefix-only cursor stays in the named-arg slot"
        );
        assert!(
            typed.items[0].label == "greeting =",
            "the named-arg candidate outranks a plain function match"
        );
    }

    #[test]
    fn empty_workspace_resolution_is_zero_not_perfect() {
        let dir = tempfile::tempdir().unwrap();
        let idx = WorkspaceIndex::build(
            dir.path(),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let stats = compute_resolution_stats(&idx, false);
        assert_eq!(stats.total_occurrences, 0);
        assert_eq!(
            stats.resolution_pct, 0.0,
            "an empty workspace resolves nothing, not everything"
        );

        // And therefore it cannot pass a minimum-resolution gate.
        let gate = RegressionThresholds {
            min_resolution_pct: Some(1.0),
            ..Default::default()
        };
        let mut r = report_with(70.0, 50.0, 9);
        r.resolution = stats;
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("resolution_pct"), "{err}");
    }

    #[test]
    fn bucket_classification_covers_every_kind() {
        let b = |kind| bucket_index(&occurrence(kind, false));
        assert_eq!(b(OccKind::DeclName), None);
        assert_eq!(b(OccKind::TypeRef), Some(0));
        assert_eq!(b(OccKind::SupertypeRef), Some(0));
        assert_eq!(b(OccKind::AnnotationRef), Some(0));
        assert_eq!(b(OccKind::Call), Some(1));
        assert_eq!(b(OccKind::MemberCall), Some(2));
        assert_eq!(b(OccKind::MemberAccess), Some(2));
        assert_eq!(b(OccKind::CallableRef), Some(2));
        assert_eq!(b(OccKind::NamedArg), Some(3));
        assert_eq!(b(OccKind::SimpleRef), Some(4));
        assert_eq!(b(OccKind::ImportRef), Some(5));
    }

    #[test]
    fn qualifier_segment_is_unscored_but_still_sampled() {
        let q = occurrence(OccKind::TypeRef, true);
        assert_eq!(bucket_index(&q), None, "qualifier segments are not scored");
        assert!(accuracy_sampleable(&q), "accuracy sampling is unchanged");
        assert!(completion_sampleable(&q), "completion sampling is unchanged");
        let t = occurrence(OccKind::TypeRef, false);
        assert_eq!(bucket_index(&t), Some(0));
    }

    #[test]
    fn score_is_equal_weight_macro_mean_and_bottleneck_is_min() {
        let b = BucketSet {
            types: BucketStat { total: 100, resolved: 90, pct: 90.0 },
            calls: BucketStat { total: 100, resolved: 80, pct: 80.0 },
            members: BucketStat { total: 100, resolved: 70, pct: 70.0 },
            named_args: BucketStat { total: 100, resolved: 60, pct: 60.0 },
            refs: BucketStat { total: 100, resolved: 100, pct: 100.0 },
            imports: BucketStat { total: 100, resolved: 0, pct: 0.0 },
        };
        let s = score_from_buckets(&b);
        assert_eq!(s.knav_score, 75.0);
        assert_eq!(s.bottleneck, 60.0);
        assert_eq!(s.bottleneck_bucket, "named_args");
        assert_eq!(s.contributing_buckets.len(), 4);
    }

    #[test]
    fn empty_buckets_are_excluded_not_counted_as_zero() {
        let b = BucketSet {
            types: BucketStat { total: 10, resolved: 10, pct: 100.0 },
            calls: BucketStat::default(),
            members: BucketStat { total: 10, resolved: 5, pct: 50.0 },
            named_args: BucketStat::default(),
            refs: BucketStat::default(),
            imports: BucketStat::default(),
        };
        let s = score_from_buckets(&b);
        assert_eq!(s.knav_score, 75.0);
        assert_eq!(s.contributing_buckets.len(), 2);
    }

    fn metrics(score: f64, calls: f64, inv: usize) -> RatchetMetrics {
        RatchetMetrics {
            score,
            buckets: vec![("calls".into(), calls)],
            completion_top1: 60.0,
            completion_top5: 90.0,
            completion_any: 95.0,
            completion_mrr: 0.7,
            legacy_resolution: 85.0,
            invariants: vec![("I1".into(), inv, 60, 60)],
            ..Default::default()
        }
    }

    #[test]
    fn ratchet_rejects_any_regression() {
        let base = metrics(70.0, 80.0, 50);
        let (fail, _) = compare_ratchet(&metrics(69.0, 80.0, 50), &base);
        assert!(fail.iter().any(|f| f.contains("knav_score")));
        let (fail, _) = compare_ratchet(&metrics(70.0, 79.0, 50), &base);
        assert!(fail.iter().any(|f| f.contains("calls")));
        let (fail, _) = compare_ratchet(&metrics(70.0, 80.0, 49), &base);
        assert!(fail.iter().any(|f| f.contains("invariant")));
    }

    fn strict_metrics(score: f64, calls: f64, lenient_only: usize) -> RatchetMetrics {
        RatchetMetrics {
            strict_score: Some(score),
            strict_buckets: vec![("calls".into(), calls)],
            lenient_only_count: Some(lenient_only),
            lenient_strict_target_mismatch: Some(0),
            ..metrics(score, calls, 50)
        }
    }

    /// #497: the headline failure mode. Lenient improves (a fallback found more targets)
    /// while Strict - the refactoring-safe measurement - loses recall. The old ratchet
    /// only compared Lenient and reported this as an improvement.
    #[test]
    fn ratchet_rejects_a_lenient_only_fallback() {
        let base = strict_metrics(70.0, 80.0, 10);
        let mut cur = strict_metrics(69.0, 79.0, 10);
        // Lenient found more targets (the fallback), Strict lost recall.
        cur.score = 75.0;
        cur.buckets = vec![("calls".into(), 85.0)];
        assert!(cur.score > base.score, "fixture must raise Lenient");
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(
            fail.iter().any(|f| f.contains("strict knav_score")),
            "{fail:?}"
        );
        assert!(fail.iter().any(|f| f.contains("strict calls")), "{fail:?}");
    }

    #[test]
    fn ratchet_accepts_strict_improvement() {
        let base = strict_metrics(70.0, 80.0, 10);
        let cur = strict_metrics(72.0, 83.0, 0);
        let (fail, imp) = compare_ratchet(&cur, &base);
        assert!(fail.is_empty(), "{fail:?}");
        assert!(
            imp.iter().any(|i| i.contains("strict knav_score")),
            "{imp:?}"
        );
        assert!(
            imp.iter().any(|i| i.contains("lenient_only_count")),
            "{imp:?}"
        );
    }

    #[test]
    fn ratchet_rejects_a_lenient_only_count_increase() {
        let base = strict_metrics(70.0, 80.0, 10);
        let cur = strict_metrics(70.0, 80.0, 11);
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(
            fail.iter().any(|f| f.contains("lenient_only_count")),
            "{fail:?}"
        );
    }

    /// #497: the real nowinandroid/circuit shape. Lenient-only fallbacks grew, but Strict
    /// (the refactoring-safe measurement) improved - so this is not a regression and the
    /// ratchet must not train everyone to reach for `--force`.
    #[test]
    fn ratchet_passes_when_lenient_only_grows_but_strict_improves() {
        let base = strict_metrics(86.69, 88.0, 267);
        let cur = strict_metrics(86.75, 88.0, 293);
        assert!(cur.lenient_only_count > base.lenient_only_count);
        assert!(cur.strict_score > base.strict_score);
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(fail.is_empty(), "{fail:?}");
    }

    /// The Goodhart guardrail: more Lenient fallbacks while Strict falls is still a
    /// failure, even though Lenient looks better.
    #[test]
    fn ratchet_rejects_lenient_only_growth_with_a_strict_drop() {
        let base = strict_metrics(82.49, 76.83, 908);
        let mut cur = strict_metrics(81.49, 75.83, 946);
        cur.score = 85.57; // Lenient rose 85.46 -> 85.57
        cur.buckets = vec![("calls".into(), 77.0)];
        assert!(cur.score > base.score, "fixture must raise Lenient");
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(
            fail.iter().any(|f| f.contains("strict knav_score")),
            "{fail:?}"
        );
        assert!(
            fail.iter().any(|f| f.contains("lenient_only_count")),
            "{fail:?}"
        );
    }

    /// Strict is monotone within a rounding-scale tolerance: one occurrence (~0.01pp) is
    /// noise, a real bucket loss is not.
    #[test]
    fn ratchet_tolerates_rounding_scale_strict_drift_but_not_a_real_bucket_loss() {
        let base = strict_metrics(86.75, 76.83, 10);
        // One occurrence moved the rounded rate by 0.01pp, and the score by 0.06.
        let drift = strict_metrics(86.69, 76.82, 10);
        let (fail, _) = compare_ratchet(&drift, &base);
        assert!(!fail.iter().any(|f| f.contains("strict")), "{fail:?}");

        // Half a percentage point is a real loss, not rounding.
        let loss = strict_metrics(86.75, 76.33, 10);
        let (fail, _) = compare_ratchet(&loss, &base);
        assert!(
            fail.iter().any(|f| f.contains("strict calls")),
            "{fail:?}"
        );
    }

    /// An old baseline has no Strict measurement. Its defaulted counters must not be read
    /// as measured zeros (which would fail every Strict bucket), and it must still ratchet
    /// on the Lenient metrics it did record.
    #[test]
    fn ratchet_keeps_old_baselines_without_strict_fields_working() {
        let old_base = metrics(70.0, 80.0, 50);
        assert!(old_base.strict_score.is_none());
        let cur = strict_metrics(72.0, 83.0, 0);
        let (fail, _) = compare_ratchet(&cur, &old_base);
        assert!(!fail.iter().any(|f| f.contains("strict")), "{fail:?}");

        // The Lenient comparison is unchanged: a Lenient drop still fails.
        let (fail, _) = compare_ratchet(&metrics(69.0, 80.0, 50), &old_base);
        assert!(fail.iter().any(|f| f.contains("knav_score")), "{fail:?}");
    }

    #[test]
    fn ratchet_compares_invariant_failures_not_raw_passes() {
        // 41/41 -> 37/37: the total shrank because resolution improved. No failures either
        // side, so this is not a regression (raw pass comparison would reject it).
        let base = RatchetMetrics {
            invariants: vec![("I4".into(), 41, 41, 41)],
            ..metrics(70.0, 80.0, 41)
        };
        let cur = RatchetMetrics {
            invariants: vec![("I4".into(), 37, 37, 37)],
            ..metrics(70.0, 80.0, 37)
        };
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(!fail.iter().any(|f| f.contains("invariant")), "{fail:?}");

        // A new failure is still caught even when the total shrank: 36/37 vs 41/41.
        let worse = RatchetMetrics {
            invariants: vec![("I4".into(), 36, 37, 37)],
            ..metrics(70.0, 80.0, 36)
        };
        let (fail, _) = compare_ratchet(&worse, &base);
        assert!(fail.iter().any(|f| f.contains("invariant")), "{fail:?}");

        // A missing invariant is a failure, not a silent pass.
        let missing = RatchetMetrics {
            invariants: vec![],
            ..metrics(70.0, 80.0, 41)
        };
        let (fail, _) = compare_ratchet(&missing, &base);
        assert!(fail.iter().any(|f| f.contains("missing")), "{fail:?}");
    }

    #[test]
    fn ratchet_rendering_keeps_json_stdout_parseable() {
        let outcome = RatchetOutcome {
            failures: vec![],
            improvements: vec!["calls 82.00 > baseline 80.00".to_string()],
            gap_table: "KNAV Score 70.00 (baseline 68.00)\n  calls 82.00 (+2.00)\n".to_string(),
        };
        let report = report_with(70.0, 50.0, 9);

        // `--json`: the JSON report is written first, then the ratchet narrative.
        let mut stdout = Vec::new();
        serde_json::to_writer_pretty(&mut stdout, &report).unwrap();
        let mut stderr = Vec::new();
        render_ratchet(&outcome, true, &mut stdout, &mut stderr).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_slice(&stdout).expect("stdout must stay valid JSON");
        assert!(parsed.get("resolution").is_some());
        let err = String::from_utf8(stderr).unwrap();
        assert!(err.contains("KNAV Score"), "{err}");
        assert!(err.contains("IMPROVEMENT: calls"), "{err}");

        // Human mode: the same narrative belongs on stdout.
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        render_ratchet(&outcome, false, &mut stdout, &mut stderr).unwrap();
        let out = String::from_utf8(stdout).unwrap();
        assert!(out.contains("KNAV Score"), "{out}");
        assert!(out.contains("IMPROVEMENT: calls"), "{out}");
        assert!(stderr.is_empty());
    }

    #[test]
    fn gap_table_uses_bottleneck_and_top5_targets() {
        let report = report_with(70.0, 50.0, 9);
        let baseline = BaselineFile {
            format_version: 1,
            machine: report.machine.clone(),
            report: report.clone(),
        };
        let targets = RepoTargets {
            score: Some(80.0),
            bottleneck: Some(65.0),
            completion_top1: Some(70.0),
            completion_top5: Some(95.0),
            ..Default::default()
        };
        let table = format_gap_table(&report, &baseline, Some(&targets));
        // bottleneck and completion_top5 are part of the target ladder, not dead fields.
        assert!(
            table.contains("bottleneck: calls 50.00 (target 65.00)"),
            "{table}"
        );
        assert!(table.contains("top5 90.0 (target 95.0)"), "{table}");
        assert!(table.contains("top1 50.0 (target 70.0)"), "{table}");
    }

    #[test]
    fn ratchet_rejects_completion_recall_drop() {
        let base = metrics(70.0, 80.0, 50);
        // `any` is the recall ceiling: a candidate can vanish from the list while top1,
        // top5 and MRR stay flat. It must be ratcheted too.
        let mut cur = metrics(70.0, 80.0, 50);
        cur.completion_any = base.completion_any - 5.0;
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(
            fail.iter().any(|f| f.contains("completion any")),
            "{fail:?}"
        );
        // Within the 2pp noise tolerance it passes.
        cur.completion_any = base.completion_any - 1.0;
        let (fail, _) = compare_ratchet(&cur, &base);
        assert!(
            !fail.iter().any(|f| f.contains("completion any")),
            "{fail:?}"
        );
    }

    #[test]
    fn ratchet_rejects_invariant_coverage_collapse() {
        let base = metrics(70.0, 80.0, 60); // I1 60/60
        // The oracle shrank to nothing: 0 failures out of 0 checks is not a pass.
        let collapsed = RatchetMetrics {
            invariants: vec![("I1".into(), 0, 0, 0)],
            ..metrics(70.0, 80.0, 0)
        };
        let (fail, _) = compare_ratchet(&collapsed, &base);
        assert!(
            fail.iter().any(|f| f.contains("coverage collapsed")),
            "{fail:?}"
        );
        // A real shrink (resolution improved, so I4 has fewer unresolved cases) is not a
        // collapse and must not fail: 20 >= 60 * 0.25.
        let shrunk = RatchetMetrics {
            invariants: vec![("I1".into(), 20, 20, 20)],
            ..metrics(70.0, 80.0, 20)
        };
        let (fail, _) = compare_ratchet(&shrunk, &base);
        assert!(!fail.iter().any(|f| f.contains("coverage")), "{fail:?}");
    }

    #[test]
    fn ratchet_rejects_a_vacuous_zero_hit_oracle() {
        // I2 ran 60 checks but never hit a candidate (e.g. an emptied ident_to_files):
        // 60/60 passes proves nothing, so coverage - not the raw check count - is compared.
        let base = RatchetMetrics {
            invariants: vec![("I2".into(), 60, 60, 60)],
            ..metrics(70.0, 80.0, 60)
        };
        let blind = RatchetMetrics {
            invariants: vec![("I2".into(), 60, 60, 0)],
            ..metrics(70.0, 80.0, 60)
        };
        let (fail, _) = compare_ratchet(&blind, &base);
        assert!(
            fail.iter().any(|f| f.contains("coverage")),
            "a zero-hit oracle must be ratcheted: {fail:?}"
        );

        // Even without a baseline that had hits, a blind oracle fails closed.
        let empty_base = RatchetMetrics {
            invariants: vec![("I2".into(), 60, 60, 0)],
            ..metrics(70.0, 80.0, 60)
        };
        let (fail, _) = compare_ratchet(&blind, &empty_base);
        assert!(fail.iter().any(|f| f.contains("no oracle coverage")), "{fail:?}");
    }

    #[test]
    fn invariant_check_records_oracle_coverage() {
        let mut acc = InvAcc::new(I2);
        // A check that ran against an empty oracle still counts as a check, not a hit.
        acc.check_covered(true, false, || "vacuous".to_string());
        assert_eq!((acc.total, acc.passed, acc.covered), (1, 1, 0));
        acc.check_covered(true, true, || "hit".to_string());
        assert_eq!((acc.total, acc.passed, acc.covered), (2, 2, 1));
        // Regular checks are covered by construction.
        acc.check(false, || "failure".to_string());
        assert_eq!((acc.total, acc.passed, acc.covered), (3, 2, 2));
        assert_eq!(acc.failures, vec!["failure".to_string()]);
    }

    #[test]
    fn min_invariant_rate_fails_closed_on_zero_checks_and_missing_ids() {
        let gate = RegressionThresholds {
            min_invariant_rate: Some(90.0),
            ..Default::default()
        };

        // A zero-check invariant is not 100%.
        let mut r = report_with(70.0, 50.0, 9);
        r.invariants.invariants = vec![InvariantStat {
            id: I1.into(),
            passed: 0,
            total: 0,
            covered: 0,
            failures: vec![],
            notes: vec![],
        }];
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("I1_strict_definition_roundtrip has no checks"), "{err}");

        // Missing invariants are failures, not silently skipped.
        let mut r = report_with(70.0, 50.0, 9);
        r.invariants.invariants.clear();
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("I1_strict_definition_roundtrip missing"), "{err}");

        // All five present and healthy passes.
        let mut r = report_with(70.0, 50.0, 9);
        r.invariants.invariants = [I1, I2, I3, I4, I5]
            .iter()
            .map(|id| InvariantStat {
                id: (*id).into(),
                passed: 10,
                total: 10,
                covered: 10,
                failures: vec![],
                notes: vec![],
            })
            .collect();
        assert!(check_regression_gate(&r, &gate).is_ok());
    }

    #[test]
    fn ratchet_accepts_noise_and_reports_improvements() {
        let base = metrics(70.0, 80.0, 50);
        let (fail, imp) = compare_ratchet(&metrics(70.1, 80.1, 50), &base);
        assert!(fail.is_empty(), "{fail:?}");
        assert!(imp.is_empty()); // within tolerance of 0.25
        let (fail, imp) = compare_ratchet(&metrics(72.0, 83.0, 51), &base);
        assert!(fail.is_empty());
        assert!(imp.iter().any(|i| i.contains("knav_score")));
        assert!(imp.iter().any(|i| i.contains("invariant")));
    }

    #[test]
    fn old_gate_json_deserializes_with_new_optional_fields() {
        let raw = r#"{"max_cold_index_ms":2000.0,"min_resolution_pct":80.0}"#;
        let g: RegressionThresholds = serde_json::from_str(raw).unwrap();
        assert_eq!(g.max_cold_index_ms, Some(2000.0));
        assert_eq!(g.min_resolution_pct, Some(80.0));
        assert!(g.min_score.is_none());
        assert!(g.min_completion_top1_pct.is_none());
        assert!(g.min_strict_score.is_none());
        assert!(g.min_strict_types_pct.is_none());
    }

    /// #497: the Strict floors are part of the gate (and of `is_empty`), fail closed when
    /// the report carries no Strict measurement, and never touch the Lenient floors.
    #[test]
    fn strict_gate_floors_are_wired_and_fail_closed() {
        for gate in [
            RegressionThresholds {
                min_strict_score: Some(80.0),
                ..Default::default()
            },
            RegressionThresholds {
                min_strict_types_pct: Some(80.0),
                ..Default::default()
            },
            RegressionThresholds {
                min_strict_calls_pct: Some(80.0),
                ..Default::default()
            },
            RegressionThresholds {
                min_strict_members_pct: Some(80.0),
                ..Default::default()
            },
            RegressionThresholds {
                min_strict_named_args_pct: Some(80.0),
                ..Default::default()
            },
        ] {
            assert!(!gate.is_empty(), "Strict floor missing from is_empty");
        }

        let mut r = report_with(70.0, 50.0, 9);
        r.resolution.strict_buckets = Some(bucket_set(79.0));
        r.resolution.strict_knav_score = Some(79.0);
        let gate = RegressionThresholds {
            min_strict_score: Some(80.0),
            min_strict_types_pct: Some(80.0),
            min_strict_calls_pct: Some(80.0),
            min_strict_members_pct: Some(80.0),
            min_strict_named_args_pct: Some(80.0),
            ..Default::default()
        };
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        for name in [
            "strict knav_score",
            "strict types_pct",
            "strict calls_pct",
            "strict members_pct",
            "strict named_args_pct",
        ] {
            assert!(err.contains(name), "{name} not reported: {err}");
        }

        // No Strict measurement: a configured floor fails closed instead of passing.
        r.resolution.strict_buckets = None;
        r.resolution.strict_knav_score = None;
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("strict knav_score unavailable"), "{err}");
        assert!(err.contains("strict types_pct unavailable"), "{err}");

        // At/above every floor it passes.
        r.resolution.strict_buckets = Some(bucket_set(80.0));
        r.resolution.strict_knav_score = Some(80.0);
        assert!(check_regression_gate(&r, &gate).is_ok());
    }

    /// #456: a typo must be a parse error and an all-None gate must be rejected, never
    /// silently accepted as a gate that can only print PASSED.
    #[test]
    fn gate_files_reject_typos_and_empty_thresholds() {
        let dir = tempfile::tempdir().unwrap();

        let typo = dir.path().join("typo.json");
        std::fs::write(&typo, r#"{"min_resoluton_pct":82.0}"#).unwrap();
        let err = format!("{:#}", load_gate(&typo).unwrap_err());
        assert!(err.contains("min_resoluton_pct"), "{err}");

        let empty = dir.path().join("empty.json");
        std::fs::write(&empty, "{}").unwrap();
        let err = load_gate(&empty).unwrap_err().to_string();
        assert!(err.contains("no thresholds"), "{err}");

        let ok = dir.path().join("ok.json");
        std::fs::write(&ok, r#"{"min_resolution_pct":82.0}"#).unwrap();
        assert_eq!(
            load_gate(&ok).unwrap().min_resolution_pct,
            Some(82.0)
        );
    }

    #[test]
    fn completion_rank_attribution_records_ranks_and_bounded_samples() {
        let mut ranks = CompletionRankStats::default();
        // Rank 1 (top1 hit): histogram only, never a sample.
        ranks.record(OccKind::Call, "foo", "fo", Some(0));
        // Ranks 2..=5: histogram plus a bounded sample carrying the 1-based rank.
        ranks.record(OccKind::MemberCall, "x", "x", Some(2));
        ranks.record(OccKind::NamedArg, "greeting =", "gre", Some(1));
        ranks.record(OccKind::TypeRef, "Widget", "Wi", Some(4));
        // A total miss and a hit outside the top5 are not ranking errors.
        ranks.record(OccKind::Call, "missing", "mi", None);
        ranks.record(OccKind::Call, "far", "fa", Some(7));

        assert_eq!(ranks.rank_histogram, [1, 1, 1, 0, 1]);
        assert_eq!(ranks.rank_misses(), 3);
        assert_eq!(
            ranks.sample_rank_misses,
            vec![
                "MemberCall:x (prefix=x, rank=3)".to_string(),
                "NamedArg:greeting = (prefix=gre, rank=2)".to_string(),
                "TypeRef:Widget (prefix=Wi, rank=5)".to_string(),
            ]
        );

        // The sample list is bounded; the histogram stays exact.
        for i in 0..CompletionRankStats::MAX_SAMPLES {
            ranks.record(OccKind::Call, &format!("sym{i}"), "sy", Some(1));
        }
        assert_eq!(
            ranks.sample_rank_misses.len(),
            CompletionRankStats::MAX_SAMPLES
        );
        assert_eq!(
            ranks.rank_histogram[1],
            1 + CompletionRankStats::MAX_SAMPLES
        );
    }

    #[test]
    fn sample_fingerprint_is_order_independent_and_sensitive() {
        let a = vec![
            SampleId { path: "a.kt".into(), line: 1, col: 2, kind: "Call".into(), name: "x".into(), ordinal: Some(0) },
            SampleId { path: "b.kt".into(), line: 3, col: 4, kind: "TypeRef".into(), name: "Y".into(), ordinal: Some(0) },
        ];
        let mut b = a.clone();
        b.reverse();
        assert_eq!(sample_fingerprint(&a), sample_fingerprint(&b));
        let mut c = a.clone();
        c[0].line = 99;
        assert_ne!(sample_fingerprint(&a), sample_fingerprint(&c));
    }

    #[test]
    fn standalone_utf16_matches_emoji_and_cjk() {
        let line = r#"val s = "🚀你好"; val target = 1"#;
        let byte_col = line.find("target").unwrap() as u32;
        assert_eq!(standalone_utf16_col(line, byte_col), 20);
        assert_eq!(
            knav_lsp::utf16::utf16_to_utf8_col(line, standalone_utf16_col(line, byte_col)),
            byte_col
        );
    }

    fn report_with(score: f64, calls: f64, inv: usize) -> BenchmarkReport {
        let mut buckets = BucketSet::default();
        buckets.calls = BucketStat { total: 10, resolved: 5, pct: calls };
        let resolution = ResolutionStats {
            total_occurrences: 10,
            resolved_total: 5,
            resolution_pct: 50.0,
            workspace_hits: 0,
            local_hits: 0,
            binary_hits: 0,
            android_res_hits: 0,
            type_refs_total: 0,
            type_refs_resolved: 0,
            calls_total: 10,
            calls_resolved: 5,
            member_refs_total: 0,
            member_refs_resolved: 0,
            top_unresolved: vec![],
            score: Some(ScoreSummary {
                score_version: 1,
                knav_score: score,
                bottleneck: calls,
                bottleneck_bucket: "calls".into(),
                contributing_buckets: vec!["calls".into()],
            }),
            buckets,
            strict_buckets: Some(BucketSet::default()),
            strict_knav_score: Some(score),
            strict_bottleneck: Some(calls),
            strict_bottleneck_bucket: Some("calls".into()),
            lenient_only_count: 0,
            lenient_strict_target_mismatch: 0,
            dependency_unavailable: DependencyGap::default(),
        };
        BenchmarkReport {
            root: ".".into(),
            modules: 1,
            files: 1,
            decls: 1,
            binary_classes: 0,
            android_resources: 0,
            cold_index_ms: 1.0,
            warm_index_ms: 1.0,
            rss_mb: Some(1.0),
            cold_peak_rss_mb: Some(1.5),
            warm_rss_mb: Some(1.0),
            post_churn_rss_mb: Some(1.2),
            rss_delta_mb: Some(0.2),
            resolution,
            artifact_resolution: knav_project::sdk::ArtifactResolution {
                declared: 2,
                resolved: 1,
                unresolved: vec!["org.example:absent:1.0".into()],
                ..Default::default()
            },
            completion: CompletionStats {
                queries: 1,
                top1_hits: 1,
                top5_hits: 1,
                any_hits: 1,
                top1_pct: 50.0,
                top5_pct: 90.0,
                any_pct: 100.0,
                mrr: 0.5,
                latency: LatencySummary::default(),
                sample_misses: vec![],
                rank_histogram: [0; 5],
                sample_rank_misses: vec![],
                zero_prefix_member: 0,
                zero_prefix_member_queries: 0,
                zero_prefix_member_pct: 0.0,
                sample_zero_prefix_misses: Vec::new(),
            },
            definition: LatencySummary::default(),
            references: LatencySummary::default(),
            hover: LatencySummary::default(),
            workspace_symbol: LatencySummary::default(),
            document_symbol: LatencySummary::default(),
            incremental_edit: LatencySummary::default(),
            incremental_decl_edit: LatencySummary::default(),
            semantic_tokens: LatencySummary::default(),
            inlay_hint: LatencySummary::default(),
            code_action: LatencySummary::default(),
            signature_help: LatencySummary::default(),
            rename: LatencySummary::default(),
            invariants: InvariantReport {
                invariants: vec![InvariantStat {
                    id: "I1".into(),
                    passed: inv,
                    total: 10,
                    covered: 10,
                    failures: vec![],
                    notes: vec![],
                }],
                lenient_strict_divergence: 0,
            },
            seed: 0,
            sample_fingerprint: "abc".into(),
            completion_fingerprint: "def".into(),
            correctness_fingerprint: "ghi".into(),
            completion_anchors: vec![],
            correctness_anchors: vec![],
            completion_anchor_ranks: vec![],
            machine: "test/arch".into(),
        }
    }

    #[test]
    fn baseline_roundtrips_through_json() {
        let r = report_with(70.0, 50.0, 9);
        let b = BaselineFile { format_version: 1, machine: r.machine.clone(), report: r.clone() };
        let raw = serde_json::to_string(&b).unwrap();
        let back: BaselineFile = serde_json::from_str(&raw).unwrap();
        assert_eq!(back.report.resolution.score.unwrap().knav_score, 70.0);
        assert_eq!(back.machine, "test/arch");
    }

    #[test]
    fn rel_path_canonicalizes_the_root_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a/b.kt");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        // Index paths are canonicalized, so only the root spelling may vary.
        let canon = file.canonicalize().unwrap();
        let weird = dir.path().join("a/..");
        assert_eq!(rel_path(&weird, &canon), "a/b.kt");
        assert_eq!(rel_path(dir.path(), &canon), "a/b.kt");
    }

    #[test]
    fn update_refuses_across_machines_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let r = report_with(70.0, 50.0, 9);
        let mut other = BaselineFile {
            format_version: 1,
            machine: "some/other/cpu".into(),
            report: r.clone(),
        };
        other.report.machine = "some/other/cpu".into();
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();
        assert!(update_baseline(&path, &r, false, false).is_err());
        // --force overrides.
        update_baseline(&path, &r, true, false).unwrap();
        assert_eq!(load_baseline(&path).unwrap().machine, r.machine);
    }

    /// #457: `--allow-machine-mismatch` is documented to override for `--update` too, not
    /// only for a ratchet comparison.
    #[test]
    fn update_allows_cross_machine_with_allow_machine_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let r = report_with(70.0, 50.0, 9);
        let mut other = BaselineFile {
            format_version: 1,
            machine: "some/other/cpu".into(),
            report: r.clone(),
        };
        other.report.machine = "some/other/cpu".into();
        std::fs::write(&path, serde_json::to_string(&other).unwrap()).unwrap();
        assert!(update_baseline(&path, &r, false, false).is_err());
        update_baseline(&path, &r, false, true).unwrap();
        assert_eq!(load_baseline(&path).unwrap().machine, r.machine);
    }

    #[test]
    fn update_requires_force_to_lower_across_a_new_sample_set() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let mut r = report_with(70.0, 50.0, 9);
        update_baseline(&path, &r, false, false).unwrap();
        // A new sample fingerprint is not a license to ratchet DOWN: the monotone guard
        // still applies, so lowering needs --force.
        r.sample_fingerprint = "different".into();
        r.resolution.score.as_mut().unwrap().knav_score = 10.0;
        assert!(update_baseline(&path, &r, false, false).is_err());
        update_baseline(&path, &r, true, false).unwrap();
        assert_eq!(
            load_baseline(&path).unwrap().report.sample_fingerprint,
            "different"
        );
        // An improvement across a new sample set is accepted without --force.
        r.completion_fingerprint = "another".into();
        r.resolution.score.as_mut().unwrap().knav_score = 90.0;
        update_baseline(&path, &r, false, false).unwrap();
        assert_eq!(
            load_baseline(&path).unwrap().report.resolution.score.unwrap().knav_score,
            90.0
        );
    }

    #[test]
    fn update_refuses_to_lower_perf_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let mut r = report_with(70.0, 50.0, 9);
        r.definition = latency(1.0, 10.0, 20.0);
        update_baseline(&path, &r, false, false).unwrap();
        // p95 blows past the 1.5x noise factor: a re-record must not lower it silently.
        let mut slow = r.clone();
        slow.definition = latency(1.0, 16.0, 20.0);
        assert!(update_baseline(&path, &slow, false, false).is_err());
        update_baseline(&path, &slow, true, false).unwrap();
        // Within the generous noise factors (p50 x2, p95 x1.5, max x2) it passes.
        let mut noisy = r.clone();
        noisy.definition = latency(1.9, 14.0, 39.0);
        update_baseline(&path, &noisy, false, false).unwrap();
    }

    #[test]
    fn perf_ratchet_ignores_sub_millisecond_latency_noise() {
        let mut base = report_with(70.0, 50.0, 9);
        base.definition = latency(0.1, 0.2, 0.5);
        // Ratios exceeded (>=1.5x) but the absolute deltas are sub-millisecond jitter.
        let mut noisy = base.clone();
        noisy.definition = latency(0.2, 0.35, 0.9);
        let failures = compare_perf(&noisy, &base);
        assert!(failures.is_empty(), "{failures:?}");
        // A millisecond-scale regression is still caught.
        let mut real = base.clone();
        real.definition = latency(1.0, 5.0, 8.0);
        let failures = compare_perf(&real, &base);
        assert!(!failures.is_empty());
    }

    #[test]
    fn update_refuses_to_lower_baseline_without_force() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let mut r = report_with(70.0, 50.0, 9);
        update_baseline(&path, &r, false, false).unwrap();
        // Same machine, worse score -> refused.
        r.resolution.score.as_mut().unwrap().knav_score = 60.0;
        assert!(update_baseline(&path, &r, false, false).is_err());
        // Improvement -> accepted.
        r.resolution.score.as_mut().unwrap().knav_score = 80.0;
        update_baseline(&path, &r, false, false).unwrap();
        let b = load_baseline(&path).unwrap();
        assert_eq!(b.report.resolution.score.unwrap().knav_score, 80.0);
        // --force allows lowering.
        r.resolution.score.as_mut().unwrap().knav_score = 10.0;
        update_baseline(&path, &r, true, false).unwrap();
    }

    fn latency(p50: f64, p95: f64, max: f64) -> LatencySummary {
        LatencySummary {
            // The documented p95 minimum: tests for the small-set p50 fallback build
            // their summary explicitly instead (#541).
            count: MIN_SAMPLES_FOR_P95,
            p50_ms: p50,
            p95_ms: p95,
            p99_ms: p95,
            max_ms: max,
        }
    }

    #[test]
    fn latency_gate_uses_p50_below_200_samples_and_p95_at_or_above() {
        let gate = RegressionThresholds {
            max_semantic_tokens_p95_ms: Some(0.05),
            ..Default::default()
        };
        let mut r = report_with(70.0, 50.0, 9);
        // 20 samples: p95 is the 19th of 20, so a fast outlier must not hide a slow p50.
        r.semantic_tokens = LatencySummary {
            count: 20,
            p50_ms: 0.09,
            p95_ms: 0.01,
            p99_ms: 0.01,
            max_ms: 0.01,
        };
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(
            err.contains("semantic_tokens p50 (n=20 < 200) 0.09 > max 0.05"),
            "{err}"
        );

        // 200 samples: p95 is trusted again, so the same slow p50 passes behind a fast p95.
        r.semantic_tokens.count = MIN_SAMPLES_FOR_P95;
        assert!(check_regression_gate(&r, &gate).is_ok());
        // ... and a slow p95 fails, without the fallback annotation.
        r.semantic_tokens.p95_ms = 0.09;
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("semantic_tokens p95 0.09 > max 0.05"), "{err}");
        assert!(!err.contains("n=200"), "{err}");
    }

    #[test]
    fn latency_gate_fails_closed_without_samples() {
        let gate = RegressionThresholds {
            max_rename_p95_ms: Some(10.0),
            ..Default::default()
        };
        let mut r = report_with(70.0, 50.0, 9);
        r.rename = LatencySummary::default();
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("rename has no samples"), "{err}");
        // No configured ceiling: an absent query class is fine.
        assert!(check_regression_gate(&r, &RegressionThresholds::default()).is_ok());
    }

    #[test]
    fn perf_ratchet_compares_p95_only_when_both_sides_have_200_samples() {
        let small = |p50: f64, p95: f64| LatencySummary {
            count: 20,
            p50_ms: p50,
            p95_ms: p95,
            p99_ms: p95,
            max_ms: p95,
        };
        let mut base = report_with(70.0, 50.0, 9);
        base.definition = small(1.0, 2.0);
        // A p95 blow-up on a 20-sample set is not ratcheted: it is a max in disguise.
        let mut worse = base.clone();
        worse.definition = small(1.0, 100.0);
        assert!(compare_perf(&worse, &base).is_empty());
        // p50 still carries the small set.
        let mut slow = base.clone();
        slow.definition = small(10.0, 2.0);
        assert!(
            compare_perf(&slow, &base)
                .iter()
                .any(|m| m.contains("definition p50")),
            "{:?}",
            compare_perf(&slow, &base)
        );
        // With 200 samples on both sides the p95 comparison is back.
        base.definition.count = MIN_SAMPLES_FOR_P95;
        worse.definition.count = MIN_SAMPLES_FOR_P95;
        assert!(
            compare_perf(&worse, &base)
                .iter()
                .any(|m| m.contains("definition p95")),
            "{:?}",
            compare_perf(&worse, &base)
        );
    }

    #[test]
    fn perf_ratchet_fails_closed_when_a_class_has_no_samples() {
        let mut base = report_with(70.0, 50.0, 9);
        base.definition = LatencySummary {
            count: 20,
            p50_ms: 1.0,
            p95_ms: 1.0,
            p99_ms: 1.0,
            max_ms: 1.0,
        };
        let mut cur = base.clone();
        cur.definition = LatencySummary::default();
        let failures = compare_perf(&cur, &base);
        assert!(
            failures.iter().any(|f| f.contains("definition produced no samples")),
            "{failures:?}"
        );
    }

    #[test]
    fn rss_parsers_reject_failed_measurements() {
        assert_eq!(kb_to_mb(2048.0), Some(2.0));
        assert_eq!(kb_to_mb(0.0), None);
        assert_eq!(kb_to_mb(f64::NAN), None);
        assert_eq!(bytes_to_mb(2.0 * 1024.0 * 1024.0), Some(2.0));
        assert_eq!(bytes_to_mb(0.0), None);
        assert_eq!(
            parse_proc_status_rss_kb("Name:\tknav\nVmRSS:\t  1024 kB\n"),
            Some(1024.0)
        );
        assert_eq!(parse_proc_status_rss_kb("Name:\tknav\n"), None);
        assert_eq!(parse_proc_status_rss_kb("VmRSS:\tgarbage kB\n"), None);
        assert_eq!(parse_ps_rss_kb("  1024\n"), Some(1024.0));
        assert_eq!(parse_ps_rss_kb("not a number"), None);
        assert_eq!(parse_ps_rss_kb(""), None);
    }

    #[test]
    fn rss_gate_fails_closed_when_measurement_is_unavailable() {
        let gate = RegressionThresholds {
            max_rss_mb: Some(100.0),
            ..Default::default()
        };
        let mut r = report_with(70.0, 50.0, 9);
        r.rss_mb = None;
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("rss_mb unavailable"), "{err}");
        r.rss_mb = Some(101.0);
        assert!(check_regression_gate(&r, &gate).is_err());
        r.rss_mb = Some(99.0);
        assert!(check_regression_gate(&r, &gate).is_ok());
        // No RSS ceiling configured: an unavailable value is not a failure.
        r.rss_mb = None;
        assert!(check_regression_gate(&r, &RegressionThresholds::default()).is_ok());
    }

    #[test]
    fn perf_ratchet_compares_p95_not_only_p50() {
        let mut base = report_with(70.0, 50.0, 9);
        base.definition = latency(1.0, 10.0, 20.0);
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };
        let opts = RatchetOptions {
            perf: true,
            ..Default::default()
        };

        // p50 unchanged, tail blows up: p95 must fail (max is reported, not ratcheted).
        let mut cur = report_with(70.0, 50.0, 9);
        cur.definition = latency(1.0, 100.0, 200.0);
        let outcome = check_ratchet(&cur, &baseline, &opts, None).unwrap();
        assert!(
            outcome.failures.iter().any(|f| f.contains("definition p95")),
            "{:?}",
            outcome.failures
        );
        assert!(
            !outcome
                .failures
                .iter()
                .any(|f| f.contains("definition p50")),
            "{:?}",
            outcome.failures
        );

        // Perf stays opt-in: the same run passes without --perf-ratchet.
        let outcome = check_ratchet(&cur, &baseline, &RatchetOptions::default(), None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);

        // Within the noise factor (p95 x1.5) it passes.
        let mut noisy = report_with(70.0, 50.0, 9);
        noisy.definition = latency(1.0, 14.0, 38.0);
        let outcome = check_ratchet(&noisy, &baseline, &opts, None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    }

    #[test]
    fn perf_ratchet_fails_closed_when_rss_is_unavailable() {
        let opts = RatchetOptions {
            perf: true,
            ..Default::default()
        };
        let mut base = report_with(70.0, 50.0, 9);
        base.rss_mb = Some(100.0);
        let baseline = BaselineFile {
            format_version: 1,
            machine: base.machine.clone(),
            report: base,
        };

        // Unmeasured current RSS must not pass silently.
        let mut cur = report_with(70.0, 50.0, 9);
        cur.rss_mb = None;
        let outcome = check_ratchet(&cur, &baseline, &opts, None).unwrap();
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("rss_mb unavailable")),
            "{:?}",
            outcome.failures
        );

        // A baseline without RSS cannot disable the check either.
        let mut zero = report_with(70.0, 50.0, 9);
        zero.rss_mb = None;
        let zero_baseline = BaselineFile {
            format_version: 1,
            machine: zero.machine.clone(),
            report: zero,
        };
        cur.rss_mb = Some(100.0);
        let outcome = check_ratchet(&cur, &zero_baseline, &opts, None).unwrap();
        assert!(
            outcome
                .failures
                .iter()
                .any(|f| f.contains("rss_mb baseline unavailable")),
            "{:?}",
            outcome.failures
        );

        // A real measurement is compared against the 1.5x factor.
        cur.rss_mb = Some(151.0);
        let outcome = check_ratchet(&cur, &baseline, &opts, None).unwrap();
        assert!(
            outcome.failures.iter().any(|f| f.contains("rss_mb ")),
            "{:?}",
            outcome.failures
        );
        cur.rss_mb = Some(149.0);
        let outcome = check_ratchet(&cur, &baseline, &opts, None).unwrap();
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    }

    #[test]
    fn unavailable_rss_roundtrips_as_null_and_cannot_be_recorded() {
        let mut r = report_with(70.0, 50.0, 9);
        r.rss_mb = None;
        let raw = serde_json::to_string(&r).unwrap();
        assert!(raw.contains("\"rss_mb\":null"), "{raw}");
        let back: BenchmarkReport = serde_json::from_str(&raw).unwrap();
        assert!(back.rss_mb.is_none());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        assert!(update_baseline(&path, &r, false, false).is_err());
        assert!(!path.exists());
    }

    fn import(path: &str, alias: Option<&str>, wildcard: bool) -> ImportDecl {
        ImportDecl {
            path: path.to_string(),
            alias: alias.map(str::to_string),
            is_wildcard: wildcard,
            is_static: false,
            span: TextSpan::default(),
        }
    }

    #[test]
    fn missing_dependency_owner_only_classifies_provably_absent_owners() {
        let indexed = |owner: &str| matches!(owner, "org.assertj.core.api" | "com.example");

        // Explicit import whose owner is absent from both indexes: classified.
        let imports = vec![import("org.junit.jupiter.api.Test", None, false)];
        assert_eq!(
            missing_dependency_owner(&imports, "Test", &indexed).as_deref(),
            Some("org.junit.jupiter.api")
        );

        // Owner indexed: a plain unresolved miss, never hidden as a dependency gap.
        let imports = vec![import("org.assertj.core.api.Assertions", None, false)];
        assert_eq!(
            missing_dependency_owner(&imports, "Assertions", &indexed),
            None
        );

        // Wildcard imports do not prove which owner a name came from.
        let imports = vec![import("org.junit.jupiter.api", None, true)];
        assert_eq!(missing_dependency_owner(&imports, "Test", &indexed), None);

        // No explicit import of the name at all.
        let imports = vec![import("org.junit.jupiter.api.Test", None, false)];
        assert_eq!(missing_dependency_owner(&imports, "Nested", &indexed), None);

        // Aliased import binds the alias, not the original simple name.
        let imports = vec![import(
            "org.junit.jupiter.api.Test",
            Some("JUnitTest"),
            false,
        )];
        assert_eq!(
            missing_dependency_owner(&imports, "JUnitTest", &indexed).as_deref(),
            Some("org.junit.jupiter.api")
        );
        assert_eq!(missing_dependency_owner(&imports, "Test", &indexed), None);

        // Same simple name imported from an indexed owner too: ambiguous, not classified.
        let imports = vec![
            import("org.junit.jupiter.api.Test", None, false),
            import("com.example.Test", None, false),
        ];
        assert_eq!(missing_dependency_owner(&imports, "Test", &indexed), None);
    }

    #[test]
    fn artifact_resolution_is_reported_but_never_scored() {
        let mut buckets = BucketSet::default();
        buckets.types = BucketStat {
            total: 10,
            resolved: 5,
            pct: 50.0,
        };
        let score = score_from_buckets(&buckets);
        let artifacts = knav_project::sdk::ArtifactResolution {
            declared: 2,
            resolved: 1,
            unresolved: vec!["org.example:absent:1.0".into()],
            ..Default::default()
        };
        assert_eq!(artifacts.declared - artifacts.resolved, artifacts.unresolved.len());
        // The diagnostic does not mutate the buckets or the score it explains.
        assert_eq!(buckets.types.pct, 50.0);
        assert_eq!(score.knav_score, 50.0);
        assert_eq!(score.bottleneck_bucket, "types");
    }

    #[test]
    fn dependency_gap_is_reported_but_never_scored() {
        let mut buckets = BucketSet::default();
        buckets.types = BucketStat {
            total: 100,
            resolved: 60,
            pct: 60.0,
        };
        let score = score_from_buckets(&buckets);
        let gap = DependencyGap {
            by_bucket: BTreeMap::from([("types".to_string(), 30)]),
            top_missing_packages: vec![("org.junit.jupiter.api".to_string(), 30)],
        };
        assert_eq!(gap.total(), 30);
        // The diagnostic does not mutate the bucket or the score it explains.
        assert_eq!(buckets.types.pct, 60.0);
        assert_eq!(score.knav_score, 60.0);
        assert_eq!(score.bottleneck_bucket, "types");
    }

    /// #456: with --no-binaries the binary index is empty by request, so jar-satisfied
    /// import owners must not be classified as missing dependencies.
    #[test]
    fn dependency_gap_is_not_measured_without_binary_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        let src = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("A.kt"),
            "package com.ex\nimport com.absent.Foo\nfun use() { Foo() }\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        // The old always-on classification attributes the miss to an absent dependency.
        let with_binaries = compute_resolution_stats(&idx, true);
        assert!(
            with_binaries.dependency_unavailable.total() > 0,
            "{:?}",
            with_binaries.dependency_unavailable
        );
        // Not measured when the user disabled the binary index.
        let without_binaries = compute_resolution_stats(&idx, false);
        assert_eq!(without_binaries.dependency_unavailable.total(), 0);
        // It is a diagnostic only: the scored buckets are identical.
        assert_eq!(with_binaries.buckets.calls.pct, without_binaries.buckets.calls.pct);
    }

    /// #135/#136: admitting Gradle `.kts` build scripts must not move the scored buckets or
    /// any sample: build-script files are excluded from the buckets, the occurrence samplers
    /// (accuracy, completion and the correctness pool) and the declaration sampler.
    #[test]
    fn build_scripts_are_excluded_from_buckets_and_every_sampler() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        let src = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("A.kt"),
            "package com.ex\n\nfun helper() {}\nfun use() { helper() }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "plugins { id(\"com.android.application\") }\ndependencies {\n    implementation(\"androidx.core:core-ktx:1.0.0\")\n}\n",
        )
        .unwrap();

        let model = knav_project::WorkspaceModel::discover_static_only(root).unwrap();
        assert!(!model.build_scripts.is_empty());
        let opts = || BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let with_scripts = WorkspaceIndex::build_from_model(model.clone(), opts()).unwrap();
        let mut without_model = model;
        without_model.build_scripts.clear();
        let without = WorkspaceIndex::build_from_model(without_model, opts()).unwrap();

        let a = compute_resolution_stats(&with_scripts, false);
        let b = compute_resolution_stats(&without, false);
        assert_eq!(a.total_occurrences, b.total_occurrences);
        assert_eq!(a.calls_total, b.calls_total);
        assert_eq!(a.buckets.calls.total, b.buckets.calls.total);
        assert_eq!(a.buckets.types.total, b.buckets.types.total);
        assert_eq!(a.buckets.members.total, b.buckets.members.total);
        assert_eq!(a.buckets.named_args.total, b.buckets.named_args.total);

        let order = sorted_file_order(&with_scripts);
        let points = sample_occurrences(
            &with_scripts,
            &order,
            10_000,
            7,
            accuracy_sampleable,
        );
        assert!(!points.is_empty());
        assert!(
            points
                .iter()
                .all(|p| !with_scripts.is_build_script(with_scripts.files[p.file].id)),
            "a build script entered the occurrence sample"
        );
        let decls = sample_decls(&with_scripts, &order, 10_000, 7);
        assert!(!decls.is_empty());
        assert!(
            decls
                .iter()
                .all(|&(fi, _)| !with_scripts.is_build_script(with_scripts.files[fi].id)),
            "a build script entered the declaration sample"
        );

        // Same sample set as an index without the build scripts: the fingerprint is stable.
        let without_order = sorted_file_order(&without);
        let without_points = sample_occurrences(
            &without,
            &without_order,
            10_000,
            7,
            accuracy_sampleable,
        );
        assert_eq!(
            sample_fingerprint(&sample_ids(&with_scripts, root, &points)),
            sample_fingerprint(&sample_ids(&without, root, &without_points)),
            "admitting build scripts must not change the accuracy sample fingerprint"
        );
        let decl_names = |idx: &WorkspaceIndex, points: &[(usize, usize)]| {
            points
                .iter()
                .map(|&(fi, di)| {
                    (
                        idx.files[fi].path.clone(),
                        idx.files[fi].summary.decls[di].name.clone(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            decl_names(&with_scripts, &decls),
            decl_names(&without, &sample_decls(&without, &without_order, 10_000, 7)),
            "admitting build scripts must not change the declaration sample"
        );
    }

    // -----------------------------------------------------------------------
    // #493: realistic didChange, keystroke handler latencies, 3-point RSS
    // -----------------------------------------------------------------------

    #[test]
    fn stratified_file_sample_covers_all_three_strata_deterministically() {
        // 100 files with strictly increasing sizes: index i has length (i + 1) * 10.
        let sizes: Vec<(usize, u64)> = (0..100).map(|i| (i, (i as u64 + 1) * 10)).collect();
        let picked = stratified_file_sample(&sizes, 3, 7);
        assert_eq!(picked, stratified_file_sample(&sizes, 3, 7));
        assert_eq!(picked.len(), 9, "3 per stratum: {picked:?}");
        let unique: std::collections::BTreeSet<_> = picked.iter().collect();
        assert_eq!(unique.len(), picked.len(), "duplicates: {picked:?}");
        assert!(picked.iter().any(|&i| i < 34), "no small file: {picked:?}");
        assert!(
            picked.iter().any(|&i| (34..67).contains(&i)),
            "no median file: {picked:?}"
        );
        assert!(picked.iter().any(|&i| i >= 90), "no top-decile file: {picked:?}");
        // Seeded: a different seed picks a different sample (the pools are larger than k).
        assert_ne!(picked, stratified_file_sample(&sizes, 3, 8));
        // Ordering of the input must not matter: only (index, size) pairs do.
        let mut shuffled = sizes.clone();
        shuffled.reverse();
        assert_eq!(picked, stratified_file_sample(&shuffled, 3, 7));
        // Degenerate inputs never panic and never duplicate.
        assert!(stratified_file_sample(&[], 3, 1).is_empty());
        assert!(stratified_file_sample(&sizes, 0, 1).is_empty());
        assert_eq!(stratified_file_sample(&sizes[..1], 3, 1), vec![0]);
        let two = stratified_file_sample(&sizes[..2], 3, 1);
        assert_eq!(two, vec![0, 1]);
    }

    #[test]
    fn rss_delta_keeps_sign_and_rejects_missing_points() {
        assert_eq!(rss_delta(Some(10.0), Some(12.5)), Some(2.5));
        // A shrink is a real measurement, not zero.
        assert_eq!(rss_delta(Some(12.5), Some(10.0)), Some(-2.5));
        assert_eq!(rss_delta(Some(10.0), None), None);
        assert_eq!(rss_delta(None, Some(10.0)), None);
        assert_eq!(rss_delta(Some(f64::NAN), Some(1.0)), None);
        assert_eq!(rss_delta(Some(1.0), Some(f64::INFINITY)), None);
    }

    #[test]
    fn maxrss_uses_bytes_on_macos_and_kib_on_linux() {
        // The unit differs per platform and a wrong unit is a silent 1024x memory report.
        assert_eq!(maxrss_to_mb(2.0 * 1024.0 * 1024.0, true), Some(2.0));
        assert_eq!(maxrss_to_mb(2048.0, false), Some(2.0));
        assert_eq!(maxrss_to_mb(0.0, true), None);
        assert_eq!(maxrss_to_mb(0.0, false), None);
        assert_eq!(
            MAXRSS_IS_BYTES,
            cfg!(target_os = "macos"),
            "ru_maxrss is bytes on macOS/BSD and KiB on Linux"
        );
    }

    #[test]
    fn peak_rss_is_measurable_and_at_least_the_current_rss() {
        // The high-water mark can never be below the live set at the same instant.
        let peak = peak_rss_mb();
        let current = current_rss_mb();
        if let (Some(p), Some(c)) = (peak, current) {
            assert!(p >= c - 0.5, "peak {p} < current {c}");
        }
        // Not asserting Some: a sandbox may forbid getrusage. It must never fabricate 0.
        assert!(peak.map_or(true, |p| p > 0.0));
    }

    #[test]
    fn churn_name_keeps_length_and_stays_an_identifier() {
        for len in 1..=8 {
            for i in [0usize, 7, 199] {
                let n = churn_name(i, len);
                assert_eq!(n.len(), len.max(1), "len {len} i {i}: {n}");
                assert!(n.chars().next().unwrap().is_ascii_alphabetic(), "{n}");
                assert!(n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
            }
            // Same length means the edited span stays valid across successive edits.
            assert_eq!(churn_name(1, len).len(), churn_name(2, len).len());
        }
    }

    #[test]
    fn body_edit_keeps_decls_and_changes_occurrences() {
        let src = "package p\n\nfun greet(name: String): String {\n    return name.trim()\n}\n";
        let summary = knav_syntax::parse_file(Path::new("Greet.kt"), src).unwrap();
        let decls_before = summary.decls.len();
        let edit = prepare_body_edit(&summary).expect("a body occurrence");
        assert!(matches!(
            summary.language,
            SourceLanguage::Kotlin | SourceLanguage::Java
        ));
        let mut edited = src.to_string();
        edited.replace_range(
            edit.span.start_byte as usize..edit.span.end_byte as usize,
            &edit.replacement,
        );
        let reparsed = knav_syntax::parse_file(Path::new("Greet.kt"), &edited).unwrap();
        assert_eq!(reparsed.decls.len(), decls_before, "decls must stay stable");
        assert_ne!(
            reparsed.occurrences.len(),
            summary.occurrences.len(),
            "the body edit must change occurrences, or the posting fast path hides it"
        );
    }

    #[test]
    fn decl_edit_renames_the_declaration_and_a_use_in_descending_order() {
        let src = "package p\n\nfun helper(): Int = 1\n\nfun caller(): Int = helper()\n";
        let summary = knav_syntax::parse_file(Path::new("H.kt"), src).unwrap();
        let edits = prepare_decl_edit(&summary).expect("a renameable decl + use");
        assert_eq!(edits.len(), 2);
        // Descending byte order keeps earlier offsets valid while lengths change.
        assert!(edits[0].span.start_byte > edits[1].span.start_byte);
        assert!(edits
            .iter()
            .all(|e| e.replacement.ends_with("Renamed")));
        let mut edited = src.to_string();
        for e in &edits {
            edited.replace_range(
                e.span.start_byte as usize..e.span.end_byte as usize,
                &e.replacement,
            );
        }
        assert!(edited.contains("fun helperRenamed(): Int = 1"));
        assert!(edited.contains("helperRenamed()"));
        let reparsed = knav_syntax::parse_file(Path::new("H.kt"), &edited).unwrap();
        // The rename mutated decls (a new name), which is exactly what forces the table
        // rebuild the old EOF-comment edit never triggered.
        assert!(reparsed.decls.iter().any(|d| d.name == "helperRenamed"));
        assert!(!reparsed.decls.iter().any(|d| d.name == "helper"));

        // No use in the file: the declaration rename alone still mutates the tables.
        let lonely = knav_syntax::parse_file(
            Path::new("L.kt"),
            "package p\n\nfun lonely(): Int = 1\n",
        )
        .unwrap();
        let edits = prepare_decl_edit(&lonely).expect("a renameable declaration");
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].replacement, "lonelyRenamed");
    }

    #[test]
    fn span_to_utf16_range_converts_multibyte_columns() {
        let text = "val s = \"\u{1F600}\"\nval t = 1\n";
        // Line 0: `val s = "<emoji>"` - the emoji is 4 UTF-8 bytes but 2 UTF-16 units.
        let span = TextSpan {
            start_byte: 9,
            end_byte: 13,
            start_line: 0,
            start_col: 9,
            end_line: 0,
            end_col: 13,
        };
        let range = span_to_utf16_range(text, span);
        assert_eq!(range.start, Position::new(0, 9));
        assert_eq!(range.end, Position::new(0, 11));
    }

    #[test]
    fn record_tolerances_are_tighter_than_the_ratchet() {
        assert_eq!(PerfFactors::RATCHET.p95, PERF_P95_FACTOR);
        assert_eq!(PerfFactors::RATCHET.rss, PERF_RSS_FACTOR);
        assert_eq!(PerfFactors::RECORD.p95, PERF_P95_FACTOR_RECORD);
        assert_eq!(PerfFactors::RECORD.rss, PERF_RSS_FACTOR_RECORD);
        assert!(PERF_P95_FACTOR_RECORD < PERF_P95_FACTOR);
        assert!(PERF_RSS_FACTOR_RECORD < PERF_RSS_FACTOR);
        // Index and p50 keep the machine-noise tolerances in both modes.
        assert_eq!(PerfFactors::RECORD.index, PerfFactors::RATCHET.index);
        assert_eq!(PerfFactors::RECORD.p50, PerfFactors::RATCHET.p50);

        let mut base = report_with(70.0, 50.0, 9);
        base.definition = latency(1.0, 10.0, 20.0);
        base.rss_mb = Some(100.0);
        // +40% p95 and +40% RSS: tolerated by the ratchet, refused on re-record.
        let mut worse = base.clone();
        worse.definition = latency(1.0, 14.0, 20.0);
        worse.rss_mb = Some(140.0);
        assert!(
            compare_perf(&worse, &base).is_empty(),
            "the ratchet keeps the machine-noise factors: {:?}",
            compare_perf(&worse, &base)
        );
        let record = compare_perf_record(&worse, &base);
        assert!(record.iter().any(|m| m.contains("definition p95")), "{record:?}");
        assert!(record.iter().any(|m| m.contains("rss_mb")), "{record:?}");
        // +10% is accepted by both.
        let mut slight = base.clone();
        slight.definition = latency(1.0, 11.0, 20.0);
        slight.rss_mb = Some(110.0);
        assert!(compare_perf_record(&slight, &base).is_empty());
    }

    #[test]
    fn update_refuses_to_record_a_large_p95_slowdown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("baseline.json");
        let mut r = report_with(70.0, 50.0, 9);
        r.definition = latency(1.0, 10.0, 20.0);
        update_baseline(&path, &r, false, false).unwrap();
        // +49% p95: under the 1.5x ratchet factor, over the 1.15x record factor.
        let mut slow = r.clone();
        slow.definition = latency(1.0, 14.9, 20.0);
        assert!(update_baseline(&path, &slow, false, false).is_err());
        update_baseline(&path, &slow, true, false).unwrap();
    }

    #[test]
    fn new_keystroke_and_rss_thresholds_are_wired_and_fail_closed() {
        // `is_empty` must see every new field, or `load_gate` accepts a typo-only gate.
        let mut gate = RegressionThresholds {
            max_semantic_tokens_p95_ms: Some(1.0),
            ..Default::default()
        };
        assert!(!gate.is_empty());
        for name in [
            "max_inlay_hint_p95_ms",
            "max_code_action_p95_ms",
            "max_signature_help_p95_ms",
            "max_rename_p95_ms",
            "max_workspace_symbol_p95_ms",
            "max_document_symbol_p95_ms",
            "max_cold_peak_rss_mb",
            "max_post_churn_rss_mb",
        ] {
            let mut only = RegressionThresholds::default();
            match name {
                "max_inlay_hint_p95_ms" => only.max_inlay_hint_p95_ms = Some(1.0),
                "max_code_action_p95_ms" => only.max_code_action_p95_ms = Some(1.0),
                "max_signature_help_p95_ms" => only.max_signature_help_p95_ms = Some(1.0),
                "max_rename_p95_ms" => only.max_rename_p95_ms = Some(1.0),
                "max_workspace_symbol_p95_ms" => only.max_workspace_symbol_p95_ms = Some(1.0),
                "max_document_symbol_p95_ms" => only.max_document_symbol_p95_ms = Some(1.0),
                "max_cold_peak_rss_mb" => only.max_cold_peak_rss_mb = Some(1.0),
                "max_post_churn_rss_mb" => only.max_post_churn_rss_mb = Some(1.0),
                _ => unreachable!(),
            }
            assert!(!only.is_empty(), "{name} is not part of is_empty");
        }

        let mut r = report_with(70.0, 50.0, 9);
        r.semantic_tokens = latency(1.0, 2.0, 3.0);
        r.inlay_hint = latency(1.0, 2.0, 3.0);
        r.code_action = latency(1.0, 2.0, 3.0);
        r.signature_help = latency(1.0, 2.0, 3.0);
        r.rename = latency(1.0, 2.0, 3.0);
        r.workspace_symbol = latency(1.0, 2.0, 3.0);
        r.document_symbol = latency(1.0, 2.0, 3.0);
        r.cold_peak_rss_mb = Some(200.0);
        r.post_churn_rss_mb = Some(150.0);
        gate = RegressionThresholds {
            max_semantic_tokens_p95_ms: Some(1.0),
            max_inlay_hint_p95_ms: Some(1.0),
            max_code_action_p95_ms: Some(1.0),
            max_signature_help_p95_ms: Some(1.0),
            max_rename_p95_ms: Some(1.0),
            max_workspace_symbol_p95_ms: Some(1.0),
            max_document_symbol_p95_ms: Some(1.0),
            max_cold_peak_rss_mb: Some(100.0),
            max_post_churn_rss_mb: Some(100.0),
            ..Default::default()
        };
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        for name in [
            "semantic_tokens p95",
            "inlay_hint p95",
            "code_action p95",
            "signature_help p95",
            "rename p95",
            "workspace_symbol p95",
            "document_symbol p95",
            "cold_peak_rss_mb",
            "post_churn_rss_mb",
        ] {
            assert!(err.contains(name), "{name} not reported: {err}");
        }
        // Unavailable measurements fail closed against a configured ceiling.
        r.cold_peak_rss_mb = None;
        r.post_churn_rss_mb = None;
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(err.contains("cold_peak_rss_mb unavailable"), "{err}");
        assert!(err.contains("post_churn_rss_mb unavailable"), "{err}");
    }

    #[test]
    fn old_baseline_json_without_the_new_fields_still_loads() {
        // A baseline recorded before #493 has no 3-point RSS and no handler latencies.
        let r = report_with(70.0, 50.0, 9);
        let mut raw = serde_json::to_value(&r).unwrap();
        let obj = raw.as_object_mut().unwrap();
        for key in [
            "cold_peak_rss_mb",
            "warm_rss_mb",
            "post_churn_rss_mb",
            "rss_delta_mb",
            "incremental_decl_edit",
            "semantic_tokens",
            "inlay_hint",
            "code_action",
            "signature_help",
            "rename",
        ] {
            obj.remove(key);
        }
        let old: BenchmarkReport = serde_json::from_value(raw).unwrap();
        assert_eq!(old.cold_peak_rss_mb, None);
        assert_eq!(old.post_churn_rss_mb, None);
        assert_eq!(old.semantic_tokens.count, 0);
        // Optional RSS points are skipped for an old baseline instead of failing the
        // ratchet on a metric it never recorded, but a recorded one still fails closed.
        assert!(compare_perf(&r, &old).is_empty());
        let mut measured_but_missing_now = r.clone();
        measured_but_missing_now.cold_peak_rss_mb = None;
        let mut base = old.clone();
        base.cold_peak_rss_mb = Some(1.5);
        let failures = compare_perf(&measured_but_missing_now, &base);
        assert!(
            failures
                .iter()
                .any(|f| f.contains("cold_peak_rss_mb unavailable")),
            "{failures:?}"
        );
    }

    // ---- #493: invariant-oracle hardening ----

    fn test_span(start: u32, end: u32) -> TextSpan {
        TextSpan {
            start_byte: start,
            end_byte: end,
            start_line: 0,
            start_col: start,
            end_line: 0,
            end_col: end,
        }
    }

    #[test]
    fn min_invariant_coverage_rejects_a_vacuous_oracle() {
        let gate = RegressionThresholds {
            min_invariant_coverage: Some(0.5),
            ..Default::default()
        };
        assert!(
            !RegressionThresholds {
                min_invariant_coverage: Some(0.1),
                ..Default::default()
            }
            .is_empty(),
            "min_invariant_coverage must be part of is_empty"
        );

        let mut r = report_with(70.0, 50.0, 9);
        r.invariants.invariants = vec![
            InvariantStat {
                id: I1.into(),
                passed: 10,
                total: 10,
                covered: 0,
                failures: vec![],
                notes: vec![],
            },
            InvariantStat {
                id: I2.into(),
                passed: 2,
                total: 10,
                covered: 2,
                failures: vec![],
                notes: vec![],
            },
        ];
        let err = check_regression_gate(&r, &gate).unwrap_err().to_string();
        assert!(
            err.contains("I1_strict_definition_roundtrip has zero oracle coverage"),
            "{err}"
        );
        assert!(
            err.contains("I2_reference_completeness coverage 0.20"),
            "{err}"
        );

        r.invariants.invariants = vec![InvariantStat {
            id: I1.into(),
            passed: 10,
            total: 10,
            covered: 10,
            failures: vec![],
            notes: vec![],
        }];
        assert!(check_regression_gate(&r, &gate).is_ok());
    }

    #[test]
    fn ratchet_reports_vacuous_invariants_instead_of_silently_passing() {
        let base = RatchetMetrics {
            invariants: vec![("I5".into(), 0, 0, 0)],
            ..metrics(70.0, 80.0, 0)
        };
        let (fail, imp) = compare_ratchet(&base, &base);
        assert!(fail.is_empty(), "{fail:?}");
        assert!(imp.iter().any(|i| i.contains("vacuous")), "{imp:?}");

        let gained = RatchetMetrics {
            invariants: vec![("I5".into(), 5, 5, 5)],
            ..metrics(70.0, 80.0, 5)
        };
        let (fail, imp) = compare_ratchet(&gained, &base);
        assert!(fail.is_empty(), "{fail:?}");
        assert!(
            imp.iter().any(|i| i.contains("gained oracle coverage")),
            "{imp:?}"
        );
    }

    #[test]
    fn rename_plan_normalization_is_order_independent_and_detects_divergence() {
        let edit = |path: &str, start: u32, text: &str| knav_resolve::RenameEdit {
            path: PathBuf::from(path),
            span: test_span(start, start + 3),
            new_text: text.to_string(),
            file_rename: None,
        };
        let a = vec![edit("a.kt", 0, "X"), edit("b.kt", 10, "X")];
        let mut b = a.clone();
        b.reverse();
        assert_eq!(normalize_rename_edits(&a), normalize_rename_edits(&b));
        let mut c = a.clone();
        c[0].new_text = "Y".into();
        assert_ne!(normalize_rename_edits(&a), normalize_rename_edits(&c));
        let file_op = vec![knav_resolve::RenameEdit {
            path: PathBuf::from("old.kt"),
            span: TextSpan::default(),
            new_text: String::new(),
            file_rename: Some((PathBuf::from("old.kt"), PathBuf::from("new.kt"))),
        }];
        assert_eq!(normalize_rename_edits(&file_op).len(), 1);
    }

    #[test]
    fn semantic_token_deltas_validate_utf16_lengths_and_boundaries() {
        let text = "val s = \"\u{1F680}x\"\nfun target() {}\n";
        let token = |delta_line, delta_start, length| SemanticToken {
            delta_line,
            delta_start,
            length,
            token_type: 0,
            token_modifiers_bitset: 0,
        };
        // The rocket starts at UTF-16 column 9 and is 2 code units long.
        let good = vec![token(0, 9, 2), token(1, 4, 6)];
        assert_eq!(
            semantic_token_deltas_are_utf16_consistent(text, &good).unwrap(),
            2
        );
        // A length that splits the surrogate pair is invalid.
        let split = vec![token(0, 9, 1)];
        assert!(semantic_token_deltas_are_utf16_consistent(text, &split).is_err());
        // A start inside the surrogate pair does not round-trip.
        let mid = vec![token(0, 10, 1)];
        assert!(semantic_token_deltas_are_utf16_consistent(text, &mid).is_err());

        assert!(utf16_position_roundtrips(text, Position::new(0, 9)));
        assert!(!utf16_position_roundtrips(text, Position::new(0, 10)));
    }

    #[test]
    fn java_accessor_names_cover_bean_conventions() {
        assert_eq!(capitalize_ident("foo"), "Foo");
        assert_eq!(capitalize_ident(""), "");
        assert_eq!(
            java_accessor_names("foo"),
            vec!["getFoo", "setFoo", "isFoo"]
        );
    }

    #[test]
    fn target_scope_requires_same_package_or_explicit_import() {
        let imp = |path: &str, alias: Option<&str>, wildcard: bool| ImportDecl {
            path: path.into(),
            alias: alias.map(Into::into),
            is_wildcard: wildcard,
            is_static: false,
            span: TextSpan::default(),
        };
        let imports = vec![
            imp("a.b.Real", None, false),
            imp("a.b.Other", Some("Real"), false),
            imp("a.b.*", None, true),
        ];
        assert!(file_brings_target_in_scope("pkg", &[], "pkg", "Real"));
        assert!(file_brings_target_in_scope("x", &imports, "pkg", "Real"));
        assert!(!file_brings_target_in_scope(
            "x", &imports, "pkg", "Missing"
        ));
        assert!(!file_brings_target_in_scope(
            "x",
            &[imp("a.b.*", None, true)],
            "pkg",
            "Real"
        ));
    }

    #[test]
    fn binary_symbol_oracle_checks_reachability_and_member_identity() {
        let cls = knav_binary::BinaryClass {
            fqn: "p.Foo".into(),
            simple_name: "Foo".into(),
            package: "p".into(),
            kind: knav_binary::BinaryClassKind::Class,
            super_fqn: None,
            interfaces: vec![],
            members: vec![],
            ctor_params: vec![],
            type_params: vec![],
            type_param_decls: vec![],
            typealiases: vec![],
            value_class_underlying: None,
            is_deprecated: false,
            jar_id: 0,
        };
        let mut binary = knav_binary::BinaryIndex::default();
        binary.by_fqn.insert(cls.fqn.clone(), 0);
        binary.classes.push(cls);
        assert_eq!(
            binary_symbol_is_reachable(&binary, "p.Foo", None, None).unwrap(),
            "Foo"
        );
        assert!(binary_symbol_is_reachable(&binary, "p.Nope", None, None).is_err());
        assert!(binary_symbol_is_reachable(&binary, "p.Foo", Some("bar"), None).is_err());
        assert!(binary_symbol_is_reachable(&binary, "p.Foo", Some("bar"), Some(0)).is_err());
    }

    #[test]
    fn i1_extra_targets_verify_local_vars_and_android_resources() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "android { namespace = \"com.ex\" }\n",
        )
        .unwrap();
        let values = root.join("app/src/main/res/values");
        std::fs::create_dir_all(&values).unwrap();
        std::fs::write(
            values.join("strings.xml"),
            "<resources><string name=\"app_name\">App</string></resources>",
        )
        .unwrap();
        let kt = root.join("app/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&kt).unwrap();
        let src = kt.join("Screen.kt");
        std::fs::write(
            &src,
            "package com.ex\nfun use() {\n    val local = 1\n    println(local)\n    val label = R.string.app_name\n}\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&src).unwrap();
        let mut local_point = None;
        let mut resource_point = None;
        for (oi, o) in idx.file(fid).summary.occurrences.iter().enumerate() {
            let Some(t) = resolve_occurrence_with_mode(&idx, fid, o, ResolveMode::Strict) else {
                continue;
            };
            let point = SamplePoint {
                file: fid.0 as usize,
                occ: oi,
            };
            match &t {
                ResolvedTarget::LocalVar { .. } if o.name == "local" && local_point.is_none() => {
                    local_point = Some(point)
                }
                ResolvedTarget::AndroidResource { .. }
                    if o.name == "app_name" && resource_point.is_none() =>
                {
                    resource_point = Some(point)
                }
                _ => {}
            }
        }
        let points = vec![
            local_point.expect("fixture resolves a local var"),
            resource_point.expect("fixture resolves an Android resource"),
        ];
        assert_eq!(
            points.len(),
            2,
            "fixture must resolve one local and one resource"
        );
        let mut engine = LspEngine::from_index(idx);
        let mut acc = InvAcc::new(I1);
        let mut line_cache = LineCache::default();
        let mut content_cache = FxHashMap::default();
        run_i1_extra_targets(
            &mut engine,
            root,
            &points,
            &mut acc,
            &mut line_cache,
            &mut content_cache,
        );
        assert_eq!(acc.total, 2);
        assert_eq!(acc.passed, 2, "{:?}", acc.failures);
        assert_eq!(acc.covered, 2);
    }

    /// Index a one-file Gradle workspace so the I1 oracle can be exercised end-to-end.
    fn index_one_source(
        file_name: &str,
        source: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, WorkspaceIndex) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "android { namespace = \"com.ex\" }\n",
        )
        .unwrap();
        let src_dir = if file_name.ends_with(".java") {
            root.join("app/src/main/java/com/ex")
        } else {
            root.join("app/src/main/kotlin/com/ex")
        };
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join(file_name);
        std::fs::write(&src, source).unwrap();
        let idx = WorkspaceIndex::build(
            &root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        (dir, root, idx)
    }

    fn first_point_matching(
        idx: &WorkspaceIndex,
        fid: FileId,
        pred: impl Fn(&IdentOccurrence, &ResolvedTarget) -> bool,
    ) -> SamplePoint {
        idx.file(fid)
            .summary
            .occurrences
            .iter()
            .enumerate()
            .find_map(|(oi, o)| {
                let t = resolve_occurrence_with_mode(idx, fid, o, ResolveMode::Strict)?;
                pred(o, &t).then_some(SamplePoint {
                    file: fid.0 as usize,
                    occ: oi,
                })
            })
            .expect("fixture has a matching occurrence")
    }

    #[test]
    fn i1_local_oracle_accepts_synthetic_implicit_it_span() {
        // #494: implicit lambda `it` has no declaration token - its LocalBinding `decl_span`
        // is the whole lambda scope, so the oracle must verify the textual use site instead.
        let (_dir, root, idx) =
            index_one_source("Screen.kt", "package com.ex\nfun use(xs: List<Int>) {\n    xs.forEach { println(it) }\n}\n");
        let fid = idx
            .files
            .iter()
            .find(|f| f.path.ends_with("Screen.kt"))
            .unwrap()
            .id;
        let point = first_point_matching(&idx, fid, |o, t| {
            o.name == "it" && matches!(t, ResolvedTarget::LocalVar { .. })
        });
        let implicit = match resolve_occurrence_with_mode(
            &idx,
            fid,
            &idx.file(fid).summary.occurrences[point.occ],
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::LocalVar { binding_idx, .. }) => {
                let b = &idx.file(fid).summary.locals[binding_idx];
                b.is_implicit && b.decl_span == b.scope_span
            }
            other => panic!("expected an implicit `it` binding, got {other:?}"),
        };
        assert!(implicit, "fixture must be the synthetic implicit `it`");
        let mut engine = LspEngine::from_index(idx);
        let mut acc = InvAcc::new(I1);
        let mut line_cache = LineCache::default();
        let mut content_cache = FxHashMap::default();
        run_i1_extra_targets(
            &mut engine,
            &root,
            &[point],
            &mut acc,
            &mut line_cache,
            &mut content_cache,
        );
        assert_eq!(acc.total, 1);
        assert_eq!(acc.passed, 1, "{:?}", acc.failures);
        assert_eq!(acc.covered, 1);
    }

    #[test]
    fn i1_local_oracle_accepts_the_documented_lenient_invoke_redirect() {
        // #494: definition on `factory(...)` is Lenient and jumps to `operator fun invoke`;
        // the oracle accepts it only when the location is that real invoke declaration.
        let (_dir, root, idx) = index_one_source(
            "Screen.kt",
            "package com.ex\nclass Factory {\n    operator fun invoke(id: String): Int = 0\n}\nfun use() {\n    val factory = Factory()\n    val x = factory(id = \"a\")\n}\n",
        );
        let fid = idx
            .files
            .iter()
            .find(|f| f.path.ends_with("Screen.kt"))
            .unwrap()
            .id;
        let point = first_point_matching(&idx, fid, |o, t| {
            o.name == "factory" && o.kind == OccKind::Call && matches!(t, ResolvedTarget::LocalVar { .. })
        });
        let mut engine = LspEngine::from_index(idx);
        let mut acc = InvAcc::new(I1);
        let mut line_cache = LineCache::default();
        let mut content_cache = FxHashMap::default();
        run_i1_extra_targets(
            &mut engine,
            &root,
            &[point],
            &mut acc,
            &mut line_cache,
            &mut content_cache,
        );
        assert_eq!(acc.total, 1);
        assert_eq!(acc.passed, 1, "{:?}", acc.failures);
        assert!(
            acc.notes.iter().any(|n| n.contains("Lenient `invoke` redirect")),
            "{:?}",
            acc.notes
        );
    }

    #[test]
    fn i1_definition_accepts_a_constructor_owned_by_the_strict_target() {
        // #494: `new Foo(...)` is Strict-unified with the class, but definition points at the
        // constructor declaration. The redirect is accepted only for Foo, never for Bar.
        let (_dir, _src, idx) = index_one_source(
            "Foo.java",
            "package com.ex;\nclass Foo { Foo(int x) {} }\nclass Bar { void use() { Foo f = new Foo(1); } }\n",
        );
        let fid = idx
            .files
            .iter()
            .find(|f| f.path.ends_with("Foo.java"))
            .unwrap()
            .id;
        let decl = |name: &str| DeclId {
            file: fid,
            idx: idx
                .file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.name == name && d.kind == DeclKind::Class)
                .unwrap() as u32,
        };
        let foo = decl("Foo");
        let bar = decl("Bar");
        let ctor = DeclId {
            file: fid,
            idx: idx
                .file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.kind == DeclKind::Constructor && d.parent_idx == Some(foo.idx))
                .expect("Foo has a constructor") as u32,
        };
        let mut line_cache = LineCache::default();
        let loc = Location {
            uri: path_to_uri(&idx.file(fid).path).unwrap(),
            range: span_range(&idx, fid, idx.decl(ctor).name_span, &mut line_cache),
        };
        assert!(location_is_owned_constructor(
            &idx,
            foo,
            &loc,
            &mut line_cache
        ));
        assert!(!location_is_owned_constructor(
            &idx,
            bar,
            &loc,
            &mut line_cache
        ));
    }
}

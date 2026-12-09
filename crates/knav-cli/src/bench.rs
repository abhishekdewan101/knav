use anyhow::{bail, Result};
use knav_index::{BuildOptions, WorkspaceIndex};
use knav_lsp::{path_to_uri, LspEngine};
use knav_resolve::{complete_at, resolve_occurrence, ResolvedTarget};
use knav_syntax::OccKind;
use lsp_types::*;
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolutionStats {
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencySummary {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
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
    pub latency: LatencySummary,
    #[serde(default)]
    pub sample_misses: Vec<String>,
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
    pub rss_mb: f64,
    pub resolution: ResolutionStats,
    pub completion: CompletionStats,
    pub definition: LatencySummary,
    pub references: LatencySummary,
    pub hover: LatencySummary,
    pub workspace_symbol: LatencySummary,
    pub document_symbol: LatencySummary,
    pub incremental_edit: LatencySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

pub fn compute_resolution_stats(idx: &WorkspaceIndex) -> ResolutionStats {
    let per_file: Vec<(usize, usize, usize, usize, usize, usize, usize, usize, usize, usize, usize, usize, FxHashMap<String, usize>)> =
        idx.files
            .par_iter()
            .map(|f| {
                let mut total = 0usize;
                let mut resolved = 0usize;
                let mut ws = 0usize;
                let mut loc = 0usize;
                let mut bin = 0usize;
                let mut ares = 0usize;
                let mut ty_t = 0usize;
                let mut ty_r = 0usize;
                let mut call_t = 0usize;
                let mut call_r = 0usize;
                let mut mem_t = 0usize;
                let mut mem_r = 0usize;
                let mut unres: FxHashMap<String, usize> = FxHashMap::default();

                for occ in &f.summary.occurrences {
                    if occ.kind == OccKind::DeclName {
                        continue;
                    }
                    total += 1;
                    match occ.kind {
                        OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef => {
                            ty_t += 1
                        }
                        OccKind::Call => call_t += 1,
                        OccKind::MemberCall | OccKind::MemberAccess | OccKind::CallableRef => {
                            mem_t += 1
                        }
                        _ => {}
                    }

                    if let Some(target) = resolve_occurrence(idx, f.id, occ) {
                        resolved += 1;
                        match occ.kind {
                            OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef => {
                                ty_r += 1
                            }
                            OccKind::Call => call_r += 1,
                            OccKind::MemberCall | OccKind::MemberAccess | OccKind::CallableRef => {
                                mem_r += 1
                            }
                            _ => {}
                        }
                        match target {
                            ResolvedTarget::WorkspaceDecl(_) | ResolvedTarget::NamedParam { .. } => {
                                ws += 1
                            }
                            ResolvedTarget::LocalVar { .. } => loc += 1,
                            ResolvedTarget::TypeParam { .. } => loc += 1,
                            ResolvedTarget::BinarySymbol { .. } => bin += 1,
                            ResolvedTarget::AndroidResource { .. } => ares += 1,
                            ResolvedTarget::AndroidNamespace { .. } => ares += 1,
                        }
                    } else {
                        *unres.entry(occ.name.to_string()).or_insert(0) += 1;
                    }
                }
                (
                    total, resolved, ws, loc, bin, ares, ty_t, ty_r, call_t, call_r, mem_t, mem_r,
                    unres,
                )
            })
            .collect();

    let mut total = 0;
    let mut resolved = 0;
    let mut ws = 0;
    let mut loc = 0;
    let mut bin = 0;
    let mut ares = 0;
    let mut ty_t = 0;
    let mut ty_r = 0;
    let mut call_t = 0;
    let mut call_r = 0;
    let mut mem_t = 0;
    let mut mem_r = 0;
    let mut unres_all: FxHashMap<String, usize> = FxHashMap::default();

    for (t, r, w, l, b, a, tt, tr, ct, cr, mt, mr, u) in per_file {
        total += t;
        resolved += r;
        ws += w;
        loc += l;
        bin += b;
        ares += a;
        ty_t += tt;
        ty_r += tr;
        call_t += ct;
        call_r += cr;
        mem_t += mt;
        mem_r += mr;
        for (k, v) in u {
            *unres_all.entry(k).or_insert(0) += v;
        }
    }

    let mut top_unresolved: Vec<(String, usize)> = unres_all.into_iter().collect();
    top_unresolved.sort_by(|a, b| b.1.cmp(&a.1));
    top_unresolved.truncate(20);

    let pct = if total == 0 {
        100.0
    } else {
        (resolved as f64 / total as f64) * 100.0
    };

    ResolutionStats {
        total_occurrences: total,
        resolved_total: resolved,
        resolution_pct: (pct * 100.0).round() / 100.0,
        workspace_hits: ws,
        local_hits: loc,
        binary_hits: bin,
        android_res_hits: ares,
        type_refs_total: ty_t,
        type_refs_resolved: ty_r,
        calls_total: call_t,
        calls_resolved: call_r,
        member_refs_total: mem_t,
        member_refs_resolved: mem_r,
        top_unresolved,
    }
}

pub fn run_benchmark(
    root: &Path,
    queries: usize,
    index_binaries: bool,
    static_only: bool,
) -> Result<BenchmarkReport> {
    // 1. Cold index (clear disk cache first so we measure true cold start)
    let cache_dir = root.join(".knav/cache");
    let _ = std::fs::remove_dir_all(&cache_dir);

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

    let resolution = compute_resolution_stats(&warm_idx);

    let stats = warm_idx.last_stats.clone();
    let mut engine = LspEngine::from_index(warm_idx);

    // Pick deterministic sample positions spread evenly across the workspace
    let mut sample_positions: Vec<(Uri, Position, String)> = Vec::new();
    let mut sample_decls: Vec<(Uri, Position)> = Vec::new();
    let file_count = engine.index.files.len().max(1);
    let step = (file_count / queries.max(1)).max(1);

    for (fi, f) in engine.index.files.iter().enumerate().step_by(step) {
        let Some(uri) = path_to_uri(&f.path) else {
            continue;
        };
        for occ in f
            .summary
            .occurrences
            .iter()
            .filter(|o| o.kind != OccKind::DeclName)
            .take(4)
        {
            sample_positions.push((
                uri.clone(),
                Position::new(occ.span.start_line, occ.span.start_col),
                occ.name.to_string(),
            ));
            if sample_positions.len() >= queries {
                break;
            }
        }
        if let Some(d) = f.summary.decls.first() {
            sample_decls.push((
                uri.clone(),
                Position::new(d.name_span.start_line, d.name_span.start_col),
            ));
        }
        let _ = fi;
        if sample_positions.len() >= queries {
            break;
        }
    }

    // Measure textDocument/definition
    let mut def_times = Vec::with_capacity(sample_positions.len());
    for (uri, pos, _) in &sample_positions {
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

    // Measure textDocument/hover
    let mut hover_times = Vec::with_capacity(sample_positions.len());
    for (uri, pos, _) in &sample_positions {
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

    // Measure textDocument/references on declaration sites
    let mut ref_times = Vec::with_capacity(sample_decls.len());
    for (uri, pos) in sample_decls.iter().take(queries.min(60)) {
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

    // Measure workspace/symbol
    let mut wsym_times = Vec::new();
    for (_, _, q) in sample_positions.iter().take(25) {
        let prefix: String = q.chars().take(4).collect();
        let t = Instant::now();
        let _ = engine.handle_workspace_symbol(WorkspaceSymbolParams {
            query: prefix,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        wsym_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Measure documentSymbol
    let mut dsym_times = Vec::new();
    for (uri, _) in sample_decls.iter().take(30) {
        let t = Instant::now();
        let _ = engine.handle_document_symbol(DocumentSymbolParams {
            text_document: TextDocumentIdentifier { uri: uri.clone() },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        dsym_times.push(t.elapsed().as_secs_f64() * 1000.0);
    }

    // Measure incremental single-file edit (`didChange` re-parse + index slot update)
    let mut edit_times = Vec::new();
    let sample_edit_files: Vec<(std::path::PathBuf, String)> = engine
        .index
        .files
        .iter()
        .take(20)
        .filter_map(|f| {
            let content = std::fs::read_to_string(&f.path).ok()?;
            Some((f.path.clone(), content))
        })
        .collect();
    for (p, content) in sample_edit_files {
        let edited = format!("{content}\n// benchmark edit\n");
        let t = Instant::now();
        let _ = engine.index.update_file(&p, &edited);
        edit_times.push(t.elapsed().as_secs_f64() * 1000.0);
        // Restore original summary
        let _ = engine.index.update_file(&p, &content);
    }

    // Measure textDocument/completion recall & latency on sampled resolved occurrences
    let comp_budget = queries.min(120);
    let mut comp_times = Vec::with_capacity(comp_budget);
    let mut comp_top1 = 0usize;
    let mut comp_top5 = 0usize;
    let mut comp_any = 0usize;
    let mut comp_total = 0usize;
    let mut sample_misses = Vec::new();
    'comp_files: for f in engine.index.files.iter().step_by(step) {
        let Ok(content) = std::fs::read_to_string(&f.path) else {
            continue;
        };
        let mut taken_in_file = 0usize;
        for occ in &f.summary.occurrences {
            if taken_in_file >= 4 {
                break;
            }
            if !matches!(
                occ.kind,
                OccKind::MemberAccess
                    | OccKind::MemberCall
                    | OccKind::NamedArg
                    | OccKind::AnnotationRef
                    | OccKind::Call
                    | OccKind::TypeRef
                    | OccKind::SimpleRef
            ) || occ.name.len() < 2
                || !occ.name.is_ascii()
            {
                continue;
            }
            if resolve_occurrence(&engine.index, f.id, occ).is_none() {
                continue;
            }
            let prefix_len = (occ.name.len() / 2).clamp(1, 3) as u32;
            let expected = if occ.kind == OccKind::NamedArg {
                format!("{} =", occ.name)
            } else {
                occ.name.to_string()
            };
            let t = Instant::now();
            let res = complete_at(
                &engine.index,
                f.id,
                &content,
                occ.span.start_line,
                occ.span.start_col + prefix_len,
            );
            comp_times.push(t.elapsed().as_secs_f64() * 1000.0);
            comp_total += 1;
            taken_in_file += 1;
            if let Some(pos) = res.items.iter().position(|c| c.label == expected) {
                comp_any += 1;
                if pos < 5 {
                    comp_top5 += 1;
                }
                if pos == 0 {
                    comp_top1 += 1;
                }
            } else if sample_misses.len() < 15 {
                sample_misses.push(format!("{:?}:{} (prefix={})", occ.kind, expected, &occ.name[..prefix_len as usize]));
            }
            if comp_total >= comp_budget {
                break 'comp_files;
            }
        }
    }
    let completion = CompletionStats {
        queries: comp_total,
        top1_hits: comp_top1,
        top5_hits: comp_top5,
        any_hits: comp_any,
        top1_pct: if comp_total == 0 {
            100.0
        } else {
            round2((comp_top1 as f64 / comp_total as f64) * 100.0)
        },
        top5_pct: if comp_total == 0 {
            100.0
        } else {
            round2((comp_top5 as f64 / comp_total as f64) * 100.0)
        },
        any_pct: if comp_total == 0 {
            100.0
        } else {
            round2((comp_any as f64 / comp_total as f64) * 100.0)
        },
        latency: summarize_latencies(&mut comp_times),
        sample_misses,
    };

    let rss_mb = current_rss_mb();

    Ok(BenchmarkReport {
        root: root.display().to_string(),
        modules: stats.module_count,
        files: stats.file_count,
        decls: stats.decl_count,
        binary_classes: stats.binary_class_count,
        android_resources: stats.android_resource_count,
        cold_index_ms: round2(cold_index_ms),
        warm_index_ms: round2(warm_index_ms),
        rss_mb: round2(rss_mb),
        resolution,
        completion,
        definition: summarize_latencies(&mut def_times),
        references: summarize_latencies(&mut ref_times),
        hover: summarize_latencies(&mut hover_times),
        workspace_symbol: summarize_latencies(&mut wsym_times),
        document_symbol: summarize_latencies(&mut dsym_times),
        incremental_edit: summarize_latencies(&mut edit_times),
    })
}

pub fn check_regression_gate(
    report: &BenchmarkReport,
    gate: &RegressionThresholds,
) -> Result<()> {
    let mut failures = Vec::new();
    if let Some(max) = gate.max_cold_index_ms {
        if report.cold_index_ms > max {
            failures.push(format!(
                "cold_index_ms {:.2} > max {:.2}",
                report.cold_index_ms, max
            ));
        }
    }
    if let Some(max) = gate.max_warm_index_ms {
        if report.warm_index_ms > max {
            failures.push(format!(
                "warm_index_ms {:.2} > max {:.2}",
                report.warm_index_ms, max
            ));
        }
    }
    if let Some(max) = gate.max_rss_mb {
        if report.rss_mb > max {
            failures.push(format!("rss_mb {:.2} > max {:.2}", report.rss_mb, max));
        }
    }
    if let Some(min) = gate.min_resolution_pct {
        if report.resolution.resolution_pct < min {
            failures.push(format!(
                "resolution_pct {:.2}% < min {:.2}%",
                report.resolution.resolution_pct, min
            ));
        }
    }
    if let Some(max) = gate.max_def_p95_ms {
        if report.definition.p95_ms > max {
            failures.push(format!(
                "definition p95 {:.2}ms > max {:.2}ms",
                report.definition.p95_ms, max
            ));
        }
    }
    if let Some(max) = gate.max_refs_p95_ms {
        if report.references.p95_ms > max {
            failures.push(format!(
                "references p95 {:.2}ms > max {:.2}ms",
                report.references.p95_ms, max
            ));
        }
    }
    if let Some(max) = gate.max_hover_p95_ms {
        if report.hover.p95_ms > max {
            failures.push(format!(
                "hover p95 {:.2}ms > max {:.2}ms",
                report.hover.p95_ms, max
            ));
        }
    }
    if let Some(max) = gate.max_edit_p95_ms {
        if report.incremental_edit.p95_ms > max {
            failures.push(format!(
                "incremental_edit p95 {:.2}ms > max {:.2}ms",
                report.incremental_edit.p95_ms, max
            ));
        }
    }
    if let Some(min) = gate.min_completion_top5_pct {
        if report.completion.top5_pct < min {
            failures.push(format!(
                "completion top5_pct {:.2}% < min {:.2}%",
                report.completion.top5_pct, min
            ));
        }
    }
    if let Some(max) = gate.max_completion_p95_ms {
        if report.completion.latency.p95_ms > max {
            failures.push(format!(
                "completion p95 {:.2}ms > max {:.2}ms",
                report.completion.latency.p95_ms, max
            ));
        }
    }

    if !failures.is_empty() {
        bail!("Regression gate FAILED:\n  - {}", failures.join("\n  - "));
    }
    Ok(())
}

fn summarize_latencies(times: &mut [f64]) -> LatencySummary {
    if times.is_empty() {
        return LatencySummary {
            count: 0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
        };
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

pub fn current_rss_mb() -> f64 {
    let pid = std::process::id().to_string();
    let out = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output();
    if let Ok(o) = out {
        if let Ok(s) = std::str::from_utf8(&o.stdout) {
            if let Ok(kb) = s.trim().parse::<f64>() {
                return kb / 1024.0;
            }
        }
    }
    0.0
}

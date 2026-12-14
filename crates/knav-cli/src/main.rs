mod bench;
mod synth;

use anyhow::Result;
use clap::{Parser, Subcommand};
use knav_index::{BuildOptions, WorkspaceIndex};
use knav_project::WorkspaceModel;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// A workspace root must be an existing directory. Without this check a nonexistent path (or a
/// regular file) is silently accepted: static discovery inserts the root module anyway and the
/// machine's global libraries are reported as if a real workspace had been discovered (#455).
fn validate_workspace_root(root: &Path) -> Result<()> {
    if root.is_dir() {
        Ok(())
    } else {
        anyhow::bail!(
            "workspace root `{}` does not exist or is not a directory (pass an existing project directory)",
            root.display()
        )
    }
}

/// Never render an unavailable RSS measurement as `0.0 MB`.
fn rss_label(rss_mb: Option<f64>) -> String {
    match rss_mb {
        Some(mb) => format!("{mb:.1} MB"),
        None => "unavailable".to_string(),
    }
}

/// #437: `file_count` includes virtual Gradle/version-catalog files that are never parsed,
/// so `cached + fresh` alone does not add up to it. Report the virtual remainder explicitly.
fn virtual_file_count(file_count: usize, cache_hits: usize, parsed_fresh: usize) -> usize {
    file_count.saturating_sub(cache_hits + parsed_fresh)
}

/// `stats --json` must carry the artifact diagnostics too: serializing only `ResolutionStats`
/// hid declared/resolved coordinates from JSON consumers (#457).
fn stats_json_value(
    stats: &bench::ResolutionStats,
    artifacts: &knav_project::sdk::ArtifactResolution,
) -> serde_json::Result<serde_json::Value> {
    let mut value = serde_json::to_value(stats)?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "artifact_resolution".to_string(),
            serde_json::to_value(artifacts)?,
        );
    }
    Ok(value)
}

/// Text-mode counterpart of the JSON `dependency_unavailable` field (#457).
fn dependency_unavailable_line(dep: &bench::DependencyGap) -> Option<String> {
    if dep.total() == 0 {
        return None;
    }
    let by_bucket: Vec<String> = dep
        .by_bucket
        .iter()
        .map(|(bucket, n)| format!("{bucket}={n}"))
        .collect();
    let top: Vec<String> = dep
        .top_missing_packages
        .iter()
        .take(5)
        .map(|(pkg, n)| format!("{pkg} {n}"))
        .collect();
    Some(format!(
        "  Dependencies unavailable (reported only, not scored): {} | top: {}",
        by_bucket.join(", "),
        top.join(", ")
    ))
}

#[derive(Parser)]
#[command(
    name = "knav",
    version,
    about = "Fast, zero-JVM navigation and code-inspection LSP for multi-module Kotlin & Android projects"
)]
struct Cli {
    /// Run LSP server directly over stdio (compatibility flag for editors passing `--stdio`)
    #[arg(long, global = true)]
    stdio: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the LSP server over stdio (for Zed, Neovim, etc.)
    Serve {
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        no_binaries: bool,
        #[arg(long)]
        static_only: bool,
    },
    /// Inspect discovered multi-module Android/Gradle workspace model
    Inspect {
        #[arg(default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        static_only: bool,
        /// Print every selected global library (coordinate and path).
        #[arg(long)]
        libraries: bool,
    },
    /// Measure cold or warm workspace indexing speed and memory
    Index {
        #[arg(default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        no_binaries: bool,
        #[arg(long)]
        static_only: bool,
    },
    /// Measure semantic resolution rate across all files in a workspace
    Stats {
        #[arg(default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        no_cache: bool,
        #[arg(long)]
        no_binaries: bool,
        #[arg(long)]
        static_only: bool,
        #[arg(long)]
        json: bool,
    },
    /// Run full performance + accuracy + memory benchmark (with optional regression gate)
    Bench {
        #[arg(default_value = ".")]
        root: PathBuf,
        #[arg(long, default_value_t = 200)]
        queries: usize,
        #[arg(long)]
        no_binaries: bool,
        #[arg(long)]
        static_only: bool,
        #[arg(long)]
        json: bool,
        /// Deterministic sampling seed (changes which occurrences are sampled)
        #[arg(long, default_value_t = 0)]
        seed: u64,
        /// Path to JSON regression threshold file (exits non-zero if any budget is exceeded)
        #[arg(long)]
        gate: Option<PathBuf>,
        /// Path to a recorded baseline JSON: fails on any metric regression
        #[arg(long)]
        ratchet: Option<PathBuf>,
        /// With --ratchet: record the current run as the new (monotone) baseline
        #[arg(long)]
        update: bool,
        /// With --ratchet: record the current run as the new (monotone) baseline
        #[arg(long, requires = "update")]
        force: bool,
        /// With --ratchet: compare against a baseline recorded on another machine
        #[arg(long, requires = "ratchet")]
        allow_machine_mismatch: bool,
        /// With --ratchet: also fail on index/memory/p50/p95 regressions (noisy; off by default)
        #[arg(long, requires = "ratchet")]
        perf_ratchet: bool,
        /// Path to the per-repo target ladder JSON
        #[arg(long, requires = "ratchet", conflicts_with = "update")]
        targets: Option<PathBuf>,
    },
    /// Generate a synthetic N-module Compose + Java + Android monorepo for scale benchmarks
    GenSynth {
        out_dir: PathBuf,
        #[arg(long, default_value_t = 250)]
        modules: usize,
        #[arg(long, default_value_t = 6)]
        extra_files_per_module: usize,
    },
    /// Verify deterministic ground-truth navigation, references, impl, and rename assertions
    Verify {
        root: PathBuf,
        suite_json: PathBuf,
        #[arg(long)]
        no_binaries: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let command = match cli.command {
        Some(c) => c,
        None => Commands::Serve {
            no_cache: false,
            no_binaries: false,
            static_only: false,
        },
    };
    // Validate before dispatch: `inspect`, `index`, `stats`, `bench` and `verify` all take a
    // workspace root, and none of them may report a phantom workspace for a bad path.
    if let Some(root) = match &command {
        Commands::Inspect { root, .. }
        | Commands::Index { root, .. }
        | Commands::Stats { root, .. }
        | Commands::Bench { root, .. }
        | Commands::Verify { root, .. } => Some(root.as_path()),
        _ => None,
    } {
        validate_workspace_root(root)?;
    }
    match command {
        Commands::Serve {
            no_cache,
            no_binaries,
            static_only,
        } => {
            knav_lsp::run_stdio_server(BuildOptions {
                use_disk_cache: !no_cache,
                index_binaries: !no_binaries,
                static_project_only: static_only,
            })?;
        }
        Commands::Inspect {
            root,
            static_only,
            libraries,
        } => {
            let t0 = Instant::now();
            let model = if static_only {
                WorkspaceModel::discover_static_only(&root)?
            } else {
                WorkspaceModel::discover(&root)?
            };
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!("Workspace: {}", model.root.display());
            println!("Tier: {:?} ({:.1} ms)", model.tier, ms);
            println!("Modules: {}", model.modules.len());
            println!(
                "Android SDK: {}",
                model
                    .android_jar
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "none".to_string())
            );
            println!("Global libraries: {}", model.global_libraries.len());
            if libraries {
                let mut libs: Vec<_> = model.global_libraries.iter().collect();
                libs.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
                for lib in libs {
                    println!(
                        "  {} {}",
                        lib.coordinates.as_deref().unwrap_or("-"),
                        lib.jar_path.display()
                    );
                }
            }
            for m in model.modules.iter().take(25) {
                println!(
                    "  {} (android={}, ns={:?}, deps={})",
                    m.gradle_path,
                    m.is_android,
                    m.namespace,
                    m.deps.len()
                );
            }
            if model.modules.len() > 25 {
                println!("  ... (+{} more modules)", model.modules.len() - 25);
            }
        }
        Commands::Index {
            root,
            no_cache,
            no_binaries,
            static_only,
        } => {
            let t0 = Instant::now();
            let idx = WorkspaceIndex::build(
                &root,
                BuildOptions {
                    use_disk_cache: !no_cache,
                    index_binaries: !no_binaries,
                    static_project_only: static_only,
                },
            )?;
            let ms = t0.elapsed().as_secs_f64() * 1000.0;
            let s = &idx.last_stats;
            let virtual_files = virtual_file_count(s.file_count, s.cache_hits, s.parsed_fresh);
            println!(
                "Indexed {} modules, {} files ({} cached, {} fresh, {} virtual), {} decls, {} occurrences, {} bin classes, {} xml resources in {:.1} ms (RSS: {})",
                s.module_count,
                s.file_count,
                s.cache_hits,
                s.parsed_fresh,
                virtual_files,
                s.decl_count,
                s.occurrence_count,
                s.binary_class_count,
                s.android_resource_count,
                ms,
                rss_label(bench::current_rss_mb())
            );
        }
        Commands::Stats {
            root,
            no_cache,
            no_binaries,
            static_only,
            json,
        } => {
            let idx = WorkspaceIndex::build(
                &root,
                BuildOptions {
                    use_disk_cache: !no_cache,
                    index_binaries: !no_binaries,
                    static_project_only: static_only,
                },
            )?;
            let stats = bench::compute_resolution_stats(&idx, !no_binaries);
            if json {
                let value = stats_json_value(&stats, &idx.project.artifact_resolution)?;
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!(
                    "Resolution rate: {:.2}% ({}/{})",
                    stats.resolution_pct, stats.resolved_total, stats.total_occurrences
                );
                println!(
                    "  Breakdown: workspace={}, local={}, binary={}, android_res={}",
                    stats.workspace_hits,
                    stats.local_hits,
                    stats.binary_hits,
                    stats.android_res_hits
                );
                println!(
                    "  By kind (all occurrences, including locals): types={}/{}, calls={}/{}, members={}/{}",
                    stats.type_refs_resolved,
                    stats.type_refs_total,
                    stats.calls_resolved,
                    stats.calls_total,
                    stats.member_refs_resolved,
                    stats.member_refs_total
                );
                println!(
                    "  Buckets (scored, locals excluded): types={:.2}% ({}/{}), calls={:.2}% ({}/{}), members={:.2}% ({}/{}), named_args={:.2}% ({}/{}), refs={:.2}% ({}/{}), imports={:.2}% ({}/{})",
                    stats.buckets.types.pct,
                    stats.buckets.types.resolved,
                    stats.buckets.types.total,
                    stats.buckets.calls.pct,
                    stats.buckets.calls.resolved,
                    stats.buckets.calls.total,
                    stats.buckets.members.pct,
                    stats.buckets.members.resolved,
                    stats.buckets.members.total,
                    stats.buckets.named_args.pct,
                    stats.buckets.named_args.resolved,
                    stats.buckets.named_args.total,
                    stats.buckets.refs.pct,
                    stats.buckets.refs.resolved,
                    stats.buckets.refs.total,
                    stats.buckets.imports.pct,
                    stats.buckets.imports.resolved,
                    stats.buckets.imports.total
                );
                if let Some(score) = &stats.score {
                    println!(
                        "  KNAV Score: {:.2} (bottleneck: {} {:.2})",
                        score.knav_score, score.bottleneck_bucket, score.bottleneck
                    );
                }
                if let Some(line) = dependency_unavailable_line(&stats.dependency_unavailable) {
                    println!("{line}");
                }
                let artifacts = &idx.project.artifact_resolution;
                if artifacts.declared > 0 {
                    println!(
                        "  Dependencies: declared={}, resolved={}, unresolved={} (reported only, not scored)",
                        artifacts.declared,
                        artifacts.resolved,
                        artifacts.unresolved.len()
                    );
                    for root in &artifacts.roots {
                        println!(
                            "    {} ({}): declared={}, resolved={}, unresolved={}",
                            root.name,
                            root.path.display(),
                            root.declared,
                            root.resolved,
                            root.unresolved.len()
                        );
                        for coord in root.unresolved.iter().take(10) {
                            println!("      missing {coord}");
                        }
                        if root.unresolved.len() > 10 {
                            println!("      ... (+{} more)", root.unresolved.len() - 10);
                        }
                    }
                }
                println!("  Top unresolved:");
                for (name, count) in stats.top_unresolved.iter().take(15) {
                    println!("    {name}: {count}");
                }
            }
        }
        Commands::Bench {
            root,
            queries,
            no_binaries,
            static_only,
            json,
            seed,
            gate,
            ratchet,
            update,
            force,
            allow_machine_mismatch,
            perf_ratchet,
            targets,
        } => {
            let report = bench::run_benchmark(&root, queries, !no_binaries, static_only, seed)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("=== knav benchmark: {} ===", report.root);
                println!(
                    "Workspace: {} modules | {} files | {} decls | {} bin classes | {} XML res",
                    report.modules,
                    report.files,
                    report.decls,
                    report.binary_classes,
                    report.android_resources
                );
                println!(
                    "Startup:   cold={:.1} ms | warm={:.1} ms | RSS={}",
                    report.cold_index_ms,
                    report.warm_index_ms,
                    rss_label(report.rss_mb)
                );
                println!(
                    "Accuracy:  {:.2}% ({}/{}) [types {}/{}, calls {}/{}, members {}/{}]",
                    report.resolution.resolution_pct,
                    report.resolution.resolved_total,
                    report.resolution.total_occurrences,
                    report.resolution.type_refs_resolved,
                    report.resolution.type_refs_total,
                    report.resolution.calls_resolved,
                    report.resolution.calls_total,
                    report.resolution.member_refs_resolved,
                    report.resolution.member_refs_total,
                );
                println!(
                    "Latency:   def p50={:.3}ms p95={:.3}ms | refs p50={:.3}ms p95={:.3}ms | hover p50={:.3}ms p95={:.3}ms",
                    report.definition.p50_ms,
                    report.definition.p95_ms,
                    report.references.p50_ms,
                    report.references.p95_ms,
                    report.hover.p50_ms,
                    report.hover.p95_ms,
                );
                println!(
                    "           wsym p50={:.3}ms p95={:.3}ms | dsym p50={:.3}ms p95={:.3}ms | edit p50={:.3}ms p95={:.3}ms",
                    report.workspace_symbol.p50_ms,
                    report.workspace_symbol.p95_ms,
                    report.document_symbol.p50_ms,
                    report.document_symbol.p95_ms,
                    report.incremental_edit.p50_ms,
                    report.incremental_edit.p95_ms,
                );
                println!(
                    "Complete:  top1={:.1}% ({}/{}) | top5={:.1}% | any={:.1}% | MRR={:.3} | p50={:.3}ms p95={:.3}ms",
                    report.completion.top1_pct,
                    report.completion.top1_hits,
                    report.completion.queries,
                    report.completion.top5_pct,
                    report.completion.any_pct,
                    report.completion.mrr,
                    report.completion.latency.p50_ms,
                    report.completion.latency.p95_ms,
                );
                if let Some(score) = &report.resolution.score {
                    println!(
                        "Score:     {:.2} (bottleneck: {} {:.2})",
                        score.knav_score, score.bottleneck_bucket, score.bottleneck
                    );
                }
                println!(
                    "Buckets:   types={:.2}% ({}/{}) | calls={:.2}% ({}/{}) | members={:.2}% ({}/{}) | named_args={:.2}% ({}/{})",
                    report.resolution.buckets.types.pct,
                    report.resolution.buckets.types.resolved,
                    report.resolution.buckets.types.total,
                    report.resolution.buckets.calls.pct,
                    report.resolution.buckets.calls.resolved,
                    report.resolution.buckets.calls.total,
                    report.resolution.buckets.members.pct,
                    report.resolution.buckets.members.resolved,
                    report.resolution.buckets.members.total,
                    report.resolution.buckets.named_args.pct,
                    report.resolution.buckets.named_args.resolved,
                    report.resolution.buckets.named_args.total,
                );
                println!(
                    "           refs={:.2}% ({}/{}) | imports={:.2}% ({}/{}) | lenient/strict divergence={}",
                    report.resolution.buckets.refs.pct,
                    report.resolution.buckets.refs.resolved,
                    report.resolution.buckets.refs.total,
                    report.resolution.buckets.imports.pct,
                    report.resolution.buckets.imports.resolved,
                    report.resolution.buckets.imports.total,
                    report.invariants.lenient_strict_divergence,
                );
                let dep = &report.resolution.dependency_unavailable;
                if dep.total() > 0 {
                    let by_bucket: Vec<String> = dep
                        .by_bucket
                        .iter()
                        .map(|(b, n)| format!("{b}={n}"))
                        .collect();
                    let top: Vec<String> = dep
                        .top_missing_packages
                        .iter()
                        .take(5)
                        .map(|(p, n)| format!("{p} {n}"))
                        .collect();
                    println!(
                        "Deps:      unavailable (reported only, not scored): {} | top: {}",
                        by_bucket.join(", "),
                        top.join(", ")
                    );
                }
                let artifacts = &report.artifact_resolution;
                if artifacts.declared > 0 || artifacts.platforms_declared > 0 {
                    println!(
                        "Artifacts: declared={} resolved={} unresolved={} substituted={} malformed={} platforms={}/{} (reported only, not scored)",
                        artifacts.declared,
                        artifacts.resolved,
                        artifacts.unresolved.len(),
                        artifacts.version_substituted.len(),
                        artifacts.malformed.len(),
                        artifacts.platforms_resolved,
                        artifacts.platforms_declared
                    );
                    for coord in &artifacts.version_substituted {
                        println!("           substituted {coord}");
                    }
                    for coord in &artifacts.malformed {
                        println!("           malformed {coord}");
                    }
                    for coord in &artifacts.skipped_transitive {
                        if !artifacts.malformed.contains(coord) {
                            println!("           skipped transitive {coord}");
                        }
                    }
                    for root in &artifacts.roots {
                        println!(
                            "           {} ({}): declared={} resolved={} unresolved={} substituted={}",
                            root.name,
                            root.path.display(),
                            root.declared,
                            root.resolved,
                            root.unresolved.len(),
                            root.version_substituted.len()
                        );
                        for coord in root.unresolved.iter().take(5) {
                            println!("             missing {coord}");
                        }
                        if root.unresolved.len() > 5 {
                            println!("             ... (+{} more)", root.unresolved.len() - 5);
                        }
                        for coord in root.version_substituted.iter().take(5) {
                            println!("             substituted {coord}");
                        }
                        if root.version_substituted.len() > 5 {
                            println!(
                                "             ... (+{} more substituted)",
                                root.version_substituted.len() - 5
                            );
                        }
                    }
                }
                for inv in &report.invariants.invariants {
                    println!(
                        "Invariant: {:<30} {}/{} passed",
                        inv.id, inv.passed, inv.total
                    );
                    for failure in inv.failures.iter().take(3) {
                        println!("           FAIL {failure}");
                    }
                    for note in inv.notes.iter().take(2) {
                        println!("           note {note}");
                    }
                }
            }
            if let Some(gate_path) = gate {
                let thresholds = bench::load_gate(&gate_path)?;
                bench::check_regression_gate(&report, &thresholds)?;
                eprintln!("[knav] Regression gate PASSED ({})", gate_path.display());
            }
            if let Some(ratchet_path) = ratchet {
                if update {
                    bench::update_baseline(&ratchet_path, &report, force, allow_machine_mismatch)?;
                    eprintln!("[knav] Baseline updated ({})", ratchet_path.display());
                } else {
                    let baseline = bench::load_baseline(&ratchet_path)?;
                    let targets_file = match &targets {
                        Some(p) => Some(bench::load_targets(p)?),
                        None => None,
                    };
                    let name = bench::repo_name(&root);
                    let repo_targets = targets_file.as_ref().and_then(|t| t.repos.get(&name));
                    let outcome = bench::check_ratchet(
                        &report,
                        &baseline,
                        &bench::RatchetOptions {
                            allow_machine_mismatch,
                            perf: perf_ratchet,
                        },
                        repo_targets,
                    )?;
                    let mut stdout = std::io::stdout().lock();
                    let mut stderr = std::io::stderr().lock();
                    bench::render_ratchet(&outcome, json, &mut stdout, &mut stderr)?;
                    if !outcome.failures.is_empty() {
                        anyhow::bail!(
                            "Ratchet FAILED ({}):\n  - {}",
                            ratchet_path.display(),
                            outcome.failures.join("\n  - ")
                        );
                    }
                    eprintln!("[knav] Ratchet PASSED ({})", ratchet_path.display());
                }
            }
        }
        Commands::GenSynth {
            out_dir,
            modules,
            extra_files_per_module,
        } => {
            let generated =
                synth::generate_synthetic_monorepo(&out_dir, modules, extra_files_per_module)?;
            println!(
                "Generated {generated}-module synthetic Android/Compose monorepo in {}",
                out_dir.display()
            );
        }
        Commands::Verify {
            root,
            suite_json,
            no_binaries,
        } => {
            let (passed, total) = synth::verify_ground_truth(&root, &suite_json, !no_binaries)?;
            println!("Ground-truth verification PASSED ({passed}/{total})");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Cli {
        Cli::try_parse_from(args).expect("arguments should parse")
    }

    /// Regression for #437: the printed cached/fresh/virtual counters must add up.
    #[test]
    fn virtual_files_close_the_index_counter_gap() {
        assert_eq!(virtual_file_count(351, 0, 349), 2);
        assert_eq!(virtual_file_count(20, 19, 0), 1);
        assert_eq!(virtual_file_count(5, 3, 2), 0);
        assert_eq!(virtual_file_count(2, 3, 2), 0);
        let (files, cached, fresh) = (351, 0, 349);
        assert_eq!(cached + fresh + virtual_file_count(files, cached, fresh), files);
    }

    /// #455: a workspace root must be an existing directory; a nonexistent path or a file is
    /// rejected instead of being reported as a phantom workspace.
    #[test]
    fn workspace_root_must_be_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert!(validate_workspace_root(dir.path()).is_ok());

        let file = dir.path().join("Cargo.toml");
        std::fs::write(&file, "").unwrap();
        let err = validate_workspace_root(&file).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "{err}");

        let missing = dir.path().join("nonexistent-path-xyz");
        let err = validate_workspace_root(&missing).unwrap_err().to_string();
        assert!(err.contains("does not exist"), "{err}");
        assert!(err.contains("nonexistent-path-xyz"), "{err}");
    }

    /// Regression for #74: `--stdio` must be accepted before AND after the subcommand,
    /// because editors commonly invoke `knav serve --stdio`.
    #[test]
    fn stdio_flag_accepted_before_and_after_subcommand() {
        let bare = parse(&["knav", "--stdio"]);
        assert!(bare.stdio);
        assert!(bare.command.is_none());

        let before = parse(&["knav", "--stdio", "serve"]);
        assert!(before.stdio);
        assert!(matches!(before.command, Some(Commands::Serve { .. })));

        let after = parse(&["knav", "serve", "--stdio"]);
        assert!(after.stdio);
        assert!(matches!(after.command, Some(Commands::Serve { .. })));

        let plain = parse(&["knav", "serve"]);
        assert!(!plain.stdio);
        assert!(matches!(plain.command, Some(Commands::Serve { .. })));
    }

    /// #457: `stats` is an indexing command like `serve`/`index`/`bench`, so it must expose
    /// `--static-only` instead of hardcoding `static_project_only: false`.
    #[test]
    fn stats_accepts_static_only() {
        let cli = parse(&["knav", "stats", "--static-only"]);
        match cli.command {
            Some(Commands::Stats { static_only, .. }) => assert!(static_only),
            _ => panic!("expected stats"),
        }
    }

    /// #457: option files that only the ratchet branch reads must not be silently accepted
    /// (and discarded) in other modes.
    #[test]
    fn bench_ratchet_options_require_their_mode() {
        for args in [
            vec!["knav", "bench", "--perf-ratchet"],
            vec!["knav", "bench", "--targets", "t.json"],
            vec!["knav", "bench", "--allow-machine-mismatch"],
            vec!["knav", "bench", "--force"],
        ] {
            assert!(Cli::try_parse_from(&args).is_err(), "accepted: {args:?}");
        }
        // The target ladder is a check-only view: it is not discarded during --update.
        assert!(
            Cli::try_parse_from([
                "knav", "bench", "--ratchet", "b.json", "--update", "--targets", "t.json"
            ])
            .is_err()
        );
        // --allow-machine-mismatch is documented to apply to --update too.
        let cli = parse(&[
            "knav",
            "bench",
            "--ratchet",
            "b.json",
            "--update",
            "--allow-machine-mismatch",
        ]);
        assert!(matches!(
            cli.command,
            Some(Commands::Bench {
                update: true,
                allow_machine_mismatch: true,
                ..
            })
        ));
    }

    /// #457: text and JSON stats must expose the same diagnostics: JSON carries the
    /// artifact resolution and text prints the dependency gap.
    #[test]
    fn stats_surfaces_artifact_and_dependency_diagnostics() {
        let stats: bench::ResolutionStats = serde_json::from_value(serde_json::json!({
            "total_occurrences": 0,
            "resolved_total": 0,
            "resolution_pct": 0.0,
            "workspace_hits": 0,
            "local_hits": 0,
            "binary_hits": 0,
            "android_res_hits": 0,
            "type_refs_total": 0,
            "type_refs_resolved": 0,
            "calls_total": 0,
            "calls_resolved": 0,
            "member_refs_total": 0,
            "member_refs_resolved": 0,
            "top_unresolved": []
        }))
        .unwrap();
        let artifacts = knav_project::sdk::ArtifactResolution {
            declared: 2,
            resolved: 1,
            unresolved: vec!["org.example:absent:1.0".to_string()],
            ..Default::default()
        };

        let value = stats_json_value(&stats, &artifacts).unwrap();
        assert!(value.get("dependency_unavailable").is_some());
        assert_eq!(value["artifact_resolution"]["declared"], 2);
        assert_eq!(value["artifact_resolution"]["resolved"], 1);

        assert!(dependency_unavailable_line(&stats.dependency_unavailable).is_none());
        let gap = bench::DependencyGap {
            by_bucket: [("calls".to_string(), 7)].into_iter().collect(),
            top_missing_packages: vec![("org.absent".to_string(), 7)],
        };
        let line = dependency_unavailable_line(&gap).expect("a non-empty gap must be printed");
        assert!(line.contains("calls=7"), "{line}");
        assert!(line.contains("org.absent"), "{line}");
    }
}

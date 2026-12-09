mod bench;
mod synth;

use anyhow::Result;
use clap::{Parser, Subcommand};
use knav_index::{BuildOptions, WorkspaceIndex};
use knav_project::WorkspaceModel;
use std::path::PathBuf;
use std::time::Instant;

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
        /// Path to JSON regression threshold file (exits non-zero if any budget is exceeded)
        #[arg(long)]
        gate: Option<PathBuf>,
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
        Commands::Inspect { root, static_only } => {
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
            println!(
                "Indexed {} modules, {} files ({} cached, {} fresh), {} decls, {} occurrences, {} bin classes, {} xml resources in {:.1} ms (RSS: {:.1} MB)",
                s.module_count,
                s.file_count,
                s.cache_hits,
                s.parsed_fresh,
                s.decl_count,
                s.occurrence_count,
                s.binary_class_count,
                s.android_resource_count,
                ms,
                bench::current_rss_mb()
            );
        }
        Commands::Stats {
            root,
            no_cache,
            no_binaries,
            json,
        } => {
            let idx = WorkspaceIndex::build(
                &root,
                BuildOptions {
                    use_disk_cache: !no_cache,
                    index_binaries: !no_binaries,
                    static_project_only: false,
                },
            )?;
            let stats = bench::compute_resolution_stats(&idx);
            if json {
                println!("{}", serde_json::to_string_pretty(&stats)?);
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
                    "  By kind: types={}/{}, calls={}/{}, members={}/{}",
                    stats.type_refs_resolved,
                    stats.type_refs_total,
                    stats.calls_resolved,
                    stats.calls_total,
                    stats.member_refs_resolved,
                    stats.member_refs_total
                );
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
            gate,
        } => {
            let report = bench::run_benchmark(&root, queries, !no_binaries, static_only)?;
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
                    "Startup:   cold={:.1} ms | warm={:.1} ms | RSS={:.1} MB",
                    report.cold_index_ms, report.warm_index_ms, report.rss_mb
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
                    "Complete:  top1={:.1}% ({}/{}) | top5={:.1}% | any={:.1}% | p50={:.3}ms p95={:.3}ms",
                    report.completion.top1_pct,
                    report.completion.top1_hits,
                    report.completion.queries,
                    report.completion.top5_pct,
                    report.completion.any_pct,
                    report.completion.latency.p50_ms,
                    report.completion.latency.p95_ms,
                );
            }
            if let Some(gate_path) = gate {
                let raw = std::fs::read_to_string(&gate_path)?;
                let thresholds: bench::RegressionThresholds = serde_json::from_str(&raw)?;
                bench::check_regression_gate(&report, &thresholds)?;
                eprintln!("[knav] Regression gate PASSED ({})", gate_path.display());
            }
        }
        Commands::GenSynth {
            out_dir,
            modules,
            extra_files_per_module,
        } => {
            synth::generate_synthetic_monorepo(&out_dir, modules, extra_files_per_module)?;
            println!(
                "Generated {modules}-module synthetic Android/Compose monorepo in {}",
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
}

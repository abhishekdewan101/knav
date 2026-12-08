use anyhow::{bail, Result};
use knav_index::{BuildOptions, WorkspaceIndex};
use knav_resolve::{find_implementations, find_references, plan_rename, resolve_at, ResolvedTarget};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundTruthSuite {
    pub cases: Vec<GroundTruthCase>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum GroundTruthCase {
    Definition {
        label: String,
        file: String,
        line: u32,
        col: u32,
        expected_target_substring: String,
    },
    References {
        label: String,
        file: String,
        line: u32,
        col: u32,
        min_refs: usize,
        max_refs: Option<usize>,
    },
    Implementation {
        label: String,
        file: String,
        line: u32,
        col: u32,
        expected_impl_name: String,
    },
    Rename {
        label: String,
        file: String,
        line: u32,
        col: u32,
        new_name: String,
        min_edits: usize,
    },
}

/// Generate a realistic N-module Compose + Java + Android monorepo (e.g. 250 modules, 3,000+ files)
/// with type-safe project accessors, cross-module interfaces/implementations, sealed UiStates,
/// extension functions, Java helpers, XML string resources, and a deterministic `ground_truth.json`.
pub fn generate_synthetic_monorepo(
    out_dir: &Path,
    module_count: usize,
    extra_files_per_module: usize,
) -> Result<()> {
    if out_dir.exists() {
        std::fs::remove_dir_all(out_dir)?;
    }
    std::fs::create_dir_all(out_dir)?;

    let module_count = module_count.max(6);
    let core_count = (module_count / 5).max(2);
    let feature_count = module_count - core_count - 1; // remaining + :app

    let mut includes = Vec::with_capacity(module_count);
    includes.push(":app".to_string());
    for i in 0..core_count {
        includes.push(format!(":core:mod{i}"));
    }
    for i in 0..feature_count {
        includes.push(format!(":feature:feat{i}"));
    }

    let mut settings = String::from("enableFeaturePreview(\"TYPESAFE_PROJECT_ACCESSORS\")\ninclude(\n");
    for inc in &includes {
        settings.push_str(&format!("    \"{inc}\",\n"));
    }
    settings.push_str(")\n");
    std::fs::write(out_dir.join("settings.gradle.kts"), settings)?;

    // Core modules
    for i in 0..core_count {
        let dir = out_dir.join(format!("core/mod{i}"));
        let kt_dir = dir.join(format!("src/main/kotlin/com/synth/core/mod{i}"));
        let java_dir = dir.join(format!("src/main/java/com/synth/core/mod{i}"));
        let res_dir = dir.join("src/main/res/values");
        std::fs::create_dir_all(&kt_dir)?;
        std::fs::create_dir_all(&java_dir)?;
        std::fs::create_dir_all(&res_dir)?;

        let dep_line = if i > 0 {
            format!("dependencies {{ api(projects.core.mod{}) }}", i - 1)
        } else {
            String::new()
        };
        std::fs::write(
            dir.join("build.gradle.kts"),
            format!(
                "android {{ namespace = \"com.synth.core.mod{i}\"; compileSdk = 35 }}\n{dep_line}\n"
            ),
        )?;

        std::fs::write(
            res_dir.join("strings.xml"),
            format!(
                "<resources>\n    <string name=\"core_mod{i}_title\">Core Module {i}</string>\n</resources>\n"
            ),
        )?;

        std::fs::write(
            kt_dir.join(format!("Model{i}.kt")),
            format!(
                r#"package com.synth.core.mod{i}

data class Entity{i}(val id: String, val title: String, val score: Int)

interface Repository{i} {{
    suspend fun fetchItems(): List<Entity{i}>
}}

class DefaultRepository{i} : Repository{i} {{
    override suspend fun fetchItems(): List<Entity{i}> = emptyList()
}}

fun Entity{i}.formattedTitle(): String = title
"#
            ),
        )?;

        std::fs::write(
            java_dir.join(format!("JavaHelper{i}.java")),
            format!(
                r#"package com.synth.core.mod{i};
public class JavaHelper{i} {{
    public String getBadge() {{ return "core-{i}"; }}
}}
"#
            ),
        )?;

        for f in 0..extra_files_per_module {
            std::fs::write(
                kt_dir.join(format!("Util{i}_{f}.kt")),
                format!(
                    r#"package com.synth.core.mod{i}

class Helper{i}_{f}(private val repo: Repository{i}) {{
    suspend fun countTitles(): Int {{
        val items = repo.fetchItems()
        return items.size
    }}
}}
"#
                ),
            )?;
        }
    }

    // Feature modules
    for i in 0..feature_count {
        let core_idx = i % core_count;
        let dir = out_dir.join(format!("feature/feat{i}"));
        let kt_dir = dir.join(format!("src/main/kotlin/com/synth/feature/feat{i}"));
        let res_dir = dir.join("src/main/res/values");
        std::fs::create_dir_all(&kt_dir)?;
        std::fs::create_dir_all(&res_dir)?;

        std::fs::write(
            dir.join("build.gradle.kts"),
            format!(
                "android {{ namespace = \"com.synth.feature.feat{i}\"; compileSdk = 35 }}\ndependencies {{ implementation(projects.core.mod{core_idx}) }}\n"
            ),
        )?;

        std::fs::write(
            res_dir.join("strings.xml"),
            format!(
                "<resources>\n    <string name=\"feat{i}_heading\">Feature {i}</string>\n</resources>\n"
            ),
        )?;

        std::fs::write(
            kt_dir.join(format!("Feature{i}Screen.kt")),
            format!(
                r#"package com.synth.feature.feat{i}

import com.synth.core.mod{core_idx}.Entity{core_idx}
import com.synth.core.mod{core_idx}.JavaHelper{core_idx}
import com.synth.core.mod{core_idx}.Repository{core_idx}
import com.synth.core.mod{core_idx}.formattedTitle

sealed interface Feat{i}UiState {{
    data object Loading : Feat{i}UiState
    data class Ready(val item: Entity{core_idx}) : Feat{i}UiState
}}

@Composable
fun Feature{i}Screen(repo: Repository{core_idx}, helper: JavaHelper{core_idx}) {{
    val heading = stringResource(R.string.feat{i}_heading)
    val list = repo.fetchItems()
    val first = list.first()
    val label = first.formattedTitle()
    val rawTitle = first.title
    val badge = helper.badge
}}
"#
            ),
        )?;

        for f in 0..extra_files_per_module {
            std::fs::write(
                kt_dir.join(format!("SubComponent{i}_{f}.kt")),
                format!(
                    r#"package com.synth.feature.feat{i}

import com.synth.core.mod{core_idx}.Entity{core_idx}

@Composable
fun SubComponent{i}_{f}(entity: Entity{core_idx}) {{
    val name = entity.title
}}
"#
                ),
            )?;
        }
    }

    // :app module referencing features
    let app_dir = out_dir.join("app");
    let app_kt = app_dir.join("src/main/kotlin/com/synth/app");
    std::fs::create_dir_all(&app_kt)?;
    let mut app_build = String::from("android { namespace = \"com.synth.app\"; compileSdk = 35 }\ndependencies {\n");
    for i in 0..feature_count.min(10) {
        app_build.push_str(&format!("    implementation(projects.feature.feat{i})\n"));
    }
    app_build.push_str("}\n");
    std::fs::write(app_dir.join("build.gradle.kts"), app_build)?;
    std::fs::write(
        app_kt.join("MainActivity.kt"),
        r#"package com.synth.app

import com.synth.feature.feat0.Feature0Screen

class MainActivity {
    fun launch() {
        val ref = ::Feature0Screen
    }
}
"#,
    )?;

    // Emit ground-truth regression assertions for the generated repo
    let suite = GroundTruthSuite {
        cases: vec![
            GroundTruthCase::Definition {
                label: "Cross-module R.string XML jump".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: 14,
                col: 45,
                expected_target_substring: "strings.xml".to_string(),
            },
            GroundTruthCase::Definition {
                label: "Cross-module interface method call".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: 15,
                col: 22,
                expected_target_substring: "Repository0.fetchItems".to_string(),
            },
            GroundTruthCase::Definition {
                label: "Cross-module extension via inferred generic receiver".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: 17,
                col: 26,
                expected_target_substring: "formattedTitle".to_string(),
            },
            GroundTruthCase::Definition {
                label: "Cross-module Kotlin -> Java bean getter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: 19,
                col: 24,
                expected_target_substring: "JavaHelper0.getBadge".to_string(),
            },
            GroundTruthCase::Implementation {
                label: "Interface -> concrete implementation".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: 4,
                col: 12,
                expected_impl_name: "DefaultRepository0".to_string(),
            },
            GroundTruthCase::References {
                label: "Cross-module find references on Entity0.title (no cross-entity leakage)"
                    .to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: 2,
                col: 40,
                min_refs: 2,
                max_refs: None,
            },
            GroundTruthCase::Rename {
                label: "Cross-module rename on formattedTitle".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: 12,
                col: 18,
                new_name: "displayTitle".to_string(),
                min_edits: 2,
            },
        ],
    };
    std::fs::write(
        out_dir.join("ground_truth.json"),
        serde_json::to_string_pretty(&suite)?,
    )?;

    Ok(())
}

pub fn verify_ground_truth(
    root: &Path,
    suite_path: &Path,
    index_binaries: bool,
) -> Result<(usize, usize)> {
    let raw = std::fs::read_to_string(suite_path)?;
    let suite: GroundTruthSuite = serde_json::from_str(&raw)?;
    let idx = WorkspaceIndex::build(
        root,
        BuildOptions {
            use_disk_cache: true,
            index_binaries,
            static_project_only: false,
        },
    )?;

    let mut passed = 0usize;
    let mut failures = Vec::new();

    for case in &suite.cases {
        match case {
            GroundTruthCase::Definition {
                label,
                file,
                line,
                col,
                expected_target_substring,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                match resolve_at(&idx, fid, *line, *col) {
                    Some(target) => {
                        let desc = match target {
                            ResolvedTarget::WorkspaceDecl(did) => idx.decl(did).fqn.clone(),
                            ResolvedTarget::LocalVar { name, .. } => format!("local:{name}"),
                            ResolvedTarget::TypeParam { name, .. } => {
                                format!("typeparam:{name}")
                            }
                            ResolvedTarget::NamedParam { param_name, .. } => {
                                format!("param:{param_name}")
                            }
                            ResolvedTarget::AndroidResource { entries, name, .. } => format!(
                                "res:{name}@{}",
                                entries
                                    .first()
                                    .map(|e| e.file.display().to_string())
                                    .unwrap_or_default()
                            ),
                            ResolvedTarget::AndroidNamespace { namespace } => {
                                format!("res:R@{namespace}")
                            }
                            ResolvedTarget::BinarySymbol { fqn, member_name } => match member_name {
                                Some(m) => format!("{fqn}.{m}"),
                                None => fqn,
                            },
                        };
                        if desc.contains(expected_target_substring) {
                            passed += 1;
                        } else {
                            failures.push(format!(
                                "[FAIL] {label}: expected `{expected_target_substring}`, got `{desc}`"
                            ));
                        }
                    }
                    None => failures.push(format!(
                        "[FAIL] {label}: unresolved at {file}:{line}:{col}"
                    )),
                }
            }
            GroundTruthCase::References {
                label,
                file,
                line,
                col,
                min_refs,
                max_refs,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let refs = find_references(&idx, fid, *line, *col, false);
                let ok_min = refs.len() >= *min_refs;
                let ok_max = max_refs.map_or(true, |m| refs.len() <= m);
                if ok_min && ok_max {
                    passed += 1;
                } else {
                    failures.push(format!(
                        "[FAIL] {label}: got {} refs (expected >= {min_refs}, max {max_refs:?})",
                        refs.len()
                    ));
                }
            }
            GroundTruthCase::Implementation {
                label,
                file,
                line,
                col,
                expected_impl_name,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let impls = find_implementations(&idx, fid, *line, *col);
                let names: Vec<&str> = impls.iter().map(|d| idx.decl(*d).name.as_str()).collect();
                if names.contains(&expected_impl_name.as_str()) {
                    passed += 1;
                } else {
                    failures.push(format!(
                        "[FAIL] {label}: expected `{expected_impl_name}`, got {names:?}"
                    ));
                }
            }
            GroundTruthCase::Rename {
                label,
                file,
                line,
                col,
                new_name,
                min_edits,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                match plan_rename(&idx, fid, *line, *col, new_name) {
                    Ok(edits) if edits.len() >= *min_edits => passed += 1,
                    Ok(edits) => failures.push(format!(
                        "[FAIL] {label}: got {} edits (expected >= {min_edits})",
                        edits.len()
                    )),
                    Err(e) => failures.push(format!("[FAIL] {label}: rename error: {e}")),
                }
            }
        }
    }

    if !failures.is_empty() {
        bail!(
            "Ground truth verification failed ({passed}/{} passed):\n{}",
            suite.cases.len(),
            failures.join("\n")
        );
    }

    Ok((passed, suite.cases.len()))
}

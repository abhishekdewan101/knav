use anyhow::{bail, Result};
use knav_index::{BuildOptions, WorkspaceIndex};
use knav_resolve::{find_implementations, find_references, plan_rename, resolve_at, ResolvedTarget};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundTruthSuite {
    pub cases: Vec<GroundTruthCase>,
}

/// Anchor-based ground-truth position. `text` is searched literally in the file;
/// `occurrence` is 1-based, and `offset` is a byte offset into the matched text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundTruthAnchor {
    pub text: String,
    #[serde(default = "default_occurrence")]
    pub occurrence: usize,
    #[serde(default)]
    pub offset: usize,
}

fn default_occurrence() -> usize {
    1
}

fn anchored(text: &str, occurrence: usize, offset: usize) -> Option<GroundTruthAnchor> {
    Some(GroundTruthAnchor {
        text: text.to_string(),
        occurrence,
        offset,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum GroundTruthCase {
    Definition {
        label: String,
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        col: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<GroundTruthAnchor>,
        expected_target_substring: String,
        /// Optional exact parameter the target must declare. A substring alone cannot tell
        /// `heading.substring(startIndex = ...)` resolving the parameter from resolving the
        /// function itself, so named-argument cases pin the parameter name here.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_param: Option<String>,
    },
    References {
        label: String,
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        col: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<GroundTruthAnchor>,
        min_refs: usize,
        max_refs: Option<usize>,
    },
    Implementation {
        label: String,
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        col: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<GroundTruthAnchor>,
        expected_impl_name: String,
    },
    Rename {
        label: String,
        file: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        line: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        col: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<GroundTruthAnchor>,
        new_name: String,
        min_edits: usize,
    },
}

/// Generate a realistic N-module Compose + Java + Android monorepo (e.g. 250 modules, 3,000+ files)
/// with type-safe project accessors, cross-module interfaces/implementations, sealed UiStates,
/// extension functions, Java helpers, XML string resources, and a deterministic `ground_truth.json`.
///
/// The module count is clamped to at least 6; returns the number actually generated so the
/// CLI never prints the requested count when it differs.
pub fn generate_synthetic_monorepo(
    out_dir: &Path,
    module_count: usize,
    extra_files_per_module: usize,
) -> Result<usize> {
    if out_dir.exists() {
        // Never wipe an arbitrary directory: `out_dir` is a free positional argument, so a
        // typo (`knav gen-synth .`) would recursively delete real data. Only a directory that
        // looks like our own previous output (or an empty one) may be replaced.
        let is_ours = out_dir.join("ground_truth.json").is_file()
            && out_dir.join("settings.gradle.kts").is_file();
        let is_empty = std::fs::read_dir(out_dir)?.next().is_none();
        if !is_ours && !is_empty {
            bail!(
                "refusing to delete non-empty directory `{}`: it does not look like a \
                 gen-synth output (missing ground_truth.json/settings.gradle.kts). \
                 Remove it yourself or choose another path.",
                out_dir.display()
            );
        }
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

class EntityFactory{i} {{
    operator fun invoke(id: String, title: String): Entity{i} =
        Entity{i}(id = id, title = title, score = 0)
}}

class EntityHost{i}(val entity: Entity{i})

fun EntityHost{i}.withScore(score: Int): Entity{i} =
    Entity{i}(id = entity.id, title = entity.title, score = score)

fun makeEntity{i}(id: String, title: String, score: Int): Entity{i} =
    Entity{i}(id = id, title = title, score = score)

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

        // Self-contained Compose stubs so `@Composable` and `stringResource(...)` resolve as
        // workspace symbols without pulling a real Compose artifact into the fixture.
        std::fs::write(
            kt_dir.join("ComposeStubs.kt"),
            format!(
                r#"package com.synth.feature.feat{i}

annotation class Composable

fun stringResource(id: Int): String = id.toString()
"#
            ),
        )?;

        std::fs::write(
            kt_dir.join(format!("Feature{i}Screen.kt")),
            format!(
                r#"package com.synth.feature.feat{i}

import com.synth.core.mod{core_idx}.Entity{core_idx}
import com.synth.core.mod{core_idx}.EntityFactory{core_idx}
import com.synth.core.mod{core_idx}.EntityHost{core_idx}
import com.synth.core.mod{core_idx}.JavaHelper{core_idx}
import com.synth.core.mod{core_idx}.Repository{core_idx}
import com.synth.core.mod{core_idx}.formattedTitle
import com.synth.core.mod{core_idx}.makeEntity{core_idx}
import com.synth.core.mod{core_idx}.withScore

sealed interface Feat{i}UiState {{
    data object Loading : Feat{i}UiState
    data class Ready(val item: Entity{core_idx}) : Feat{i}UiState
}}

@Composable
fun Feature{i}Screen(repo: Repository{core_idx}, helper: JavaHelper{core_idx}) {{
    val heading = stringResource(id = R.string.feat{i}_heading)
    val list = repo.fetchItems()
    val first = list.first()
    val label = first.formattedTitle()
    val rawTitle = first.title
    val badge = helper.badge
    val made = makeEntity{core_idx}(id = "feat{i}", title = heading, score = {i})
    val host = EntityHost{core_idx}(entity = made)
    val scored = host.withScore(score = {i})
    val factory = EntityFactory{core_idx}()
    val invoked = factory(id = "inv{i}", title = label)
    val state: Feat{i}UiState = Feat{i}UiState.Ready(item = scored)
    val trimmed = list.dropLast(n = 1)
    val sub = heading.substring(startIndex = 0, endIndex = 1)
}}
"#
            ),
        )?;

        if i == 0 {
            std::fs::write(
                kt_dir.join("Feature0Usage.kt"),
                r#"package com.synth.feature.feat0

import com.synth.core.mod0.DefaultRepository0

fun feature0Usage() {
    val ready: Feat0UiState.Ready? = null
    val defaultRepo: DefaultRepository0? = null
}
"#,
            )?;
        }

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
                line: None,
                col: None,
                anchor: anchored("feat0_heading", 1, 0),
                expected_target_substring: "strings.xml".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Cross-module interface method call".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("fetchItems", 1, 0),
                expected_target_substring: "Repository0.fetchItems".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Cross-module extension via inferred generic receiver".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("first.formattedTitle", 1, "first.".len()),
                expected_target_substring: "formattedTitle".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Cross-module Kotlin -> Java bean getter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("helper.badge", 1, "helper.".len()),
                expected_target_substring: "JavaHelper0.getBadge".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Sealed UiState definition from Ready usage".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Usage.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("Feat0UiState.Ready", 1, "Feat0UiState.".len()),
                expected_target_substring: "Ready".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Binary list.first() member call".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("list.first", 1, "list.".len()),
                expected_target_substring: "first".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "Concrete repository type reference".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Usage.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("defaultRepo: DefaultRepository0", 1, "defaultRepo: ".len()),
                expected_target_substring: "DefaultRepository0".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on workspace factory function parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("makeEntity0(id =", 1, "makeEntity0(".len()),
                expected_target_substring: "param:id".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on workspace constructor property".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("EntityHost0(entity =", 1, "EntityHost0(".len()),
                expected_target_substring: "EntityHost0.entity".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on member extension parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("host.withScore(score =", 1, "host.withScore(".len()),
                expected_target_substring: "param:score".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on operator fun invoke parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("factory(id =", 1, "factory(".len()),
                expected_target_substring: "param:id".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on sealed data class constructor property".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("Feat0UiState.Ready(item =", 1, "Feat0UiState.Ready(".len()),
                expected_target_substring: "Ready.item".to_string(),
                expected_param: None,
            },
            GroundTruthCase::Definition {
                label: "NamedArg on binary stdlib member parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("heading.substring(startIndex =", 1, "heading.substring(".len()),
                expected_target_substring: "substring".to_string(),
                // `substring` also matches the function itself: pin the exact parameter.
                expected_param: Some("startIndex".to_string()),
            },
            GroundTruthCase::Implementation {
                label: "Interface -> concrete implementation".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("interface Repository0", 1, "interface ".len()),
                expected_impl_name: "DefaultRepository0".to_string(),
            },
            GroundTruthCase::References {
                label: "Cross-module find references on Entity0.title (no cross-entity leakage)"
                    .to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("title: String", 1, 0),
                min_refs: 2,
                max_refs: None,
            },
            GroundTruthCase::References {
                label: "Cross-module extension references on formattedTitle".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("first.formattedTitle", 1, "first.".len()),
                min_refs: 2,
                max_refs: None,
            },
            GroundTruthCase::References {
                label: "Java helper class references".to_string(),
                file: "core/mod0/src/main/java/com/synth/core/mod0/JavaHelper0.java".to_string(),
                line: None,
                col: None,
                anchor: anchored("class JavaHelper0", 1, "class ".len()),
                min_refs: 2,
                max_refs: None,
            },
            GroundTruthCase::Rename {
                label: "Cross-module rename on formattedTitle".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("formattedTitle", 1, 0),
                new_name: "displayTitle".to_string(),
                min_edits: 2,
            },
            GroundTruthCase::Rename {
                label: "Cross-module rename on Entity0.title".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("title: String", 1, 0),
                new_name: "heading".to_string(),
                min_edits: 5,
            },
        ],
    };
    std::fs::write(
        out_dir.join("ground_truth.json"),
        serde_json::to_string_pretty(&suite)?,
    )?;

    Ok(module_count)
}

/// Convert a byte offset into a 0-based line and UTF-8 byte column.
fn byte_offset_to_line_col(src: &str, byte_offset: usize) -> Option<(u32, u32)> {
    if byte_offset > src.len() || !src.is_char_boundary(byte_offset) {
        return None;
    }
    let before = &src[..byte_offset];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = before.rfind('\n').map(|i| i + 1).unwrap_or(0);
    Some((line, (byte_offset - line_start) as u32))
}

/// Resolve an anchor to a 0-based (line, UTF-8 byte column) position.
fn anchor_position(src: &str, anchor: &GroundTruthAnchor) -> Option<(u32, u32)> {
    if anchor.text.is_empty() || anchor.occurrence == 0 || anchor.offset > anchor.text.len() {
        return None;
    }
    let mut search_from = 0usize;
    let mut match_start = None;
    for _ in 0..anchor.occurrence {
        let rel = src[search_from..].find(&anchor.text)?;
        let abs = search_from + rel;
        match_start = Some(abs);
        search_from = abs + anchor.text.len();
    }
    byte_offset_to_line_col(src, match_start? + anchor.offset)
}

fn case_position(
    root: &Path,
    file: &str,
    line: Option<u32>,
    col: Option<u32>,
    anchor: Option<&GroundTruthAnchor>,
) -> Result<(u32, u32), String> {
    if let Some(anchor) = anchor {
        let src = std::fs::read_to_string(root.join(file))
            .map_err(|e| format!("cannot read {file}: {e}"))?;
        return anchor_position(&src, anchor).ok_or_else(|| {
            format!(
                "anchor {:?} occurrence {} offset {} not found in {file}",
                anchor.text, anchor.occurrence, anchor.offset
            )
        });
    }
    match (line, col) {
        (Some(line), Some(col)) => Ok((line, col)),
        _ => Err(format!("neither anchor nor line/col provided for {file}")),
    }
}

fn binary_member_declares_param(
    cls: &knav_binary::BinaryClass,
    member_name: Option<&str>,
    param: &str,
) -> bool {
    match member_name {
        Some(name) => cls
            .members
            .iter()
            .filter(|m| &*m.name == name)
            .any(|m| m.param_names().iter().any(|n| &**n == param)),
        None => cls
            .ctor_params
            .iter()
            .any(|ps| ps.iter().any(|p| p.name == param)),
    }
}

fn target_declares_param(idx: &WorkspaceIndex, target: &ResolvedTarget, param: &str) -> bool {
    match target {
        ResolvedTarget::NamedParam { param_name, .. } => param_name == param,
        ResolvedTarget::WorkspaceDecl(did) => &*idx.decl(*did).name == param,
        ResolvedTarget::BinarySymbol { fqn, member_name, ..} => idx
            .binary
            .lookup_fqn(fqn)
            .map_or(false, |cls| {
                binary_member_declares_param(cls, member_name.as_deref(), param)
            }),
        _ => false,
    }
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
                anchor,
                expected_target_substring,
                expected_param,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let (line, col) = match case_position(root, file, *line, *col, anchor.as_ref()) {
                    Ok(pos) => pos,
                    Err(e) => {
                        failures.push(format!("[FAIL] {label}: {e}"));
                        continue;
                    }
                };
                match resolve_at(&idx, fid, line, col) {
                    Some(target) => {
                        // Check the parameter before `desc` consumes the target.
                        let param_ok = expected_param
                            .as_deref()
                            .map_or(true, |p| target_declares_param(&idx, &target, p));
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
                            ResolvedTarget::FileFacade { file } => {
                                let fqn = knav_index::file_facade_fqn(idx.file(file))
                                    .unwrap_or_else(|| "facade".to_string());
                                format!("facade:{fqn}")
                            }
                            ResolvedTarget::BinarySymbol { ref fqn, member_name: ref m ,
                ..} => match m {
                                Some(m) => format!("{fqn}.{m}"),
                                None => fqn.clone(),
                            },
                        };
                        if desc.contains(expected_target_substring) && param_ok {
                            passed += 1;
                        } else {
                            failures.push(format!(
                                "[FAIL] {label}: expected `{expected_target_substring}`{param_note}, got `{desc}`",
                                param_note = expected_param
                                    .as_deref()
                                    .map(|p| format!(" declaring parameter `{p}`"))
                                    .unwrap_or_default()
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
                anchor,
                min_refs,
                max_refs,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let (line, col) = match case_position(root, file, *line, *col, anchor.as_ref()) {
                    Ok(pos) => pos,
                    Err(e) => {
                        failures.push(format!("[FAIL] {label}: {e}"));
                        continue;
                    }
                };
                let refs = find_references(&idx, fid, line, col, false);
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
                anchor,
                expected_impl_name,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let (line, col) = match case_position(root, file, *line, *col, anchor.as_ref()) {
                    Ok(pos) => pos,
                    Err(e) => {
                        failures.push(format!("[FAIL] {label}: {e}"));
                        continue;
                    }
                };
                let impls = find_implementations(&idx, fid, line, col);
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
                anchor,
                new_name,
                min_edits,
            } => {
                let fpath = root.join(file);
                let Some(fid) = idx.file_id_for_path(&fpath) else {
                    failures.push(format!("[FAIL] {label}: file not indexed: {file}"));
                    continue;
                };
                let (line, col) = match case_position(root, file, *line, *col, anchor.as_ref()) {
                    Ok(pos) => pos,
                    Err(e) => {
                        failures.push(format!("[FAIL] {label}: {e}"));
                        continue;
                    }
                };
                match plan_rename(&idx, fid, line, col, new_name) {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// The binary named-arg ground truth must pin the parameter, not just the containing
    /// function: `desc.contains("substring")` is true for both.
    #[test]
    fn binary_named_arg_pins_the_parameter() {
        let member = knav_binary::BinaryMember::new(
            "substring",
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            vec!["Int".into(), "Int".into()],
            vec!["startIndex".into(), "endIndex".into()],
            &[],
            "String",
        );
        let cls = knav_binary::BinaryClass {
            fqn: "kotlin.text.substring".into(),
            simple_name: "substring".into(),
            package: "kotlin.text".into(),
            kind: knav_binary::BinaryClassKind::Class,
            super_fqn: None,
            interfaces: vec![],
            members: vec![member],
            ctor_params: vec![],
            type_params: vec![],
            typealiases: vec![],
            value_class_underlying: None,
            jar_id: 0,
            is_deprecated: false,
        };
        assert!(binary_member_declares_param(&cls, Some("substring"), "startIndex"));
        assert!(binary_member_declares_param(&cls, Some("substring"), "endIndex"));
        assert!(!binary_member_declares_param(&cls, Some("substring"), "nope"));
        // Resolving the function itself (no member) does not declare the parameter.
        assert!(!binary_member_declares_param(&cls, None, "startIndex"));
    }

    #[test]
    fn gen_synth_refuses_to_delete_a_foreign_non_empty_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let sentinel = sub.join("sentinel.txt");
        std::fs::write(&sentinel, "keep").unwrap();
        let err = generate_synthetic_monorepo(dir.path(), 6, 0).unwrap_err();
        assert!(err.to_string().contains("refusing to delete"), "{err}");
        assert!(sentinel.exists(), "foreign data must never be deleted");
        // Our own previous output (marker files present) is still replaced.
        generate_synthetic_monorepo(dir.path(), 6, 0).unwrap_err();
        std::fs::write(dir.path().join("ground_truth.json"), "{}").unwrap();
        std::fs::write(dir.path().join("settings.gradle.kts"), "").unwrap();
        assert_eq!(generate_synthetic_monorepo(dir.path(), 6, 0).unwrap(), 6);
    }

    #[test]
    fn generated_module_count_reports_the_clamped_total() {
        let dir = tempfile::tempdir().unwrap();
        // Requesting 2 modules is clamped to the minimum of 6: the caller must be told 6.
        assert_eq!(generate_synthetic_monorepo(dir.path(), 2, 0).unwrap(), 6);
    }

    /// #182: the scale fixture must exercise the `named_args` bucket, otherwise the bench
    /// silently drops it from the KNAV Score and a named-argument regression is invisible.
    #[test]
    fn generated_fixture_emits_named_arguments() {
        let dir = tempfile::tempdir().unwrap();
        generate_synthetic_monorepo(dir.path(), 6, 0).unwrap();
        let idx = WorkspaceIndex::build(
            dir.path(),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: false,
            },
        )
        .unwrap();
        let named: Vec<_> = idx
            .files
            .iter()
            .flat_map(|f| f.summary.occurrences.iter())
            .filter(|o| o.kind == knav_syntax::OccKind::NamedArg)
            .collect();
        assert!(
            !named.is_empty(),
            "generated fixture has no NamedArg occurrences (#182)"
        );
        for expected in ["id", "title", "score", "entity", "item"] {
            assert!(
                named.iter().any(|o| &*o.name == expected),
                "generated fixture is missing a NamedArg `{expected} =` call site: {:?}",
                named.iter().map(|o| &*o.name).collect::<Vec<_>>()
            );
        }
    }
}

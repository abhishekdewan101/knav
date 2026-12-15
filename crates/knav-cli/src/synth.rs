use anyhow::{bail, Result};
use knav_index::{BuildOptions, DeclId, WorkspaceIndex};
use knav_resolve::{
    find_implementations, find_references, plan_rename, resolve_at, RenameEdit, ResolvedTarget,
};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroundTruthSuite {
    pub cases: Vec<GroundTruthCase>,
}

/// Anchor-based ground-truth position. `text` is searched literally in the file;
/// `occurrence` is 1-based, and `offset` is a byte offset into the matched text.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(tag = "kind", deny_unknown_fields)]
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
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_edits: Option<usize>,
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

// I4 negative control: referenced but never declared or imported, so Strict resolution
// must leave it unresolved. It is deliberately absent from `ground_truth.json`.
val negativeControl{i} = missingNegativeControlHelper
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
        /* ✓ café 日本語 */ val items = repo.fetchItems()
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
    val negativeControl = missingNegativeControlHelper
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
    /* ✓ café 日本語 */ val name = entity.title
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

    // Emit ground-truth regression assertions for the generated repo.
    //
    // Exact upper bounds are derived from the fixture layout, not recorded by running the
    // resolver: every feature whose `core_idx` is 0 imports and uses core module 0's
    // declarations, and every extra file in such a feature uses `entity.title` once. A
    // resolver that leaked references from `Entity1.title` (or another entity) into
    // `Entity0.title` would exceed these bounds instead of silently passing.
    let core0_features = (0..feature_count).filter(|i| i % core_count == 0).count();
    let entity_title_refs = 5 + core0_features * (1 + extra_files_per_module);
    let entity_title_edits = 6 + core0_features * (1 + extra_files_per_module);
    let formatted_title_refs = 2 * core0_features;
    let formatted_title_edits = 1 + 2 * core0_features;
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
                expected_target_substring: "makeEntity0.id".to_string(),
                expected_param: Some("makeEntity0.id".to_string()),
            },
            GroundTruthCase::Definition {
                label: "NamedArg on workspace constructor property".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("EntityHost0(entity =", 1, "EntityHost0(".len()),
                expected_target_substring: "EntityHost0.entity".to_string(),
                expected_param: Some("EntityHost0.entity".to_string()),
            },
            GroundTruthCase::Definition {
                label: "NamedArg on member extension parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("host.withScore(score =", 1, "host.withScore(".len()),
                expected_target_substring: "withScore.score".to_string(),
                expected_param: Some("withScore.score".to_string()),
            },
            GroundTruthCase::Definition {
                label: "NamedArg on operator fun invoke parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("factory(id =", 1, "factory(".len()),
                expected_target_substring: "invoke.id".to_string(),
                expected_param: Some("invoke.id".to_string()),
            },
            GroundTruthCase::Definition {
                label: "NamedArg on sealed data class constructor property".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("Feat0UiState.Ready(item =", 1, "Feat0UiState.Ready(".len()),
                expected_target_substring: "Ready.item".to_string(),
                expected_param: Some("Ready.item".to_string()),
            },
            GroundTruthCase::Definition {
                label: "NamedArg on binary stdlib member parameter".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("heading.substring(startIndex =", 1, "heading.substring(".len()),
                expected_target_substring: "substring".to_string(),
                // `substring` also matches the function itself: pin the exact parameter
                // and the callee it belongs to.
                expected_param: Some("substring.startIndex".to_string()),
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
                max_refs: Some(entity_title_refs),
            },
            GroundTruthCase::References {
                label: "Cross-module extension references on formattedTitle".to_string(),
                file: "feature/feat0/src/main/kotlin/com/synth/feature/feat0/Feature0Screen.kt"
                    .to_string(),
                line: None,
                col: None,
                anchor: anchored("first.formattedTitle", 1, "first.".len()),
                min_refs: 2,
                max_refs: Some(formatted_title_refs),
            },
            GroundTruthCase::References {
                label: "Java helper class references".to_string(),
                file: "core/mod0/src/main/java/com/synth/core/mod0/JavaHelper0.java".to_string(),
                line: None,
                col: None,
                anchor: anchored("class JavaHelper0", 1, "class ".len()),
                min_refs: 2,
                max_refs: Some(formatted_title_refs),
            },
            GroundTruthCase::Rename {
                label: "Cross-module rename on formattedTitle".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("formattedTitle", 1, 0),
                new_name: "displayTitle".to_string(),
                min_edits: 2,
                max_edits: Some(formatted_title_edits),
            },
            GroundTruthCase::Rename {
                label: "Cross-module rename on Entity0.title".to_string(),
                file: "core/mod0/src/main/kotlin/com/synth/core/mod0/Model0.kt".to_string(),
                line: None,
                col: None,
                anchor: anchored("title: String", 1, 0),
                new_name: "heading".to_string(),
                min_edits: 5,
                max_edits: Some(entity_title_edits),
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

fn target_declares_param(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    expected: &str,
    at_named_arg: bool,
) -> bool {
    // `expected` is either `param` or `owner.param`. The owner pins the callee so resolving
    // the function itself can never satisfy a named-argument assertion.
    let (owner, param) = match expected.rsplit_once('.') {
        Some((owner, param)) => (Some(owner), param),
        None => (None, expected),
    };
    match target {
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            let callee = idx.decl(*decl);
            param_name == param
                && owner
                    .map_or(true, |o| callee.name.contains(o) || callee.fqn.contains(o))
        }
        ResolvedTarget::WorkspaceDecl(did) => {
            let decl = idx.decl(*did);
            if &*decl.name != param {
                return false;
            }
            owner.map_or(true, |o| {
                decl.fqn.contains(o)
                    || decl.parent_idx.map_or(false, |pidx| {
                        idx.decl(DeclId {
                            file: did.file,
                            idx: pidx,
                        })
                        .fqn
                        .contains(o)
                    })
            })
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            ..
        } => {
            // A cursor on the function resolves to the same BinarySymbol as a cursor on
            // one of its named arguments: require the cursor to actually be a NamedArg.
            at_named_arg
                && owner.map_or(true, |o| {
                    member_name.as_deref().map_or(false, |m| m.contains(o))
                        || fqn.contains(o)
                })
                && idx.binary.lookup_fqn(fqn).map_or(false, |cls| {
                    binary_member_declares_param(cls, member_name.as_deref(), param)
                })
        }
        _ => false,
    }
}

fn occurrence_at(
    idx: &WorkspaceIndex,
    fid: knav_index::FileId,
    line: u32,
    col: u32,
) -> Option<&knav_syntax::IdentOccurrence> {
    idx.file(fid)
        .summary
        .occurrences
        .iter()
        .find(|o| o.span.start_line == line && o.span.start_col == col)
}

/// Java call sites name the JVM accessor, not the Kotlin property.
fn java_accessor_matches(new_text: &str, new_name: &str) -> bool {
    let mut chars = new_name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let capitalized = format!("{}{}", first.to_uppercase(), chars.as_str());
    new_text == format!("get{capitalized}")
        || new_text == format!("is{capitalized}")
        || new_text == format!("set{capitalized}")
}

/// Every rename edit must actually change the text and spell the requested new name
/// (or the Java accessor derived from it). A no-op rename is a failure, not a pass.
fn rename_edit_text_ok(edit: &RenameEdit, new_name: &str) -> bool {
    if edit.file_rename.is_some() {
        return edit.new_text == new_name;
    }
    let Ok(src) = std::fs::read_to_string(&edit.path) else {
        return false;
    };
    let Some(old) = src.get(edit.span.start_byte as usize..edit.span.end_byte as usize) else {
        return false;
    };
    old != edit.new_text
        && (edit.new_text == new_name || java_accessor_matches(&edit.new_text, new_name))
}

pub fn verify_ground_truth(
    root: &Path,
    suite_path: &Path,
    index_binaries: bool,
) -> Result<(usize, usize)> {
    let raw = std::fs::read_to_string(suite_path)?;
    let suite: GroundTruthSuite = serde_json::from_str(&raw)?;
    if suite.cases.is_empty() {
        bail!(
            "ground-truth suite `{}` has no cases: an empty suite verifies nothing",
            suite_path.display()
        );
    }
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
                        let at_named_arg = occurrence_at(&idx, fid, line, col)
                            .map_or(false, |o| o.kind == knav_syntax::OccKind::NamedArg);
                        let param_ok = expected_param.as_deref().map_or(true, |p| {
                            target_declares_param(&idx, &target, p, at_named_arg)
                        });
                        let desc = match target {
                            ResolvedTarget::WorkspaceDecl(did) => idx.decl(did).fqn.clone(),
                            ResolvedTarget::LocalVar { name, .. } => format!("local:{name}"),
                            ResolvedTarget::TypeParam { name, .. } => {
                                format!("typeparam:{name}")
                            }
                            ResolvedTarget::NamedParam { decl, param_name, .. } => {
                                format!("param:{}.{param_name}", idx.decl(decl).fqn)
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
                max_edits,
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
                if occurrence_at(&idx, fid, line, col)
                    .map_or(false, |o| &*o.name == new_name.as_str())
                {
                    failures.push(format!(
                        "[FAIL] {label}: new_name `{new_name}` is unchanged from the old name"
                    ));
                    continue;
                }
                match plan_rename(&idx, fid, line, col, new_name) {
                    Ok(edits)
                        if edits.len() >= *min_edits
                            && max_edits.map_or(true, |m| edits.len() <= m)
                            && edits.iter().all(|e| rename_edit_text_ok(e, new_name)) =>
                    {
                        passed += 1
                    }
                    Ok(edits) => failures.push(format!(
                        "[FAIL] {label}: got {} edits (expected >= {min_edits}, max {max_edits:?}); texts {:?}",
                        edits.len(),
                        edits.iter().map(|e| e.new_text.as_str()).collect::<Vec<_>>()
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
            type_param_decls: Vec::new(),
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

    /// #437: a typo like `max_ref` must be an error, not a silently dropped check.
    #[test]
    fn suite_json_rejects_unknown_fields() {
        let err = serde_json::from_str::<GroundTruthSuite>(
            r#"{"cases":[{"kind":"References","label":"x","file":"A.kt","min_refs":1,"max_ref":3}]}"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
        let err = serde_json::from_str::<GroundTruthSuite>(r#"{"cases":[],"typo":1}"#).unwrap_err();
        assert!(err.to_string().contains("unknown field"), "{err}");
    }

    /// #437: an empty suite used to print PASSED (0/0) and exit 0.
    #[test]
    fn empty_suite_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let suite = dir.path().join("ground_truth.json");
        std::fs::write(&suite, r#"{"cases":[]}"#).unwrap();
        let err = verify_ground_truth(dir.path(), &suite, false).unwrap_err();
        assert!(err.to_string().contains("no cases"), "{err}");
    }

    fn tiny_rename_workspace(dir: &Path, new_name: &str, max_edits: Option<usize>) -> std::path::PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("Foo.kt"),
            "package tiny\n\nclass Foo {\n    val bar: Int = 1\n    fun use(): Int = bar\n}\n",
        )
        .unwrap();
        let suite = dir.join("ground_truth.json");
        let max = max_edits.map_or(String::new(), |m| format!(r#","max_edits":{m}"#));
        std::fs::write(
            &suite,
            format!(
                r#"{{"cases":[{{"kind":"Rename","label":"rename","file":"src/Foo.kt","anchor":{{"text":"bar: Int","offset":0}},"new_name":"{new_name}","min_edits":1{max}}}]}}"#
            ),
        )
        .unwrap();
        suite
    }

    /// #437: a Rename case with `new_name == old_name` used to report PASSED.
    #[test]
    fn no_op_rename_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let suite = tiny_rename_workspace(dir.path(), "bar", None);
        let err = verify_ground_truth(dir.path(), &suite, false).unwrap_err();
        assert!(err.to_string().contains("unchanged"), "{err}");
    }

    /// #437: an over-rename must fail the upper bound.
    #[test]
    fn rename_max_edits_is_enforced() {
        let dir = tempfile::tempdir().unwrap();
        let suite = tiny_rename_workspace(dir.path(), "baz", Some(0));
        let err = verify_ground_truth(dir.path(), &suite, false).unwrap_err();
        assert!(err.to_string().contains("max Some(0)"), "{err}");
    }

    /// #437: edit contents are checked, so a no-op or wrong replacement is a failure.
    #[test]
    fn rename_edit_text_must_change_to_the_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Foo.kt");
        std::fs::write(&path, "hello world").unwrap();
        let edit = |new_text: &str| RenameEdit {
            path: path.clone(),
            span: knav_syntax::TextSpan {
                start_byte: 0,
                end_byte: 5,
                start_line: 0,
                start_col: 0,
                end_line: 0,
                end_col: 5,
            },
            new_text: new_text.to_string(),
            file_rename: None,
        };
        assert!(!rename_edit_text_ok(&edit("hello"), "hello"));
        assert!(!rename_edit_text_ok(&edit("wrong"), "greeting"));
        assert!(rename_edit_text_ok(&edit("greeting"), "greeting"));
        assert!(rename_edit_text_ok(&edit("getGreeting"), "greeting"));
    }

    /// #437: every generated References/Rename case must carry an upper bound.
    #[test]
    fn generated_suite_has_two_sided_bounds() {
        let dir = tempfile::tempdir().unwrap();
        generate_synthetic_monorepo(dir.path(), 6, 0).unwrap();
        let raw = std::fs::read_to_string(dir.path().join("ground_truth.json")).unwrap();
        let suite: GroundTruthSuite = serde_json::from_str(&raw).unwrap();
        for case in &suite.cases {
            match case {
                GroundTruthCase::References { label, max_refs, .. } => {
                    assert!(max_refs.is_some(), "References `{label}` has no max_refs")
                }
                GroundTruthCase::Rename { label, max_edits, .. } => {
                    assert!(max_edits.is_some(), "Rename `{label}` has no max_edits")
                }
                _ => {}
            }
        }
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

    /// #493: the scale fixture must exercise the non-ASCII (I5) and unresolved (I4)
    /// oracles. Without them both invariants pass vacuously at 0/0 on synth250.
    #[test]
    fn generated_fixture_exercises_non_ascii_and_negative_controls() {
        let dir = tempfile::tempdir().unwrap();
        generate_synthetic_monorepo(dir.path(), 8, 2).unwrap();
        let idx = WorkspaceIndex::build(
            dir.path(),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: false,
            },
        )
        .unwrap();

        let non_ascii: Vec<_> = idx
            .files
            .iter()
            .filter(|f| !f.is_external && f.summary.has_non_ascii)
            .collect();
        assert!(
            non_ascii.len() >= 5,
            "expected >= 5 generated non-ASCII files (I5 oracle), got {} (#493)",
            non_ascii.len()
        );

        // I5 only measures a difference when the non-ASCII text PRECEDES an occurrence on
        // the same line: then its UTF-8 byte column differs from its UTF-16 column.
        let mut preceded = 0usize;
        for f in &non_ascii {
            let Ok(src) = std::fs::read_to_string(&f.path) else {
                continue;
            };
            for occ in &f.summary.occurrences {
                let Some(line) = src.lines().nth(occ.span.start_line as usize) else {
                    continue;
                };
                let end = (occ.span.start_col as usize).min(line.len());
                if !line[..end].is_ascii() {
                    preceded += 1;
                }
            }
        }
        assert!(
            preceded > 0,
            "non-ASCII text never precedes an occurrence on the same line: \
             UTF-16 vs UTF-8 column math would never differ (#493)"
        );

        // I4 needs occurrences that stay unresolved in Strict mode, but they must not be
        // part of the scored ground truth (no `ground_truth.json` case references them).
        let mut unresolved = 0usize;
        for f in idx.files.iter().filter(|f| !f.is_external) {
            for occ in &f.summary.occurrences {
                if occ.name.contains("NegativeControl")
                    && knav_resolve::resolve_occurrence_with_mode(
                        &idx,
                        f.id,
                        occ,
                        knav_resolve::ResolveMode::Strict,
                    )
                    .is_none()
                {
                    unresolved += 1;
                }
            }
        }
        assert!(
            unresolved > 0,
            "generated fixture has no controlled unresolved negative-control identifier \
             (I4 oracle) (#493)"
        );
    }

    /// #493: Every checked-in ground-truth suite (NowInAndroid + representative corpus repos)
    /// must parse cleanly, use text anchors instead of fragile line/col offsets, carry
    /// two-sided bounds on every References/Rename case, and cover all 4 LSP query kinds.
    #[test]
    fn checked_in_ground_truth_suites_are_anchored_and_two_sided() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let suites: &[(&str, usize)] = &[
            ("benchmarks/nowinandroid_ground_truth.json", 30),
            ("benchmarks/corpus/circuit_ground_truth.json", 10),
            ("benchmarks/corpus/okhttp_ground_truth.json", 10),
            ("benchmarks/corpus/metro_ground_truth.json", 10),
            ("benchmarks/corpus/duckduckgo_ground_truth.json", 10),
        ];

        for &(rel_path, min_cases) in suites {
            let path = root.join(rel_path);
            let raw = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
            let suite: GroundTruthSuite = serde_json::from_str(&raw)
                .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()));

            assert!(
                suite.cases.len() >= min_cases,
                "{rel_path}: expected >= {min_cases} cases, got {}",
                suite.cases.len()
            );

            let (mut defs, mut impls, mut refs, mut renames) = (0usize, 0usize, 0usize, 0usize);
            for case in &suite.cases {
                let (label, line, col, anchor) = match case {
                    GroundTruthCase::Definition {
                        label,
                        line,
                        col,
                        anchor,
                        ..
                    } => {
                        defs += 1;
                        (label, *line, *col, anchor)
                    }
                    GroundTruthCase::Implementation {
                        label,
                        line,
                        col,
                        anchor,
                        ..
                    } => {
                        impls += 1;
                        (label, *line, *col, anchor)
                    }
                    GroundTruthCase::References {
                        label,
                        line,
                        col,
                        anchor,
                        min_refs,
                        max_refs,
                        ..
                    } => {
                        refs += 1;
                        assert!(
                            *min_refs > 0,
                            "{rel_path} [{label}]: min_refs must be > 0"
                        );
                        let max = max_refs.unwrap_or_else(|| {
                            panic!("{rel_path} [{label}]: References case must set two-sided max_refs")
                        });
                        assert!(
                            max >= *min_refs,
                            "{rel_path} [{label}]: max_refs ({max}) < min_refs ({min_refs})"
                        );
                        (label, *line, *col, anchor)
                    }
                    GroundTruthCase::Rename {
                        label,
                        line,
                        col,
                        anchor,
                        min_edits,
                        max_edits,
                        ..
                    } => {
                        renames += 1;
                        assert!(
                            *min_edits > 0,
                            "{rel_path} [{label}]: min_edits must be > 0"
                        );
                        let max = max_edits.unwrap_or_else(|| {
                            panic!("{rel_path} [{label}]: Rename case must set two-sided max_edits")
                        });
                        assert!(
                            max >= *min_edits,
                            "{rel_path} [{label}]: max_edits ({max}) < min_edits ({min_edits})"
                        );
                        (label, *line, *col, anchor)
                    }
                };
                assert!(
                    anchor.is_some() && line.is_none() && col.is_none(),
                    "{rel_path} [{label}]: checked-in ground truth must use `anchor` without `line`/`col`"
                );
            }

            assert!(defs > 0, "{rel_path}: missing Definition cases");
            assert!(impls > 0, "{rel_path}: missing Implementation cases");
            assert!(refs > 0, "{rel_path}: missing References cases");
            assert!(renames > 0, "{rel_path}: missing Rename cases");
        }
    }
}

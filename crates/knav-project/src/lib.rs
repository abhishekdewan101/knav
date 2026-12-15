pub mod bazel_static;
pub mod gradle_static;
pub mod json_model;
pub mod model_cache;
pub mod sdk;

use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Unique identifier for a module within a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ModuleId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceSetKind {
    Main,
    Test,
    AndroidTest,
    TestFixtures,
    /// Gradle build script (`.gradle.kts`, `settings.gradle.kts`, precompiled script plugins).
    BuildScript,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSet {
    pub name: String,
    pub kind: SourceSetKind,
    pub source_dirs: Vec<PathBuf>,
    pub generated_dirs: Vec<PathBuf>,
    pub resource_dirs: Vec<PathBuf>,
    /// This source set's `AndroidManifest.xml`, when one exists. Manifests are project inputs
    /// in their own right: a variant can have a manifest without owning a `res/` directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<PathBuf>,
    /// Direct `dependsOn` parents in Kotlin's source-set hierarchy (`androidMain` ->
    /// `jvmCommonMain` -> `commonMain`). Empty for non-KMP sets. `serde(default)` keeps
    /// older `.knav/project.json` models readable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// Minimum number of `dependsOn` hops from `from` to `to` inside one module's KMP
/// source-set hierarchy. `Some(0)` for the same set, `None` when `to` is not an ancestor
/// of `from` (unrelated platform siblings, or a descendant direction).
pub fn source_set_distance(source_sets: &[SourceSet], from: &str, to: &str) -> Option<usize> {
    if from == to {
        return Some(0);
    }
    let by_name: FxHashMap<&str, &SourceSet> =
        source_sets.iter().map(|s| (s.name.as_str(), s)).collect();
    let mut seen: FxHashSet<&str> = FxHashSet::default();
    let mut frontier: Vec<(&str, usize)> = vec![(from, 0)];
    seen.insert(from);
    while !frontier.is_empty() {
        let mut next: Vec<(&str, usize)> = Vec::new();
        for (name, dist) in frontier {
            let Some(set) = by_name.get(name) else {
                continue;
            };
            for parent in &set.depends_on {
                let parent = parent.as_str();
                if parent == to {
                    return Some(dist + 1);
                }
                if seen.insert(parent) {
                    next.push((parent, dist + 1));
                }
            }
        }
        frontier = next;
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleDep {
    pub target: ModuleId,
    pub is_api: bool,
    pub is_test: bool,
}

/// A Gradle build script (`.kts`) admitted to the workspace index outside a regular
/// Kotlin/Java source root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildScript {
    pub path: PathBuf,
    /// Owning module (deepest containing module, or the root project).
    pub module_id: ModuleId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub coordinates: Option<String>,
    pub jar_path: PathBuf,
    pub sources_jar: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CatalogEntryKind {
    Version,
    Library,
    Bundle,
    Plugin,
}

/// One addressable version-catalog accessor (`libs.plugins.android.application`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionCatalogEntry {
    /// Accessor segments after the catalog root, e.g. `["plugins", "android", "application"]`.
    pub path: Vec<String>,
    pub kind: CatalogEntryKind,
    /// Byte span of the alias key inside the TOML catalog.
    pub span: TextSpan,
    /// `group:artifact:version` for libraries, plugin id for plugins, version for versions.
    pub value: Option<String>,
}

/// Parsed `gradle/libs.versions.toml` accessor tree, persisted in [`WorkspaceModel`] so
/// `libs.*` navigation and completion work without re-reading the catalog.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionCatalogModel {
    /// Root accessor name (`libs` for `gradle/libs.versions.toml`).
    pub name: String,
    pub toml_path: PathBuf,
    pub entries: Vec<VersionCatalogEntry>,
}

/// Byte span inside a file (mirrors `knav_syntax::TextSpan` without a project->syntax dep).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextSpan {
    pub start_byte: u32,
    pub end_byte: u32,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModuleInfo {
    pub id: ModuleId,
    /// Gradle path such as `:app` or `:core:data`.
    pub gradle_path: String,
    /// Normalized accessor key such as `core.data` for `projects.core.data`.
    pub accessor_key: String,
    pub dir: PathBuf,
    pub namespace: Option<String>,
    pub is_android: bool,
    pub source_sets: Vec<SourceSet>,
    pub deps: Vec<ModuleDep>,
    pub libraries: Vec<LibraryEntry>,
    /// `resValue(...)` declarations from build scripts (kind, name, line).
    #[serde(default)]
    pub res_values: Vec<ResValue>,
    /// `buildConfigField(...)` fields synthesized into `BuildConfig`, with their declared types.
    #[serde(default)]
    pub build_config_fields: Vec<BuildConfigField>,
    /// `buildFeatures { viewBinding = true }` enables `*Binding` synthesis.
    #[serde(default)]
    pub view_binding: bool,
    /// Package of the Compose Multiplatform generated `Res` class
    /// (`compose.resources.packageOfResClass`, or `<group>.<module>.generated.resources`).
    #[serde(default)]
    pub compose_resources_package: Option<String>,
    /// `composeResources` directories discovered under this module's source sets.
    #[serde(default)]
    pub compose_resources_dirs: Vec<PathBuf>,
}

/// Fields AGP always generates on every Android module's `BuildConfig`, even when the module
/// declares no custom `buildConfigField(...)` entries. `(name, Kotlin type)`.
pub const AGP_BUILTIN_BUILD_CONFIG_FIELDS: &[(&str, &str)] = &[
    ("DEBUG", "Boolean"),
    ("APPLICATION_ID", "String"),
    ("BUILD_TYPE", "String"),
    ("FLAVOR", "String"),
    ("VERSION_CODE", "Int"),
    ("VERSION_NAME", "String"),
];

/// A `buildConfigField(...)` declaration: the field name plus its declared AGP/Kotlin type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BuildConfigField {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<String>,
}

impl BuildConfigField {
    pub fn typed(name: impl Into<String>, ty: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ty: Some(ty.into()),
        }
    }

    pub fn untyped(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ty: None,
        }
    }
}

impl<'de> Deserialize<'de> for BuildConfigField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Repr {
            Name(String),
            Full {
                name: String,
                #[serde(default)]
                ty: Option<String>,
            },
        }
        Ok(match Repr::deserialize(deserializer)? {
            Repr::Name(name) => Self { name, ty: None },
            Repr::Full { name, ty } => Self { name, ty },
        })
    }
}

/// Normalize an AGP/Groovy/Kotlin declared `BuildConfig` type to a Kotlin type name.
pub fn normalize_build_config_type(ty: Option<&str>) -> String {
    let ty = ty.unwrap_or("String").trim().trim_matches(['\'', '"']);
    match ty {
        "int" | "Int" | "Integer" | "java.lang.Integer" => "Int".to_string(),
        "boolean" | "Boolean" | "java.lang.Boolean" => "Boolean".to_string(),
        "long" | "Long" | "java.lang.Long" => "Long".to_string(),
        "float" | "Float" | "java.lang.Float" => "Float".to_string(),
        "double" | "Double" | "java.lang.Double" => "Double".to_string(),
        "char" | "Char" | "Character" | "java.lang.Character" => "Char".to_string(),
        "String" | "string" | "java.lang.String" => "String".to_string(),
        "" => "String".to_string(),
        other => other.to_string(),
    }
}

impl ModuleInfo {
    /// Minimum `dependsOn` hops between two KMP source sets in this module (see
    /// [`source_set_distance`]).
    pub fn source_set_distance(&self, from: &str, to: &str) -> Option<usize> {
        source_set_distance(&self.source_sets, from, to)
    }

    /// Members of the synthesized `BuildConfig` class: AGP built-ins first, then custom fields.
    /// A custom field that shadows a built-in keeps the built-in's type and is not duplicated.
    pub fn build_config_members(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = AGP_BUILTIN_BUILD_CONFIG_FIELDS
            .iter()
            .map(|&(name, ty)| (name.to_string(), ty.to_string()))
            .collect();
        let mut custom: Vec<&BuildConfigField> = self.build_config_fields.iter().collect();
        custom.sort_by(|a, b| a.name.cmp(&b.name).then(a.ty.cmp(&b.ty)));
        for field in custom {
            if out.iter().any(|(name, _)| name == &field.name) {
                continue;
            }
            out.push((
                field.name.clone(),
                normalize_build_config_type(field.ty.as_deref()),
            ));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResValue {
    pub kind: String,
    pub name: String,
    pub line: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ModelTier {
    /// Loaded from exported `.knav/project.json` or `.kotlin-analyzer/project.json`.
    GradleJson,
    /// Instant static discovery from `settings.gradle(.kts)`, `build.gradle(.kts)`, `libs.versions.toml`, and local caches.
    StaticZeroGradle,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkspaceModel {
    pub root: PathBuf,
    pub tier: ModelTier,
    pub modules: Vec<ModuleInfo>,
    pub android_jar: Option<PathBuf>,
    pub android_sources_dir: Option<PathBuf>,
    pub jdk_home: Option<PathBuf>,
    /// Global library pool deduplicated by path (Android SDK + resolved/cached JARs/AARs).
    pub global_libraries: Vec<LibraryEntry>,
    /// Map from Gradle path (e.g. `:core:data`) -> ModuleId
    #[serde(skip)]
    pub path_to_id: FxHashMap<String, ModuleId>,
    /// Precomputed transitive visible modules for each module (including self).
    #[serde(skip)]
    pub visible_modules: Vec<Vec<ModuleId>>,
    /// Precomputed per-module visibility rank (`rank[from][target] = 0 for self, 1.. for deps`).
    #[serde(skip)]
    pub module_ranks: Vec<FxHashMap<ModuleId, u32>>,
    /// Reverse dependencies: for module M, which modules depend on M (directly or transitively).
    #[serde(skip)]
    pub reverse_dependents: Vec<Vec<ModuleId>>,
    /// Transitive reverse dependency closure per module, INCLUDING `is_test` dependency edges
    /// (unlike `reverse_dependents`, which follows only main-source visibility). Used to bound
    /// `findReferences` to modules that can legally name a declaration (#489).
    #[serde(skip)]
    pub all_reverse_dependents: Vec<FxHashSet<ModuleId>>,
    /// Gradle `.kts` build scripts admitted to the workspace index.
    #[serde(default)]
    pub build_scripts: Vec<BuildScript>,
    /// Parsed version-catalog accessor trees (`libs.*`), one per `*.versions.toml`.
    #[serde(default)]
    pub version_catalogs: Vec<VersionCatalogModel>,
    /// Declared Maven coordinates and where each was satisfied (Gradle cache / mavenLocal).
    /// Reported only (`knav stats`, benchmark dependency section): it never changes which
    /// JARs are selected for the binary index. `#[serde(default)]` keeps old models loading.
    #[serde(default)]
    pub artifact_resolution: sdk::ArtifactResolution,
}

/// Diagnostic for a `.knav/project.json` that exists but cannot be loaded: the path and the
/// underlying error are surfaced instead of silently pretending the workspace is static (#455).
fn project_json_fallback_warning(json_path: &Path, err: &anyhow::Error) -> String {
    format!(
        "warning: could not load workspace model {}: {err:#}; falling back to static discovery",
        json_path.display()
    )
}

/// `discover` plus the optional project.json diagnostic, returned instead of printed so the
/// fallback is testable without capturing the process stderr.
fn discover_with_diagnostics(root: &Path) -> Result<(WorkspaceModel, Option<String>)> {
    // Drop any report from an earlier resolution on this thread: only this discovery's
    // artifact availability may be persisted.
    let _ = sdk::take_last_artifact_resolution();
    let mut warning = None;
    let mut model = if let Some(json_path) = json_model::find_model_json(root) {
        match json_model::load_model_json(root, &json_path) {
            Ok(m) => m,
            Err(err) => {
                warning = Some(project_json_fallback_warning(&json_path, &err));
                discover_tier0(root)?
            }
        }
    } else {
        discover_tier0(root)?
    };
    model.artifact_resolution = sdk::take_last_artifact_resolution().unwrap_or_default();
    model.finalize_graphs();
    Ok((model, warning))
}

/// True when the workspace has a Gradle settings file at its root.
fn has_gradle_settings(root: &Path) -> bool {
    root.join("settings.gradle").is_file() || root.join("settings.gradle.kts").is_file()
}

/// Tier-0 routing: Gradle settings -> Bazel root -> the existing Gradle walk fallback.
/// A Bazel workspace is only chosen when no Gradle settings exist, so polyglot checkouts keep
/// their Gradle project model.
fn discover_tier0(root: &Path) -> Result<WorkspaceModel> {
    if has_gradle_settings(root) {
        gradle_static::discover_static(root)
    } else if bazel_static::is_bazel_root(root) {
        bazel_static::discover_bazel(root)
    } else {
        gradle_static::discover_static(root)
    }
}

impl WorkspaceModel {
    /// Load workspace using Tier 1 JSON model if present, otherwise Tier 0 instant static discovery.
    /// Tier-0 precedence is Gradle settings -> Bazel root -> Gradle walk fallback.
    pub fn discover(root: &Path) -> Result<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let stamp = model_cache::stamp_for(&root, 0);
        if let Some(model) = model_cache::load_with_stamp(&root, stamp) {
            return Ok(model);
        }
        let (model, warning) = discover_with_diagnostics(&root)?;
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        model_cache::save_with_stamp(&root, &model, stamp);
        Ok(model)
    }

    /// Force Tier 0 zero-Gradle static discovery (useful for benchmarking and regression tests).
    pub fn discover_static_only(root: &Path) -> Result<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let stamp = model_cache::stamp_for(&root, 1);
        if let Some(model) = model_cache::load_with_stamp(&root, stamp) {
            return Ok(model);
        }
        let _ = sdk::take_last_artifact_resolution();
        let mut model = gradle_static::discover_static(&root)?;
        model.artifact_resolution =
            sdk::take_last_artifact_resolution().unwrap_or_default();
        model.finalize_graphs();
        model_cache::save_with_stamp(&root, &model, stamp);
        Ok(model)
    }

    pub fn finalize_graphs(&mut self) {
        self.path_to_id.clear();
        for m in &self.modules {
            self.path_to_id.insert(m.gradle_path.clone(), m.id);
        }

        let n = self.modules.len();
        let mut visible = vec![Vec::new(); n];
        let mut rev: Vec<FxHashSet<ModuleId>> = vec![FxHashSet::default(); n];

        for i in 0..n {
            let start = ModuleId(i as u32);
            let mut visited = FxHashSet::default();
            let mut order = Vec::new();
            visited.insert(start);
            order.push(start);

            // Direct deps (both implementation and api) + transitive api deps.
            // `is_test` dependencies must NEVER leak into main-source visibility!
            let mut queue = Vec::new();
            for dep in &self.modules[i].deps {
                if dep.is_test {
                    continue;
                }
                if visited.insert(dep.target) {
                    order.push(dep.target);
                    queue.push(dep.target);
                }
            }
            // BFS along transitive deps: follow `is_api` strictly first, and also allow
            // transitive module visibility for symbols used across multi-module Android builds.
            let mut head = 0;
            while head < queue.len() {
                let curr = queue[head];
                head += 1;
                if let Some(cm) = self.modules.get(curr.0 as usize) {
                    for dep in &cm.deps {
                        if dep.is_api && !dep.is_test && visited.insert(dep.target) {
                            order.push(dep.target);
                            queue.push(dep.target);
                        }
                    }
                }
            }

            for &vis_mod in &order {
                if vis_mod != start {
                    rev[vis_mod.0 as usize].insert(start);
                }
            }
            visible[i] = order;
        }

        let mut module_ranks = vec![FxHashMap::default(); n];
        for (i, vis) in visible.iter().enumerate() {
            let map = &mut module_ranks[i];
            for (rank, &m) in vis.iter().enumerate() {
                map.insert(m, rank as u32);
            }
        }

        self.visible_modules = visible;
        self.module_ranks = module_ranks;
        self.reverse_dependents = rev
            .into_iter()
            .map(|s| {
                let mut v: Vec<ModuleId> = s.into_iter().collect();
                v.sort();
                v
            })
            .collect();
        self.all_reverse_dependents = compute_all_reverse_dependents(&self.modules);
    }

    pub fn module(&self, id: ModuleId) -> Option<&ModuleInfo> {
        self.modules.get(id.0 as usize)
    }

    /// Find the deepest module directory containing `path`.
    pub fn module_for_path(&self, path: &Path) -> Option<ModuleId> {
        let mut best: Option<(usize, ModuleId)> = None;
        for m in &self.modules {
            if path.starts_with(&m.dir) {
                let depth = m.dir.as_os_str().len();
                if best.map_or(true, |(best_depth, _)| depth > best_depth) {
                    best = Some((depth, m.id));
                }
            }
        }
        best.map(|(_, id)| id)
    }

    pub fn is_visible(&self, from: ModuleId, target: ModuleId) -> bool {
        if from == target {
            return true;
        }
        self.visible_modules
            .get(from.0 as usize)
            .map_or(false, |v| v.contains(&target))
    }

    /// O(1) visibility rank of `target` from `from` (0 = self, 1.. = direct/transitive api deps, u32::MAX = other).
    pub fn module_rank(&self, from: ModuleId, target: ModuleId) -> u32 {
        if from == target {
            return 0;
        }
        self.module_ranks
            .get(from.0 as usize)
            .and_then(|m| m.get(&target).copied())
            .unwrap_or(u32::MAX)
    }

    /// Returns modules ordered by proximity from `from` (self -> direct/api deps -> remaining modules).
    pub fn module_search_order(&self, from: ModuleId) -> Vec<ModuleId> {
        let mut seen = FxHashSet::default();
        let mut out = Vec::with_capacity(self.modules.len());
        if let Some(vis) = self.visible_modules.get(from.0 as usize) {
            for &id in vis {
                if seen.insert(id) {
                    out.push(id);
                }
            }
        }
        for m in &self.modules {
            if seen.insert(m.id) {
                out.push(m.id);
            }
        }
        out
    }

    pub fn all_source_dirs(&self) -> Vec<(ModuleId, SourceSetKind, PathBuf, bool)> {
        let mut out = Vec::new();
        for m in &self.modules {
            for ss in &m.source_sets {
                for dir in &ss.source_dirs {
                    out.push((m.id, ss.kind, dir.clone(), false));
                }
                for dir in &ss.generated_dirs {
                    out.push((m.id, ss.kind, dir.clone(), true));
                }
            }
        }
        out
    }
}

/// Transitive reverse dependency closure over ALL dependency edges, including test source-set
/// edges (`testImplementation(project(":feature"))`). A test source set can legitimately
/// reference a public declaration of the module it tests, so `findReferences` must not prune it.
/// The walk is visited-set based, so dependency cycles terminate.
fn compute_all_reverse_dependents(modules: &[ModuleInfo]) -> Vec<FxHashSet<ModuleId>> {
    let n = modules.len();
    let mut direct_rev: Vec<Vec<ModuleId>> = vec![Vec::new(); n];
    for m in modules {
        for dep in &m.deps {
            if let Some(list) = direct_rev.get_mut(dep.target.0 as usize) {
                list.push(m.id);
            }
        }
    }
    for list in &mut direct_rev {
        list.sort();
        list.dedup();
    }
    let mut out: Vec<FxHashSet<ModuleId>> = Vec::with_capacity(n);
    for dependents in &direct_rev {
        let mut seen: FxHashSet<ModuleId> = FxHashSet::default();
        let mut stack: Vec<ModuleId> = dependents.clone();
        while let Some(curr) = stack.pop() {
            if !seen.insert(curr) {
                continue;
            }
            if let Some(next) = direct_rev.get(curr.0 as usize) {
                for &dep in next {
                    if !seen.contains(&dep) {
                        stack.push(dep);
                    }
                }
            }
        }
        out.push(seen);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn module_with_fields(fields: &[BuildConfigField]) -> ModuleInfo {
        ModuleInfo {
            id: ModuleId(0),
            gradle_path: ":app".to_string(),
            accessor_key: "app".to_string(),
            dir: PathBuf::from("/tmp/app"),
            namespace: Some("com.ex.app".to_string()),
            is_android: true,
            source_sets: Vec::new(),
            deps: Vec::new(),
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: fields.to_vec(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        }
    }

    /// #464: a valid but module-less export (a torn write) must fall back to static discovery
    /// with a diagnostic instead of yielding an empty workspace.
    #[test]
    fn module_less_project_json_falls_back_to_static_discovery() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".knav")).unwrap();
        std::fs::write(dir.path().join(".knav/project.json"), r#"{"version":1}"#).unwrap();
        std::fs::write(
            dir.path().join("settings.gradle.kts"),
            "include(\":app\")\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.path().join("app/src/main/kotlin")).unwrap();

        let (model, warning) = discover_with_diagnostics(dir.path()).unwrap();
        assert_eq!(model.tier, ModelTier::StaticZeroGradle);
        assert!(
            !model.modules.is_empty(),
            "must not return an empty workspace"
        );
        let warning = warning.expect("a module-less project.json must produce a diagnostic");
        assert!(warning.contains("no modules"), "{warning}");
        assert!(warning.contains("falling back"), "{warning}");
    }

    /// #455: a broken `.knav/project.json` must not be indistinguishable from no JSON at all:
    /// discovery falls back to Tier 0 but reports the JSON path and the load error.
    #[test]
    fn broken_project_json_reports_path_and_error_before_falling_back() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".knav")).unwrap();
        let json = dir.path().join(".knav/project.json");
        std::fs::write(&json, "{ this is not json").unwrap();

        let (model, warning) = discover_with_diagnostics(dir.path()).unwrap();
        assert_eq!(model.tier, ModelTier::StaticZeroGradle);
        let warning = warning.expect("a broken project.json must produce a diagnostic");
        assert!(warning.contains(".knav/project.json"), "{warning}");
        assert!(warning.contains("falling back"), "{warning}");

        // No JSON at all stays quiet: static discovery is the normal path, not a warning.
        let plain = tempfile::tempdir().unwrap();
        let (_model, warning) = discover_with_diagnostics(plain.path()).unwrap();
        assert!(warning.is_none(), "{warning:?}");
    }

    /// The artifact report is persisted but optional: an old model without it still loads,
    /// and a model that carries it round-trips unchanged.
    #[test]
    fn artifact_resolution_is_optional_in_persisted_models() {
        let legacy = r#"{
            "root": "/tmp/ws",
            "tier": "StaticZeroGradle",
            "modules": [],
            "android_jar": null,
            "android_sources_dir": null,
            "jdk_home": null,
            "global_libraries": []
        }"#;
        let mut model: WorkspaceModel = serde_json::from_str(legacy).unwrap();
        assert_eq!(model.artifact_resolution, sdk::ArtifactResolution::default());

        model.artifact_resolution = sdk::ArtifactResolution {
            declared: 1,
            resolved: 0,
            unresolved: vec!["org.example:absent:1.0".to_string()],
            ..Default::default()
        };
        let json = serde_json::to_string(&model).unwrap();
        let back: WorkspaceModel = serde_json::from_str(&json).unwrap();
        assert_eq!(back.artifact_resolution, model.artifact_resolution);
    }

    /// #122: AGP built-in BuildConfig fields are synthesized even with zero custom fields,
    /// and custom fields never duplicate a built-in.
    #[test]
    fn build_config_members_include_agp_builtins_and_custom_fields() {
        let plain = module_with_fields(&[]);
        let names: Vec<String> = plain
            .build_config_members()
            .into_iter()
            .map(|(n, _)| n)
            .collect();
        for builtin in [
            "DEBUG",
            "APPLICATION_ID",
            "BUILD_TYPE",
            "FLAVOR",
            "VERSION_CODE",
            "VERSION_NAME",
        ] {
            assert!(
                names.iter().any(|n| n == builtin),
                "missing {builtin}: {names:?}"
            );
        }

        let custom = module_with_fields(&[
            BuildConfigField::untyped("API_URL"),
            BuildConfigField::typed("DEBUG", "String"),
            BuildConfigField::typed("METADATA_VERSION", "int"),
        ]);
        let members = custom.build_config_members();
        assert_eq!(
            members.iter().filter(|(n, _)| n == "DEBUG").count(),
            1,
            "DEBUG must not be duplicated: {members:?}"
        );
        assert!(members.iter().any(|(n, t)| n == "DEBUG" && t == "Boolean"));
        assert!(members.iter().any(|(n, t)| n == "API_URL" && t == "String"));
        assert!(
            members
                .iter()
                .any(|(n, t)| n == "METADATA_VERSION" && t == "Int"),
            "declared AGP type must be normalized to Kotlin: {members:?}"
        );
    }

    fn graph_module(id: u32, name: &str, deps: &[(u32, bool, bool)]) -> ModuleInfo {
        ModuleInfo {
            id: ModuleId(id),
            gradle_path: format!(":{name}"),
            accessor_key: name.to_string(),
            dir: PathBuf::from(format!("/tmp/ws/{name}")),
            namespace: None,
            is_android: false,
            source_sets: Vec::new(),
            deps: deps
                .iter()
                .map(|&(target, is_api, is_test)| ModuleDep {
                    target: ModuleId(target),
                    is_api,
                    is_test,
                })
                .collect(),
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        }
    }

    fn graph_model(modules: Vec<ModuleInfo>) -> WorkspaceModel {
        let mut model = WorkspaceModel {
            root: PathBuf::from("/tmp/ws"),
            tier: ModelTier::StaticZeroGradle,
            modules,
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: Vec::new(),
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
            all_reverse_dependents: Vec::new(),
            build_scripts: Vec::new(),
            version_catalogs: Vec::new(),
            artifact_resolution: Default::default(),
        };
        model.finalize_graphs();
        model
    }

    fn reverse_ids(model: &WorkspaceModel, module: u32) -> Vec<u32> {
        let mut ids: Vec<u32> = model.all_reverse_dependents[module as usize]
            .iter()
            .map(|m| m.0)
            .collect();
        ids.sort();
        ids
    }

    /// #489: the reverse-dependent closure is transitive and includes test-source-set edges, so
    /// a test-only dependency still keeps the depending module in the reference cone.
    #[test]
    fn all_reverse_dependents_is_transitive_and_includes_test_edges() {
        // 10 modules: app -> featureA -> core, featureB..H chained, plus app's TEST source set
        // depending on featureD.
        let modules = vec![
            graph_module(0, "app", &[(1, false, false), (5, false, true)]),
            graph_module(1, "featureA", &[(2, false, false)]),
            graph_module(2, "core", &[]),
            graph_module(3, "featureB", &[(2, false, false)]),
            graph_module(4, "featureC", &[(3, false, false)]),
            graph_module(5, "featureD", &[(4, false, false)]),
            graph_module(6, "featureE", &[(5, false, false)]),
            graph_module(7, "featureF", &[(6, false, false)]),
            graph_module(8, "featureG", &[(7, false, false)]),
            graph_module(9, "featureH", &[(8, false, false)]),
        ];
        let model = graph_model(modules);

        assert_eq!(reverse_ids(&model, 1), vec![0], "featureA <- app");
        assert_eq!(
            reverse_ids(&model, 9),
            Vec::<u32>::new(),
            "featureH has no dependents"
        );
        assert_eq!(
            reverse_ids(&model, 5),
            vec![0, 6, 7, 8, 9],
            "featureD <- app (TEST edge), featureE..H"
        );
        // The main-source-only graph misses app for featureD; the closure must not.
        assert!(
            !model.reverse_dependents[5].contains(&ModuleId(0)),
            "test edges are intentionally absent from reverse_dependents"
        );
        assert_eq!(
            reverse_ids(&model, 2),
            vec![0, 1, 3, 4, 5, 6, 7, 8, 9],
            "core is transitively visible to every module"
        );
    }

    /// #489: a dependency cycle must terminate and still produce the full closure.
    #[test]
    fn all_reverse_dependents_is_cycle_safe() {
        let modules = vec![
            graph_module(0, "a", &[(1, false, false)]),
            graph_module(1, "b", &[(2, false, false)]),
            graph_module(2, "c", &[(0, false, false)]),
        ];
        let model = graph_model(modules);
        // In a cycle every module transitively depends on every module, including itself.
        assert_eq!(reverse_ids(&model, 0), vec![0, 1, 2]);
        assert_eq!(reverse_ids(&model, 1), vec![0, 1, 2]);
        assert_eq!(reverse_ids(&model, 2), vec![0, 1, 2]);
    }
}

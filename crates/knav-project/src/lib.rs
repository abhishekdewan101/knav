pub mod gradle_static;
pub mod json_model;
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceSet {
    pub name: String,
    pub kind: SourceSetKind,
    pub source_dirs: Vec<PathBuf>,
    pub generated_dirs: Vec<PathBuf>,
    pub resource_dirs: Vec<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ModuleDep {
    pub target: ModuleId,
    pub is_api: bool,
    pub is_test: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub coordinates: Option<String>,
    pub jar_path: PathBuf,
    pub sources_jar: Option<PathBuf>,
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
    /// `buildConfigField(...)` field names synthesized into `BuildConfig`.
    #[serde(default)]
    pub build_config_fields: Vec<String>,
    /// `buildFeatures { viewBinding = true }` enables `*Binding` synthesis.
    #[serde(default)]
    pub view_binding: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

impl WorkspaceModel {
    /// Load workspace using Tier 1 JSON model if present, otherwise Tier 0 instant static discovery.
    pub fn discover(root: &Path) -> Result<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut model = if let Some(json_path) = json_model::find_model_json(&root) {
            match json_model::load_model_json(&root, &json_path) {
                Ok(m) => m,
                Err(_) => gradle_static::discover_static(&root)?,
            }
        } else {
            gradle_static::discover_static(&root)?
        };
        model.finalize_graphs();
        Ok(model)
    }

    /// Force Tier 0 zero-Gradle static discovery (useful for benchmarking and regression tests).
    pub fn discover_static_only(root: &Path) -> Result<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let mut model = gradle_static::discover_static(&root)?;
        model.finalize_graphs();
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

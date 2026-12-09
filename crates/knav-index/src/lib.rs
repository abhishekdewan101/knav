use anyhow::Result;
use knav_android::AndroidResourceIndex;
use knav_binary::BinaryIndex;
use knav_project::{ModuleId, SourceSetKind, WorkspaceModel};
use knav_syntax::{DeclKind, DeclSummary, ParsedFileSummary, SourceLanguage, parse_file};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeclId {
    pub file: FileId,
    pub idx: u32,
}

#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub id: FileId,
    pub path: PathBuf,
    pub module_id: ModuleId,
    pub source_set: SourceSetKind,
    pub is_generated: bool,
    /// True for read-only extracted library sources/stubs outside workspace source roots.
    /// External files are never indexed into workspace symbol/reference tables or renameable.
    pub is_external: bool,
    /// True once removed via `remove_file`; skipped by `rebuild_tables` and `search_symbols`.
    pub is_deleted: bool,
    pub summary: ParsedFileSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct CachedFileEntry {
    path: PathBuf,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    /// SHA-256 of the file bytes the summary was parsed from. This is the authoritative
    /// change detector: `(size, mtime)` alone silently misses same-size edits within the
    /// same mtime tick (or any filesystem with coarse timestamps).
    hash: [u8; 32],
    summary: ParsedFileSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct WorkspaceFileCache {
    format_version: u32,
    entries: Vec<CachedFileEntry>,
}

/// Zero-copy borrowing serializer matching `CachedFileEntry`'s exact postcard wire layout.
#[derive(Serialize)]
struct CachedFileEntryRef<'a> {
    path: &'a Path,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    hash: [u8; 32],
    summary: &'a ParsedFileSummary,
}

#[derive(Serialize)]
struct WorkspaceFileCacheRef<'a> {
    format_version: u32,
    entries: Vec<CachedFileEntryRef<'a>>,
}

// v14: `CachedFileEntry` gained `mtime_nanos` and a content `hash`.
const WORKSPACE_CACHE_VERSION: u32 = 15;

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub module_count: usize,
    pub file_count: usize,
    pub decl_count: usize,
    pub occurrence_count: usize,
    pub binary_class_count: usize,
    pub android_resource_count: usize,
    pub cache_hits: usize,
    pub parsed_fresh: usize,
}

pub struct WorkspaceIndex {
    pub project: WorkspaceModel,
    pub android_res: AndroidResourceIndex,
    pub binary: BinaryIndex,
    pub cache_dir: PathBuf,

    pub files: Vec<IndexedFile>,
    pub path_to_file: FxHashMap<PathBuf, FileId>,

    // Fast semantic lookup maps (workspace files only; never polluted by external library sources!)
    pub fqn_to_decls: FxHashMap<String, Vec<DeclId>>,
    pub name_to_decls: FxHashMap<String, Vec<DeclId>>,
    pub pkg_to_decls: FxHashMap<(String, String), Vec<DeclId>>,
    pub extension_by_name: FxHashMap<String, Vec<DeclId>>,
    pub members_by_parent: FxHashMap<DeclId, Vec<DeclId>>,
    /// Supertype simple name -> direct subtypes (verified semantically against resolved DeclId by callers)
    pub subtypes_by_super: FxHashMap<String, Vec<DeclId>>,
    /// Inverted index: identifier name -> files containing that identifier (O(1) insert/remove)
    pub ident_to_files: FxHashMap<String, FxHashSet<FileId>>,
    /// Import target simple name -> files that import it under an alias (deduplicated)
    pub alias_to_files: FxHashMap<String, FxHashSet<FileId>>,
    /// Sorted/auxiliary indexes used by completion to avoid linear scans over the maps above.
    pub completion_index: CompletionIndex,

    pub last_stats: IndexStats,
}

/// Completion-oriented secondary indexes over workspace declarations.
///
/// `names` is sorted by lowercased simple name so callers can do an O(log N + K)
/// prefix range lookup instead of walking every declaration. `name_bigrams`
/// holds sorted posting lists for the adjacent byte pairs of each lowercased
/// name so substring/camel-word candidates can be intersected without a full
/// scan. The remaining maps mirror `pkg_to_decls`, `extension_by_name`, and
/// `fqn_to_decls` with keys ordered for range queries.
#[derive(Default)]
pub struct CompletionIndex {
    pub names: BTreeMap<Box<str>, Vec<DeclId>>,
    pub name_bigrams: FxHashMap<[u8; 2], Vec<DeclId>>,
    pub name_chars: FxHashMap<u8, Vec<DeclId>>,
    pub pkg_names: FxHashMap<Box<str>, BTreeMap<Box<str>, Vec<DeclId>>>,
    pub extensions: BTreeMap<Box<str>, Vec<DeclId>>,
    pub fqns: BTreeMap<Box<str>, Vec<DeclId>>,
    pub annotations: Vec<DeclId>,
    pub types: Vec<DeclId>,
}

impl CompletionIndex {
    fn push_sorted(v: &mut Vec<DeclId>, did: DeclId) {
        if let Err(pos) = v.binary_search(&did) {
            v.insert(pos, did);
        }
    }

    fn unique_bigrams(lower: &str) -> FxHashSet<[u8; 2]> {
        let bytes = lower.as_bytes();
        if bytes.len() < 2 {
            return FxHashSet::default();
        }
        bytes.windows(2).map(|w| [w[0], w[1]]).collect()
    }

    fn unique_chars(lower: &str) -> FxHashSet<u8> {
        lower.as_bytes().iter().copied().collect()
    }

    fn add_name(&mut self, name: &str, did: DeclId) {
        let lower = name.to_lowercase();
        self.names
            .entry(lower.as_str().into())
            .or_default()
            .push(did);
        for bg in Self::unique_bigrams(&lower) {
            Self::push_sorted(self.name_bigrams.entry(bg).or_default(), did);
        }
        for ch in Self::unique_chars(&lower) {
            Self::push_sorted(self.name_chars.entry(ch).or_default(), did);
        }
    }

    fn remove_name(&mut self, name: &str, did: DeclId) {
        let lower = name.to_lowercase();
        if let Some(v) = self.names.get_mut(lower.as_str()) {
            v.retain(|d| *d != did);
            if v.is_empty() {
                self.names.remove(lower.as_str());
            }
        }
        for bg in Self::unique_bigrams(&lower) {
            if let Some(v) = self.name_bigrams.get_mut(&bg) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.name_bigrams.remove(&bg);
                }
            }
        }
        for ch in Self::unique_chars(&lower) {
            if let Some(v) = self.name_chars.get_mut(&ch) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.name_chars.remove(&ch);
                }
            }
        }
    }

    /// Rebuild all auxiliary indexes from the canonical lookup maps.
    pub fn rebuild_from(
        &mut self,
        name_to_decls: &FxHashMap<String, Vec<DeclId>>,
        pkg_to_decls: &FxHashMap<(String, String), Vec<DeclId>>,
        extension_by_name: &FxHashMap<String, Vec<DeclId>>,
        fqn_to_decls: &FxHashMap<String, Vec<DeclId>>,
    ) {
        self.names.clear();
        self.name_bigrams.clear();
        self.name_chars.clear();
        self.pkg_names.clear();
        self.extensions.clear();
        self.fqns.clear();
        self.annotations.clear();
        self.types.clear();

        for (name, decls) in name_to_decls {
            let lower = name.to_lowercase();
            self.names
                .entry(lower.as_str().into())
                .or_default()
                .extend_from_slice(decls);
            for bg in Self::unique_bigrams(&lower) {
                let posting = self.name_bigrams.entry(bg).or_default();
                for &did in decls {
                    Self::push_sorted(posting, did);
                }
            }
            for ch in Self::unique_chars(&lower) {
                let posting = self.name_chars.entry(ch).or_default();
                for &did in decls {
                    Self::push_sorted(posting, did);
                }
            }
        }
        for ((pkg, name), decls) in pkg_to_decls {
            self.pkg_names
                .entry(pkg.as_str().into())
                .or_default()
                .entry(name.to_lowercase().into_boxed_str())
                .or_default()
                .extend_from_slice(decls);
        }
        for (name, decls) in extension_by_name {
            self.extensions
                .entry(name.to_lowercase().into_boxed_str())
                .or_default()
                .extend_from_slice(decls);
        }
        for (fqn, decls) in fqn_to_decls {
            self.fqns
                .entry(fqn.as_str().into())
                .or_default()
                .extend_from_slice(decls);
        }
    }

    /// Incrementally add one declaration after a file edit.
    pub fn insert_decl(&mut self, pkg: &str, decl: &DeclSummary, did: DeclId) {
        self.add_name(&decl.name, did);
        if decl.parent_idx.is_none() {
            self.pkg_names
                .entry(pkg.into())
                .or_default()
                .entry(decl.name.to_lowercase().into_boxed_str())
                .or_default()
                .push(did);
        }
        if decl.modifiers.is_extension {
            self.extensions
                .entry(decl.name.to_lowercase().into_boxed_str())
                .or_default()
                .push(did);
        }
        self.fqns
            .entry(decl.fqn.as_str().into())
            .or_default()
            .push(did);
        if decl.kind == DeclKind::AnnotationClass {
            self.annotations.push(did);
        }
        if decl.kind.is_type() {
            self.types.push(did);
        }
    }

    /// Incrementally remove one declaration before a file edit/delete.
    pub fn remove_decl(&mut self, pkg: &str, decl: &DeclSummary, did: DeclId) {
        self.remove_name(&decl.name, did);
        if decl.parent_idx.is_none() {
            let lower = decl.name.to_lowercase();
            if let Some(inner) = self.pkg_names.get_mut(pkg) {
                if let Some(v) = inner.get_mut(lower.as_str()) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        inner.remove(lower.as_str());
                    }
                }
                if inner.is_empty() {
                    self.pkg_names.remove(pkg);
                }
            }
        }
        if decl.modifiers.is_extension {
            let lower = decl.name.to_lowercase();
            if let Some(v) = self.extensions.get_mut(lower.as_str()) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.extensions.remove(lower.as_str());
                }
            }
        }
        if let Some(v) = self.fqns.get_mut(decl.fqn.as_str()) {
            v.retain(|d| *d != did);
            if v.is_empty() {
                self.fqns.remove(decl.fqn.as_str());
            }
        }
        if decl.kind == DeclKind::AnnotationClass {
            self.annotations.retain(|d| *d != did);
        }
        if decl.kind.is_type() {
            self.types.retain(|d| *d != did);
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BuildOptions {
    pub use_disk_cache: bool,
    pub index_binaries: bool,
    pub static_project_only: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            use_disk_cache: true,
            index_binaries: true,
            static_project_only: false,
        }
    }
}

impl WorkspaceIndex {
    pub fn build(root: &Path, opts: BuildOptions) -> Result<Self> {
        let project = if opts.static_project_only {
            WorkspaceModel::discover_static_only(root)?
        } else {
            WorkspaceModel::discover(root)?
        };
        Self::build_from_model(project, opts)
    }

    pub fn build_from_model(project: WorkspaceModel, opts: BuildOptions) -> Result<Self> {
        let cache_dir = project.root.join(".knav/cache");
        if opts.use_disk_cache {
            let _ = std::fs::create_dir_all(&cache_dir);
        }

        let raw_files = collect_workspace_files(&project);

        let cached_map: FxHashMap<PathBuf, CachedFileEntry> = if opts.use_disk_cache {
            load_file_cache(&cache_dir)
                .into_iter()
                .map(|e| (e.path.clone(), e))
                .collect()
        } else {
            FxHashMap::default()
        };

        let res_inputs: Vec<(u32, Option<String>, Vec<PathBuf>)> = project
            .modules
            .iter()
            .map(|m| {
                let rdirs: Vec<PathBuf> = m
                    .source_sets
                    .iter()
                    .flat_map(|ss| ss.resource_dirs.iter().cloned())
                    .collect();
                (m.id.0, m.namespace.clone(), rdirs)
            })
            .collect();

        let jar_inputs: Vec<(PathBuf, Option<PathBuf>)> = if opts.index_binaries {
            project
                .global_libraries
                .iter()
                .map(|l| (l.jar_path.clone(), l.sources_jar.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let ((parsed_files, mut android_res), mut binary) = rayon::join(
            || {
                rayon::join(
                    || parse_all_files(&raw_files, cached_map),
                    || AndroidResourceIndex::build(&res_inputs),
                )
            },
            || {
                BinaryIndex::build(
                    &jar_inputs,
                    if opts.use_disk_cache {
                        Some(cache_dir.as_path())
                    } else {
                        None
                    },
                    project.android_sources_dir.clone(),
                )
            },
        );

        let mut cache_hits = 0usize;
        let mut parsed_fresh = 0usize;
        let mut files = Vec::with_capacity(parsed_files.len());
        let mut file_meta: Vec<FileMeta> = if opts.use_disk_cache {
            Vec::with_capacity(parsed_files.len())
        } else {
            Vec::new()
        };

        for (i, item) in parsed_files.into_iter().enumerate() {
            let id = FileId(i as u32);
            if item.from_cache {
                cache_hits += 1;
            } else {
                parsed_fresh += 1;
            }
            if opts.use_disk_cache {
                file_meta.push(item.meta);
            }
            files.push(IndexedFile {
                id,
                path: item.path,
                module_id: item.module_id,
                source_set: item.source_set,
                is_generated: item.is_generated,
                is_external: false,
                is_deleted: false,
                summary: item.summary,
            });
        }

        if opts.use_disk_cache && parsed_fresh > 0 {
            save_file_cache(&cache_dir, &files, &file_meta);
        }

        // Index `resValue(...)` declarations as synthetic Android resources (no Gradle build needed).
        for m in &project.modules {
            let Some(ns) = m.namespace.as_deref() else {
                continue;
            };
            for rv in &m.res_values {
                let Some(kind) = knav_android::ResourceKind::from_r_class_name(&rv.kind) else {
                    continue;
                };
                let build_file = ["build.gradle.kts", "build.gradle"]
                    .iter()
                    .map(|f| m.dir.join(f))
                    .find(|p| p.is_file())
                    .unwrap_or_else(|| m.dir.join("build.gradle.kts"));
                android_res.entries.push(knav_android::ResourceEntry {
                    module_id: m.id.0,
                    namespace: Some(ns.to_string()),
                    kind,
                    name: rv.name.clone(),
                    file: build_file,
                    line: rv.line,
                    col: 0,
                    value_preview: None,
                });
            }
        }
        android_res.rebuild_maps();

        // Synthesize `BuildConfig` and ViewBinding `*Binding` classes from static build-script info
        // when `build/generated/` does not exist yet.
        let mut synthesized = false;
        for m in &project.modules {
            let Some(ns) = m.namespace.as_deref() else {
                continue;
            };
            // AGP always generates `BuildConfig` for Android modules, with built-in fields in
            // addition to any custom `buildConfigField(...)` entries.
            let config_members = m.build_config_members();
            if !config_members.is_empty() {
                let members = config_members
                    .into_iter()
                    .map(|(f, ty)| {
                        knav_binary::BinaryMember::new(
                            f,
                            false,
                            true,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            ty,
                        )
                    })
                    .collect();
                binary.classes.push(knav_binary::BinaryClass {
                    fqn: format!("{ns}.BuildConfig"),
                    simple_name: "BuildConfig".to_string(),
                    package: ns.to_string(),
                    kind: knav_binary::BinaryClassKind::Object,
                    super_fqn: None,
                    interfaces: Vec::new(),
                    members,
                    ctor_params: Vec::new(),
                    type_params: Vec::new(),
                    typealiases: Vec::new(),
                    jar_id: knav_binary::BUILTIN_JAR_ID,
                });
                synthesized = true;
            }
            if m.view_binding {
                // Generated binding stems for THIS module (partial AGP output must only suppress itself).
                let generated_stems: FxHashSet<String> = files
                    .iter()
                    .filter(|f| f.module_id == m.id && f.is_generated)
                    .filter_map(|f| f.path.file_stem().map(|st| st.to_string_lossy().to_string()))
                    .collect();
                // Pre-group ids by layout file once (avoids O(layouts x entries)).
                let mut ids_by_file: FxHashMap<&std::path::Path, Vec<String>> =
                    FxHashMap::default();
                for e in android_res.entries.iter().filter(|e| {
                    e.module_id == m.id.0 && e.kind == knav_android::ResourceKind::Id
                }) {
                    let v = ids_by_file.entry(e.file.as_path()).or_default();
                    let c = camel_case(&e.name);
                    if !v.contains(&c) {
                        v.push(c);
                    }
                }
                // Merge ids across qualifier variants of the same layout (`layout/`, `layout-land/`).
                let mut bindings: FxHashMap<String, Vec<String>> = FxHashMap::default();
                let mut binding_order: Vec<String> = Vec::new();
                for layout_entry in android_res.entries.iter().filter(|e| {
                    e.module_id == m.id.0 && e.kind == knav_android::ResourceKind::Layout
                }) {
                    let binding = format!("{}Binding", pascal_case(&layout_entry.name));
                    if generated_stems.contains(&binding) {
                        continue;
                    }
                    if !bindings.contains_key(&binding) {
                        binding_order.push(binding.clone());
                    }
                    let slot = bindings.entry(binding).or_default();
                    if let Some(ids) = ids_by_file.get(layout_entry.file.as_path()) {
                        for id in ids {
                            if !slot.contains(id) {
                                slot.push(id.clone());
                            }
                        }
                    }
                }
                for binding in binding_order {
                    let id_names = bindings.remove(&binding).unwrap_or_default();
                    let mut members = vec![
                        knav_binary::BinaryMember::new(
                            "root",
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            "android.view.View",
                        ),
                        knav_binary::BinaryMember::new(
                            "rootView",
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            "android.view.View",
                        ),
                    ];
                    for idn in id_names {
                        members.push(knav_binary::BinaryMember::new(
                            idn,
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            "android.view.View",
                        ));
                    }
                    binary.classes.push(knav_binary::BinaryClass {
                        fqn: format!("{ns}.databinding.{binding}"),
                        simple_name: binding,
                        package: format!("{ns}.databinding"),
                        kind: knav_binary::BinaryClassKind::Class,
                        super_fqn: None,
                        interfaces: Vec::new(),
                        members,
                        ctor_params: Vec::new(),
                        type_params: Vec::new(),
                        typealiases: Vec::new(),
                        jar_id: knav_binary::BUILTIN_JAR_ID,
                    });
                    synthesized = true;
                }
            }
        }
        if synthesized {
            binary.rebuild_maps();
        }

        let mut index = Self {
            project,
            android_res,
            binary,
            cache_dir,
            files,
            path_to_file: FxHashMap::default(),
            fqn_to_decls: FxHashMap::default(),
            name_to_decls: FxHashMap::default(),
            pkg_to_decls: FxHashMap::default(),
            extension_by_name: FxHashMap::default(),
            members_by_parent: FxHashMap::default(),
            subtypes_by_super: FxHashMap::default(),
            ident_to_files: FxHashMap::default(),
            alias_to_files: FxHashMap::default(),
            completion_index: CompletionIndex::default(),
            last_stats: IndexStats {
                module_count: 0,
                file_count: 0,
                decl_count: 0,
                occurrence_count: 0,
                binary_class_count: 0,
                android_resource_count: 0,
                cache_hits,
                parsed_fresh,
            },
        };
        index.rebuild_tables();
        index.last_stats.cache_hits = cache_hits;
        index.last_stats.parsed_fresh = parsed_fresh;
        Ok(index)
    }

    pub fn is_external_path(&self, path: &Path) -> bool {
        let canon = canonicalize_best_effort(path);
        let cache_canon = canonicalize_best_effort(&self.cache_dir);
        if canon.starts_with(&cache_canon) {
            return true;
        }
        if let Some(ref sdk_src) = self.project.android_sources_dir {
            let sdk_canon = canonicalize_best_effort(sdk_src);
            if canon.starts_with(&sdk_canon) {
                return true;
            }
        }
        let root_canon = canonicalize_best_effort(&self.project.root);
        if !canon.starts_with(&root_canon) {
            return true;
        }
        false
    }

    pub fn rebuild_tables(&mut self) {
        self.path_to_file.clear();
        self.fqn_to_decls.clear();
        self.name_to_decls.clear();
        self.pkg_to_decls.clear();
        self.extension_by_name.clear();
        self.members_by_parent.clear();
        self.subtypes_by_super.clear();
        self.ident_to_files.clear();
        self.alias_to_files.clear();

        let mut decl_count = 0usize;
        let mut occ_count = 0usize;
        let mut ws_file_count = 0usize;

        for f in &self.files {
            if f.is_deleted {
                continue;
            }
            self.path_to_file.insert(f.path.clone(), f.id);
            if f.is_external {
                continue;
            }
            ws_file_count += 1;
            decl_count += f.summary.decls.len();
            occ_count += f.summary.occurrences.len();

            for (idx, decl) in f.summary.decls.iter().enumerate() {
                let did = DeclId {
                    file: f.id,
                    idx: idx as u32,
                };
                self.fqn_to_decls
                    .entry(decl.fqn.clone())
                    .or_default()
                    .push(did);
                self.name_to_decls
                    .entry(decl.name.clone())
                    .or_default()
                    .push(did);

                if decl.parent_idx.is_none() {
                    self.pkg_to_decls
                        .entry((f.summary.package.clone(), decl.name.clone()))
                        .or_default()
                        .push(did);
                } else if let Some(pidx) = decl.parent_idx {
                    let parent_id = DeclId {
                        file: f.id,
                        idx: pidx,
                    };
                    self.members_by_parent
                        .entry(parent_id)
                        .or_default()
                        .push(did);
                }

                if decl.modifiers.is_extension {
                    self.extension_by_name
                        .entry(decl.name.clone())
                        .or_default()
                        .push(did);
                }

                if decl.kind.is_type() {
                    if decl.kind == DeclKind::TypeAlias {
                        if let Some(ref rhs) = decl.return_type {
                            let rhs_base = rhs
                                .split('<')
                                .next()
                                .unwrap_or(rhs)
                                .trim()
                                .trim_end_matches('?');
                            let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                            if !rhs_simple.is_empty() {
                                self.subtypes_by_super
                                    .entry(rhs_simple.to_string())
                                    .or_default()
                                    .push(did);
                                for imp in &f.summary.imports {
                                    if imp.alias.as_deref() == Some(rhs_simple) {
                                        let target_simple =
                                            imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                        if target_simple != rhs_simple {
                                            self.subtypes_by_super
                                                .entry(target_simple.to_string())
                                                .or_default()
                                                .push(did);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    for sup in &decl.supertypes {
                        let simple = sup.rsplit('.').next().unwrap_or(sup);
                        self.subtypes_by_super
                            .entry(simple.to_string())
                            .or_default()
                            .push(did);
                        // Also index under the real imported simple name when inheriting via an import alias
                        // (`import com.a.BaseRepo as BR; class Impl : BR`)!
                        for imp in &f.summary.imports {
                            if imp.alias.as_deref() == Some(simple) {
                                let target_simple =
                                    imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                if target_simple != simple {
                                    self.subtypes_by_super
                                        .entry(target_simple.to_string())
                                        .or_default()
                                        .push(did);
                                }
                            }
                        }
                    }
                }
            }

            for occ in &f.summary.occurrences {
                self.ident_to_files
                    .entry(occ.name.clone())
                    .or_default()
                    .insert(f.id);
            }

            for imp in &f.summary.imports {
                if imp.alias.is_some() {
                    let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                    self.alias_to_files
                        .entry(target.to_string())
                        .or_default()
                        .insert(f.id);
                }
            }
        }

        self.completion_index.rebuild_from(
            &self.name_to_decls,
            &self.pkg_to_decls,
            &self.extension_by_name,
            &self.fqn_to_decls,
        );
        for f in &self.files {
            if f.is_deleted || f.is_external {
                continue;
            }
            for (idx, decl) in f.summary.decls.iter().enumerate() {
                let did = DeclId {
                    file: f.id,
                    idx: idx as u32,
                };
                if decl.kind == DeclKind::AnnotationClass {
                    self.completion_index.annotations.push(did);
                }
                if decl.kind.is_type() {
                    self.completion_index.types.push(did);
                }
            }
        }

        self.last_stats = IndexStats {
            module_count: self.project.modules.len(),
            file_count: ws_file_count,
            decl_count,
            occurrence_count: occ_count,
            binary_class_count: self.binary.classes.len(),
            android_resource_count: self.android_res.len(),
            cache_hits: self.last_stats.cache_hits,
            parsed_fresh: self.last_stats.parsed_fresh,
        };
    }

    /// Incrementally update a single open/edited file in the index without re-indexing the workspace.
    /// External/cached library files are kept isolated (`is_external = true`) and never pollute workspace tables.
    pub fn update_file(&mut self, path: &Path, content: &str) -> Option<FileId> {
        let canon = canonicalize_best_effort(path);
        let new_summary = parse_file(&canon, content)?;
        let is_external = self.is_external_path(&canon);

        let file_id = if let Some(&fid) = self.path_to_file.get(&canon) {
            if !self.files[fid.0 as usize].is_external && !self.files[fid.0 as usize].is_deleted {
                self.remove_file_from_tables(fid);
            }
            self.files[fid.0 as usize].is_deleted = false;
            self.files[fid.0 as usize].is_external = is_external;
            self.files[fid.0 as usize].summary = new_summary;
            fid
        } else {
            let fid = FileId(self.files.len() as u32);
            let module_id = self.project.module_for_path(&canon).unwrap_or(ModuleId(0));
            let source_set = infer_source_set_kind(&canon);
            self.files.push(IndexedFile {
                id: fid,
                path: canon.clone(),
                module_id,
                source_set,
                is_generated: false,
                is_external,
                is_deleted: false,
                summary: new_summary,
            });
            self.path_to_file.insert(canon, fid);
            fid
        };

        if !self.files[file_id.0 as usize].is_external {
            self.insert_file_into_tables(file_id);
        }
        Some(file_id)
    }

    /// Remove a deleted file's declarations and occurrences from all lookup tables.
    pub fn remove_file(&mut self, path: &Path) {
        let canon = canonicalize_best_effort(path);
        let Some(&fid) = self
            .path_to_file
            .get(&canon)
            .or_else(|| self.path_to_file.get(path))
        else {
            return;
        };
        if !self.files[fid.0 as usize].is_external && !self.files[fid.0 as usize].is_deleted {
            self.remove_file_from_tables(fid);
        }
        self.files[fid.0 as usize].is_deleted = true;
        self.files[fid.0 as usize].summary = ParsedFileSummary {
            language: SourceLanguage::Kotlin,
            package: String::new(),
            imports: Vec::new(),
            decls: Vec::new(),
            occurrences: Vec::new(),
            locals: Vec::new(),
            smart_casts: Vec::new(),
            has_non_ascii: false,
        };
        self.path_to_file.remove(&canon);
        self.path_to_file.remove(path);
    }

    fn remove_file_from_tables(&mut self, fid: FileId) {
        let old = &self.files[fid.0 as usize];
        for (idx, decl) in old.summary.decls.iter().enumerate() {
            let did = DeclId {
                file: fid,
                idx: idx as u32,
            };
            self.completion_index
                .remove_decl(&old.summary.package, decl, did);
            if let Some(v) = self.fqn_to_decls.get_mut(&decl.fqn) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.fqn_to_decls.remove(&decl.fqn);
                }
            }
            if let Some(v) = self.name_to_decls.get_mut(&decl.name) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.name_to_decls.remove(&decl.name);
                }
            }
            if decl.parent_idx.is_none() {
                let key = (old.summary.package.clone(), decl.name.clone());
                if let Some(v) = self.pkg_to_decls.get_mut(&key) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        self.pkg_to_decls.remove(&key);
                    }
                }
            } else if let Some(pidx) = decl.parent_idx {
                self.members_by_parent.remove(&DeclId {
                    file: fid,
                    idx: pidx,
                });
            }
            if decl.modifiers.is_extension {
                if let Some(v) = self.extension_by_name.get_mut(&decl.name) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        self.extension_by_name.remove(&decl.name);
                    }
                }
            }
            if decl.kind.is_type() {
                let mut keys_to_remove: Vec<String> = Vec::new();
                if decl.kind == DeclKind::TypeAlias {
                    if let Some(ref rhs) = decl.return_type {
                        let rhs_base = rhs
                            .split('<')
                            .next()
                            .unwrap_or(rhs)
                            .trim()
                            .trim_end_matches('?');
                        let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                        if !rhs_simple.is_empty() {
                            keys_to_remove.push(rhs_simple.to_string());
                            for imp in &old.summary.imports {
                                if imp.alias.as_deref() == Some(rhs_simple) {
                                    let target_simple =
                                        imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                    keys_to_remove.push(target_simple.to_string());
                                }
                            }
                        }
                    }
                }
                for sup in &decl.supertypes {
                    let simple = sup.rsplit('.').next().unwrap_or(sup);
                    keys_to_remove.push(simple.to_string());
                    for imp in &old.summary.imports {
                        if imp.alias.as_deref() == Some(simple) {
                            let target_simple = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                            keys_to_remove.push(target_simple.to_string());
                        }
                    }
                }
                for key in keys_to_remove {
                    if let Some(v) = self.subtypes_by_super.get_mut(&key) {
                        v.retain(|d| *d != did);
                        if v.is_empty() {
                            self.subtypes_by_super.remove(&key);
                        }
                    }
                }
            }
        }
        for occ in &old.summary.occurrences {
            if let Some(set) = self.ident_to_files.get_mut(&occ.name) {
                set.remove(&fid);
                if set.is_empty() {
                    self.ident_to_files.remove(&occ.name);
                }
            }
        }
        for imp in &old.summary.imports {
            if imp.alias.is_some() {
                let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                if let Some(set) = self.alias_to_files.get_mut(target) {
                    set.remove(&fid);
                    if set.is_empty() {
                        self.alias_to_files.remove(target);
                    }
                }
            }
        }
    }

    fn insert_file_into_tables(&mut self, fid: FileId) {
        let f = &self.files[fid.0 as usize];
        for (idx, decl) in f.summary.decls.iter().enumerate() {
            let did = DeclId {
                file: fid,
                idx: idx as u32,
            };
            self.completion_index
                .insert_decl(&f.summary.package, decl, did);
            self.fqn_to_decls
                .entry(decl.fqn.clone())
                .or_default()
                .push(did);
            self.name_to_decls
                .entry(decl.name.clone())
                .or_default()
                .push(did);
            if decl.parent_idx.is_none() {
                self.pkg_to_decls
                    .entry((f.summary.package.clone(), decl.name.clone()))
                    .or_default()
                    .push(did);
            } else if let Some(pidx) = decl.parent_idx {
                self.members_by_parent
                    .entry(DeclId {
                        file: fid,
                        idx: pidx,
                    })
                    .or_default()
                    .push(did);
            }
            if decl.modifiers.is_extension {
                self.extension_by_name
                    .entry(decl.name.clone())
                    .or_default()
                    .push(did);
            }
            if decl.kind.is_type() {
                if decl.kind == DeclKind::TypeAlias {
                    if let Some(ref rhs) = decl.return_type {
                        let rhs_base = rhs
                            .split('<')
                            .next()
                            .unwrap_or(rhs)
                            .trim()
                            .trim_end_matches('?');
                        let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                        if !rhs_simple.is_empty() {
                            self.subtypes_by_super
                                .entry(rhs_simple.to_string())
                                .or_default()
                                .push(did);
                            for imp in &f.summary.imports {
                                if imp.alias.as_deref() == Some(rhs_simple) {
                                    let target_simple =
                                        imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                    if target_simple != rhs_simple {
                                        self.subtypes_by_super
                                            .entry(target_simple.to_string())
                                            .or_default()
                                            .push(did);
                                    }
                                }
                            }
                        }
                    }
                }
                for sup in &decl.supertypes {
                    let simple = sup.rsplit('.').next().unwrap_or(sup);
                    self.subtypes_by_super
                        .entry(simple.to_string())
                        .or_default()
                        .push(did);
                    for imp in &f.summary.imports {
                        if imp.alias.as_deref() == Some(simple) {
                            let target_simple = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                            if target_simple != simple {
                                self.subtypes_by_super
                                    .entry(target_simple.to_string())
                                    .or_default()
                                    .push(did);
                            }
                        }
                    }
                }
            }
        }

        for occ in &f.summary.occurrences {
            self.ident_to_files
                .entry(occ.name.clone())
                .or_default()
                .insert(fid);
        }
        for imp in &f.summary.imports {
            if imp.alias.is_some() {
                let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                self.alias_to_files
                    .entry(target.to_string())
                    .or_default()
                    .insert(fid);
            }
        }
    }

    pub fn file(&self, id: FileId) -> &IndexedFile {
        &self.files[id.0 as usize]
    }

    pub fn get_file(&self, id: FileId) -> Option<&IndexedFile> {
        self.files.get(id.0 as usize)
    }

    pub fn decl(&self, id: DeclId) -> &DeclSummary {
        &self.files[id.file.0 as usize].summary.decls[id.idx as usize]
    }

    pub fn get_decl(&self, id: DeclId) -> Option<&DeclSummary> {
        self.files
            .get(id.file.0 as usize)?
            .summary
            .decls
            .get(id.idx as usize)
    }

    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        if let Some(&fid) = self.path_to_file.get(path) {
            return Some(fid);
        }
        let canon = canonicalize_best_effort(path);
        self.path_to_file.get(&canon).copied()
    }

    pub fn members_of(&self, parent: DeclId) -> &[DeclId] {
        self.members_by_parent
            .get(&parent)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn direct_subtypes_of(&self, type_name: &str) -> &[DeclId] {
        self.subtypes_by_super
            .get(type_name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Fuzzy search across all workspace declarations for `workspace/symbol` (never returns external files).
    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<(DeclId, i32)> {
        let q = query.trim().to_ascii_lowercase();
        let q_bytes = q.as_bytes();
        let mut matches: Vec<(DeclId, i32)> = Vec::new();
        for f in &self.files {
            if f.is_generated || f.is_external || f.is_deleted {
                continue;
            }
            for (idx, d) in f.summary.decls.iter().enumerate() {
                if matches!(d.kind, DeclKind::CompanionObject) || d.name == "AnonymousObject" {
                    continue;
                }
                let score = if q_bytes.is_empty() {
                    if d.parent_idx.is_none() { 10 } else { 1 }
                } else {
                    match fuzzy_score_ascii(&d.name, q_bytes) {
                        Some(s) => s,
                        None => continue,
                    }
                };
                matches.push((
                    DeclId {
                        file: f.id,
                        idx: idx as u32,
                    },
                    score,
                ));
            }
        }
        matches.sort_by(|a, b| b.1.cmp(&a.1));
        matches.truncate(limit);
        matches
    }
}

/// Zero-allocation ASCII case-insensitive fuzzy scorer.
fn fuzzy_score_ascii(candidate: &str, query_lower: &[u8]) -> Option<i32> {
    let cb = candidate.as_bytes();
    if cb.len() == query_lower.len()
        && cb
            .iter()
            .zip(query_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return Some(1000);
    }
    if cb.len() >= query_lower.len()
        && cb[..query_lower.len()]
            .iter()
            .zip(query_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return Some(800 - cb.len() as i32);
    }
    if query_lower.len() <= cb.len() {
        for start in 0..=cb.len() - query_lower.len() {
            if cb[start..start + query_lower.len()]
                .iter()
                .zip(query_lower)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
            {
                return Some(500 - start as i32 * 2 - cb.len() as i32);
            }
        }
    }
    let mut qi = 0usize;
    let mut score = 200;
    for &b in cb {
        if qi < query_lower.len() && b.to_ascii_lowercase() == query_lower[qi] {
            qi += 1;
            score += 5;
        }
    }
    if qi == query_lower.len() {
        Some(score - cb.len() as i32)
    } else {
        None
    }
}

struct RawSourceFile {
    path: PathBuf,
    module_id: ModuleId,
    source_set: SourceSetKind,
    is_generated: bool,
}

fn collect_workspace_files(project: &WorkspaceModel) -> Vec<RawSourceFile> {
    let source_dirs = project.all_source_dirs();
    let per_dir: Vec<Vec<RawSourceFile>> = source_dirs
        .par_iter()
        .map(|(mod_id, ss_kind, dir, is_gen)| {
            let mut local = Vec::new();
            for entry in WalkDir::new(dir).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if matches!(p.extension().and_then(|e| e.to_str()), Some("kt" | "java")) {
                    local.push(RawSourceFile {
                        path: p.to_path_buf(),
                        module_id: *mod_id,
                        source_set: *ss_kind,
                        is_generated: *is_gen,
                    });
                }
            }
            local
        })
        .collect();

    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for batch in per_dir {
        for f in batch {
            if seen.insert(f.path.clone()) {
                out.push(f);
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

#[derive(Debug, Clone, Copy)]
struct FileMeta {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    hash: [u8; 32],
}

struct ParsedWorkItem {
    path: PathBuf,
    module_id: ModuleId,
    source_set: SourceSetKind,
    is_generated: bool,
    meta: FileMeta,
    summary: ParsedFileSummary,
    from_cache: bool,
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Stream a file through SHA-256 without loading it fully into memory.
fn hash_file(path: &Path) -> Option<[u8; 32]> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

fn parse_all_files(
    raw: &[RawSourceFile],
    mut cached: FxHashMap<PathBuf, CachedFileEntry>,
) -> Vec<ParsedWorkItem> {
    // 1. Stat files in parallel (sub-second mtime: seconds + nanos).
    let stats: Vec<Option<(u64, u64, u32)>> = raw
        .par_iter()
        .map(|rf| {
            let meta = std::fs::metadata(&rf.path).ok()?;
            let size = meta.len();
            let (mtime_secs, mtime_nanos) = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            Some((size, mtime_secs, mtime_nanos))
        })
        .collect();

    // 2. Move cache hits out of `cached` without cloning `ParsedFileSummary`, then drop `cached` immediately.
    // A metadata match is not sufficient: verify the content hash so same-size/same-timestamp
    // rewrites are re-parsed instead of serving a stale summary.
    let mut results: Vec<Option<ParsedWorkItem>> = (0..raw.len()).map(|_| None).collect();
    let mut misses: Vec<(usize, u64, u64, u32)> = Vec::new();
    for (idx, (rf, st)) in raw.iter().zip(stats.into_iter()).enumerate() {
        let Some((size, mtime_secs, mtime_nanos)) = st else {
            continue;
        };
        let metadata_matches = cached.get(&rf.path).map_or(false, |h| {
            h.size == size && h.mtime_secs == mtime_secs && h.mtime_nanos == mtime_nanos
        });
        if metadata_matches && hash_file(&rf.path) == cached.get(&rf.path).map(|h| h.hash) {
            if let Some(hit) = cached.remove(&rf.path) {
                results[idx] = Some(ParsedWorkItem {
                    path: hit.path,
                    module_id: rf.module_id,
                    source_set: rf.source_set,
                    is_generated: rf.is_generated,
                    meta: FileMeta {
                        size,
                        mtime_secs,
                        mtime_nanos,
                        hash: hit.hash,
                    },
                    summary: hit.summary,
                    from_cache: true,
                });
                continue;
            }
        }
        misses.push((idx, size, mtime_secs, mtime_nanos));
    }
    drop(cached);

    // 3. Parse only cache misses in parallel.
    let parsed_misses: Vec<(usize, Option<ParsedWorkItem>)> = misses
        .into_par_iter()
        .map(|(idx, size, mtime_secs, mtime_nanos)| {
            let rf = &raw[idx];
            let item = std::fs::read_to_string(&rf.path).ok().and_then(|content| {
                parse_file(&rf.path, &content).map(|summary| ParsedWorkItem {
                    path: rf.path.clone(),
                    module_id: rf.module_id,
                    source_set: rf.source_set,
                    is_generated: rf.is_generated,
                    meta: FileMeta {
                        size,
                        mtime_secs,
                        mtime_nanos,
                        hash: hash_bytes(content.as_bytes()),
                    },
                    summary,
                    from_cache: false,
                })
            });
            (idx, item)
        })
        .collect();

    for (idx, item) in parsed_misses {
        results[idx] = item;
    }

    results.into_iter().flatten().collect()
}

fn load_file_cache(cache_dir: &Path) -> Vec<CachedFileEntry> {
    let p = cache_dir.join("workspace_files.bin");
    let Ok(bytes) = std::fs::read(&p) else {
        return Vec::new();
    };
    let Ok(cache) = postcard::from_bytes::<WorkspaceFileCache>(&bytes) else {
        return Vec::new();
    };
    if cache.format_version != WORKSPACE_CACHE_VERSION {
        return Vec::new();
    }
    cache.entries
}

fn save_file_cache(cache_dir: &Path, files: &[IndexedFile], file_meta: &[FileMeta]) {
    let p = cache_dir.join("workspace_files.bin");
    let tmp = cache_dir.join("workspace_files.bin.tmp");
    let entries: Vec<CachedFileEntryRef<'_>> = files
        .iter()
        .zip(file_meta.iter())
        .map(|(f, meta)| CachedFileEntryRef {
            path: f.path.as_path(),
            size: meta.size,
            mtime_secs: meta.mtime_secs,
            mtime_nanos: meta.mtime_nanos,
            hash: meta.hash,
            summary: &f.summary,
        })
        .collect();
    let cache = WorkspaceFileCacheRef {
        format_version: WORKSPACE_CACHE_VERSION,
        entries,
    };
    if let Ok(bytes) = postcard::to_allocvec(&cache) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Canonicalize `path` even when the leaf (or intermediate directories) do not exist yet
/// or were already deleted — critical on macOS where `/var` is a symlink to `/private/var`.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.exists() {
            if let Ok(mut canon) = std::fs::canonicalize(parent) {
                for comp in tail.into_iter().rev() {
                    canon.push(comp);
                }
                return canon;
            }
            break;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn infer_source_set_kind(path: &Path) -> SourceSetKind {
    let s = path.to_string_lossy();
    if s.contains("/src/androidTest/") || s.contains("\\src\\androidTest\\") {
        SourceSetKind::AndroidTest
    } else if s.contains("/src/test/") || s.contains("\\src\\test\\") {
        SourceSetKind::Test
    } else {
        SourceSetKind::Main
    }
}

fn pascal_case(name: &str) -> String {
    name.split(|c: char| c == '_' || c == '-' || c == '.')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut ch = s.chars();
            match ch.next() {
                Some(f) => f.to_uppercase().collect::<String>() + ch.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

fn camel_case(name: &str) -> String {
    let p = pascal_case(name);
    let mut ch = p.chars();
    match ch.next() {
        Some(f) => f.to_lowercase().collect::<String>() + ch.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use knav_project::{ModelTier, ModuleInfo, SourceSet};
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn single_module_model(root: &Path, src: &Path) -> WorkspaceModel {
        let module = ModuleInfo {
            id: ModuleId(0),
            gradle_path: ":app".to_string(),
            accessor_key: "app".to_string(),
            dir: root.to_path_buf(),
            namespace: Some("com.example".to_string()),
            is_android: false,
            source_sets: vec![SourceSet {
                name: "main".to_string(),
                kind: SourceSetKind::Main,
                source_dirs: vec![src.to_path_buf()],
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
            }],
            deps: Vec::new(),
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
        };
        WorkspaceModel {
            root: root.to_path_buf(),
            tier: ModelTier::StaticZeroGradle,
            modules: vec![module],
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: Vec::new(),
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
        }
    }

    fn pin_mtime(path: &Path, t: SystemTime) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }

    /// Regression for #73: a same-byte-length rewrite inside the same mtime tick must not
    /// be served from the workspace disk cache.
    #[test]
    fn workspace_cache_invalidates_same_size_same_mtime_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "fun alphaOne(): Int = 1\n").unwrap();
        let pinned = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        pin_mtime(&file, pinned);

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };

        let first = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(first.last_stats.cache_hits, 0);
        assert_eq!(first.last_stats.parsed_fresh, 1);
        assert!(first.name_to_decls.contains_key("alphaOne"));

        // Unchanged file (same size, mtime and content) is still a cache hit.
        let second = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(second.last_stats.cache_hits, 1);
        assert_eq!(second.last_stats.parsed_fresh, 0);
        assert!(second.name_to_decls.contains_key("alphaOne"));

        // Same byte length and the exact same mtime: only the content hash can detect this.
        fs::write(&file, "fun betaTwoX(): Int = 2\n").unwrap();
        pin_mtime(&file, pinned);

        let third = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(third.last_stats.cache_hits, 0);
        assert_eq!(third.last_stats.parsed_fresh, 1);
        assert!(third.name_to_decls.contains_key("betaTwoX"));
        assert!(!third.name_to_decls.contains_key("alphaOne"));
    }
}

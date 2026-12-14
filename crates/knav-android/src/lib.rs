use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const ANDROID_NS: &str = "http://schemas.android.com/apk/res/android";
const TOOLS_NS: &str = "http://schemas.android.com/tools";
const APP_NS: &str = "http://schemas.android.com/apk/res-auto";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResourceKind {
    String,
    Drawable,
    Mipmap,
    Color,
    Dimen,
    Layout,
    Id,
    Style,
    Bool,
    Integer,
    Array,
    Plurals,
    Attr,
    Raw,
    Font,
    Xml,
    Anim,
    Animator,
    Interpolator,
    Transition,
    Fraction,
    Menu,
    Navigation,
    Styleable,
}

impl ResourceKind {
    /// Every `R` class the indexer can emit, in stable order. Completion and any other
    /// kind-listing surface must build from this slice so it cannot drift from the enum.
    pub const ALL: &'static [ResourceKind] = &[
        Self::String,
        Self::Drawable,
        Self::Mipmap,
        Self::Color,
        Self::Dimen,
        Self::Layout,
        Self::Id,
        Self::Style,
        Self::Bool,
        Self::Integer,
        Self::Array,
        Self::Plurals,
        Self::Attr,
        Self::Raw,
        Self::Font,
        Self::Xml,
        Self::Anim,
        Self::Animator,
        Self::Interpolator,
        Self::Transition,
        Self::Fraction,
        Self::Menu,
        Self::Navigation,
        Self::Styleable,
    ];

    pub fn from_r_class_name(name: &str) -> Option<Self> {
        Some(match name {
            "string" => Self::String,
            "drawable" => Self::Drawable,
            "mipmap" => Self::Mipmap,
            "color" => Self::Color,
            "dimen" => Self::Dimen,
            "layout" => Self::Layout,
            "id" => Self::Id,
            "style" => Self::Style,
            "bool" => Self::Bool,
            "integer" => Self::Integer,
            "array" => Self::Array,
            "plurals" => Self::Plurals,
            "attr" => Self::Attr,
            "raw" => Self::Raw,
            "font" => Self::Font,
            "xml" => Self::Xml,
            "anim" => Self::Anim,
            "animator" => Self::Animator,
            "interpolator" => Self::Interpolator,
            "transition" => Self::Transition,
            "fraction" => Self::Fraction,
            "menu" => Self::Menu,
            "navigation" => Self::Navigation,
            "styleable" => Self::Styleable,
            _ => return None,
        })
    }

    pub fn as_r_class_name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Drawable => "drawable",
            Self::Mipmap => "mipmap",
            Self::Color => "color",
            Self::Dimen => "dimen",
            Self::Layout => "layout",
            Self::Id => "id",
            Self::Style => "style",
            Self::Bool => "bool",
            Self::Integer => "integer",
            Self::Array => "array",
            Self::Plurals => "plurals",
            Self::Attr => "attr",
            Self::Raw => "raw",
            Self::Font => "font",
            Self::Xml => "xml",
            Self::Anim => "anim",
            Self::Animator => "animator",
            Self::Interpolator => "interpolator",
            Self::Transition => "transition",
            Self::Fraction => "fraction",
            Self::Menu => "menu",
            Self::Navigation => "navigation",
            Self::Styleable => "styleable",
        }
    }
}

/// Byte range of a resource declaration's `name` attribute value inside its XML file.
/// Values resources carry this so rename can edit the declaration atomically without
/// re-parsing the file; file-backed resources have no `name` attribute and leave it `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceNameSpan {
    pub start_byte: usize,
    pub end_byte: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResourceEntry {
    pub module_id: u32,
    pub namespace: Option<String>,
    pub kind: ResourceKind,
    pub name: String,
    pub file: PathBuf,
    /// 0-based line and column
    pub line: u32,
    pub col: u32,
    /// Optional value preview (e.g., string literal or hex color) for hover tooltips
    pub value_preview: Option<String>,
    /// Exact byte range of the declaring `name="..."` value (values XML) or the name part of
    /// `@+id/...` (layout ids). `None` for file-backed resources and synthesized entries.
    #[serde(default)]
    pub name_span: Option<ResourceNameSpan>,
}

/// A reference to an Android resource from XML (`@string/foo`, `@drawable/bar`, `?attr/baz`,
/// `@+id/qux`), including `AndroidManifest.xml` and `res/**/*.xml`.
///
/// `start_byte..end_byte` covers the whole reference token (e.g. `@string/app_name`) so
/// `textDocument/references` and go-to-definition can map it back to a precise LSP range.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReference {
    pub module_id: u32,
    pub namespace: Option<String>,
    pub kind: ResourceKind,
    pub name: String,
    pub file: PathBuf,
    /// 0-based line and column of the reference token.
    pub line: u32,
    pub col: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    /// `true` for `@+id/...` declarations.
    pub is_declaration: bool,
}

/// One `<argument>` declared on a Navigation SafeArgs destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationArgument {
    pub name: String,
    /// Raw `app:argType` (`string`, `integer`, `reference`, a fully-qualified class, ...).
    pub arg_type: Option<String>,
    pub default_value: Option<String>,
    pub nullable: bool,
}

/// One `<action>` of a Navigation destination.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationAction {
    /// `android:id` without the `@+id/`/`@id/` prefix.
    pub id: Option<String>,
    /// `app:destination` without the `@id/` prefix.
    pub destination: Option<String>,
}

/// A Navigation graph destination (`<fragment>` / `<dialog>`) with the actions and arguments
/// that SafeArgs turns into `<Dest>Directions` / `<Dest>Args`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NavigationDestination {
    pub module_id: u32,
    pub namespace: Option<String>,
    pub file: PathBuf,
    /// `android:id` without the `@+id/`/`@id/` prefix.
    pub id: Option<String>,
    /// Fully-qualified `android:name` of the destination class.
    pub class_name: Option<String>,
    pub actions: Vec<NavigationAction>,
    pub arguments: Vec<NavigationArgument>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AndroidResourceIndex {
    pub entries: Vec<ResourceEntry>,
    /// XML references (`@string/foo`, `?attr/bar`, manifest usages, ...), sorted by file/offset.
    #[serde(default)]
    pub references: Vec<ResourceReference>,
    /// Navigation graph destinations, sorted by (file, id). Used to synthesize unbuilt
    /// Navigation SafeArgs `*Directions` / `*Args` classes.
    #[serde(default)]
    pub navigation: Vec<NavigationDestination>,
    /// (kind, name) -> indices into `entries`
    #[serde(skip)]
    by_kind_name: FxHashMap<(ResourceKind, String), Vec<usize>>,
    /// (namespace, kind, name) -> indices into `entries`
    #[serde(skip)]
    by_ns_kind_name: FxHashMap<(String, ResourceKind, String), Vec<usize>>,
    /// All indexed namespaces for O(1) `has_namespace`.
    #[serde(skip)]
    namespaces: FxHashSet<String>,
    /// Every workspace namespace from the project inputs, kept so incremental updates use the
    /// same allow-list as a full build (a module may own a namespace without any indexed
    /// resources, e.g. when its resources come from an AAR).
    #[serde(default)]
    workspace_namespaces: FxHashSet<String>,
    /// (kind, name) -> indices into `references`
    #[serde(skip)]
    refs_by_kind_name: FxHashMap<(ResourceKind, String), Vec<usize>>,
    /// (namespace, kind, name) -> indices into `references`
    #[serde(skip)]
    refs_by_ns_kind_name: FxHashMap<(String, ResourceKind, String), Vec<usize>>,
    /// file -> indices into `references` (sorted by `start_byte`)
    #[serde(skip)]
    refs_by_file: FxHashMap<PathBuf, Vec<usize>>,
}

/// Android's R-name normalization: `.` becomes `_` (`Theme.Nia` -> `Theme_Nia`).
fn normalize_resource_name(name: &str) -> String {
    name.replace('.', "_")
}

impl AndroidResourceIndex {
    pub fn build(inputs: &[(u32, Option<String>, Vec<PathBuf>)]) -> Self {
        Self::build_with_manifests(inputs, &[])
    }

    /// Build the index from resource directories plus the project's `AndroidManifest.xml`
    /// files. Manifests are first-class inputs: a source set can own a manifest without any
    /// `res/` directory (a debug/benchmark variant, or a module whose resources come from an
    /// AAR), and its `@string/...` references must still be indexed (#431).
    pub fn build_with_manifests(
        inputs: &[(u32, Option<String>, Vec<PathBuf>)],
        manifests: &[(u32, Option<String>, PathBuf)],
    ) -> Self {
        // Every workspace namespace, used to drop explicit `@pkg:...` references to libraries
        // that cannot resolve to this workspace's merged resource table.
        let workspace_namespaces: FxHashSet<String> = inputs
            .iter()
            .filter_map(|(_, ns, _)| ns.clone())
            .chain(manifests.iter().filter_map(|(_, ns, _)| ns.clone()))
            .collect();
        let collected: Vec<(Vec<ResourceEntry>, Vec<ResourceReference>, Vec<NavigationDestination>)> = inputs
            .par_iter()
            .map(|(mod_id, ns, res_dirs)| {
                let mut entries = Vec::new();
                let mut references = Vec::new();
                let mut navigation = Vec::new();
                for res_dir in res_dirs {
                    index_res_dir(
                        *mod_id,
                        ns.as_deref(),
                        res_dir,
                        &mut entries,
                        &mut references,
                        &mut navigation,
                    );
                }
                (entries, references, navigation)
            })
            .collect();

        let mut entries = Vec::new();
        let mut references = Vec::new();
        let mut navigation = Vec::new();
        for (e, r, n) in collected {
            entries.extend(e);
            references.extend(r);
            navigation.extend(n);
        }
        // Explicit manifests are indexed independently of `res/` discovery. Manifests that
        // also sit next to a resource dir are indexed twice and deduplicated below.
        for (module_id, namespace, manifest) in manifests {
            let mut ignored_navigation = Vec::new();
            index_single_res_file(
                *module_id,
                namespace.as_deref(),
                manifest,
                None,
                &mut entries,
                &mut references,
                &mut ignored_navigation,
            );
        }
        // The same manifest can be reached from several resource dirs of one module.
        references.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then(a.start_byte.cmp(&b.start_byte))
                .then(a.name.cmp(&b.name))
        });
        references.dedup_by(|a, b| {
            a.file == b.file && a.start_byte == b.start_byte && a.kind == b.kind && a.name == b.name
        });
        references.retain(|r| {
            r.namespace
                .as_deref()
                .is_none_or(|ns| workspace_namespaces.contains(ns))
        });
        // Deterministic order: the same graph reached through a symlinked resource dir must
        // not change synthesis output.
        navigation.sort_by(|a, b| {
            a.file
                .cmp(&b.file)
                .then(a.id.cmp(&b.id))
                .then(a.class_name.cmp(&b.class_name))
        });
        navigation.dedup();

        let mut idx = Self {
            entries,
            references,
            navigation,
            by_kind_name: FxHashMap::default(),
            by_ns_kind_name: FxHashMap::default(),
            namespaces: FxHashSet::default(),
            workspace_namespaces,
            refs_by_kind_name: FxHashMap::default(),
            refs_by_ns_kind_name: FxHashMap::default(),
            refs_by_file: FxHashMap::default(),
        };
        idx.rebuild_maps();
        idx
    }

    pub fn rebuild_maps(&mut self) {
        #[cfg(test)]
        REBUILD_MAPS_CALLS.with(|count| count.set(count.get() + 1));
        self.by_kind_name.clear();
        self.by_ns_kind_name.clear();
        self.namespaces.clear();
        for (i, e) in self.entries.iter().enumerate() {
            self.by_kind_name
                .entry((e.kind, e.name.clone()))
                .or_default()
                .push(i);
            if let Some(ref ns) = e.namespace {
                self.namespaces.insert(ns.clone());
                self.by_ns_kind_name
                    .entry((ns.clone(), e.kind, e.name.clone()))
                    .or_default()
                    .push(i);
            }
        }

        self.refs_by_kind_name.clear();
        self.refs_by_ns_kind_name.clear();
        self.refs_by_file.clear();
        for (i, r) in self.references.iter().enumerate() {
            // Android maps `.` to `_` in R names: `@style/Theme.Nia` is `R.style.Theme_Nia`.
            let name = normalize_resource_name(&r.name);
            self.refs_by_kind_name
                .entry((r.kind, name.clone()))
                .or_default()
                .push(i);
            if let Some(ref ns) = r.namespace {
                self.refs_by_ns_kind_name
                    .entry((ns.clone(), r.kind, name))
                    .or_default()
                    .push(i);
            }
            self.refs_by_file.entry(r.file.clone()).or_default().push(i);
        }
        for indices in self.refs_by_file.values_mut() {
            indices.sort_by_key(|&i| self.references[i].start_byte);
        }
    }

    /// Look up Android XML resources. When `strict_namespace` is true and `namespace` is Some,
    /// only resources belonging to that exact namespace are returned (enforcing AGP 8+ non-transitive R).
    /// Whether any indexed resource belongs to `namespace` (used for root/aliased `R`).
    ///
    /// A module can own a namespace without any indexed resource of its own (its resources
    /// come from an AAR), so the project allow-list counts too: otherwise strict lookup
    /// silently falls back to the whole workspace table (#460).
    pub fn has_namespace(&self, namespace: &str) -> bool {
        self.namespaces.contains(namespace) || self.workspace_namespaces.contains(namespace)
    }

    /// Replace the project namespace allow-list (e.g. after loading the disk cache, whose
    /// manifest only stamps files and would otherwise keep a stale set when an AAR-only
    /// module is added).
    pub fn set_workspace_namespaces(&mut self, namespaces: impl IntoIterator<Item = String>) {
        self.workspace_namespaces = namespaces.into_iter().collect();
    }

    pub fn lookup(
        &self,
        namespace: Option<&str>,
        kind: ResourceKind,
        name: &str,
        preferred_modules: &[u32],
    ) -> Vec<&ResourceEntry> {
        self.lookup_with_mode(namespace, kind, name, preferred_modules, false)
    }

    pub fn lookup_with_mode(
        &self,
        namespace: Option<&str>,
        kind: ResourceKind,
        name: &str,
        preferred_modules: &[u32],
        strict_namespace: bool,
    ) -> Vec<&ResourceEntry> {
        let indices = if let Some(ns) = namespace {
            let exact = self
                .by_ns_kind_name
                .get(&(ns.to_string(), kind, name.to_string()));
            if strict_namespace {
                exact
            } else {
                exact.or_else(|| self.by_kind_name.get(&(kind, name.to_string())))
            }
        } else {
            self.by_kind_name.get(&(kind, name.to_string()))
        };

        let Some(indices) = indices else {
            return Vec::new();
        };

        let mut res: Vec<&ResourceEntry> = indices.iter().map(|&i| &self.entries[i]).collect();
        // Sort so resources in the caller's own module or direct dependencies come first,
        // and default (non-qualified) values/res files come before localized qualifiers.
        res.sort_by_key(|e| {
            let mod_rank = preferred_modules
                .iter()
                .position(|&m| m == e.module_id)
                .unwrap_or(usize::MAX);
            let is_qualified = e
                .file
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().contains('-'))
                .unwrap_or(false);
            (mod_rank, is_qualified, &e.file, e.line)
        });
        res
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn reference_count(&self) -> usize {
        self.references.len()
    }

    /// XML references to `(kind, name)` (`@string/foo`, `?attr/foo`, ...).
    /// When `strict_namespace` is true only references from that exact namespace are returned.
    pub fn references_to(
        &self,
        namespace: Option<&str>,
        kind: ResourceKind,
        name: &str,
        strict_namespace: bool,
    ) -> Vec<&ResourceReference> {
        let name = normalize_resource_name(name);
        let indices = if let Some(ns) = namespace {
            let exact = self
                .refs_by_ns_kind_name
                .get(&(ns.to_string(), kind, name.clone()));
            if strict_namespace {
                exact
            } else {
                exact.or_else(|| self.refs_by_kind_name.get(&(kind, name)))
            }
        } else {
            self.refs_by_kind_name.get(&(kind, name))
        };
        indices
            .map(|v| v.iter().map(|&i| &self.references[i]).collect())
            .unwrap_or_default()
    }

    /// The XML reference covering `byte` in `path` (for go-to-definition from XML).
    pub fn reference_at(&self, path: &Path, byte: usize) -> Option<&ResourceReference> {
        let indices = self.refs_by_file.get(path).or_else(|| {
            let canon = canon_best_effort(path);
            self.refs_by_file.get(&canon)
        })?;
        // Last reference starting at or before `byte` (list is sorted by start offset).
        let pos = indices.partition_point(|&i| self.references[i].start_byte <= byte);
        let &i = indices.get(pos.checked_sub(1)?)?;
        let r = &self.references[i];
        (byte < r.end_byte).then_some(r)
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Incrementally remove all resource entries coming from `path` (e.g. deleted XML/drawable).
    pub fn remove_file(&mut self, path: &Path) {
        self.remove_files(std::slice::from_ref(&path.to_path_buf()));
    }

    /// Remove every entry/reference coming from any of `paths`, filtering and rebuilding the
    /// lookup maps once instead of once per file (deleting a resource directory used to be
    /// O(files * entries), #462).
    pub fn remove_files(&mut self, paths: &[PathBuf]) {
        if paths.is_empty() {
            return;
        }
        let mut targets: FxHashSet<PathBuf> = FxHashSet::default();
        for path in paths {
            targets.insert(path.clone());
            targets.insert(canon_best_effort(path));
        }
        self.remove_files_matching(|file| targets.contains(file));
    }

    /// Remove every entry/reference/navigation coming from a file under any of `prefixes`,
    /// except files for which `keep` returns true (open buffers are authoritative).
    ///
    /// All per-file structures are filtered through one predicate so adding a new one cannot
    /// silently leave stale data behind on a directory delete (#549). Returns whether
    /// anything was removed.
    pub fn remove_files_under<F>(&mut self, prefixes: &[PathBuf], keep: F) -> bool
    where
        F: Fn(&Path) -> bool,
    {
        if prefixes.is_empty() {
            return false;
        }
        let mut normalized: Vec<PathBuf> = Vec::with_capacity(prefixes.len() * 2);
        for prefix in prefixes {
            normalized.push(prefix.clone());
            normalized.push(canon_best_effort(prefix));
        }
        self.remove_files_matching(|file| {
            normalized.iter().any(|prefix| file.starts_with(prefix)) && !keep(file)
        })
    }

    /// Filter every per-file structure with one predicate and rebuild the lookup maps once.
    fn remove_files_matching(&mut self, remove: impl Fn(&Path) -> bool) -> bool {
        let before = self.entries.len();
        let before_refs = self.references.len();
        let before_nav = self.navigation.len();
        self.entries.retain(|e| !remove(&e.file));
        self.references.retain(|r| !remove(&r.file));
        self.navigation.retain(|n| !remove(&n.file));
        let removed = self.entries.len() != before
            || self.references.len() != before_refs
            || self.navigation.len() != before_nav;
        if removed {
            self.rebuild_maps();
        }
        removed
    }

    /// Incrementally re-index a single Android resource file (`values/*.xml`, `layout/*.xml`, `drawable/*`, etc.).
    pub fn update_file(&mut self, module_id: u32, namespace: Option<&str>, path: &Path) {
        self.update_file_with_text(module_id, namespace, path, None);
    }

    /// Incrementally re-index a single Android resource file, optionally using in-memory `text_override`
    /// (e.g. from `textDocument/didSave` `params.text` before disk flush).
    pub fn update_file_with_text(
        &mut self,
        module_id: u32,
        namespace: Option<&str>,
        path: &Path,
        text_override: Option<&str>,
    ) {
        let canon = canon_best_effort(path);
        // Namespaces a reference may target: the project allow-list captured at build time
        // (identical to the full-build filter), plus this module's namespace. Older cached
        // indexes without the project set fall back to the namespaces seen in entries.
        let mut allowed: FxHashSet<String> = if self.workspace_namespaces.is_empty() {
            self.namespaces.clone()
        } else {
            self.workspace_namespaces.clone()
        };
        if let Some(ns) = namespace {
            allowed.insert(ns.to_string());
        }
        let before_entries = self.entries.len();
        let before_refs = self.references.len();
        let before_nav = self.navigation.len();
        self.entries.retain(|e| e.file != path && e.file != canon);
        self.references
            .retain(|r| r.file != path && r.file != canon);
        self.navigation
            .retain(|n| n.file != path && n.file != canon);
        let reindexed = text_override.is_some() || canon.is_file();
        if reindexed {
            let mut new_refs = Vec::new();
            index_single_res_file(
                module_id,
                namespace,
                &canon,
                text_override,
                &mut self.entries,
                &mut new_refs,
                &mut self.navigation,
            );
            new_refs.retain(|r| {
                r.namespace
                    .as_deref()
                    .is_none_or(|ns| allowed.contains(ns))
            });
            self.references.extend(new_refs);
            self.navigation.sort_by(|a, b| {
                a.file
                    .cmp(&b.file)
                    .then(a.id.cmp(&b.id))
                    .then(a.class_name.cmp(&b.class_name))
            });
            self.navigation.dedup();
        }
        // A deletion of a file that was never indexed changes nothing: rebuilding every
        // map for it is pure waste (#462).
        if reindexed
            || self.entries.len() != before_entries
            || self.references.len() != before_refs
            || self.navigation.len() != before_nav
        {
            self.rebuild_maps();
        }
    }
}

#[cfg(test)]
std::thread_local! {
    /// Number of full map rebuilds, so batch-removal tests can prove one rebuild (#462).
    static REBUILD_MAPS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Prefix used by [`parse_layout_binding`] for `<include layout="@layout/x">` fields: the
/// synthesized ViewBinding type is `<namespace>.databinding.<PascalCase(x)>Binding`.
pub const INCLUDED_LAYOUT_TYPE_PREFIX: &str = "@layout/";

/// One `android:id` field of a ViewBinding layout: the id (camelCased by the caller) and the
/// concrete widget type inferred from the XML tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutBindingField {
    pub id: String,
    /// Fully-qualified widget type, `android.view.View` when unknown, or
    /// `@layout/<stem>` for an `<include>` (mapped to the included binding by the indexer).
    pub view_type: String,
}

/// One `<variable name="..." type="..."/>` of a DataBinding `<layout>` document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutBindingVariable {
    pub name: String,
    /// Fully-qualified when the layout's `<import>` makes the short type resolvable.
    pub ty: String,
}

/// Statically extracted shape of one layout XML file for ViewBinding/DataBinding synthesis.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LayoutBindingInfo {
    /// Concrete type of the binding root view (the child of a `<layout>` wrapper when present).
    pub root_type: String,
    /// Fields in document order, deduplicated by id (first declaration wins).
    pub fields: Vec<LayoutBindingField>,
    /// `<variable>` declarations of a DataBinding `<data>` block, in document order.
    pub variables: Vec<LayoutBindingVariable>,
    /// Root view opted out with `tools:viewBindingIgnore="true"`: AGP generates no binding.
    pub ignored: bool,
}

/// Parse a layout XML file into the root view type and `android:id` fields. Qualifier variants
/// (`layout-land/`) are merged by the caller. Returns `None` for unreadable/non-XML files.
pub fn parse_layout_binding(path: &Path) -> Option<LayoutBindingInfo> {
    let text = std::fs::read_to_string(path).ok()?;
    parse_layout_binding_text(&text)
}

pub fn parse_layout_binding_text(text: &str) -> Option<LayoutBindingInfo> {
    let doc = roxmltree::Document::parse(text).ok()?;
    let root = doc.root_element();
    // `<layout><data>...</data><RealRoot .../></layout>`: the binding root is the first
    // non-`data` element child, not the `<layout>` wrapper itself.
    let root_node = if root.tag_name().name() == "layout" {
        root.children()
            .find(|n| n.is_element() && n.tag_name().name() != "data")?
    } else {
        root
    };
    let root_type = if root_node.tag_name().name() == "merge" {
        // A `<merge>` root has no view of its own: `inflate(parent)` returns the parent type,
        // which is unknowable from the layout alone, so keep the generic View fallback.
        "android.view.View".to_string()
    } else {
        layout_view_type(root_node)
    };

    // AGP skips a layout whose root view opts out of view binding (#311). Check both the
    // document element and the real binding root so `<layout>` wrappers work either way.
    let ignored = [root, root_node].iter().any(|node| {
        node.attribute((TOOLS_NS, "viewBindingIgnore"))
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    });

    // DataBinding `<import>`s let a `<variable type="User"/>` name resolve to its FQN.
    let mut imports: Vec<(String, String)> = Vec::new();
    for node in root
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "import")
    {
        let Some(ty) = node.attribute("type").map(str::trim).filter(|t| !t.is_empty()) else {
            continue;
        };
        let alias = node
            .attribute("alias")
            .map(str::trim)
            .filter(|a| !a.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| ty.rsplit('.').next().unwrap_or(ty).to_string());
        imports.push((alias, ty.to_string()));
    }
    let mut variables: Vec<LayoutBindingVariable> = Vec::new();
    for node in root
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "variable")
    {
        let (Some(name), Some(ty)) = (
            node.attribute("name").map(str::trim).filter(|n| !n.is_empty()),
            node.attribute("type").map(str::trim).filter(|t| !t.is_empty()),
        ) else {
            continue;
        };
        if variables.iter().any(|v| v.name == name) {
            continue;
        }
        let (base, suffix) = match ty.strip_suffix('?') {
            Some(base) => (base, "?"),
            None => (ty, ""),
        };
        let resolved = imports
            .iter()
            .rev()
            .find(|(alias, _)| alias == base)
            .map(|(_, fqn)| fqn.as_str())
            .unwrap_or(base);
        variables.push(LayoutBindingVariable {
            name: name.to_string(),
            ty: format!("{resolved}{suffix}"),
        });
    }

    let mut fields: Vec<LayoutBindingField> = Vec::new();
    for node in root.descendants().filter(|n| n.is_element()) {
        // Ids inside `<data>` are data-binding variables, not view fields.
        if node
            .ancestors()
            .any(|a| a.is_element() && a.tag_name().name() == "data")
        {
            continue;
        }
        let Some(id) = node
            .attribute((ANDROID_NS, "id"))
            .and_then(|v| v.strip_prefix("@+id/").or_else(|| v.strip_prefix("@id/")))
            .map(str::trim)
            .filter(|v| !v.is_empty())
        else {
            continue;
        };
        if fields.iter().any(|f| f.id == id) {
            continue;
        }
        fields.push(LayoutBindingField {
            id: id.to_string(),
            view_type: layout_view_type(node),
        });
    }
    Some(LayoutBindingInfo {
        root_type,
        fields,
        variables,
        ignored,
    })
}

fn layout_view_type(node: roxmltree::Node<'_, '_>) -> String {
    let tag = node.tag_name().name();
    if tag == "include" {
        let layout = node
            .attribute("layout")
            .or_else(|| node.attribute((ANDROID_NS, "layout")));
        if let Some(name) = layout.and_then(|l| l.strip_prefix("@layout/")) {
            return format!("{INCLUDED_LAYOUT_TYPE_PREFIX}{name}");
        }
        return "android.view.View".to_string();
    }
    if tag == "view" {
        return node
            .attribute("class")
            .or_else(|| node.attribute((ANDROID_NS, "class")))
            .unwrap_or("android.view.View")
            .to_string();
    }
    if tag == "fragment" || tag == "merge" {
        return "android.view.View".to_string();
    }
    // Fully-qualified custom views / AndroidX widgets (`androidx.recyclerview.widget.RecyclerView`).
    if tag.contains('.') {
        return tag.to_string();
    }
    framework_view_type(tag)
        .unwrap_or("android.view.View")
        .to_string()
}

/// Map short framework layout tags to their fully-qualified widget type. AndroidX and custom
/// views must be written fully qualified in XML, so they never reach this table.
fn framework_view_type(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "View" => "android.view.View",
        "ViewGroup" => "android.view.ViewGroup",
        "ViewStub" => "android.view.ViewStub",
        "SurfaceView" => "android.view.SurfaceView",
        "TextureView" => "android.view.TextureView",
        "FrameLayout" => "android.widget.FrameLayout",
        "LinearLayout" => "android.widget.LinearLayout",
        "RelativeLayout" => "android.widget.RelativeLayout",
        "AbsoluteLayout" => "android.widget.AbsoluteLayout",
        "GridLayout" => "android.widget.GridLayout",
        "TableLayout" => "android.widget.TableLayout",
        "TableRow" => "android.widget.TableRow",
        "Space" => "android.widget.Space",
        "ScrollView" => "android.widget.ScrollView",
        "HorizontalScrollView" => "android.widget.HorizontalScrollView",
        "NestedScrollView" => "androidx.core.widget.NestedScrollView",
        "TextView" => "android.widget.TextView",
        "EditText" => "android.widget.EditText",
        "AutoCompleteTextView" => "android.widget.AutoCompleteTextView",
        "MultiAutoCompleteTextView" => "android.widget.MultiAutoCompleteTextView",
        "Button" => "android.widget.Button",
        "ImageButton" => "android.widget.ImageButton",
        "ImageView" => "android.widget.ImageView",
        "QuickContactBadge" => "android.widget.QuickContactBadge",
        "CheckBox" => "android.widget.CheckBox",
        "RadioButton" => "android.widget.RadioButton",
        "RadioGroup" => "android.widget.RadioGroup",
        "Switch" => "android.widget.Switch",
        "ToggleButton" => "android.widget.ToggleButton",
        "CheckedTextView" => "android.widget.CheckedTextView",
        "ProgressBar" => "android.widget.ProgressBar",
        "SeekBar" => "android.widget.SeekBar",
        "RatingBar" => "android.widget.RatingBar",
        "Spinner" => "android.widget.Spinner",
        "ListView" => "android.widget.ListView",
        "GridView" => "android.widget.GridView",
        "ExpandableListView" => "android.widget.ExpandableListView",
        "AdapterView" => "android.widget.AdapterView",
        "AbsListView" => "android.widget.AbsListView",
        "AbsSpinner" => "android.widget.AbsSpinner",
        "AdapterViewFlipper" => "android.widget.AdapterViewFlipper",
        "Gallery" => "android.widget.Gallery",
        "TwoLineListItem" => "android.widget.TwoLineListItem",
        "DialerFilter" => "android.widget.DialerFilter",
        "WebView" => "android.webkit.WebView",
        "Toolbar" => "android.widget.Toolbar",
        "VideoView" => "android.widget.VideoView",
        "DatePicker" => "android.widget.DatePicker",
        "TimePicker" => "android.widget.TimePicker",
        "CalendarView" => "android.widget.CalendarView",
        "NumberPicker" => "android.widget.NumberPicker",
        "SearchView" => "android.widget.SearchView",
        "TabHost" => "android.widget.TabHost",
        "TabWidget" => "android.widget.TabWidget",
        "ViewFlipper" => "android.widget.ViewFlipper",
        "ViewSwitcher" => "android.widget.ViewSwitcher",
        "TextSwitcher" => "android.widget.TextSwitcher",
        "ImageSwitcher" => "android.widget.ImageSwitcher",
        "ViewAnimator" => "android.widget.ViewAnimator",
        "StackView" => "android.widget.StackView",
        "MediaController" => "android.widget.MediaController",
        "ZoomButton" => "android.widget.ZoomButton",
        "ZoomControls" => "android.widget.ZoomControls",
        "SlidingDrawer" => "android.widget.SlidingDrawer",
        "GestureOverlayView" => "android.gesture.GestureOverlayView",
        "Chronometer" => "android.widget.Chronometer",
        "AnalogClock" => "android.widget.AnalogClock",
        "DigitalClock" => "android.widget.DigitalClock",
        "TextClock" => "android.widget.TextClock",
        _ => return None,
    })
}

/// One resource accessor generated by the Compose Multiplatform resources plugin.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ComposeResourceEntry {
    /// Generated nested object name (`string`, `drawable`, `plurals`, `files`, ...).
    pub kind: String,
    /// Generated accessor name (`app_name`, `icon`, ...).
    pub name: String,
}

/// Scan `composeResources/**` directories into the accessor set the Compose resources plugin
/// generates (`Res.<kind>.<name>`). Mirrors the Android XML rules where they overlap: values XML
/// declares typed resources, every other directory kind is derived from the folder name and the
/// resource name from the file stem. Results are sorted and deduplicated for deterministic
/// synthesis.
pub fn scan_compose_resources(dirs: &[PathBuf]) -> Vec<ComposeResourceEntry> {
    scan_compose_resources_with(dirs, &|path| std::fs::read_to_string(path).ok())
}

/// Overlay-aware variant of [`scan_compose_resources`]: `read_text` supplies a file's text
/// (an open-buffer overlay), so the synthesized `Res` surface is built from exactly the same
/// text as the rest of the index instead of stale on-disk contents (#344).
pub fn scan_compose_resources_with(
    dirs: &[PathBuf],
    read_text: &dyn Fn(&Path) -> Option<String>,
) -> Vec<ComposeResourceEntry> {
    let mut out = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        for entry in WalkDir::new(dir)
            .follow_links(true)
            .min_depth(1)
            .max_depth(8)
            .into_iter()
            .flatten()
        {
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(dir) else {
                continue;
            };
            let mut comps = rel.components();
            let Some(first) = comps.next() else {
                continue;
            };
            let folder = first.as_os_str().to_string_lossy();
            let base_folder = folder.split('-').next().unwrap_or(&folder);
            if base_folder == "values" {
                if path.extension().and_then(|e| e.to_str()) == Some("xml") {
                    if let Some(text) = read_text(path) {
                        parse_compose_values_xml(&text, &mut out);
                    }
                }
                continue;
            }
            let Some(fname) = path.file_name().and_then(|f| f.to_str()) else {
                continue;
            };
            let stem = fname
                .strip_suffix(".9.png")
                .unwrap_or_else(|| fname.rsplit_once('.').map(|(s, _)| s).unwrap_or(fname));
            if stem.is_empty() {
                continue;
            }
            out.push(ComposeResourceEntry {
                kind: base_folder.to_string(),
                name: normalize_compose_name(stem),
            });
        }
    }
    out.sort();
    out.dedup();
    out
}

fn parse_compose_values_xml(text: &str, out: &mut Vec<ComposeResourceEntry>) {
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return;
    };
    for node in doc.root_element().children().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        let Some(raw_name) = node.attribute("name") else {
            continue;
        };
        let kind = match tag {
            "string" => "string",
            "plurals" => "plurals",
            "string-array" | "integer-array" | "array" => "array",
            "color" => "color",
            "dimen" => "dimen",
            "bool" => "bool",
            "integer" => "integer",
            "font" => "font",
            "drawable" => "drawable",
            "item" => match node.attribute("type") {
                Some(t) => t,
                None => continue,
            },
            _ => continue,
        };
        out.push(ComposeResourceEntry {
            kind: kind.to_string(),
            name: normalize_compose_name(raw_name),
        });
    }
}

fn normalize_compose_name(name: &str) -> String {
    name.replace(['-', '.'], "_")
}

fn canon_best_effort(path: &Path) -> PathBuf {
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

fn read_text<'a>(path: &Path, text_override: Option<&'a str>) -> Option<Cow<'a, str>> {
    match text_override {
        Some(t) => Some(Cow::Borrowed(t)),
        None => std::fs::read_to_string(path).ok().map(Cow::Owned),
    }
}

fn index_single_res_file(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text_override: Option<&str>,
    out: &mut Vec<ResourceEntry>,
    refs: &mut Vec<ResourceReference>,
    navigation: &mut Vec<NavigationDestination>,
) {
    let canon = canon_best_effort(path);
    let is_xml = canon.extension().and_then(|e| e.to_str()) == Some("xml");
    let file_name = canon.file_name().and_then(|f| f.to_str()).unwrap_or("");

    // Manifest values are references, not resource definitions, but they must be indexed so
    // `findReferences` on `R.string.app_name` sees `android:label="@string/app_name"`.
    if file_name == "AndroidManifest.xml" {
        if let Some(text) = read_text(&canon, text_override) {
            parse_xml_references(module_id, namespace, &canon, &text, refs, false);
        }
        return;
    }

    let Some(parent_name) = canon.parent().and_then(|p| p.file_name()) else {
        return;
    };
    let folder = parent_name.to_string_lossy();
    let base_folder = folder.split('-').next().unwrap_or(&folder);

    if base_folder == "values" {
        if is_xml {
            if let Some(text) = read_text(&canon, text_override) {
                parse_values_xml(module_id, namespace, &canon, &text, out, refs);
                // `@+id/...` is legal in values XML (`<item name="android:id">`), and
                // aapt2 declares every compiled id in `R.id` (#460).
                parse_xml_ids(module_id, namespace, &canon, &text, out);
                parse_xml_references(module_id, namespace, &canon, &text, refs, true);
            }
        }
        return;
    }

    if let Some(kind) = ResourceKind::from_r_class_name(base_folder) {
        if let Some(fname) = canon.file_name().and_then(|f| f.to_str()) {
            let res_name = fname
                .strip_suffix(".9.png")
                .or_else(|| fname.rsplit_once('.').map(|(stem, _)| stem))
                .unwrap_or(fname);
            if !res_name.is_empty() {
                out.push(ResourceEntry {
                    module_id,
                    namespace: namespace.map(|s| s.to_string()),
                    kind,
                    name: res_name.to_string(),
                    file: canon.clone(),
                    line: 0,
                    col: 0,
                    value_preview: None,
                    name_span: None,
                });
            }
        }
    }

    // `@+id/` and `@type/name` references are legal in any XML resource directory
    // (`layout`, `menu`, `navigation`, `drawable`, `xml`, `animator`, `anim`, `transition`,
    // `interpolator`, `font`, ...), not just the four originally special-cased folders.
    // `res/raw` is the exception: aapt2 copies it verbatim, so its XML is opaque bytes and
    // must never be indexed as references/ids (a rename would rewrite the asset) (#432).
    if is_xml && base_folder != "raw" {
        if let Some(text) = read_text(&canon, text_override) {
            parse_xml_ids(module_id, namespace, &canon, &text, out);
            parse_xml_references(module_id, namespace, &canon, &text, refs, false);
            if base_folder == "navigation" {
                parse_navigation_graph(module_id, namespace, &canon, &text, navigation);
            }
        }
    }
}

fn index_res_dir(
    module_id: u32,
    namespace: Option<&str>,
    res_dir: &Path,
    out: &mut Vec<ResourceEntry>,
    refs: &mut Vec<ResourceReference>,
    navigation: &mut Vec<NavigationDestination>,
) {
    if !res_dir.is_dir() {
        return;
    }
    for entry in WalkDir::new(res_dir)
        .follow_links(true)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .flatten()
    {
        if !entry.file_type().is_file() {
            continue;
        }
        index_single_res_file(
            module_id,
            namespace,
            entry.path(),
            None,
            out,
            refs,
            navigation,
        );
    }
    // The manifest sits next to `res/` (`.../src/main/res` -> `.../src/main/AndroidManifest.xml`).
    if let Some(manifest) = res_dir.parent().map(|p| p.join("AndroidManifest.xml")) {
        if manifest.is_file() {
            let mut ignored_navigation = Vec::new();
            index_single_res_file(
                module_id,
                namespace,
                &manifest,
                None,
                out,
                refs,
                &mut ignored_navigation,
            );
        }
    }
}

fn parse_values_xml(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text: &str,
    out: &mut Vec<ResourceEntry>,
    refs: &mut Vec<ResourceReference>,
) {
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return;
    };
    let line_starts = compute_line_starts(text);

    for node in doc.root_element().children().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        let Some(name_attr) = node.attributes().find(|a| a.name() == "name") else {
            continue;
        };
        let raw_name = name_attr.value();
        let name_range = name_attr.range_value();
        let name_span = Some(ResourceNameSpan {
            start_byte: name_range.start,
            end_byte: name_range.end,
        });
        let kind = match tag {
            "string" => Some(ResourceKind::String),
            "color" => Some(ResourceKind::Color),
            "dimen" => Some(ResourceKind::Dimen),
            "bool" => Some(ResourceKind::Bool),
            "integer" => Some(ResourceKind::Integer),
            "style" => Some(ResourceKind::Style),
            "string-array" | "integer-array" | "array" => Some(ResourceKind::Array),
            "plurals" => Some(ResourceKind::Plurals),
            "attr" => Some(ResourceKind::Attr),
            "declare-styleable" => Some(ResourceKind::Styleable),
            "drawable" => Some(ResourceKind::Drawable),
            "fraction" => Some(ResourceKind::Fraction),
            "item" => node
                .attribute("type")
                .and_then(ResourceKind::from_r_class_name),
            _ => None,
        };
        let Some(kind) = kind else {
            continue;
        };

        let offset = node.range().start;
        let (line, col) = offset_to_line_col(&line_starts, offset);
        let preview = node
            .text()
            .map(|t| t.trim())
            .filter(|t| !t.is_empty())
            .map(|t| {
                if t.chars().count() > 100 {
                    let prefix: String = t.chars().take(97).collect();
                    format!("{prefix}...")
                } else {
                    t.to_string()
                }
            });

        // Android turns `.` into `_` in R.style.* names (e.g. Theme.Nia -> Theme_Nia)
        let r_name = raw_name.replace('.', "_");
        out.push(ResourceEntry {
            module_id,
            namespace: namespace.map(|s| s.to_string()),
            kind,
            name: r_name,
            file: path.to_path_buf(),
            line,
            col,
            value_preview: preview,
            name_span,
        });

        // `<style parent="X">` (and the implicit parent of a dotted name) references another
        // style even when the value omits the `@style/` prefix (#308).
        if tag == "style" {
            push_style_parent_references(
                module_id,
                namespace,
                path,
                &line_starts,
                node,
                raw_name,
                name_range.start,
                refs,
            );
        }

        // `<declare-styleable name="Badge"><attr name="badgeColor" format="color"/></declare-styleable>`
        // generates BOTH `R.styleable.Badge_badgeColor` and `R.attr.badgeColor`!
        if tag == "declare-styleable" {
            for child in node
                .children()
                .filter(|c| c.is_element() && c.tag_name().name() == "attr")
            {
                let Some(attr_name) = child.attribute("name") else {
                    continue;
                };
                let (cline, ccol) = offset_to_line_col(&line_starts, child.range().start);
                out.push(ResourceEntry {
                    module_id,
                    namespace: namespace.map(|s| s.to_string()),
                    kind: ResourceKind::Styleable,
                    name: format!(
                        "{}_{}",
                        raw_name.replace('.', "_"),
                        attr_name.replace(':', "_")
                    ),
                    file: path.to_path_buf(),
                    line: cline,
                    col: ccol,
                    value_preview: None,
                    name_span: child.attributes().find(|a| a.name() == "name").map(|a| {
                        let r = a.range_value();
                        ResourceNameSpan {
                            start_byte: r.start,
                            end_byte: r.end,
                        }
                    }),
                });
                // aapt compiles every non-framework `<attr>` child into `R.attr`, with or
                // without an explicit `format=` (#309).
                if !attr_name.starts_with("android:") {
                    out.push(ResourceEntry {
                        module_id,
                        namespace: namespace.map(|s| s.to_string()),
                        kind: ResourceKind::Attr,
                        name: attr_name.replace(':', "_"),
                        file: path.to_path_buf(),
                        line: cline,
                        col: ccol,
                        value_preview: None,
                        name_span: child.attributes().find(|a| a.name() == "name").map(|a| {
                            let r = a.range_value();
                            ResourceNameSpan {
                                start_byte: r.start,
                                end_byte: r.end,
                            }
                        }),
                    });
                }
            }
        }
    }
    // `@+id/...` also appears as element text (`<item name="android:id">@+id/foo</item>`,
    // `<item name="foo" type="id">@+id/foo</item>`): aapt2 declares every compiled id.
    // Runs after the element pass so an id already declared by `type="id"` is not doubled.
    parse_values_text_ids(module_id, namespace, path, text, &doc, &line_starts, out);
}

/// Index the style a `<style>` element inherits from: the explicit `parent="..."` value
/// (aapt accepts it without the `@style/` prefix) or, when no `parent` attribute is present,
/// the implicit parent of a dotted style name (`LightTheme.YouTube` inherits `LightTheme`).
/// Framework (`android:`) parents are skipped: they never resolve to this workspace's `R`.
fn push_style_parent_references(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    line_starts: &[usize],
    node: roxmltree::Node<'_, '_>,
    raw_name: &str,
    name_start: usize,
    out: &mut Vec<ResourceReference>,
) {
    let style_name = raw_name.trim();
    let mut emit = |name: &str, start: usize, end: usize| {
        let (line, col) = offset_to_line_col(line_starts, start);
        out.push(ResourceReference {
            module_id,
            namespace: namespace.map(|s| s.to_string()),
            kind: ResourceKind::Style,
            name: normalize_resource_name(name),
            file: path.to_path_buf(),
            line,
            col,
            start_byte: start,
            end_byte: end,
            is_declaration: false,
        });
    };

    if let Some(parent) = node.attribute_node("parent") {
        let raw = parent.value();
        let trimmed = raw.trim();
        // `@style/...` / `?attr/...` are handled by the generic reference scanner, and an
        // empty parent explicitly disables inheritance.
        if trimmed.is_empty()
            || trimmed.starts_with('@')
            || trimmed.starts_with('?')
            || trimmed.contains(':')
        {
            return;
        }
        let leading = raw.len() - raw.trim_start().len();
        let start = parent.range_value().start + leading;
        emit(trimmed, start, start + trimmed.len());
        return;
    }

    // No explicit parent: a dotted name inherits from everything before the last segment.
    if let Some((parent, _)) = style_name.rsplit_once('.') {
        if parent.is_empty() {
            return;
        }
        let leading = raw_name.len() - raw_name.trim_start().len();
        let start = name_start + leading;
        emit(parent, start, start + parent.len());
    }
}

/// Strip the `@+id/` / `@id/` prefix from a Navigation id reference.
fn navigation_id(value: &str) -> Option<String> {
    value
        .trim()
        .strip_prefix("@+id/")
        .or_else(|| value.trim().strip_prefix("@id/"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Parse a `res/navigation/*.xml` graph into SafeArgs destinations. Nested graphs are walked
/// with `descendants`, so a destination inside an `<include>`/nested `<navigation>` is found.
/// Only direct `<action>`/`<argument>` children belong to a destination, matching what the
/// SafeArgs plugin generates for `<Dest>Directions` / `<Dest>Args`.
pub fn parse_navigation_graph(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text: &str,
    out: &mut Vec<NavigationDestination>,
) {
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return;
    };
    for node in doc.descendants().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        if tag != "fragment" && tag != "dialog" {
            continue;
        }
        let attr = |ns: &str, name: &str| {
            node.attributes()
                .find(|a| a.namespace() == Some(ns) && a.name() == name)
                .map(|a| a.value().trim().to_string())
                .filter(|v| !v.is_empty())
        };
        let mut actions = Vec::new();
        let mut arguments = Vec::new();
        for child in node.children().filter(|c| c.is_element()) {
            match child.tag_name().name() {
                "action" => {
                    let cattr = |ns: &str, name: &str| {
                        child
                            .attributes()
                            .find(|a| a.namespace() == Some(ns) && a.name() == name)
                            .map(|a| a.value().trim().to_string())
                            .filter(|v| !v.is_empty())
                    };
                    let id = cattr(ANDROID_NS, "id").and_then(|v| navigation_id(&v));
                    let destination = cattr(APP_NS, "destination")
                        .and_then(|v| navigation_id(&v));
                    if id.is_some() || destination.is_some() {
                        actions.push(NavigationAction { id, destination });
                    }
                }
                "argument" => {
                    let cattr = |ns: &str, name: &str| {
                        child
                            .attributes()
                            .find(|a| a.namespace() == Some(ns) && a.name() == name)
                            .map(|a| a.value().trim().to_string())
                            .filter(|v| !v.is_empty())
                    };
                    let Some(name) = cattr(ANDROID_NS, "name") else {
                        continue;
                    };
                    let nullable = cattr(APP_NS, "nullable")
                        .or_else(|| cattr(ANDROID_NS, "nullable"))
                        .is_some_and(|v| v == "true");
                    arguments.push(NavigationArgument {
                        name,
                        arg_type: cattr(APP_NS, "argType")
                            .or_else(|| cattr(ANDROID_NS, "argType")),
                        default_value: cattr(ANDROID_NS, "defaultValue"),
                        nullable,
                    });
                }
                _ => {}
            }
        }
        out.push(NavigationDestination {
            module_id,
            namespace: namespace.map(|s| s.to_string()),
            file: path.to_path_buf(),
            id: attr(ANDROID_NS, "id").and_then(|v| navigation_id(&v)),
            class_name: attr(ANDROID_NS, "name"),
            actions,
            arguments,
        });
    }
}

fn parse_xml_ids(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text: &str,
    out: &mut Vec<ResourceEntry>,
) {
    // Avoid a full XML parse when the file cannot declare any id.
    if !text.contains("@+id/") {
        return;
    }
    let Ok(doc) = roxmltree::Document::parse(text) else {
        return;
    };
    let line_starts = compute_line_starts(text);

    for node in doc.descendants().filter(|n| n.is_element()) {
        for attr in node.attributes() {
            // Design-time `tools:` namespace attributes are not real resources.
            if attr.namespace() == Some(TOOLS_NS) {
                continue;
            }
            // A bare `id="..."` (or `app:id`) is not the Android id attribute; only
            // `android:id` declares `R.id`. Other namespaced attributes may still carry
            // `@+id/` (`android:layout_below="@+id/header"`, `app:...="@+id/x"`).
            if attr.name() == "id" && attr.namespace() != Some(ANDROID_NS) {
                continue;
            }
            if let Some(id_name) = attr.value().strip_prefix("@+id/") {
                let id_name = id_name.trim();
                if id_name.is_empty() {
                    continue;
                }
                let (line, col) = offset_to_line_col(&line_starts, node.range().start);
                let value_range = attr.range_value();
                let name_start = value_range.start + "@+id/".len();
                out.push(ResourceEntry {
                    module_id,
                    namespace: namespace.map(|s| s.to_string()),
                    kind: ResourceKind::Id,
                    name: id_name.to_string(),
                    file: path.to_path_buf(),
                    line,
                    col,
                    value_preview: None,
                    name_span: Some(ResourceNameSpan {
                        start_byte: name_start,
                        end_byte: name_start + id_name.len(),
                    }),
                });
            }
        }
    }
}

/// Index `@type/name`, `@+id/name` and `?attr/name` references in XML text (manifest, layouts,
/// menus, values, preferences, ...). Framework (`@android:...`) and foreign-package references
/// are skipped: they cannot resolve to this workspace's `R`.
fn parse_xml_references(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text: &str,
    out: &mut Vec<ResourceReference>,
    text_node_values: bool,
) {
    if !text.contains('@') && !text.contains('?') {
        return;
    }
    let line_starts = compute_line_starts(text);
    // Value ranges of attributes in the `tools:` namespace. Parsing once is both cheaper than
    // resolving prefixes per token and correct for inherited `xmlns:` bindings on ancestors.
    let mut tools_ranges: Vec<(usize, usize)> = roxmltree::Document::parse(text)
        .map(|doc| {
            doc.descendants()
                .filter(|n| n.is_element())
                .flat_map(|n| n.attributes())
                .filter(|a| a.namespace() == Some(TOOLS_NS))
                .map(|a| {
                    let r = a.range_value();
                    (r.start, r.end)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    tools_ranges.sort_unstable();
    let in_tools_attr = |pos: usize| -> bool {
        let next = tools_ranges.partition_point(|&(start, _)| start <= pos);
        next > 0 && pos < tools_ranges[next - 1].1
    };
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut in_comment = false;
    while i < bytes.len() {
        if in_comment {
            if bytes[i..].starts_with(b"-->") {
                in_comment = false;
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            in_comment = true;
            i += 4;
            continue;
        }
        if bytes[i..].starts_with(b"<![CDATA[") {
            i = text[i + 9..]
                .find("]]>")
                .map(|p| i + 9 + p + 3)
                .unwrap_or(bytes.len());
            continue;
        }
        let b = bytes[i];
        if b == b'@' || b == b'?' {
            let prev = if i == 0 { b'>' } else { bytes[i - 1] };
            let prev_ok = matches!(
                prev,
                b'"' | b'\''
                    | b'>'
                    | b' '
                    | b'\t'
                    | b'\n'
                    | b'\r'
                    | b'{'
                    | b'('
                    | b','
                    | b'='
                    | b'['
                    | b'\\'
            );
            // `\@string/foo` is an escaped literal, not a resource reference. Count the
            // whole backslash run: `\\@string/foo` is an escaped backslash plus a real
            // reference.
            let escaped = i > 0
                && bytes[..i]
                    .iter()
                    .rev()
                    .take_while(|b| **b == b'\\')
                    .count()
                    % 2
                    == 1;
            if prev_ok && !escaped {
                if let Some((end, kind, name, is_decl, explicit_ns)) =
                    scan_reference_token(text, i)
                {
                    // aapt only treats a value as a reference when the WHOLE trimmed value
                    // is one: `Hello @string/name` and text-node prose are literal text
                    // that a rename must never rewrite (#460).
                    if !token_spans_whole_value(text, i, end, text_node_values) {
                        i = end;
                        continue;
                    }
                    // Design-time attributes in the `tools:` namespace are not real resource
                    // references. When the document is malformed, fall back to resolving the
                    // attribute's prefix through the bindings on its own start tag.
                    if in_tools_attr(i)
                        || (tools_ranges.is_empty()
                            && enclosing_attribute_namespace(text, i).as_deref() == Some(TOOLS_NS))
                    {
                        i = end;
                        continue;
                    }
                    let (line, col) = offset_to_line_col(&line_starts, i);
                    out.push(ResourceReference {
                        module_id,
                        // An explicit `@pkg:type/name` package is the reference's real
                        // namespace; otherwise it belongs to the calling module.
                        namespace: explicit_ns.or(namespace).map(|s| s.to_string()),
                        kind,
                        name,
                        file: path.to_path_buf(),
                        line,
                        col,
                        start_byte: i,
                        end_byte: end,
                        is_declaration: is_decl,
                    });
                    i = end;
                    continue;
                }
            }
        }
        i += 1;
    }
}

/// Namespace URI bound to the prefix of the XML attribute whose quoted value contains `pos`.
/// Returns `None` for an unprefixed attribute or an undeclared prefix.
fn enclosing_attribute_namespace(text: &str, pos: usize) -> Option<String> {
    let name = enclosing_attribute_name(text, pos)?;
    let (prefix, _) = name.split_once(':')?;
    // Attribute values cannot contain a raw `<`, so the nearest one starts this element.
    let tag_start = text[..pos].rfind('<')?;
    let tag_end = pos + text[pos..].find('>')?;
    let tag = &text[tag_start..tag_end];
    let decl = format!("xmlns:{prefix}");
    let mut search = 0usize;
    while let Some(rel) = tag[search..].find(&decl) {
        let i = search + rel;
        // Require an exact attribute name (`xmlns:tl`, not `xmlns:tlx`).
        let after = tag[i + decl.len()..].trim_start();
        if let Some(rest) = after.strip_prefix('=') {
            let rest = rest.trim_start();
            if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let value = &rest[1..];
                if let Some(end) = value.find(q) {
                    return Some(value[..end].to_string());
                }
            }
        }
        search = i + decl.len();
    }
    None
}

/// Name of the XML attribute whose quoted value contains `pos`, if any.
fn enclosing_attribute_name(text: &str, pos: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'"' | b'\'' => {
                let between = &text[i + 1..pos];
                if between.contains('<') || between.contains('>') {
                    return None;
                }
                let mut start = i;
                // `attr="value"`: skip the `=` (and whitespace) between name and quote.
                while start > 0
                    && (bytes[start - 1] == b'=' || bytes[start - 1].is_ascii_whitespace())
                {
                    start -= 1;
                }
                let name_end = start;
                while start > 0
                    && (bytes[start - 1].is_ascii_alphanumeric()
                        || matches!(bytes[start - 1], b'_' | b':' | b'.' | b'-'))
                {
                    start -= 1;
                }
                return Some(&text[start..name_end]);
            }
            b'<' => return None,
            _ => {}
        }
    }
    None
}

/// Byte range of the XML attribute value or text node containing `pos`, and whether it is
/// an attribute value (quoted) rather than element text.
fn enclosing_value_bounds(text: &str, pos: usize) -> (usize, usize, bool) {
    let bytes = text.as_bytes();
    let mut start = 0usize;
    let mut is_attr = false;
    let mut i = pos;
    while i > 0 {
        i -= 1;
        match bytes[i] {
            b'"' | b'\'' => {
                start = i + 1;
                is_attr = true;
                break;
            }
            b'>' | b'<' => {
                start = i + 1;
                break;
            }
            _ => {}
        }
    }
    let mut end = bytes.len();
    let mut j = pos;
    while j < bytes.len() {
        match bytes[j] {
            b'"' | b'\'' | b'<' => {
                end = j;
                break;
            }
            _ => {}
        }
        j += 1;
    }
    (start, end, is_attr)
}

/// Whether the token `start..end` is the whole trimmed value (allowing an even run of
/// escaped backslashes before it, e.g. `\\\\@string/foo`). Element text is only a value in
/// values XML: layout text nodes are literal prose, never references.
fn token_spans_whole_value(text: &str, start: usize, end: usize, text_node_values: bool) -> bool {
    let (vs, ve, is_attr) = enclosing_value_bounds(text, start);
    if !is_attr && !text_node_values {
        return false;
    }
    let value = &text[vs..ve];
    let token = &text[start..end];
    let trimmed = value.trim();
    if trimmed == token {
        return true;
    }
    let trimmed_start = vs + (value.len() - value.trim_start().len());
    if start < trimmed_start {
        return false;
    }
    let prefix = &text[trimmed_start..start];
    !prefix.is_empty()
        && prefix.bytes().all(|b| b == b'\\')
        && prefix.len() % 2 == 0
        && trimmed.get(prefix.len()..) == Some(token)
}

/// Parse one `@...` / `?...` token starting at `start`.
/// Returns `(end_byte, kind, name, is_declaration, explicit_package)`; framework references
/// (`@android:...`) are rejected, while other explicit packages are returned so the caller
/// can keep those that belong to a workspace namespace.
fn scan_reference_token<'a>(
    text: &'a str,
    start: usize,
) -> Option<(usize, ResourceKind, String, bool, Option<&'a str>)> {
    let bytes = text.as_bytes();
    let mut j = start + 1;
    let mut is_decl = false;
    if bytes.get(j) == Some(&b'+') {
        is_decl = true;
        j += 1;
    }
    while j < bytes.len() {
        let b = bytes[j];
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'/' | b'-' | b'*') {
            j += 1;
        } else {
            break;
        }
    }
    // Trim trailing separator punctuation (e.g. `@string/foo.` at the end of a sentence).
    while j > start + 1 && matches!(bytes[j - 1], b'.' | b'-' | b':' | b'/') {
        j -= 1;
    }
    let token = &text[start..j];
    let prefix = token.chars().next()?;
    let body = &token[1..];
    if body.is_empty() {
        return None;
    }

    if prefix == '@' {
        let body = body.strip_prefix('+').unwrap_or(body);
        if body == "null" || body == "empty" || body == "id" {
            return None;
        }
        let (type_part, name) = body.split_once('/')?;
        let (package, type_name) = match type_part.split_once(':') {
            Some((pkg, ty)) => (Some(pkg.trim_start_matches('*')), ty),
            None => (None, type_part),
        };
        if let Some(pkg) = package {
            if pkg == "android" || pkg == "*android" {
                return None;
            }
        }
        if name.is_empty() {
            return None;
        }
        let kind = ResourceKind::from_r_class_name(type_name)?;
        return Some((j, kind, name.to_string(), is_decl, package));
    }

    // `?attr/foo`, `?foo`, `?android:attr/foo`, `?com.example:attr/foo`
    let (package, rest) = match body.split_once(':') {
        Some((pkg, rest)) => (Some(pkg.trim_start_matches('*')), rest),
        None => (None, body),
    };
    if let Some(pkg) = package {
        if pkg == "android" || pkg == "*android" {
            return None;
        }
    }
    let name = rest.strip_prefix("attr/").unwrap_or(rest);
    if name.is_empty() {
        return None;
    }
    Some((j, ResourceKind::Attr, name.to_string(), false, package))
}

/// Declare the `@+id/...` tokens found in values XML text nodes.
fn parse_values_text_ids(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text: &str,
    doc: &roxmltree::Document<'_>,
    line_starts: &[usize],
    out: &mut Vec<ResourceEntry>,
) {
    if !text.contains("@+id/") {
        return;
    }
    let mut seen: FxHashSet<String> = out
        .iter()
        .filter(|e| e.kind == ResourceKind::Id && e.file == path)
        .map(|e| e.name.clone())
        .collect();
    for node in doc.descendants().filter(|n| n.is_text()) {
        let Some(value) = node.text() else { continue };
        let base = node.range().start;
        let mut search = 0usize;
        while let Some(rel) = value[search..].find("@+id/") {
            let at = base + search + rel;
            search += rel + "@+id/".len();
            let Some((_, ResourceKind::Id, name, is_decl, _)) = scan_reference_token(text, at)
            else {
                continue;
            };
            if !is_decl || name.is_empty() || !seen.insert(name.clone()) {
                continue;
            }
            let (line, col) = offset_to_line_col(line_starts, at);
            let name_start = at + "@+id/".len();
            let name_end = name_start + name.len();
            out.push(ResourceEntry {
                module_id,
                namespace: namespace.map(|s| s.to_string()),
                kind: ResourceKind::Id,
                name,
                file: path.to_path_buf(),
                line,
                col,
                value_preview: None,
                name_span: Some(ResourceNameSpan {
                    start_byte: name_start,
                    end_byte: name_end,
                }),
            });
        }
    }
}

fn compute_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn offset_to_line_col(line_starts: &[usize], offset: usize) -> (u32, u32) {
    let line = match line_starts.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    let col = offset.saturating_sub(line_starts[line]);
    (line as u32, col as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn indexes_strings_colors_drawables_and_layout_ids() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::create_dir_all(res.join("drawable")).unwrap();
        std::fs::create_dir_all(res.join("layout")).unwrap();

        std::fs::write(
            res.join("values/strings.xml"),
            r#"<resources>
    <string name="app_name">Now in Android</string>
    <color name="brand_primary">#FF6200EE</color>
</resources>"#,
        )
        .unwrap();
        std::fs::write(res.join("drawable/ic_bookmark.xml"), "<vector/>").unwrap();
        std::fs::write(
            res.join("layout/activity_main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/root_container"/>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(
            0,
            Some("com.example.app".to_string()),
            vec![res.clone()],
        )]);

        let app_name = idx.lookup(
            Some("com.example.app"),
            ResourceKind::String,
            "app_name",
            &[0],
        );
        assert_eq!(app_name.len(), 1);
        assert_eq!(app_name[0].line, 1);
        assert_eq!(app_name[0].value_preview.as_deref(), Some("Now in Android"));

        let ic = idx.lookup(None, ResourceKind::Drawable, "ic_bookmark", &[0]);
        assert_eq!(ic.len(), 1);

        let id = idx.lookup(None, ResourceKind::Id, "root_container", &[0]);
        assert_eq!(id.len(), 1);
    }

    #[test]
    fn navigation_graph_destinations_actions_and_arguments_are_indexed() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("navigation")).unwrap();
        let graph = res.join("navigation/nav_graph.xml");
        std::fs::write(
            &graph,
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto"
    android:id="@+id/nav_graph">
  <fragment android:id="@+id/homeFragment"
      android:name="com.example.app.home.HomeFragment">
    <action android:id="@+id/action_homeFragment_to_detailFragment"
        app:destination="@id/detailFragment" />
    <argument android:name="userId" app:argType="string" />
    <argument android:name="count" app:argType="integer"
        android:defaultValue="0" />
    <argument android:name="optional" app:argType="long"
        app:nullable="true" />
  </fragment>
  <dialog android:id="@+id/detailFragment"
      android:name="com.example.app.detail.DetailDialog">
    <argument android:name="item" app:argType="com.example.model.Item" />
  </dialog>
</navigation>"#,
        )
        .unwrap();

        let mut idx = AndroidResourceIndex::build(&[(
            7,
            Some("com.example.app".to_string()),
            vec![res.clone()],
        )]);
        assert_eq!(idx.navigation.len(), 2, "one entry per destination");
        let home = idx
            .navigation
            .iter()
            .find(|d| d.id.as_deref() == Some("homeFragment"))
            .expect("home destination");
        assert_eq!(
            home.class_name.as_deref(),
            Some("com.example.app.home.HomeFragment")
        );
        assert_eq!(home.module_id, 7);
        assert_eq!(
            home.actions[0].id.as_deref(),
            Some("action_homeFragment_to_detailFragment")
        );
        assert_eq!(home.actions[0].destination.as_deref(), Some("detailFragment"));
        assert_eq!(home.arguments[0].name, "userId");
        assert_eq!(home.arguments[0].arg_type.as_deref(), Some("string"));
        assert_eq!(home.arguments[1].default_value.as_deref(), Some("0"));
        assert!(home.arguments[2].nullable);
        let dialog = idx
            .navigation
            .iter()
            .find(|d| d.id.as_deref() == Some("detailFragment"))
            .expect("dialog destination");
        // SafeArgs generates the same `<Dest>Args` / `<Dest>Directions` surface for a
        // `<dialog>` as for a `<fragment>` (the tag name is never consulted), so the dialog
        // destination is indexed exactly like the fragment above (#553).
        assert_eq!(
            dialog.class_name.as_deref(),
            Some("com.example.app.detail.DetailDialog")
        );
        assert_eq!(dialog.arguments[0].name, "item");

        // Incremental edits replace the file's destinations instead of duplicating them.
        std::fs::write(
            &graph,
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android">
  <fragment android:id="@+id/homeFragment" android:name="com.example.app.Home" />
</navigation>"#,
        )
        .unwrap();
        idx.update_file(7, Some("com.example.app"), &graph);
        assert_eq!(idx.navigation.len(), 1);
        assert!(idx.navigation[0].actions.is_empty());
        assert!(idx.navigation[0].arguments.is_empty());

        idx.remove_file(&graph);
        assert!(idx.navigation.is_empty());
    }

    #[test]
    fn resource_kind_all_covers_every_r_class() {
        let names: Vec<&str> = ResourceKind::ALL
            .iter()
            .map(|k| k.as_r_class_name())
            .collect();
        assert_eq!(
            names.len(),
            24,
            "ResourceKind gained/lost a variant: update ResourceKind::ALL"
        );
        let unique: FxHashSet<&str> = names.iter().copied().collect();
        assert_eq!(
            unique.len(),
            names.len(),
            "duplicate entry in ResourceKind::ALL"
        );
        for name in names {
            assert_eq!(
                ResourceKind::from_r_class_name(name).map(|k| k.as_r_class_name()),
                Some(name),
            );
        }
    }

    #[test]
    fn indexes_fraction_values_and_references() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::create_dir_all(res.join("layout")).unwrap();
        std::fs::write(
            res.join("values/fractions.xml"),
            r#"<resources>
    <fraction name="guideline_start">0%</fraction>
    <fraction name="guideline_end">100%</fraction>
</resources>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("layout/activity_main.xml"),
            r#"<View xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto"
    app:layout_constraintGuide_percent="@fraction/guideline_start"/>"#,
        )
        .unwrap();

        let idx =
            AndroidResourceIndex::build(&[(0, Some("com.example.app".to_string()), vec![res])]);

        let start = idx.lookup(None, ResourceKind::Fraction, "guideline_start", &[0]);
        assert_eq!(start.len(), 1, "values <fraction> must be indexed");
        assert_eq!(start[0].value_preview.as_deref(), Some("0%"));
        let end = idx.lookup(None, ResourceKind::Fraction, "guideline_end", &[0]);
        assert_eq!(end.len(), 1);

        let refs = idx.references_to(None, ResourceKind::Fraction, "guideline_start", false);
        assert_eq!(
            refs.len(),
            1,
            "@fraction/... must be recorded as a reference"
        );
        assert_eq!(refs[0].name, "guideline_start");
    }

    #[test]
    fn styleable_attr_children_register_attr_without_format() {
        // Regression for #309: aapt compiles every `<attr>` child of a styleable into
        // `R.attr`, not just the ones carrying an explicit `format=`.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::write(
            res.join("values/attrs.xml"),
            r#"<resources>
    <declare-styleable name="PirPlatformIconsView">
        <attr name="pirPlatformsVisible">
            <flag name="ios" value="1"/>
            <flag name="android" value="2"/>
        </attr>
        <attr name="placeholder"/>
        <attr name="android:frameworkAttr"/>
        <attr name="formatted" format="color"/>
    </declare-styleable>
</resources>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(0, None, vec![res])]);
        for name in ["pirPlatformsVisible", "placeholder", "formatted"] {
            assert_eq!(
                idx.lookup(None, ResourceKind::Attr, name, &[0]).len(),
                1,
                "R.attr.{name} must exist"
            );
        }
        assert_eq!(
            idx.lookup(
                None,
                ResourceKind::Styleable,
                "PirPlatformIconsView_pirPlatformsVisible",
                &[0]
            )
            .len(),
            1
        );
        assert!(
            idx.lookup(None, ResourceKind::Attr, "android_frameworkAttr", &[0])
                .is_empty()
        );
    }

    #[test]
    fn indexes_styleables_menu_ids_namespaces_and_animator_distinctly() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        for d in [
            "values",
            "menu",
            "layout",
            "anim",
            "animator",
            "navigation",
            "drawable",
        ] {
            std::fs::create_dir_all(res.join(d)).unwrap();
        }
        std::fs::write(
            res.join("values/attrs.xml"),
            r#"<resources>
    <declare-styleable name="Badge">
        <attr name="badgeColor" format="color"/>
        <attr name="android:textColor"/>
    </declare-styleable>
</resources>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("menu/main.xml"),
            r#"<menu xmlns:android="http://schemas.android.com/apk/res/android">
    <item android:id="@+id/action_search"/>
</menu>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    android:id="@+id/real_root"
    android:layout_below="@+id/header"
    tools:id="@+id/fake_tools_id"/>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("navigation/nav.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android"><fragment android:id="@+id/nav_fragment"/></navigation>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("drawable/sel.xml"),
            r#"<selector xmlns:android="http://schemas.android.com/apk/res/android"><item android:id="@+id/drawable_state"/></selector>"#,
        )
        .unwrap();
        std::fs::write(res.join("anim/fade.xml"), "<alpha/>").unwrap();
        std::fs::write(res.join("animator/flip.xml"), "<objectAnimator/>").unwrap();

        let idx = AndroidResourceIndex::build(&[(0, None, vec![res.clone()])]);

        assert_eq!(
            idx.lookup(None, ResourceKind::Styleable, "Badge_badgeColor", &[0])
                .len(),
            1
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Attr, "badgeColor", &[0])
                .len(),
            1
        );
        assert!(
            idx.lookup(None, ResourceKind::Attr, "android_textColor", &[0])
                .is_empty()
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Id, "action_search", &[0])
                .len(),
            1
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Id, "real_root", &[0]).len(),
            1
        );
        assert_eq!(idx.lookup(None, ResourceKind::Id, "header", &[0]).len(), 1);
        assert!(
            idx.lookup(None, ResourceKind::Id, "fake_tools_id", &[0])
                .is_empty()
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Id, "nav_fragment", &[0])
                .len(),
            1
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Id, "drawable_state", &[0])
                .len(),
            1
        );

        assert!(
            idx.lookup(None, ResourceKind::Anim, "flip", &[0])
                .is_empty()
        );
        assert_eq!(
            idx.lookup(None, ResourceKind::Animator, "flip", &[0]).len(),
            1
        );
        assert_eq!(idx.lookup(None, ResourceKind::Anim, "fade", &[0]).len(), 1);
    }

    #[test]
    fn layout_binding_honours_tools_view_binding_ignore() {
        // Regression for #311: AGP skips a layout whose root opts out of view binding.
        let ignored = r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    tools:viewBindingIgnore="true">
    <TextView android:id="@+id/title"/>
</FrameLayout>"#;
        let info = parse_layout_binding_text(ignored).expect("valid layout");
        assert!(info.ignored);

        let normal = r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    tools:viewBindingIgnore="false">
    <TextView android:id="@+id/title"/>
</FrameLayout>"#;
        assert!(!parse_layout_binding_text(normal).unwrap().ignored);
    }

    /// #461: a DataBinding `<layout>` exposes its `<variable>`s (with `<import>` types
    /// resolved to FQNs) instead of dropping everything inside `<data>`.
    #[test]
    fn layout_binding_extracts_data_variables_and_imports() {
        let info = parse_layout_binding_text(
            r#"<layout xmlns:android="http://schemas.android.com/apk/res/android">
    <data>
        <import type="com.example.model.User"/>
        <import type="com.example.model.Address" alias="Addr"/>
        <variable name="user" type="User"/>
        <variable name="address" type="Addr?"/>
        <variable name="raw" type="kotlin.String"/>
    </data>
    <TextView android:id="@+id/title"/>
</layout>"#,
        )
        .unwrap();
        let vars: Vec<(&str, &str)> = info
            .variables
            .iter()
            .map(|v| (v.name.as_str(), v.ty.as_str()))
            .collect();
        assert_eq!(
            vars,
            vec![
                ("user", "com.example.model.User"),
                ("address", "com.example.model.Address?"),
                ("raw", "kotlin.String"),
            ]
        );
        assert_eq!(info.fields.len(), 1, "data ids are not view fields");
    }

    #[test]
    fn indexes_ids_from_every_xml_resource_dir() {
        // Regression for #42: aapt collects `@+id` from any XML resource, not just
        // layout/menu/navigation/drawable (e.g. preferences in `res/xml` or `res/animator`).
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        for d in [
            "xml",
            "animator",
            "anim",
            "transition",
            "interpolator",
            "font",
        ] {
            std::fs::create_dir_all(res.join(d)).unwrap();
        }
        std::fs::write(
            res.join("xml/prefs.xml"),
            r#"<PreferenceScreen xmlns:android="http://schemas.android.com/apk/res/android">
    <Preference android:id="@+id/pref_id" android:key="k"/>
</PreferenceScreen>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("animator/with_id.xml"),
            r#"<objectAnimator xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/anim_id"/>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("anim/with_id.xml"),
            r#"<alpha xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/anim_res_id"/>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("transition/with_id.xml"),
            r#"<transitionSet xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/transition_id"/>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("interpolator/with_id.xml"),
            r#"<accelerateInterpolator xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/interpolator_id"/>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("font/font_family.xml"),
            r#"<font-family xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/font_id"/>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(0, None, vec![res.clone()])]);

        for id in [
            "pref_id",
            "anim_id",
            "anim_res_id",
            "transition_id",
            "interpolator_id",
            "font_id",
        ] {
            assert_eq!(
                idx.lookup(None, ResourceKind::Id, id, &[0]).len(),
                1,
                "R.id.{id} must be indexed"
            );
        }
        // `res/animator/with_id.xml` must not leak into R.anim and vice versa.
        assert!(
            idx.lookup(None, ResourceKind::Anim, "anim_id", &[0])
                .is_empty()
        );
        assert!(
            idx.lookup(None, ResourceKind::Animator, "anim_res_id", &[0])
                .is_empty()
        );
    }

    #[test]
    fn id_attributes_respect_xml_namespaces() {
        // Regression for #6: `tools:id` and a bare `id=` are not `R.id`, while `@+id/` on
        // app-namespace (and other android-namespaced) attributes is a real id declaration.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("layout")).unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto"
    xmlns:tools="http://schemas.android.com/tools"
    android:id="@+id/android_id"
    app:customAttr="@+id/app_id"
    android:layout_below="@+id/below_id"
    tools:id="@+id/tools_id"
    id="@+id/bare_id"/>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(0, None, vec![res.clone()])]);
        for id in ["android_id", "app_id", "below_id"] {
            assert_eq!(idx.lookup(None, ResourceKind::Id, id, &[0]).len(), 1);
        }
        assert!(
            idx.lookup(None, ResourceKind::Id, "tools_id", &[0])
                .is_empty()
        );
        assert!(
            idx.lookup(None, ResourceKind::Id, "bare_id", &[0])
                .is_empty()
        );
    }

    #[test]
    fn tools_attribute_filter_uses_namespace_not_prefix() {
        // #379: prefixes are arbitrary aliases, so `tl:` bound to the tools namespace is
        // design-time-only while a `tools:` prefix bound elsewhere is a real reference.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("layout")).unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tl="http://schemas.android.com/tools"
    xmlns:tools="http://example.com/not-tools"
    tl:text="@string/aliased_tools"
    tools:text="@string/real_reference"
    tl:id="@+id/tools_only_id"
    android:id="@+id/real_id"/>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(0, Some("com.example".to_string()), vec![res])]);
        assert!(
            idx.references_to(None, ResourceKind::String, "aliased_tools", false)
                .is_empty(),
            "`tl:` is bound to the tools namespace"
        );
        assert_eq!(
            idx.references_to(None, ResourceKind::String, "real_reference", false)
                .len(),
            1,
            "`tools:` here is not the tools namespace"
        );
        assert!(
            idx.lookup(None, ResourceKind::Id, "tools_only_id", &[0])
                .is_empty()
        );
        assert_eq!(idx.lookup(None, ResourceKind::Id, "real_id", &[0]).len(), 1);
    }

    #[test]
    fn indexes_xml_resource_references_from_manifest_and_resources() {
        // Regression for #43: `@string/app_name` in AndroidManifest.xml and layouts must be
        // part of the reference index so findReferences on R.string.app_name is bidirectional.
        let tmp = tempdir().unwrap();
        let main = tmp.path().join("app/src/main");
        let res = main.join("res");
        for d in ["values", "layout"] {
            std::fs::create_dir_all(res.join(d)).unwrap();
        }
        let manifest_text = r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:label="@string/app_name" android:icon="@mipmap/ic_launcher"/>
</manifest>"#;
        std::fs::write(main.join("AndroidManifest.xml"), manifest_text).unwrap();
        std::fs::write(
            res.join("values/strings.xml"),
            r#"<resources xmlns:tools="http://schemas.android.com/tools">
    <string name="app_name">Now in Android</string>
    <color name="brand_alias">@color/brand</color>
    <string name="tools_only" tools:ignore="@string/ignored_by_tools">x</string>
</resources>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    android:text="@string/app_name"
    android:background="?attr/colorPrimary"
    tools:text="@string/tools_fake"
    android:hint="@android:string/ok"/>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build(&[(0, Some("com.example".to_string()), vec![res])]);

        let app_name =
            idx.references_to(Some("com.example"), ResourceKind::String, "app_name", true);
        assert_eq!(app_name.len(), 2, "manifest + layout: {app_name:?}");
        assert!(
            app_name
                .iter()
                .any(|r| r.file.ends_with("AndroidManifest.xml"))
        );
        assert!(app_name.iter().any(|r| r.file.ends_with("layout/main.xml")));
        assert!(
            app_name
                .iter()
                .all(|r| r.namespace.as_deref() == Some("com.example"))
        );

        let manifest_ref = app_name
            .iter()
            .find(|r| r.file.ends_with("AndroidManifest.xml"))
            .unwrap();
        assert_eq!(manifest_ref.line, 1);
        assert_eq!(
            &manifest_text[manifest_ref.start_byte..manifest_ref.end_byte],
            "@string/app_name"
        );
        let at = idx
            .reference_at(&manifest_ref.file, manifest_ref.start_byte + 2)
            .expect("go-to-definition from an XML reference");
        assert_eq!(at.kind, ResourceKind::String);
        assert_eq!(at.name, "app_name");

        assert_eq!(
            idx.references_to(None, ResourceKind::Color, "brand", false)
                .len(),
            1
        );
        assert_eq!(
            idx.references_to(None, ResourceKind::Attr, "colorPrimary", false)
                .len(),
            1
        );
        assert_eq!(
            idx.references_to(None, ResourceKind::Mipmap, "ic_launcher", false)
                .len(),
            1
        );
        // `tools:` attributes are design-time only; framework refs are not workspace refs.
        assert!(
            idx.references_to(None, ResourceKind::String, "tools_fake", false)
                .is_empty()
        );
        assert!(
            idx.references_to(None, ResourceKind::String, "ignored_by_tools", false)
                .is_empty()
        );
        assert!(
            idx.references_to(None, ResourceKind::String, "ok", false)
                .is_empty()
        );
    }

    #[test]
    fn indexes_a_manifest_without_any_res_directory() {
        // #431: a variant/source set can own an AndroidManifest.xml and no `res/` at all.
        let tmp = tempdir().unwrap();
        let main = tmp.path().join("app/src/debug");
        std::fs::create_dir_all(&main).unwrap();
        let manifest = main.join("AndroidManifest.xml");
        std::fs::write(
            &manifest,
            r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android">
    <application android:label="@string/app_name" android:icon="@mipmap/ic_launcher"/>
</manifest>"#,
        )
        .unwrap();

        let idx = AndroidResourceIndex::build_with_manifests(
            &[],
            &[(0, Some("com.example".to_string()), manifest)],
        );

        assert!(idx.entries.is_empty(), "a manifest defines no resources");
        let app_name =
            idx.references_to(Some("com.example"), ResourceKind::String, "app_name", true);
        assert_eq!(app_name.len(), 1, "{app_name:?}");
        assert!(app_name[0].file.ends_with("AndroidManifest.xml"));
        assert_eq!(app_name[0].line, 1);
        assert_eq!(
            idx.references_to(
                Some("com.example"),
                ResourceKind::Mipmap,
                "ic_launcher",
                true
            )
            .len(),
            1
        );
    }

    #[test]
    fn indexes_bare_and_implicit_style_parent_references() {
        // Regression for #308: aapt accepts `parent="X"` without `@style/`, and a dotted
        // style name implicitly inherits from the name minus its last segment.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        let styles = r#"<resources xmlns:android="http://schemas.android.com/apk/res/android">
    <style name="Base.LightTheme"/>
    <style name="LightTheme" parent="Base.LightTheme"/>
    <style name="LightSettingsTheme" parent="LightTheme"/>
    <style name="LightTheme.YouTube"/>
    <style name="FrameworkChild" parent="android:Theme.Material.Light"/>
    <style name="NoParent" parent=""/>
</resources>"#;
        let path = res.join("values/styles.xml");
        std::fs::write(&path, styles).unwrap();

        let idx =
            AndroidResourceIndex::build(&[(0, Some("com.example.app".to_string()), vec![res])]);

        let base = idx.references_to(None, ResourceKind::Style, "Base_LightTheme", false);
        assert_eq!(base.len(), 1, "dotted parent must normalize like R.style: {base:?}");
        assert_eq!(
            &styles[base[0].start_byte..base[0].end_byte],
            "Base.LightTheme"
        );

        let light = idx.references_to(None, ResourceKind::Style, "LightTheme", false);
        assert_eq!(light.len(), 2, "explicit + implicit parent: {light:?}");
        assert!(
            light
                .iter()
                .all(|r| &styles[r.start_byte..r.end_byte] == "LightTheme")
        );

        // `android:` parents are framework references; `parent=""` disables inheritance.
        assert!(
            idx.references_to(None, ResourceKind::Style, "Theme_Material_Light", false)
                .is_empty()
        );
        assert!(
            idx.references_to(None, ResourceKind::Style, "NoParent", false)
                .is_empty()
        );

        // The parent value resolves back to the reference for go-to-definition.
        let at = idx
            .reference_at(&path, light[0].start_byte)
            .expect("reference at parent value");
        assert_eq!(at.kind, ResourceKind::Style);
        assert_eq!(at.name, "LightTheme");
    }

    /// #344: the Compose `Res` scan must read values XML through the caller's overlay so an
    /// unsaved buffer edit is synthesized exactly like a saved one.
    #[test]
    fn compose_scan_uses_overlay_text_for_values_xml() {
        let tmp = tempdir().unwrap();
        let compose = tmp.path().join("composeResources");
        let values = compose.join("values");
        std::fs::create_dir_all(&values).unwrap();
        let strings = values.join("strings.xml");
        std::fs::write(
            &strings,
            r#"<resources><string name="disk_name">Disk</string></resources>"#,
        )
        .unwrap();
        let buffer = r#"<resources><string name="buffer_name">Buffer</string></resources>"#;
        let entries = scan_compose_resources_with(&[compose], &|path| {
            if path == strings {
                Some(buffer.to_string())
            } else {
                std::fs::read_to_string(path).ok()
            }
        });
        assert!(
            entries
                .iter()
                .any(|e| e.kind == "string" && e.name == "buffer_name"),
            "{entries:?}"
        );
        assert!(
            !entries
                .iter()
                .any(|e| e.kind == "string" && e.name == "disk_name"),
            "{entries:?}"
        );
    }

    #[test]
    fn namespaces_are_indexed_for_root_and_aliased_r() {
        // Regression for #7: root `R` / `import ... R as AppR` need O(1) has_namespace.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::write(
            res.join("values/strings.xml"),
            "<resources><string name=\"x\">x</string></resources>",
        )
        .unwrap();
        let idx =
            AndroidResourceIndex::build(&[(0, Some("com.example.app".to_string()), vec![res])]);
        assert!(idx.has_namespace("com.example.app"));
        assert!(!idx.has_namespace("com.other"));
        // Non-transitive namespace lookup keeps `com.other` from seeing `com.example.app`.
        assert!(
            idx.lookup_with_mode(Some("com.other"), ResourceKind::String, "x", &[0], true)
                .is_empty()
        );
    }

    #[test]
    fn framework_short_tags_map_to_concrete_widget_types() {
        // #433: the short-tag table must mirror AGP's framework package probe, otherwise
        // standard widgets type their ViewBinding field as `android.view.View`.
        assert_eq!(
            framework_view_type("AutoCompleteTextView"),
            Some("android.widget.AutoCompleteTextView")
        );
        assert_eq!(
            framework_view_type("TextClock"),
            Some("android.widget.TextClock")
        );
        assert_eq!(
            framework_view_type("StackView"),
            Some("android.widget.StackView")
        );
        let info = parse_layout_binding_text(
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
    <AutoCompleteTextView android:id="@+id/city"/>
</LinearLayout>"#,
        )
        .unwrap();
        assert_eq!(info.fields[0].id, "city");
        assert_eq!(info.fields[0].view_type, "android.widget.AutoCompleteTextView");
    }

    #[test]
    fn incremental_update_keeps_project_namespace_references() {
        // #431: a full build keeps `@com.lib:...` because `:lib` is a workspace module, even
        // when its resources come from an AAR and it owns no indexed entries. An edit must
        // not silently drop that reference by rebuilding the allow-list from entries.
        let tmp = tempdir().unwrap();
        let app_res = tmp.path().join("app/res");
        std::fs::create_dir_all(app_res.join("layout")).unwrap();
        let layout = app_res.join("layout/screen.xml");
        let xml = r#"<View xmlns:android="http://schemas.android.com/apk/res/android"
    android:background="@com.lib:drawable/bg"/>"#;
        std::fs::write(&layout, xml).unwrap();
        // `lib` has a namespace but no `res/` directory of its own.
        let lib_res = tmp.path().join("lib/res");
        let inputs = vec![
            (0, Some("com.app".to_string()), vec![app_res]),
            (1, Some("com.lib".to_string()), vec![lib_res]),
        ];
        let mut idx = AndroidResourceIndex::build(&inputs);
        let count = |idx: &AndroidResourceIndex| {
            idx.references_to(Some("com.lib"), ResourceKind::Drawable, "bg", false)
                .len()
        };
        assert_eq!(count(&idx), 1, "full build keeps the workspace namespace ref");
        idx.update_file_with_text(0, Some("com.app"), &layout, Some(xml));
        assert_eq!(
            count(&idx),
            1,
            "incremental update must use the same allow-list as the full build"
        );
    }

    #[test]
    fn res_raw_xml_is_not_parsed_as_resource_xml() {
        // #432: aapt2 copies `res/raw` verbatim, so `@string/foo` / `@+id/x` inside it are
        // opaque bytes. Indexing them as references would let a rename rewrite the asset.
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("raw")).unwrap();
        std::fs::write(
            res.join("raw/keep.xml"),
            r#"<resources xmlns:android="http://schemas.android.com/apk/res/android">
    <string name="opaque">@string/app_name</string>
    <View android:id="@+id/opaque_id"/>
</resources>"#,
        )
        .unwrap();
        let idx =
            AndroidResourceIndex::build(&[(0, Some("com.example.app".to_string()), vec![res])]);
        assert_eq!(
            idx.lookup(None, ResourceKind::Raw, "keep", &[0]).len(),
            1,
            "the Raw entry itself must stay indexed"
        );
        assert!(
            idx.references_to(None, ResourceKind::String, "app_name", false)
                .is_empty(),
            "opaque raw assets must not be indexed as references"
        );
        assert!(
            idx.lookup(None, ResourceKind::Id, "opaque_id", &[0])
                .is_empty(),
            "opaque raw assets must not declare ids"
        );
    }

    /// #462: deleting a resource tree must filter and rebuild the maps once, not per file.
    #[test]
    fn batch_remove_rebuilds_maps_once() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::create_dir_all(res.join("layout")).unwrap();
        std::fs::write(
            res.join("values/strings.xml"),
            "<resources><string name=\"a\">@string/b</string></resources>",
        )
        .unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<View xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/x"/>"#,
        )
        .unwrap();
        let mut idx = AndroidResourceIndex::build(&[(0, Some("com.example".to_string()), vec![res.clone()])]);
        assert!(!idx.is_empty());
        REBUILD_MAPS_CALLS.with(|count| count.set(0));
        idx.remove_files(&[
            res.join("values/strings.xml"),
            res.join("layout/main.xml"),
        ]);
        assert_eq!(
            REBUILD_MAPS_CALLS.with(|count| count.get()),
            1,
            "the whole batch must rebuild once"
        );
        assert!(idx.is_empty());
        assert!(idx.references.is_empty());
    }

    /// #549: navigation is a per-file structure that can exist without any entry/reference
    /// for the same file, so a prefix removal must filter it too. The keep predicate (open
    /// buffers) is honoured, and the call reports whether anything was removed.
    #[test]
    fn prefix_remove_drops_navigation_only_files() {
        let tmp = tempdir().unwrap();
        let nav_dir = tmp.path().join("res/navigation");
        std::fs::create_dir_all(&nav_dir).unwrap();
        let graph = nav_dir.join("nav.xml");
        std::fs::write(&graph, "<navigation/>").unwrap();

        let mut idx = AndroidResourceIndex::default();
        idx.navigation.push(NavigationDestination {
            module_id: 0,
            namespace: Some("com.example".to_string()),
            file: graph.clone(),
            id: None,
            class_name: Some("com.example.HomeFragment".to_string()),
            actions: Vec::new(),
            arguments: Vec::new(),
        });

        assert!(
            !idx.remove_files_under(&[nav_dir.clone()], |_| true),
            "a kept (open-buffer) navigation file must survive and report no removal"
        );
        assert_eq!(idx.navigation.len(), 1);

        assert!(idx.remove_files_under(&[nav_dir], |_| false));
        assert!(idx.navigation.is_empty());
    }

    /// #460: a module whose resources come from an AAR owns a namespace but has no indexed
    /// entries. It must still count as a known namespace so strict lookup never falls back
    /// to another module's resource.
    #[test]
    fn has_namespace_includes_aar_backed_modules_without_entries() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("app/res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::write(
            res.join("values/strings.xml"),
            "<resources><string name=\"app_name\">App</string></resources>",
        )
        .unwrap();
        let lib_res = tmp.path().join("lib/res");
        let idx = AndroidResourceIndex::build(&[
            (0, Some("com.app".to_string()), vec![res]),
            (1, Some("com.lib".to_string()), vec![lib_res]),
        ]);
        assert!(idx.has_namespace("com.lib"));
        assert!(idx.has_namespace("com.app"));
        assert!(!idx.has_namespace("com.other"));
        assert!(
            idx.lookup_with_mode(Some("com.lib"), ResourceKind::String, "app_name", &[0], true)
                .is_empty(),
            "strict lookup must never cross into another module's namespace"
        );
    }

    /// #460: only a value that is entirely a reference is one. Compound attribute values and
    /// text-node prose are literal text that rename must not rewrite; an escaped backslash
    /// before a reference does not make it literal.
    #[test]
    fn only_whole_values_are_indexed_as_references() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::create_dir_all(res.join("layout")).unwrap();
        std::fs::write(
            res.join("values/values.xml"),
            r#"<resources>
    <string name="compound">Hello @string/name</string>
    <string name="whole">@string/real</string>
    <string name="escaped">\@string/escaped</string>
    <string name="double_escaped">\\@string/real2</string>
</resources>"#,
        )
        .unwrap();
        std::fs::write(
            res.join("layout/main.xml"),
            r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android"
    android:text="Prefix @string/name"
    android:tag="\\@string/real2">@string/text_prose</TextView>"#,
        )
        .unwrap();
        let idx = AndroidResourceIndex::build(&[(0, Some("com.example".to_string()), vec![res])]);
        let names = |idx: &AndroidResourceIndex| -> Vec<String> {
            ["name", "real", "real2", "escaped", "text_prose"]
                .into_iter()
                .filter(|n| {
                    !idx.references_to(None, ResourceKind::String, n, false)
                        .is_empty()
                })
                .map(str::to_string)
                .collect()
        };
        assert_eq!(names(&idx), vec!["real", "real2"]);
    }

    /// #460: `@+id/...` in values XML text declares `R.id`, not just a reference.
    #[test]
    fn values_xml_text_declares_ids() {
        let tmp = tempdir().unwrap();
        let res = tmp.path().join("res");
        std::fs::create_dir_all(res.join("values")).unwrap();
        std::fs::write(
            res.join("values/ids.xml"),
            r#"<resources>
    <item name="foo" type="id">@+id/foo</item>
    <style name="S"><item name="android:id">@+id/bar</item></style>
</resources>"#,
        )
        .unwrap();
        let idx = AndroidResourceIndex::build(&[(0, Some("com.example".to_string()), vec![res])]);
        assert_eq!(idx.lookup(None, ResourceKind::Id, "foo", &[0]).len(), 1);
        assert_eq!(idx.lookup(None, ResourceKind::Id, "bar", &[0]).len(), 1);
        assert!(
            idx.references_to(None, ResourceKind::Id, "foo", false)
                .iter()
                .any(|r| r.is_declaration)
        );
    }
}

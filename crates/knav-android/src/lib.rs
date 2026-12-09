use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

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
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AndroidResourceIndex {
    pub entries: Vec<ResourceEntry>,
    /// (kind, name) -> indices into `entries`
    #[serde(skip)]
    by_kind_name: FxHashMap<(ResourceKind, String), Vec<usize>>,
    /// (namespace, kind, name) -> indices into `entries`
    #[serde(skip)]
    by_ns_kind_name: FxHashMap<(String, ResourceKind, String), Vec<usize>>,
    /// All indexed namespaces for O(1) `has_namespace`.
    #[serde(skip)]
    namespaces: FxHashSet<String>,
}

impl AndroidResourceIndex {
    pub fn build(inputs: &[(u32, Option<String>, Vec<PathBuf>)]) -> Self {
        let entries: Vec<ResourceEntry> = inputs
            .par_iter()
            .flat_map(|(mod_id, ns, res_dirs)| {
                let mut local = Vec::new();
                for res_dir in res_dirs {
                    index_res_dir(*mod_id, ns.as_deref(), res_dir, &mut local);
                }
                local
            })
            .collect();

        let mut idx = Self {
            entries,
            by_kind_name: FxHashMap::default(),
            by_ns_kind_name: FxHashMap::default(),
            namespaces: FxHashSet::default(),
        };
        idx.rebuild_maps();
        idx
    }

    pub fn rebuild_maps(&mut self) {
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
    }

    /// Look up Android XML resources. When `strict_namespace` is true and `namespace` is Some,
    /// only resources belonging to that exact namespace are returned (enforcing AGP 8+ non-transitive R).
    /// Whether any indexed resource belongs to `namespace` (used for root/aliased `R`).
    pub fn has_namespace(&self, namespace: &str) -> bool {
        self.namespaces.contains(namespace)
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

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Incrementally remove all resource entries coming from `path` (e.g. deleted XML/drawable).
    pub fn remove_file(&mut self, path: &Path) {
        let canon = canon_best_effort(path);
        let before = self.entries.len();
        self.entries.retain(|e| e.file != path && e.file != canon);
        if self.entries.len() != before {
            self.rebuild_maps();
        }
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
        self.entries.retain(|e| e.file != path && e.file != canon);
        if text_override.is_some() || canon.is_file() {
            index_single_res_file(
                module_id,
                namespace,
                &canon,
                text_override,
                &mut self.entries,
            );
        }
        self.rebuild_maps();
    }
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

fn index_single_res_file(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text_override: Option<&str>,
    out: &mut Vec<ResourceEntry>,
) {
    let canon = canon_best_effort(path);
    let Some(parent_name) = canon.parent().and_then(|p| p.file_name()) else {
        return;
    };
    let folder = parent_name.to_string_lossy();
    let base_folder = folder.split('-').next().unwrap_or(&folder);

    if base_folder == "values" {
        if canon.extension().and_then(|e| e.to_str()) == Some("xml") {
            parse_values_xml(module_id, namespace, &canon, text_override, out);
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
                });
            }
        }
        if matches!(base_folder, "layout" | "menu" | "navigation" | "drawable")
            && canon.extension().and_then(|e| e.to_str()) == Some("xml")
        {
            parse_xml_ids(module_id, namespace, &canon, text_override, out);
        }
    }
}

fn index_res_dir(
    module_id: u32,
    namespace: Option<&str>,
    res_dir: &Path,
    out: &mut Vec<ResourceEntry>,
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
        index_single_res_file(module_id, namespace, entry.path(), None, out);
    }
}

fn parse_values_xml(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text_override: Option<&str>,
    out: &mut Vec<ResourceEntry>,
) {
    let owned;
    let text = match text_override {
        Some(t) => t,
        None => {
            let Ok(s) = std::fs::read_to_string(path) else {
                return;
            };
            owned = s;
            &owned
        }
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        return;
    };
    let line_starts = compute_line_starts(&text);

    for node in doc.root_element().children().filter(|n| n.is_element()) {
        let tag = node.tag_name().name();
        let Some(raw_name) = node.attribute("name") else {
            continue;
        };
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
        });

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
                });
                if child.attribute("format").is_some() && !attr_name.starts_with("android:") {
                    out.push(ResourceEntry {
                        module_id,
                        namespace: namespace.map(|s| s.to_string()),
                        kind: ResourceKind::Attr,
                        name: attr_name.replace(':', "_"),
                        file: path.to_path_buf(),
                        line: cline,
                        col: ccol,
                        value_preview: None,
                    });
                }
            }
        }
    }
}

fn parse_xml_ids(
    module_id: u32,
    namespace: Option<&str>,
    path: &Path,
    text_override: Option<&str>,
    out: &mut Vec<ResourceEntry>,
) {
    let owned;
    let text = match text_override {
        Some(t) => t,
        None => {
            let Ok(s) = std::fs::read_to_string(path) else {
                return;
            };
            owned = s;
            &owned
        }
    };
    // Avoid a full XML parse when the file cannot declare any id.
    if !text.contains("@+id/") {
        return;
    }
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        return;
    };
    let line_starts = compute_line_starts(&text);

    for node in doc.descendants().filter(|n| n.is_element()) {
        for attr in node.attributes() {
            // Design-time `tools:` namespace attributes are not real resources.
            if attr.namespace() == Some("http://schemas.android.com/tools") {
                continue;
            }
            // `@+id/` may appear on ANY attribute (`android:id`, `android:layout_below`, ...)
            if let Some(id_name) = attr.value().strip_prefix("@+id/") {
                let (line, col) = offset_to_line_col(&line_starts, node.range().start);
                out.push(ResourceEntry {
                    module_id,
                    namespace: namespace.map(|s| s.to_string()),
                    kind: ResourceKind::Id,
                    name: id_name.to_string(),
                    file: path.to_path_buf(),
                    line,
                    col,
                    value_preview: None,
                });
            }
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
}

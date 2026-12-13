//! Static Bazel discovery (v1).
//!
//! This is a *hand-rolled Starlark scanner*, not an interpreter. It reads `BUILD` /
//! `BUILD.bazel` files, `MODULE.bazel`, `WORKSPACE` and `maven_install.json` and turns every
//! JVM/Android target into one [`ModuleInfo`] (`gradle_path = "//pkg:target"`). Nothing is
//! executed and Bazel is never invoked.
//!
//! Routing precedence lives in [`crate::WorkspaceModel::discover`]:
//! Tier-1 JSON model -> Gradle settings -> Bazel root -> Gradle walk fallback.
//!
//! Documented limits (v1):
//! - `bazel-bin` / generated sources are absent (no action graph is evaluated).
//! - `.bzl` macros are not expanded; only `load()` aliases of rule names are followed.
//! - `select()` branches are not evaluated (the known literal part of a concatenation is kept).
//! - `package(default_visibility)` / `visibility` are parsed but ignored.
//! - External jars are only found when the artifact already exists in the local Maven/Gradle
//!   cache (or Bazel has already materialized it on this machine).
//! - List/dict comprehensions are skipped safely rather than evaluated.
//! - Source ownership is directory-granular ([`SourceSet::source_dirs`]): a target listing
//!   `A.kt` owns `A.kt`'s parent directory, so an undeclared sibling or a nested subpackage
//!   source can be indexed by the enclosing target.

use crate::{
    LibraryEntry, ModelTier, ModuleDep, ModuleId, ModuleInfo, SourceSet, SourceSetKind,
    WorkspaceModel,
};
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Files that make a directory a Bazel workspace root.
const BAZEL_ROOT_MARKERS: &[&str] = &[
    "WORKSPACE",
    "WORKSPACE.bazel",
    "MODULE.bazel",
    "BUILD",
    "BUILD.bazel",
    ".bazelrc",
    "maven_install.json",
];

/// True when `root` looks like a Bazel workspace root.
pub fn is_bazel_root(root: &Path) -> bool {
    BAZEL_ROOT_MARKERS
        .iter()
        .any(|marker| root.join(marker).is_file())
}

/// Instant Tier-0 Bazel discovery: scan `BUILD`/`BUILD.bazel` files and map targets.
pub fn discover_bazel(root: &Path) -> Result<WorkspaceModel> {
    let external = ExternalIndex::load(root);
    let mut targets = Vec::new();
    for (pkg, build_file) in find_build_files(root) {
        targets.extend(parse_build_file(root, &pkg, &build_file));
    }
    // Deterministic order: package, then target name. Duplicate labels are impossible in a
    // valid Bazel workspace, but keep the first one if a tree contains stale copies.
    targets
        .sort_by(|a, b| (a.pkg.as_str(), a.name.as_str()).cmp(&(b.pkg.as_str(), b.name.as_str())));
    let mut seen: FxHashSet<(String, String)> = FxHashSet::default();
    targets.retain(|t| seen.insert((t.pkg.clone(), t.name.clone())));

    // Expand srcs into concrete source directories before test/main separation.
    for t in &mut targets {
        let pkg_dir = root.join(&t.pkg);
        t.source_dirs = collect_source_dirs(&pkg_dir, &t.srcs);
        t.resource_dirs = collect_resource_dirs(&pkg_dir, &t.resource_files, t.is_android);
    }

    // A test target's roots are never handed to a main target. This is what keeps
    // `src/test/...` out of main-source visibility even when a main target uses
    // `glob(["**/*.kt"])`. Only strictly nested test roots are pruned: a test target in the
    // same Bazel package shares the package directory with its library, and dropping that
    // directory would empty the library entirely (#377).
    let mut test_dirs: FxHashMap<String, Vec<PathBuf>> = FxHashMap::default();
    for t in &targets {
        if t.is_test_rule {
            test_dirs
                .entry(t.pkg.clone())
                .or_default()
                .extend(t.source_dirs.iter().cloned());
        }
    }
    for t in &mut targets {
        if !t.is_test_like() {
            if let Some(dirs) = test_dirs.get(&t.pkg) {
                t.source_dirs
                    .retain(|d| !dirs.iter().any(|test| d != test && d.starts_with(test)));
            }
        }
        t.source_dirs.sort();
        t.source_dirs.dedup();
        t.resource_dirs.sort();
        t.resource_dirs.dedup();
    }

    // Test targets are ordered first so the indexer's first-wins dedup assigns files under a
    // nested test root to the test module, never to the enclosing main module.
    targets.sort_by(|a, b| {
        a.pkg
            .cmp(&b.pkg)
            .then_with(|| (!a.is_test_rule).cmp(&(!b.is_test_rule)))
            .then_with(|| a.name.cmp(&b.name))
    });

    // Label -> target index, so `//pkg:target`, `//pkg`, and `:target` all resolve.
    let mut label_to_idx: FxHashMap<String, usize> = FxHashMap::default();
    for (idx, t) in targets.iter().enumerate() {
        label_to_idx.insert(target_label(&t.pkg, &t.name), idx);
    }

    let mut modules = Vec::with_capacity(targets.len());
    let mut all_coords: Vec<(String, String, Option<String>)> = Vec::new();

    for (idx, t) in targets.iter().enumerate() {
        let id = ModuleId(idx as u32);
        let mut dep_map: FxHashMap<(usize, bool), bool> = FxHashMap::default();
        let mut libraries: Vec<LibraryEntry> = Vec::new();

        for (labels, is_api) in [
            (&t.deps, false),
            (&t.api_deps, true),
            (&t.exports, true),
            (&t.runtime_deps, false),
        ] {
            for label in labels {
                if let Some(canon) = canonical_label(&t.pkg, label) {
                    if let Some(&j) = label_to_idx.get(&canon) {
                        if j == idx {
                            continue;
                        }
                        let is_test = targets[j].is_test_like();
                        let entry = dep_map.entry((j, is_test)).or_insert(false);
                        *entry |= is_api;
                        continue;
                    }
                }
                if let Some(lib) = external.resolve(label) {
                    libraries.push(lib);
                }
            }
        }

        // `java_import` / `kt_jvm_import` point at prebuilt jars instead of sources.
        for jar in &t.jars {
            if is_label(jar) {
                continue;
            }
            let path = root.join(&t.pkg).join(jar);
            if path.extension().and_then(|e| e.to_str()) == Some("jar") {
                libraries.push(LibraryEntry {
                    coordinates: None,
                    jar_path: path,
                    sources_jar: None,
                });
            }
        }

        libraries.sort_by(|a, b| {
            (a.coordinates.as_deref(), a.jar_path.as_os_str())
                .cmp(&(b.coordinates.as_deref(), b.jar_path.as_os_str()))
        });
        libraries.dedup_by(|a, b| a.coordinates == b.coordinates && a.jar_path == b.jar_path);
        for lib in &libraries {
            if let Some(c) = &lib.coordinates {
                if let Some(tuple) = coordinates_tuple(c) {
                    all_coords.push(tuple);
                }
            }
        }

        let mut deps: Vec<ModuleDep> = dep_map
            .into_iter()
            .map(|((j, is_test), is_api)| ModuleDep {
                target: ModuleId(j as u32),
                is_api,
                is_test,
            })
            .collect();
        deps.sort_by_key(|d| (d.target, d.is_test));

        let mut source_sets = Vec::new();
        if !t.source_dirs.is_empty() || !t.resource_dirs.is_empty() {
            let kind = if t.is_test_rule {
                SourceSetKind::Test
            } else {
                SourceSetKind::Main
            };
            source_sets.push(SourceSet {
                name: if kind == SourceSetKind::Test {
                    "test".to_string()
                } else {
                    "main".to_string()
                },
                kind,
                source_dirs: t.source_dirs.clone(),
                generated_dirs: Vec::new(),
                resource_dirs: t.resource_dirs.clone(),
                manifest: t
                    .resource_dirs
                    .iter()
                    .filter_map(|r| r.parent().map(|p| p.join("AndroidManifest.xml")))
                    .chain(std::iter::once(
                        root.join(&t.pkg).join("AndroidManifest.xml"),
                    ))
                    .find(|p| p.is_file()),
                depends_on: Vec::new(),
            });
        }

        modules.push(ModuleInfo {
            id,
            gradle_path: target_label(&t.pkg, &t.name),
            accessor_key: target_accessor(&t.pkg, &t.name),
            dir: root.join(&t.pkg),
            namespace: t.custom_package.clone(),
            is_android: t.is_android,
            source_sets,
            deps,
            libraries,
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        });
    }

    let has_android_module = modules.iter().any(|m| m.is_android);
    let (android_jar, android_sources_dir) =
        crate::sdk::discover_android_sdk_for(root, None, has_android_module);
    let jdk_home = crate::sdk::discover_jdk_home();
    let mut global_libraries = crate::sdk::resolve_cached_libraries(&all_coords);
    if let Some(ref ajar) = android_jar {
        global_libraries.insert(
            0,
            LibraryEntry {
                coordinates: Some("com.android:android-sdk".to_string()),
                jar_path: ajar.clone(),
                sources_jar: None,
            },
        );
    }
    for entry in crate::sdk::jdk_fallback_entries(root, jdk_home.as_deref(), android_jar.as_deref())
    {
        global_libraries.insert(0, entry);
    }

    Ok(WorkspaceModel {
        root: root.to_path_buf(),
        tier: ModelTier::StaticZeroGradle,
        modules,
        android_jar,
        android_sources_dir,
        jdk_home,
        global_libraries,
        path_to_id: FxHashMap::default(),
        visible_modules: Vec::new(),
        module_ranks: Vec::new(),
        reverse_dependents: Vec::new(),
        all_reverse_dependents: Default::default(),
        build_scripts: Vec::new(),
        version_catalogs: Vec::new(),
        artifact_resolution: Default::default(),
    })
}

fn find_build_files(root: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let walker = WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !is_ignored_dir(e));
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if name != "BUILD" && name != "BUILD.bazel" {
            continue;
        }
        let Some(dir) = entry.path().parent() else {
            continue;
        };
        let rel = dir.strip_prefix(root).unwrap_or(Path::new(""));
        let pkg = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        out.push((pkg, entry.path().to_path_buf()));
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

fn is_ignored_dir(entry: &walkdir::DirEntry) -> bool {
    if !entry.file_type().is_dir() || entry.depth() == 0 {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    name == ".git"
        || name == ".knav"
        || name == "node_modules"
        || name == ".bench"
        || name.starts_with("bazel-")
        || name.starts_with('.')
}

fn parse_build_file(root: &Path, pkg: &str, path: &Path) -> Vec<RawTarget> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let stripped = strip_comments(&text);
    let pkg_dir = root.join(pkg);
    let mut scanner = Scanner::new(&stripped, &pkg_dir, pkg);
    scanner.parse_build();
    let filegroups = std::mem::take(&mut scanner.filegroups);
    let mut targets = scanner.targets;
    for t in &mut targets {
        t.srcs = expand_label_srcs(&t.pkg, &t.srcs, &filegroups);
    }
    targets
}

/// Expand package-local label `srcs` (`:filegroup` / `//pkg:filegroup`) recursively.
///
/// Only `filegroup` targets are recorded: generated labels (a `genrule` output, for example)
/// stay opaque because their files do not exist until Bazel runs.
fn expand_label_srcs(
    pkg: &str,
    srcs: &[String],
    filegroups: &FxHashMap<String, Vec<String>>,
) -> Vec<String> {
    fn walk(
        pkg: &str,
        src: &str,
        filegroups: &FxHashMap<String, Vec<String>>,
        visiting: &mut FxHashSet<String>,
        out: &mut Vec<String>,
    ) {
        if let Some(name) = package_local_label(pkg, src) {
            if let Some(inner) = filegroups.get(name) {
                if !visiting.insert(name.to_string()) {
                    return;
                }
                for s in inner {
                    walk(pkg, s, filegroups, visiting, out);
                }
                visiting.remove(name);
                return;
            }
        }
        out.push(src.to_string());
    }
    let mut out = Vec::new();
    let mut visiting = FxHashSet::default();
    for src in srcs {
        walk(pkg, src, filegroups, &mut visiting, &mut out);
    }
    out
}

/// The target name when `label` refers to a target in `pkg` (`:x`, `//pkg:x`).
fn package_local_label<'a>(pkg: &str, label: &'a str) -> Option<&'a str> {
    if let Some(name) = label.strip_prefix(':') {
        return Some(name);
    }
    let (p, name) = label.strip_prefix("//")?.split_once(':')?;
    (p == pkg).then_some(name)
}

#[derive(Debug, Clone, PartialEq)]
enum Value {
    Str(String),
    List(Vec<Value>),
    Dict(Vec<(Value, Value)>),
    Bool(bool),
    Int(i64),
    Opaque,
}

#[derive(Debug, Clone)]
struct RawTarget {
    pkg: String,
    name: String,
    srcs: Vec<String>,
    deps: Vec<String>,
    api_deps: Vec<String>,
    exports: Vec<String>,
    runtime_deps: Vec<String>,
    jars: Vec<String>,
    resource_files: Vec<String>,
    custom_package: Option<String>,
    testonly: bool,
    is_test_rule: bool,
    is_android: bool,
    source_dirs: Vec<PathBuf>,
    resource_dirs: Vec<PathBuf>,
}

impl RawTarget {
    fn is_test_like(&self) -> bool {
        self.is_test_rule || self.testonly
    }
}

fn is_known_rule(rule: &str) -> bool {
    matches!(
        rule,
        "kt_jvm_library"
            | "kt_jvm_binary"
            | "kt_jvm_test"
            | "java_library"
            | "java_binary"
            | "java_test"
            | "kt_android_library"
            | "android_library"
            | "android_binary"
            | "android_local_test"
            | "kt_android_local_test"
            | "java_import"
            | "kt_jvm_import"
    )
}

fn is_test_rule(rule: &str) -> bool {
    rule.ends_with("_test") || rule.contains("_test_")
}

fn is_android_rule(rule: &str) -> bool {
    rule.contains("android")
}

struct Scanner<'a> {
    src: &'a str,
    pos: usize,
    pkg_dir: &'a Path,
    pkg: &'a str,
    vars: FxHashMap<String, Value>,
    aliases: FxHashMap<String, String>,
    filegroups: FxHashMap<String, Vec<String>>,
    targets: Vec<RawTarget>,
}

impl<'a> Scanner<'a> {
    fn new(src: &'a str, pkg_dir: &'a Path, pkg: &'a str) -> Self {
        Self {
            src,
            pos: 0,
            pkg_dir,
            pkg,
            vars: FxHashMap::default(),
            aliases: FxHashMap::default(),
            filegroups: FxHashMap::default(),
            targets: Vec::new(),
        }
    }

    fn parse_build(&mut self) {
        loop {
            self.skip_ws();
            if self.pos >= self.src.len() {
                break;
            }
            if !self.at_ident_start() {
                self.bump();
                continue;
            }
            let mut name = self.parse_ident().unwrap_or_default();
            self.skip_ws();
            while self.peek() == Some('.') {
                self.bump();
                self.skip_ws();
                let Some(seg) = self.parse_ident() else {
                    break;
                };
                name.push('.');
                name.push_str(&seg);
                self.skip_ws();
            }
            if name == "load" && self.peek() == Some('(') {
                self.parse_load();
                continue;
            }
            if self.peek() == Some('=') && self.peek_n(1) != Some('=') {
                self.bump();
                let value = self.parse_value();
                self.vars.insert(name, value);
                continue;
            }
            if self.peek() == Some('(') {
                let args = self.parse_args();
                self.handle_call(&name, args);
                continue;
            }
            // A stray token: skip it and let the loop resynchronize.
            self.bump();
        }
    }

    fn parse_load(&mut self) {
        let args = self.parse_args();
        let mut first = true;
        for (key, value) in args {
            let Value::Str(loaded) = value else {
                continue;
            };
            if first && key.is_none() {
                // The `.bzl` file itself, not a symbol.
                first = false;
                continue;
            }
            first = false;
            match key {
                Some(alias) => {
                    self.aliases.insert(alias, loaded);
                }
                None => {
                    self.aliases.insert(loaded.clone(), loaded);
                }
            }
        }
    }

    fn handle_call(&mut self, name: &str, args: Vec<(Option<String>, Value)>) {
        let resolved = self
            .aliases
            .get(name)
            .cloned()
            .unwrap_or_else(|| name.to_string());
        let base = resolved.rsplit('.').next().unwrap_or(&resolved);
        if base == "package" {
            // `package(default_visibility = ...)` is intentionally ignored in v1.
            return;
        }
        if base == "maven_install" || resolved == "maven.install" {
            return;
        }
        if base == "filegroup" {
            if let Some(name) = arg_string(&args, "name") {
                self.filegroups
                    .insert(name, arg_string_list(&args, "srcs"));
            }
            return;
        }
        let has_srcs = arg_value(&args, "srcs").is_some();
        let has_deps =
            arg_value(&args, "deps").is_some() || arg_value(&args, "runtime_deps").is_some();
        if !is_known_rule(base) && !(has_srcs && has_deps) {
            return;
        }
        let Some(target_name) = arg_string(&args, "name") else {
            return;
        };
        let srcs = arg_string_list(&args, "srcs");
        let deps = arg_string_list(&args, "deps");
        let api_deps = arg_string_list(&args, "api_deps");
        let exports = arg_string_list(&args, "exports");
        let runtime_deps = arg_string_list(&args, "runtime_deps");
        let jars = arg_string_list(&args, "jars");
        let resource_files = arg_string_list(&args, "resource_files");
        let manifest = arg_string(&args, "manifest");
        let custom_package = arg_string(&args, "custom_package");
        let testonly = match arg_value(&args, "testonly") {
            Some(Value::Bool(v)) => *v,
            Some(Value::Int(v)) => *v != 0,
            _ => false,
        };
        let android = is_android_rule(base)
            || manifest.is_some()
            || !resource_files.is_empty()
            || custom_package.is_some();
        self.targets.push(RawTarget {
            pkg: self.pkg.to_string(),
            name: target_name,
            srcs,
            deps,
            api_deps,
            exports,
            runtime_deps,
            jars,
            resource_files,
            custom_package,
            testonly,
            is_test_rule: is_test_rule(base),
            is_android: android,
            source_dirs: Vec::new(),
            resource_dirs: Vec::new(),
        });
    }

    fn parse_args(&mut self) -> Vec<(Option<String>, Value)> {
        let mut out = Vec::new();
        if self.peek() != Some('(') {
            return out;
        }
        self.bump();
        loop {
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(')') => {
                    self.bump();
                    break;
                }
                _ => {}
            }
            let save = self.pos;
            if self.at_ident_start() {
                let ident = self.parse_ident().unwrap_or_default();
                self.skip_ws();
                if self.peek() == Some('=') && self.peek_n(1) != Some('=') {
                    self.bump();
                    let value = self.parse_value();
                    out.push((Some(ident), value));
                    self.skip_ws();
                    if self.peek() == Some(',') {
                        self.bump();
                    }
                    continue;
                }
                self.pos = save;
            }
            if self.peek() == Some('*') {
                self.bump();
                if self.peek() == Some('*') {
                    self.bump();
                }
                let value = self.parse_value();
                out.push((None, value));
            } else {
                let value = self.parse_value();
                out.push((None, value));
            }
            self.skip_ws();
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(')') => {
                    self.bump();
                    break;
                }
                None => break,
                _ => {
                    // Malformed argument list: consume one token and keep going.
                    self.bump();
                }
            }
        }
        out
    }

    fn parse_value(&mut self) -> Value {
        self.parse_additive()
    }

    fn parse_additive(&mut self) -> Value {
        let mut value = self.parse_primary();
        loop {
            self.skip_ws();
            if self.peek() != Some('+') {
                break;
            }
            self.bump();
            let rhs = self.parse_primary();
            value = concat_values(value, rhs);
        }
        value
    }

    fn parse_primary(&mut self) -> Value {
        self.skip_ws();
        let Some(c) = self.peek() else {
            return Value::Opaque;
        };
        match c {
            '"' | '\'' => Value::Str(self.parse_string()),
            '[' => self.parse_list(),
            '{' => self.parse_dict(),
            '(' => {
                self.bump();
                let value = self.parse_value();
                self.skip_ws();
                if self.peek() == Some(')') {
                    self.bump();
                }
                value
            }
            'r' | 'R' | 'b' | 'B' if self.looks_like_prefixed_string() => {
                Value::Str(self.parse_string())
            }
            '-' | '0'..='9' => Value::Int(self.parse_int()),
            _ if self.at_ident_start() => {
                let ident = self.parse_ident().unwrap_or_default();
                self.skip_ws();
                if self.peek() == Some('(') {
                    match ident.as_str() {
                        "glob" => self.parse_glob(),
                        "select" => {
                            // Keep select() opaque: consume its arguments without choosing a branch.
                            let _ = self.parse_args();
                            Value::Opaque
                        }
                        "Label" => {
                            let args = self.parse_args();
                            args.into_iter()
                                .find_map(|(_, v)| match v {
                                    Value::Str(s) => Some(Value::Str(s)),
                                    _ => None,
                                })
                                .unwrap_or(Value::Opaque)
                        }
                        _ => {
                            let _ = self.parse_args();
                            Value::Opaque
                        }
                    }
                } else {
                    match ident.as_str() {
                        "True" => Value::Bool(true),
                        "False" => Value::Bool(false),
                        "None" => Value::Opaque,
                        _ => self.vars.get(&ident).cloned().unwrap_or(Value::Opaque),
                    }
                }
            }
            _ => {
                self.bump();
                Value::Opaque
            }
        }
    }

    fn parse_glob(&mut self) -> Value {
        let args = self.parse_args();
        let mut include: Vec<String> = Vec::new();
        let mut exclude: Vec<String> = Vec::new();
        let mut positional = 0usize;
        for (key, value) in args {
            match key.as_deref() {
                Some("include") => include.extend(string_list(&value)),
                Some("exclude") => exclude.extend(string_list(&value)),
                None => {
                    if positional == 0 {
                        include.extend(string_list(&value));
                    } else if positional == 1 {
                        exclude.extend(string_list(&value));
                    }
                    positional += 1;
                }
                _ => {}
            }
        }
        let files = expand_glob(self.pkg_dir, &include, &exclude);
        Value::List(files.into_iter().map(Value::Str).collect())
    }

    fn parse_list(&mut self) -> Value {
        self.bump(); // '['
        let mut items = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => break,
                Some(']') => {
                    self.bump();
                    break;
                }
                _ => {}
            }
            items.push(self.parse_value());
            self.skip_ws();
            if self.starts_word("for") {
                // List comprehension: skip it safely instead of evaluating it.
                self.skip_until_close(']');
                return Value::Opaque;
            }
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some(']') => {
                    self.bump();
                    break;
                }
                None => break,
                _ => {
                    self.bump();
                }
            }
        }
        Value::List(items)
    }

    fn parse_dict(&mut self) -> Value {
        self.bump(); // '{'
        let mut entries = Vec::new();
        loop {
            self.skip_ws();
            match self.peek() {
                None => break,
                Some('}') => {
                    self.bump();
                    break;
                }
                _ => {}
            }
            let key = self.parse_value();
            self.skip_ws();
            if self.peek() == Some(':') {
                self.bump();
            }
            let value = self.parse_value();
            entries.push((key, value));
            self.skip_ws();
            if self.starts_word("for") {
                self.skip_until_close('}');
                return Value::Opaque;
            }
            match self.peek() {
                Some(',') => {
                    self.bump();
                }
                Some('}') => {
                    self.bump();
                    break;
                }
                None => break,
                _ => {
                    self.bump();
                }
            }
        }
        Value::Dict(entries)
    }

    fn parse_int(&mut self) -> i64 {
        let mut sign = 1i64;
        if self.peek() == Some('-') {
            sign = -1;
            self.bump();
        }
        let mut n = 0i64;
        while let Some(c) = self.peek() {
            if let Some(d) = c.to_digit(10) {
                n = n.saturating_mul(10).saturating_add(i64::from(d));
                self.bump();
            } else {
                break;
            }
        }
        sign * n
    }

    fn parse_string(&mut self) -> String {
        let mut raw = false;
        loop {
            match self.peek() {
                Some('r') | Some('R') => {
                    raw = true;
                    self.bump();
                }
                Some('b') | Some('B') => {
                    self.bump();
                }
                _ => break,
            }
        }
        let Some(quote) = self.bump() else {
            return String::new();
        };
        let triple = self.src[self.pos..].starts_with(&format!("{quote}{quote}"));
        if triple {
            self.pos += 2;
        }
        let closing = format!("{quote}{quote}{quote}");
        let mut out = String::new();
        while self.pos < self.src.len() {
            if triple {
                if self.src[self.pos..].starts_with(&closing) {
                    self.pos += 3;
                    break;
                }
            } else if self.peek() == Some(quote) {
                self.bump();
                break;
            }
            let Some(c) = self.bump() else {
                break;
            };
            if !raw && c == '\\' {
                if let Some(escaped) = self.bump() {
                    out.push(match escaped {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '0' => '\0',
                        other => other,
                    });
                }
            } else {
                if !triple && c == '\n' {
                    break;
                }
                out.push(c);
            }
        }
        out
    }

    fn looks_like_prefixed_string(&self) -> bool {
        let mut i = self.pos;
        while let Some(c) = self.src[i..].chars().next() {
            match c {
                'r' | 'R' | 'b' | 'B' => i += c.len_utf8(),
                '"' | '\'' => return true,
                _ => return false,
            }
        }
        false
    }

    fn skip_until_close(&mut self, close: char) {
        let open = match close {
            ']' => '[',
            '}' => '{',
            ')' => '(',
            _ => return,
        };
        let mut depth = 1usize;
        while self.pos < self.src.len() {
            let Some(c) = self.peek() else {
                break;
            };
            if c == '"' || c == '\'' {
                self.parse_string();
                continue;
            }
            self.bump();
            if c == open {
                depth += 1;
            } else if c == close {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
    }

    fn starts_word(&self, word: &str) -> bool {
        self.src[self.pos..].starts_with(word)
            && self.src[self.pos + word.len()..]
                .chars()
                .next()
                .map_or(true, |c| !(c.is_alphanumeric() || c == '_'))
    }

    fn at_ident_start(&self) -> bool {
        self.peek()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    }

    fn parse_ident(&mut self) -> Option<String> {
        if !self.at_ident_start() {
            return None;
        }
        let start = self.pos;
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                self.bump();
            } else {
                break;
            }
        }
        Some(self.src[start..self.pos].to_string())
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if c.is_whitespace() {
                self.bump();
            } else {
                break;
            }
        }
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn peek_n(&self, n: usize) -> Option<char> {
        self.src[self.pos..].chars().nth(n)
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }
}

fn concat_values(a: Value, b: Value) -> Value {
    match (a, b) {
        (Value::List(mut x), Value::List(y)) => {
            x.extend(y);
            Value::List(x)
        }
        (Value::List(x), Value::Opaque) | (Value::Opaque, Value::List(x)) => Value::List(x),
        (Value::Str(a), Value::Str(b)) => Value::Str(a + &b),
        _ => Value::Opaque,
    }
}

fn arg_value<'a>(args: &'a [(Option<String>, Value)], key: &str) -> Option<&'a Value> {
    args.iter()
        .find_map(|(k, v)| (k.as_deref() == Some(key)).then_some(v))
}

fn arg_string(args: &[(Option<String>, Value)], key: &str) -> Option<String> {
    match arg_value(args, key) {
        Some(Value::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

fn arg_string_list(args: &[(Option<String>, Value)], key: &str) -> Vec<String> {
    arg_value(args, key).map(string_list).unwrap_or_default()
}

fn string_list(value: &Value) -> Vec<String> {
    match value {
        Value::Str(s) => vec![s.clone()],
        Value::List(items) => items.iter().flat_map(string_list).collect(),
        Value::Dict(entries) => entries.iter().flat_map(|(k, _)| string_list(k)).collect(),
        _ => Vec::new(),
    }
}

fn target_label(pkg: &str, name: &str) -> String {
    if pkg.is_empty() {
        format!("//:{name}")
    } else {
        format!("//{pkg}:{name}")
    }
}

fn target_accessor(pkg: &str, name: &str) -> String {
    let raw = if pkg.is_empty() {
        name.to_string()
    } else {
        format!("{}.{}", pkg.replace('/', "."), name)
    };
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn is_label(s: &str) -> bool {
    s.starts_with(':') || s.starts_with("//") || s.starts_with('@')
}

/// Canonicalize an internal Bazel label (`:x`, `//pkg`, `//pkg:x`) for the given package.
fn canonical_label(pkg: &str, label: &str) -> Option<String> {
    if label.starts_with('@') {
        return None;
    }
    if let Some(rest) = label.strip_prefix("//") {
        if rest.is_empty() {
            return None;
        }
        if let Some((p, t)) = rest.split_once(':') {
            return Some(if p.is_empty() {
                format!("//:{t}")
            } else {
                format!("//{p}:{t}")
            });
        }
        let p = rest.trim_end_matches('/');
        let t = p.rsplit('/').next().unwrap_or(p);
        return Some(format!("//{p}:{t}"));
    }
    if let Some(rest) = label.strip_prefix(':') {
        return Some(if pkg.is_empty() {
            format!("//:{rest}")
        } else {
            format!("//{pkg}:{rest}")
        });
    }
    None
}

fn collect_source_dirs(pkg_dir: &Path, srcs: &[String]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for src in srcs {
        if is_label(src) {
            continue;
        }
        let path = Path::new(src);
        let has_source_ext = matches!(
            path.extension().and_then(|e| e.to_str()),
            Some("kt" | "java")
        );
        if has_source_ext {
            out.push(match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => pkg_dir.join(parent),
                _ => pkg_dir.to_path_buf(),
            });
        } else if pkg_dir.join(path).is_dir() {
            out.push(pkg_dir.join(path));
        }
    }
    out
}

fn collect_resource_dirs(
    pkg_dir: &Path,
    resource_files: &[String],
    is_android: bool,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for file in resource_files {
        if is_label(file) {
            continue;
        }
        let path = pkg_dir.join(file);
        let mut cur = path.parent();
        while let Some(p) = cur {
            if p.file_name().and_then(|n| n.to_str()) == Some("res") {
                out.push(p.to_path_buf());
                break;
            }
            if p == pkg_dir {
                break;
            }
            cur = p.parent();
        }
    }
    if is_android {
        let res = pkg_dir.join("res");
        if res.is_dir() {
            out.push(res);
        }
    }
    out
}

fn expand_glob(pkg_dir: &Path, include: &[String], exclude: &[String]) -> Vec<String> {
    if include.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let walker = WalkDir::new(pkg_dir)
        .into_iter()
        .filter_entry(|e| !is_glob_boundary(e, pkg_dir));
    for entry in walker.flatten() {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(pkg_dir) else {
            continue;
        };
        let rel = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/");
        if include.iter().any(|p| glob_match(p, &rel))
            && !exclude.iter().any(|p| glob_match(p, &rel))
        {
            out.push(rel);
        }
    }
    out.sort();
    out.dedup();
    out
}

fn is_glob_boundary(entry: &walkdir::DirEntry, root: &Path) -> bool {
    if !entry.file_type().is_dir() || entry.path() == root {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    if name == ".git" || name.starts_with("bazel-") {
        return true;
    }
    // Bazel globs never cross a package boundary.
    entry.path().join("BUILD").is_file() || entry.path().join("BUILD.bazel").is_file()
}

fn glob_match(pattern: &str, path: &str) -> bool {
    let pat: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments(&pat, &segs)
}

fn match_segments(pat: &[&str], segs: &[&str]) -> bool {
    if pat.is_empty() {
        return segs.is_empty();
    }
    if pat[0] == "**" {
        if match_segments(&pat[1..], segs) {
            return true;
        }
        if !segs.is_empty() {
            return match_segments(pat, &segs[1..]);
        }
        return false;
    }
    if segs.is_empty() || !match_segment(pat[0], segs[0]) {
        return false;
    }
    match_segments(&pat[1..], &segs[1..])
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            dp[i][j] = match p[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                c => dp[i - 1][j - 1] && c == t[j - 1],
            };
        }
    }
    dp[p.len()][t.len()]
}

/// Resolve `@repo//:label` external dependencies to library coordinates. Only coordinates are
/// stored on modules; the jar resolver in [`crate::sdk`] finds actual jars elsewhere.
#[derive(Debug, Default)]
struct ExternalIndex {
    /// Normalized `group_artifact` label -> `(group, artifact, version)`.
    maven: FxHashMap<String, (String, String, Option<String>)>,
    /// Bazel module repo name -> version (from `bazel_dep`).
    bazel_deps: FxHashMap<String, String>,
}

impl ExternalIndex {
    fn load(root: &Path) -> Self {
        let mut index = ExternalIndex::default();
        for name in ["MODULE.bazel", "WORKSPACE", "WORKSPACE.bazel"] {
            let path = root.join(name);
            if let Ok(text) = std::fs::read_to_string(path) {
                index.scan_module_file(&strip_comments(&text));
            }
        }
        for name in ["maven_install.json"] {
            let path = root.join(name);
            if let Ok(text) = std::fs::read_to_string(path) {
                index.scan_maven_lock(&text);
            }
        }
        index
    }

    fn scan_module_file(&mut self, text: &str) {
        let pkg_dir = Path::new(".");
        let mut scanner = Scanner::new(text, pkg_dir, "");
        // Reuse the statement loop but intercept the module-level calls we care about.
        loop {
            scanner.skip_ws();
            if scanner.pos >= scanner.src.len() {
                break;
            }
            if !scanner.at_ident_start() {
                scanner.bump();
                continue;
            }
            let mut name = scanner.parse_ident().unwrap_or_default();
            scanner.skip_ws();
            while scanner.peek() == Some('.') {
                scanner.bump();
                scanner.skip_ws();
                let Some(seg) = scanner.parse_ident() else {
                    break;
                };
                name.push('.');
                name.push_str(&seg);
                scanner.skip_ws();
            }
            if scanner.peek() == Some('=') && scanner.peek_n(1) != Some('=') {
                scanner.bump();
                let value = scanner.parse_value();
                scanner.vars.insert(name, value);
                continue;
            }
            if scanner.peek() != Some('(') {
                scanner.bump();
                continue;
            }
            let args = scanner.parse_args();
            match name.as_str() {
                "bazel_dep" => {
                    if let (Some(repo), Some(version)) =
                        (arg_string(&args, "name"), arg_string(&args, "version"))
                    {
                        self.bazel_deps.insert(repo, version);
                    }
                }
                "maven.install" | "maven_install" => {
                    for (key, value) in &args {
                        if key.as_deref() == Some("artifacts") {
                            for artifact in string_list(value) {
                                if let Some((g, a, v)) = parse_maven_artifact(&artifact) {
                                    self.maven.insert(maven_label(&g, &a), (g, a, v));
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    fn scan_maven_lock(&mut self, text: &str) {
        let Ok(json) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        let Some(artifacts) = json.get("artifacts").and_then(|v| v.as_object()) else {
            return;
        };
        for (key, entry) in artifacts {
            let parts: Vec<&str> = key.split(':').collect();
            if parts.len() < 2 {
                continue;
            }
            if parts.get(3) == Some(&"sources") {
                continue;
            }
            let version = entry
                .get("version")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            self.maven
                .entry(maven_label(parts[0], parts[1]))
                .or_insert_with(|| (parts[0].to_string(), parts[1].to_string(), version));
        }
    }

    fn resolve(&self, label: &str) -> Option<LibraryEntry> {
        let (repo, artifact) = parse_external_label(label)?;
        if let Some((g, a, v)) = self.maven.get(&normalize_maven_label(artifact)) {
            let coordinates = match v {
                Some(v) => format!("{g}:{a}:{v}"),
                None => format!("{g}:{a}"),
            };
            return Some(LibraryEntry {
                coordinates: Some(coordinates),
                jar_path: PathBuf::new(),
                sources_jar: None,
            });
        }
        if let Some(version) = self.bazel_deps.get(repo) {
            return Some(LibraryEntry {
                coordinates: Some(format!("bazel_dep:{repo}:{version}")),
                jar_path: PathBuf::new(),
                sources_jar: None,
            });
        }
        None
    }
}

fn parse_external_label(label: &str) -> Option<(&str, &str)> {
    let rest = label.strip_prefix('@')?;
    let (repo, tail) = rest.split_once("//")?;
    let artifact = tail.rsplit(':').next().unwrap_or(tail);
    if artifact.is_empty() {
        return None;
    }
    Some((repo, artifact))
}

fn normalize_maven_label(label: &str) -> String {
    label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

fn maven_label(group: &str, artifact: &str) -> String {
    format!(
        "{}_{}",
        normalize_maven_label(group),
        normalize_maven_label(artifact)
    )
}

fn parse_maven_artifact(artifact: &str) -> Option<(String, String, Option<String>)> {
    let parts: Vec<&str> = artifact.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    let group = parts[0].to_string();
    let name = parts[1].to_string();
    let version = if parts.len() >= 4 && matches!(parts[2], "jar" | "aar") {
        parts.get(3).map(|s| s.to_string())
    } else {
        parts.get(2).map(|s| s.to_string())
    };
    Some((group, name, version))
}

fn coordinates_tuple(coordinates: &str) -> Option<(String, String, Option<String>)> {
    if coordinates.starts_with("bazel_dep:") {
        return None;
    }
    let parts: Vec<&str> = coordinates.split(':').collect();
    if parts.len() < 2 {
        return None;
    }
    Some((
        parts[0].to_string(),
        parts[1].to_string(),
        parts.get(2).map(|s| s.to_string()),
    ))
}

/// UTF-8 safe comment stripper (same style as the Gradle scanner: char-based, never mangles
/// non-ASCII text and never treats `//` inside a string as a comment).
fn strip_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let chars: Vec<char> = src.chars().collect();
    let mut i = 0;
    let mut in_str: Option<char> = None;
    while i < chars.len() {
        let ch = chars[i];
        if let Some(q) = in_str {
            out.push(ch);
            if ch == '\\' && i + 1 < chars.len() {
                i += 1;
                out.push(chars[i]);
            } else if ch == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_str = Some(ch);
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '#' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '/' {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                if chars[i] == '\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceSetKind;

    fn write(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    /// Mirror the indexer's first-wins source-dir walk so a test can assert ownership.
    fn indexed_files(model: &WorkspaceModel) -> FxHashMap<ModuleId, Vec<PathBuf>> {
        let mut seen: FxHashSet<PathBuf> = FxHashSet::default();
        let mut out: FxHashMap<ModuleId, Vec<PathBuf>> = FxHashMap::default();
        for module in &model.modules {
            for source_set in &module.source_sets {
                for dir in &source_set.source_dirs {
                    for entry in WalkDir::new(dir).into_iter().flatten() {
                        if !entry.file_type().is_file() {
                            continue;
                        }
                        let path = entry.path().to_path_buf();
                        if !matches!(
                            path.extension().and_then(|e| e.to_str()),
                            Some("kt" | "java")
                        ) {
                            continue;
                        }
                        if seen.insert(path.clone()) {
                            out.entry(module.id).or_default().push(path);
                        }
                    }
                }
            }
        }
        out
    }

    fn target<'a>(model: &'a WorkspaceModel, label: &str) -> &'a ModuleInfo {
        model
            .modules
            .iter()
            .find(|m| m.gradle_path == label)
            .unwrap_or_else(|| {
                panic!(
                    "missing {label}: {:?}",
                    model
                        .modules
                        .iter()
                        .map(|m| &m.gradle_path)
                        .collect::<Vec<_>>()
                )
            })
    }

    #[test]
    fn root_detection_markers() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!is_bazel_root(dir.path()));
        for marker in BAZEL_ROOT_MARKERS {
            let d = tempfile::tempdir().unwrap();
            std::fs::write(d.path().join(marker), "").unwrap();
            assert!(is_bazel_root(d.path()), "{marker}");
        }
    }

    #[test]
    fn parses_library_glob_deps_api_and_testonly() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "app/BUILD.bazel",
            r#"
load("@rules_kotlin//kotlin:jvm.bzl", "kt_jvm_library", alias_test = "kt_jvm_test")

SRCS = ["Main.kt"]

kt_jvm_library(
    name = "lib",
    srcs = glob(["src/main/**/*.kt"], exclude = ["src/main/**/*Test.kt"]) + SRCS,
    deps = [":dep", "//other:thing", "@maven//:com_example_core"],
    api_deps = [":api"],
    exports = [":exported"],
    visibility = ["//visibility:public"],
)

kt_jvm_library(name = "dep", srcs = ["Dep.kt"])
kt_jvm_library(name = "api", srcs = ["Api.kt"])
kt_jvm_library(name = "exported", srcs = ["Exported.kt"])
kt_jvm_library(name = "helper", srcs = ["Helper.kt"], testonly = True)
kt_jvm_library(name = "uses_helper", srcs = ["Uses.kt"], deps = [":helper"])

alias_test(
    name = "lib_test",
    srcs = ["src/test/LibTest.kt"],
    deps = [":lib"],
)
"#,
        );
        write(dir.path(), "app/src/main/A.kt", "class A");
        write(dir.path(), "app/src/main/ATest.kt", "class ATest");
        write(dir.path(), "app/Main.kt", "class Main");
        write(
            dir.path(),
            "other/BUILD.bazel",
            "kt_jvm_library(name = \"thing\", srcs = [\"Thing.kt\"])\n",
        );
        write(dir.path(), "other/Thing.kt", "class Thing");
        write(dir.path(), "app/src/test/LibTest.kt", "class LibTest");

        let mut model = discover_bazel(dir.path()).unwrap();
        model.finalize_graphs();
        let lib = target(&model, "//app:lib");
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("app/src/main"))
        );
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("app"))
        );
        assert!(
            !lib.source_sets[0]
                .source_dirs
                .iter()
                .any(|d| d.ends_with("src/test"))
        );
        let dep_targets: Vec<&str> = lib
            .deps
            .iter()
            .map(|d| model.module(d.target).unwrap().gradle_path.as_str())
            .collect();
        assert!(dep_targets.contains(&"//other:thing"));
        assert!(
            lib.deps
                .iter()
                .any(|d| d.is_api && model.module(d.target).unwrap().gradle_path == "//app:api")
        );
        assert!(
            lib.deps
                .iter()
                .any(|d| model.module(d.target).unwrap().gradle_path == "//app:exported")
        );

        let helper = target(&model, "//app:helper");
        assert!(helper.source_sets[0].kind == SourceSetKind::Main);
        let uses = target(&model, "//app:uses_helper");
        assert!(uses.deps.iter().any(|d| d.is_test && model.module(d.target).unwrap().gradle_path == "//app:helper"));

        let test = target(&model, "//app:lib_test");
        assert_eq!(test.source_sets[0].kind, SourceSetKind::Test);
        let indexed = indexed_files(&model);
        let test_file = dir.path().join("app/src/test/LibTest.kt");
        assert!(
            indexed
                .get(&test.id)
                .is_some_and(|files| files.contains(&test_file)),
            "test source must belong to the test module"
        );
        assert!(
            indexed
                .get(&lib.id)
                .is_none_or(|files| !files.contains(&test_file)),
            "test source must not leak into the main module"
        );
        assert!(!model.is_visible(lib.id, test.id));
        assert!(
            !model
                .visible_modules
                .get(lib.id.0 as usize)
                .unwrap()
                .contains(&test.id)
        );
    }

    #[test]
    fn all_required_rules_become_modules() {
        let rules = [
            "kt_jvm_library",
            "kt_jvm_binary",
            "kt_jvm_test",
            "java_library",
            "java_binary",
            "java_test",
            "kt_android_library",
            "android_library",
            "android_binary",
            "kt_android_local_test",
            "java_import",
            "kt_jvm_import",
        ];
        let dir = tempfile::tempdir().unwrap();
        let mut build = String::new();
        for (i, rule) in rules.iter().enumerate() {
            build.push_str(&format!(
                "{rule}(name = \"t{i}\", srcs = [\"S{i}.kt\"], deps = [])\n"
            ));
            write(dir.path(), &format!("pkg/S{i}.kt"), "class S");
        }
        write(dir.path(), "pkg/BUILD", &build);
        let model = discover_bazel(dir.path()).unwrap();
        for i in 0..rules.len() {
            target(&model, &format!("//pkg:t{i}"));
        }
    }

    #[test]
    fn android_rule_collects_res_and_namespace() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "android/BUILD.bazel",
            r#"
android_library(
    name = "res",
    custom_package = "com.example.android",
    manifest = "AndroidManifest.xml",
    resource_files = glob(["res/**"]),
)
"#,
        );
        write(dir.path(), "android/res/values/strings.xml", "<resources/>");
        write(dir.path(), "android/AndroidManifest.xml", "<manifest/>");
        let model = discover_bazel(dir.path()).unwrap();
        let m = target(&model, "//android:res");
        assert!(m.is_android);
        assert_eq!(m.namespace.as_deref(), Some("com.example.android"));
        assert!(
            m.source_sets[0]
                .resource_dirs
                .contains(&dir.path().join("android/res"))
        );
    }

    #[test]
    fn maven_labels_from_module_file_and_lock_file() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "MODULE.bazel",
            r#"
bazel_dep(name = "rules_kotlin", version = "1.9.5")
maven = use_extension("@rules_jvm_external//:extensions.bzl", "maven")
maven.install(
    name = "maven",
    artifacts = [
        "com.example:core:1.2.3",
        "androidx.compose.ui:ui:1.7.6",
    ],
)
"#,
        );
        write(
            dir.path(),
            "maven_install.json",
            r#"{"artifacts": {"org.other:locked": {"version": "9.9"}, "org.other:locked:aar": {"version": "9.9"}, "org.other:locked:jar:sources": {"version": "9.9"}}}"#,
        );
        write(
            dir.path(),
            "app/BUILD.bazel",
            r#"
kt_jvm_library(
    name = "lib",
    srcs = ["Lib.kt"],
    deps = [
        "@maven//:com_example_core",
        "@maven//:androidx_compose_ui_ui",
        "@maven//:org_other_locked",
        "@rules_kotlin//kotlin:jvm",
    ],
)
"#,
        );
        write(dir.path(), "app/Lib.kt", "class Lib");
        let mut model = discover_bazel(dir.path()).unwrap();
        model.finalize_graphs();
        let lib = target(&model, "//app:lib");
        let coords: Vec<&str> = lib
            .libraries
            .iter()
            .filter_map(|l| l.coordinates.as_deref())
            .collect();
        assert!(coords.contains(&"com.example:core:1.2.3"), "{coords:?}");
        assert!(
            coords.contains(&"androidx.compose.ui:ui:1.7.6"),
            "{coords:?}"
        );
        assert!(coords.contains(&"org.other:locked:9.9"), "{coords:?}");
        assert!(
            coords.contains(&"bazel_dep:rules_kotlin:1.9.5"),
            "{coords:?}"
        );
        assert!(
            lib.libraries
                .iter()
                .all(|l| l.jar_path.as_os_str().is_empty())
        );
    }

    #[test]
    fn select_is_opaque_and_comprehensions_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pkg/BUILD.bazel",
            r#"
kt_jvm_library(
    name = "lib",
    srcs = ["A.kt"] + select({"//conditions:default": ["B.kt"]}),
    deps = [":dep"],
)
kt_jvm_library(name = "dep", srcs = [x for x in ["C.kt"]])
"#,
        );
        write(dir.path(), "pkg/A.kt", "class A");
        let model = discover_bazel(dir.path()).unwrap();
        let lib = target(&model, "//pkg:lib");
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("pkg"))
        );
        let dep = target(&model, "//pkg:dep");
        assert!(dep.source_sets.is_empty());
    }

    #[test]
    fn package_boundary_stops_glob() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pkg/BUILD.bazel",
            "kt_jvm_library(name = \"lib\", srcs = glob([\"**/*.kt\"]))\n",
        );
        write(dir.path(), "pkg/A.kt", "class A");
        write(
            dir.path(),
            "pkg/sub/BUILD.bazel",
            "kt_jvm_library(name = \"sub\", srcs = [\"B.kt\"])\n",
        );
        write(dir.path(), "pkg/sub/B.kt", "class B");
        let model = discover_bazel(dir.path()).unwrap();
        let lib = target(&model, "//pkg:lib");
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("pkg"))
        );
        assert!(
            !lib.source_sets[0]
                .source_dirs
                .iter()
                .any(|d| d.ends_with("sub"))
        );
    }

    #[test]
    fn source_dirs_are_subset_of_declared_srcs() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pkg/BUILD.bazel",
            "kt_jvm_library(name = \"lib\", srcs = [\"src/a/A.kt\", \"src/b/B.kt\"])\n",
        );
        write(dir.path(), "pkg/src/a/A.kt", "class A");
        write(dir.path(), "pkg/src/b/B.kt", "class B");
        write(dir.path(), "pkg/src/other/Other.kt", "class Other");
        let model = discover_bazel(dir.path()).unwrap();
        let lib = target(&model, "//pkg:lib");
        let declared: FxHashSet<PathBuf> = ["pkg/src/a/A.kt", "pkg/src/b/B.kt"]
            .iter()
            .map(|p| dir.path().join(p))
            .collect();
        let indexed: FxHashSet<PathBuf> = lib.source_sets[0]
            .source_dirs
            .iter()
            .flat_map(|d| WalkDir::new(d).into_iter().flatten())
            .filter(|e| e.file_type().is_file())
            .filter(|e| {
                matches!(
                    e.path().extension().and_then(|x| x.to_str()),
                    Some("kt" | "java")
                )
            })
            .map(|e| e.path().to_path_buf())
            .collect();
        assert!(indexed.is_subset(&declared), "{indexed:?}");
    }

    #[test]
    fn discover_routes_gradle_before_bazel_and_bazel_before_walk() {
        // Both Gradle settings and a Bazel marker: Gradle wins.
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "settings.gradle", "include ':app'\n");
        write(dir.path(), "build.gradle", "");
        write(dir.path(), "app/build.gradle", "");
        write(
            dir.path(),
            "BUILD.bazel",
            "kt_jvm_library(name = \"bazel_only\", srcs = [\"B.kt\"])\n",
        );
        write(dir.path(), "app/App.kt", "class App");
        let model = WorkspaceModel::discover(dir.path()).unwrap();
        assert!(
            model
                .modules
                .iter()
                .all(|m| !m.gradle_path.starts_with("//"))
        );

        // Bazel root without Gradle settings.
        let bdir = tempfile::tempdir().unwrap();
        write(bdir.path(), "MODULE.bazel", "module(name = \"x\")\n");
        write(
            bdir.path(),
            "pkg/BUILD.bazel",
            "kt_jvm_library(name = \"lib\", srcs = [\"A.kt\"])\n",
        );
        write(bdir.path(), "pkg/A.kt", "class A");
        let model = WorkspaceModel::discover(bdir.path()).unwrap();
        assert!(model.modules.iter().any(|m| m.gradle_path == "//pkg:lib"));

        // No Bazel/Gradle markers: the existing Gradle walk still works.
        let wdir = tempfile::tempdir().unwrap();
        write(wdir.path(), "src/A.kt", "class A");
        let model = WorkspaceModel::discover(wdir.path()).unwrap();
        assert_eq!(model.tier, ModelTier::StaticZeroGradle);
    }

    #[test]
    fn glob_matching_supports_double_star_and_excludes() {
        assert!(glob_match("**/*.kt", "a/b/C.kt"));
        assert!(glob_match("src/**", "src/a/b.kt"));
        assert!(glob_match("*.kt", "A.kt"));
        assert!(!glob_match("*.kt", "a/A.kt"));
        assert!(glob_match("**/*Test.kt", "a/ATest.kt"));
        assert!(glob_match("a?c.kt", "abc.kt"));
    }

    /// Real-checkout validation against the pinned `rules_kotlin` survey checkout
    /// (`.bench/survey/rules_kotlin`). Skipped when the checkout is absent; set
    /// `KNAV_BAZEL_SURVEY_ROOT` to point at another copy.
    fn rules_kotlin_checkout() -> Option<PathBuf> {
        if let Ok(dir) = std::env::var("KNAV_BAZEL_SURVEY_ROOT") {
            let dir = PathBuf::from(dir);
            return dir.is_dir().then_some(dir);
        }
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.bench/survey/rules_kotlin");
        dir.is_dir().then_some(dir)
    }

    /// JVM/Android rule names declared directly in BUILD files (not expanded macros).
    const DECLARED_RULES: &[&str] = &[
        "kt_jvm_library",
        "kt_jvm_binary",
        "kt_jvm_test",
        "kt_jvm_import",
        "java_library",
        "java_binary",
        "java_test",
        "java_import",
        "kt_android_library",
        "kt_android_local_test",
        "android_library",
        "android_binary",
        "android_local_test",
    ];

    fn declared_target_count(root: &Path) -> usize {
        let mut count = 0;
        for (_, path) in find_build_files(root) {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            for line in strip_comments(&text).lines() {
                let line = line.trim_start();
                for rule in DECLARED_RULES {
                    if let Some(rest) = line.strip_prefix(rule) {
                        if rest.trim_start().starts_with('(') {
                            count += 1;
                        }
                    }
                }
            }
        }
        count
    }

    /// Every source file a target declares: literal files, expanded globs, directory srcs.
    fn target_source_files(root: &Path, target: &RawTarget) -> Vec<PathBuf> {
        let pkg_dir = root.join(&target.pkg);
        let mut out = Vec::new();
        for src in &target.srcs {
            if is_label(src) {
                continue;
            }
            let path = pkg_dir.join(src);
            if path.is_file() {
                if matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("kt" | "java")
                ) {
                    out.push(path);
                }
            } else if path.is_dir() {
                for entry in WalkDir::new(&path).into_iter().flatten() {
                    if entry.file_type().is_file()
                        && matches!(
                            entry.path().extension().and_then(|e| e.to_str()),
                            Some("kt" | "java")
                        )
                    {
                        out.push(entry.path().to_path_buf());
                    }
                }
            }
        }
        out
    }

    fn declared_source_files(root: &Path) -> FxHashSet<PathBuf> {
        let mut out = FxHashSet::default();
        for (pkg, path) in find_build_files(root) {
            for target in parse_build_file(root, &pkg, &path) {
                out.extend(target_source_files(root, &target));
            }
        }
        out
    }

    #[test]
    fn rules_kotlin_survey_matches_build_declarations() {
        let Some(root) = rules_kotlin_checkout() else {
            eprintln!("rules_kotlin survey checkout absent; skipping");
            return;
        };
        let mut model = discover_bazel(&root).unwrap();
        model.finalize_graphs();

        // 1. Module count is in the right ballpark of BUILD-declared targets. Macros and
        //    `srcs`+`deps` helper rules add targets, so the parser may find more, never fewer.
        let declared = declared_target_count(&root);
        assert!(declared > 100, "unexpectedly few BUILD targets: {declared}");
        assert!(
            model.modules.len() >= declared,
            "{} modules < {declared} declared targets",
            model.modules.len()
        );
        assert!(
            model.modules.len() <= declared * 3 / 2,
            "{} modules far above {declared} declared targets",
            model.modules.len()
        );
        assert!(
            model
                .modules
                .iter()
                .any(|m| m.gradle_path == "//examples/env_demo:env_demo"),
            "hash-comment BUILD file was not parsed"
        );

        // 2. Negative invariant: indexed sources are a subset of the union of all `srcs`,
        //    up to the directory granularity of `SourceSet::source_dirs`. A target that lists
        //    `A.kt` owns the whole parent directory, so an undeclared sibling or a nested
        //    subpackage source may be indexed; such a file must share its directory with a
        //    declared source or live in a nested Bazel package, and the over-index must stay
        //    under 10% (a regression that widens globs would blow this up).
        let declared_files = declared_source_files(&root);
        let declared_dirs: FxHashSet<&Path> =
            declared_files.iter().filter_map(|f| f.parent()).collect();
        let indexed = indexed_files(&model);
        let mut undeclared = 0usize;
        for (module, files) in &indexed {
            for file in files {
                if declared_files.contains(file) {
                    continue;
                }
                let module = model.module(*module).unwrap();
                let parent = file.parent().unwrap();
                let nested_package = parent
                    .ancestors()
                    .take_while(|d| *d != module.dir)
                    .any(|d| d.join("BUILD").is_file() || d.join("BUILD.bazel").is_file());
                assert!(
                    declared_dirs.contains(parent) || nested_package,
                    "{} indexed source {} outside every declared srcs directory",
                    module.gradle_path,
                    file.display()
                );
                undeclared += 1;
            }
        }
        let indexed_total: usize = indexed.values().map(Vec::len).sum();
        assert!(
            undeclared * 10 <= indexed_total,
            "{undeclared} of {indexed_total} indexed files are not declared in any srcs"
        );

        // 3. Source dirs never escape their package (globs stop at package boundaries).
        for module in &model.modules {
            for dir in module.source_sets.iter().flat_map(|s| &s.source_dirs) {
                assert!(
                    dir.starts_with(&module.dir),
                    "{} source dir {} escapes {}",
                    module.gradle_path,
                    dir.display(),
                    module.dir.display()
                );
            }
        }

        // 4. Declared test rules stay test-only and none of their sources are dropped.
        //    (File ownership is directory-granular, so a test file can share a source dir with
        //    a main target; the guarantee validated here is the test target's own kind.)
        let indexed_set: FxHashSet<&PathBuf> = indexed.values().flatten().collect();
        let mut test_targets = 0usize;
        for (pkg, path) in find_build_files(&root) {
            for target in parse_build_file(&root, &pkg, &path) {
                if !target.is_test_rule {
                    continue;
                }
                let label = target_label(&target.pkg, &target.name);
                let Some(module) = model.modules.iter().find(|m| m.gradle_path == label) else {
                    continue;
                };
                test_targets += 1;
                for source_set in &module.source_sets {
                    assert_eq!(
                        source_set.kind,
                        SourceSetKind::Test,
                        "{label} is not a test source set"
                    );
                }
                let files = target_source_files(&root, &target);
                assert_eq!(
                    files.is_empty(),
                    module.source_sets.is_empty(),
                    "{label} source-set presence does not match its srcs"
                );
                for file in files {
                    assert!(
                        indexed_set.contains(&file),
                        "{label} test source {} was not indexed",
                        file.display()
                    );
                }
            }
        }
        assert!(test_targets > 0);

        // 5. Every `@maven//:artifact` label resolves to coordinates in its lock file.
        let mut workspaces: Vec<PathBuf> = Vec::new();
        for entry in WalkDir::new(&root).into_iter().flatten() {
            if entry.file_type().is_file()
                && entry.file_name() == "MODULE.bazel"
                && entry
                    .path()
                    .parent()
                    .is_some_and(|d| d.join("maven_install.json").is_file())
            {
                workspaces.push(entry.path().parent().unwrap().to_path_buf());
            }
        }
        workspaces.sort();
        workspaces.dedup();
        assert!(!workspaces.is_empty(), "no maven_install workspace found");
        let mut resolved = 0usize;
        for workspace in &workspaces {
            let external = ExternalIndex::load(workspace);
            for entry in WalkDir::new(workspace).into_iter().flatten() {
                let name = entry.file_name().to_string_lossy();
                if !entry.file_type().is_file() || (name != "BUILD" && name != "BUILD.bazel") {
                    continue;
                }
                let Ok(text) = std::fs::read_to_string(entry.path()) else {
                    continue;
                };
                for token in text.split('"') {
                    if token.starts_with('@') && token.contains("//:") {
                        let library = external.resolve(token).unwrap_or_else(|| {
                            panic!("{token} in {} did not resolve", entry.path().display())
                        });
                        assert!(library.coordinates.is_some(), "{token}");
                        resolved += 1;
                    }
                }
            }
        }
        assert!(resolved > 20, "only {resolved} maven labels resolved");
    }

    #[test]
    fn hash_comments_do_not_corrupt_identifiers() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pkg/BUILD.bazel",
            r#"
# Example mentioning kt_jvm_library in a comment
kt_jvm_library(
    name = "lib",
    srcs = ["A.kt"],
    # and deps in another comment
    deps = [],
)
"#,
        );
        write(dir.path(), "pkg/A.kt", "class A");
        let model = discover_bazel(dir.path()).unwrap();
        target(&model, "//pkg:lib");
    }

    #[test]
    fn sibling_test_target_does_not_prune_main_source_dir() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "examples/plugin/src/noarg/BUILD.bazel",
            r#"
kt_jvm_library(
    name = "noarg",
    srcs = ["NoArg.kt"],
)

kt_jvm_test(
    name = "noarg_test",
    srcs = ["NoArgTest.kt"],
    deps = [":noarg"],
)
"#,
        );
        write(dir.path(), "examples/plugin/src/noarg/NoArg.kt", "class NoArg");
        write(
            dir.path(),
            "examples/plugin/src/noarg/NoArgTest.kt",
            "class NoArgTest",
        );
        let model = discover_bazel(dir.path()).unwrap();
        let lib = target(&model, "//examples/plugin/src/noarg:noarg");
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("examples/plugin/src/noarg")),
            "main target lost its source dir: {:?}",
            lib.source_sets[0].source_dirs
        );
    }

    #[test]
    fn filegroup_srcs_are_expanded_with_cycle_guard() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "pkg/BUILD.bazel",
            r#"
filegroup(
    name = "sources",
    srcs = [":loop", "A.kt"],
)

filegroup(name = "loop", srcs = [":sources"])

kt_jvm_library(
    name = "lib",
    srcs = [":sources"],
)
"#,
        );
        write(dir.path(), "pkg/A.kt", "class A");
        let model = discover_bazel(dir.path()).unwrap();
        let lib = target(&model, "//pkg:lib");
        assert!(
            lib.source_sets[0]
                .source_dirs
                .contains(&dir.path().join("pkg")),
            "filegroup source was dropped: {:?}",
            lib.source_sets[0].source_dirs
        );
    }
}

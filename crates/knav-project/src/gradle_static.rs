use crate::{
    LibraryEntry, ModelTier, ModuleDep, ModuleId, ModuleInfo, SourceSet, SourceSetKind,
    WorkspaceModel,
};
use anyhow::Result;
use rayon::prelude::*;
use regex::Regex;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use walkdir::WalkDir;

#[derive(Debug, Default)]
struct VersionCatalog {
    versions: FxHashMap<String, String>,
    /// alias (e.g. "androidx.compose.ui") -> (group, artifact, version)
    libraries: FxHashMap<String, (String, String, Option<String>)>,
    /// bundle alias -> list of library aliases
    bundles: FxHashMap<String, Vec<String>>,
}

/// Instant Tier-0 static multi-module Gradle + Android discovery.
/// Parses settings.gradle(.kts), libs.versions.toml, and every module's build.gradle(.kts)
/// in parallel without invoking Gradle or starting a JVM.
pub fn discover_static(root: &Path) -> Result<WorkspaceModel> {
    let catalog = parse_version_catalogs(root);
    let raw_modules = discover_module_dirs(root);

    // Build lookup tables for resolving `:core:data` AND type-safe `projects.core.data` accessors.
    let mut path_to_id: FxHashMap<String, ModuleId> = FxHashMap::default();
    let mut accessor_to_id: FxHashMap<String, ModuleId> = FxHashMap::default();
    let mut normalized_to_id: FxHashMap<String, ModuleId> = FxHashMap::default();

    for (idx, (gradle_path, _dir)) in raw_modules.iter().enumerate() {
        let id = ModuleId(idx as u32);
        let accessor = gradle_path_to_accessor(gradle_path);
        let norm = normalize_accessor(&accessor);
        path_to_id.insert(gradle_path.clone(), id);
        accessor_to_id.insert(accessor, id);
        normalized_to_id.insert(norm, id);
    }

    // Parse every module's build.gradle(.kts), AndroidManifest.xml, and source roots in parallel.
    let parsed: Vec<(ModuleInfo, Option<u32>, Vec<(String, String, Option<String>)>)> = raw_modules
        .par_iter()
        .enumerate()
        .map(|(idx, (gradle_path, dir))| {
            let id = ModuleId(idx as u32);
            let accessor_key = gradle_path_to_accessor(gradle_path);
            parse_module(
                id,
                gradle_path,
                &accessor_key,
                dir,
                &path_to_id,
                &accessor_to_id,
                &normalized_to_id,
                &catalog,
            )
        })
        .collect();

    let mut modules = Vec::with_capacity(parsed.len());
    let mut preferred_sdk: Option<u32> = None;
    let mut all_coords: Vec<(String, String, Option<String>)> = Vec::new();

    for (m, sdk_ver, coords) in parsed {
        if let Some(v) = sdk_ver {
            preferred_sdk = Some(preferred_sdk.map_or(v, |prev| prev.max(v)));
        }
        all_coords.extend(coords);
        modules.push(m);
    }

    // Also seed from version catalog directly so Compose/AndroidX libs are available even if
    // referenced via convention plugins (`nowinandroid` uses build-logic convention plugins!).
    for (_, (g, a, v)) in &catalog.libraries {
        all_coords.push((g.clone(), a.clone(), v.clone()));
    }
    // The Kotlin Gradle plugin implicitly adds `kotlin-stdlib` to every Kotlin project even when
    // it is not explicitly listed in `libs.versions.toml` — seed it from local Gradle/Maven caches!
    all_coords.push((
        "org.jetbrains.kotlin".to_string(),
        "kotlin-stdlib".to_string(),
        catalog.versions.get("kotlin").cloned(),
    ));

    let (android_jar, android_sources_dir) = crate::sdk::discover_android_sdk(root, preferred_sdk);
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
    })
}

fn discover_module_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let mut modules: FxHashMap<String, PathBuf> = FxHashMap::default();
    let mut custom_dirs: FxHashMap<String, PathBuf> = FxHashMap::default();

    let settings_file = ["settings.gradle.kts", "settings.gradle"]
        .iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file());

    if let Some(sf) = settings_file {
        if let Ok(text) = std::fs::read_to_string(&sf) {
            let cleaned = strip_comments(&text);

            // Capture explicit projectDir overrides:
            // - project(":foo").projectDir = file("bar/baz")
            // - project(':foo').projectDir = new File(rootDir, 'bar/baz')
            let re_pdir = regex_project_dir();
            for cap in re_pdir.captures_iter(&cleaned) {
                let p = normalize_gradle_path(&cap[1]);
                let dir = root.join(&cap[2]);
                custom_dirs.insert(p, dir);
            }
            let re_pdir_new = regex_project_dir_new_file();
            for cap in re_pdir_new.captures_iter(&cleaned) {
                let p = normalize_gradle_path(&cap[1]);
                let dir = root.join(&cap[2]);
                custom_dirs.insert(p, dir);
            }

            // Capture include(...) blocks (Kotlin DSL) AND Groovy `include ':a', ':b'` statements
            let re_inc = regex_include();
            let re_str = regex_quoted_str();
            for cap in re_inc.captures_iter(&cleaned) {
                let args = &cap[1];
                for s in re_str.captures_iter(args) {
                    let gpath = normalize_gradle_path(&s[1]);
                    let dir = custom_dirs.get(&gpath).cloned().unwrap_or_else(|| {
                        let rel = gpath.trim_start_matches(':').replace(':', "/");
                        root.join(rel)
                    });
                    if dir.is_dir() {
                        modules.insert(gpath, dir);
                    }
                }
            }
            let re_inc_groovy = regex_include_groovy();
            for cap in re_inc_groovy.captures_iter(&cleaned) {
                let args = &cap[1];
                for s in re_str.captures_iter(args) {
                    let gpath = normalize_gradle_path(&s[1]);
                    let dir = custom_dirs.get(&gpath).cloned().unwrap_or_else(|| {
                        let rel = gpath.trim_start_matches(':').replace(':', "/");
                        root.join(rel)
                    });
                    if dir.is_dir() {
                        modules.insert(gpath, dir);
                    }
                }
            }

            // Capture includeBuild("build-logic") etc.
            let re_ib = regex_include_build();
            for cap in re_ib.captures_iter(&cleaned) {
                let sub_root = root.join(&cap[1]);
                if sub_root.is_dir() {
                    let prefix = format!(":{}", cap[1].trim_matches('/').replace('/', ":"));
                    for (sub_path, sub_dir) in discover_subbuild_modules(&sub_root, &prefix) {
                        modules.entry(sub_path).or_insert(sub_dir);
                    }
                }
            }
        }
    }

    // Walk fallback: catch modules included dynamically or projects without settings.gradle,
    // without duplicating directories already mapped via `projectDir = ...`.
    let known_dirs: FxHashSet<PathBuf> = modules
        .values()
        .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    for entry in WalkDir::new(root)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git" | ".gradle" | ".idea" | ".knav" | "build" | "target" | "node_modules" | "src" | ".bench"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path();
        if dir == root {
            continue;
        }
        let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if known_dirs.contains(&canon_dir) {
            continue;
        }
        let has_build =
            dir.join("build.gradle.kts").is_file() || dir.join("build.gradle").is_file();
        let has_src = dir.join("src").is_dir();
        if has_build && has_src {
            if let Ok(rel) = dir.strip_prefix(root) {
                let gpath = format!(
                    ":{}",
                    rel.components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(":")
                );
                modules.entry(gpath).or_insert_with(|| dir.to_path_buf());
            }
        }
    }

    // Include root module if it has src/ directly
    if root.join("src").is_dir() || modules.is_empty() {
        modules.entry(":".to_string()).or_insert_with(|| root.to_path_buf());
    }

    let mut result: Vec<(String, PathBuf)> = modules.into_iter().collect();
    result.sort_by(|a, b| a.0.cmp(&b.0));
    result
}

fn discover_subbuild_modules(sub_root: &Path, prefix: &str) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    for entry in WalkDir::new(sub_root)
        .max_depth(3)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(name.as_ref(), ".git" | ".gradle" | "build" | "src")
        })
        .flatten()
    {
        if entry.file_type().is_dir()
            && (entry.path().join("build.gradle.kts").is_file()
                || entry.path().join("build.gradle").is_file())
            && entry.path().join("src").is_dir()
        {
            if let Ok(rel) = entry.path().strip_prefix(sub_root) {
                let suffix = rel
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join(":");
                let gpath = if suffix.is_empty() {
                    prefix.to_string()
                } else {
                    format!("{prefix}:{suffix}")
                };
                out.push((gpath, entry.path().to_path_buf()));
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn parse_module(
    id: ModuleId,
    gradle_path: &str,
    accessor_key: &str,
    dir: &Path,
    path_to_id: &FxHashMap<String, ModuleId>,
    accessor_to_id: &FxHashMap<String, ModuleId>,
    normalized_to_id: &FxHashMap<String, ModuleId>,
    catalog: &VersionCatalog,
) -> (ModuleInfo, Option<u32>, Vec<(String, String, Option<String>)>) {
    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.is_file());

    let mut namespace = None;
    let mut is_android = false;
    let mut compile_sdk = None;
    let mut deps_set: FxHashMap<(ModuleId, bool), bool> = FxHashMap::default();
    let mut coords: Vec<(String, String, Option<String>)> = Vec::new();

    if let Some(bf) = build_file {
        if let Ok(raw) = std::fs::read_to_string(&bf) {
            let text = strip_comments(&raw);

            if text.contains("android {")
                || text.contains("com.android.")
                || text.contains("nowinandroid.android")
                || text.contains("android.application")
                || text.contains("android.library")
                || text.contains("android.feature")
                || text.contains("namespace")
            {
                is_android = true;
            }

            if let Some(cap) = regex_namespace().captures(&text) {
                namespace = Some(cap[1].to_string());
                is_android = true;
            }

            if let Some(cap) = regex_compile_sdk().captures(&text) {
                compile_sdk = cap[1].parse::<u32>().ok();
            }

            // Project dependencies via project(":foo:bar")
            for cap in regex_dep_project().captures_iter(&text) {
                let cfg = &cap[1];
                let target_path = normalize_gradle_path(&cap[2]);
                if let Some(&target_id) = path_to_id.get(&target_path) {
                    if target_id != id {
                        let is_api = cfg == "api" || cfg.ends_with("Api");
                        let is_test = cfg.contains("test") || cfg.contains("Test");
                        let entry = deps_set.entry((target_id, is_test)).or_insert(false);
                        *entry = *entry || is_api;
                    }
                }
            }

            // Type-safe project accessors: implementation(projects.core.data)
            for cap in regex_dep_accessor().captures_iter(&text) {
                let cfg = &cap[1];
                let acc = &cap[2];
                let target = accessor_to_id
                    .get(acc)
                    .or_else(|| normalized_to_id.get(&normalize_accessor(acc)));
                if let Some(&target_id) = target {
                    if target_id != id {
                        let is_api = cfg == "api" || cfg.ends_with("Api");
                        let is_test = cfg.contains("test") || cfg.contains("Test");
                        let entry = deps_set.entry((target_id, is_test)).or_insert(false);
                        *entry = *entry || is_api;
                    }
                }
            }

            // External deps via libs.bundles.foo OR libs.foo.bar
            for cap in regex_dep_libs().captures_iter(&text) {
                let alias = &cap[1];
                if let Some(bundle_name) = alias.strip_prefix("bundles.") {
                    if let Some(members) = catalog.bundles.get(bundle_name) {
                        for m in members {
                            if let Some(coord) = catalog.libraries.get(m) {
                                coords.push(coord.clone());
                            }
                        }
                    }
                } else if let Some(coord) = catalog.libraries.get(alias) {
                    coords.push(coord.clone());
                }
            }

            // Direct string Maven coordinates: implementation("group:name:ver")
            for cap in regex_dep_maven().captures_iter(&text) {
                coords.push((
                    cap[1].to_string(),
                    cap[2].to_string(),
                    Some(cap[3].to_string()),
                ));
            }
        }
    }

    // Fallback namespace from AndroidManifest.xml
    if namespace.is_none() {
        let manifest = dir.join("src/main/AndroidManifest.xml");
        if let Ok(xml) = std::fs::read_to_string(&manifest) {
            is_android = true;
            if let Some(cap) = regex_manifest_pkg().captures(&xml) {
                namespace = Some(cap[1].to_string());
            }
        }
    }

    let source_sets = discover_source_sets(dir, &mut is_android);
    let mut deps: Vec<ModuleDep> = deps_set
        .into_iter()
        .map(|((target, is_test), is_api)| ModuleDep {
            target,
            is_api,
            is_test,
        })
        .collect();
    deps.sort_by_key(|d| (d.target, d.is_test));

    (
        ModuleInfo {
            id,
            gradle_path: gradle_path.to_string(),
            accessor_key: accessor_key.to_string(),
            dir: dir.to_path_buf(),
            namespace,
            is_android,
            source_sets,
            deps,
            libraries: Vec::new(),
        },
        compile_sdk,
        coords,
    )
}

fn discover_source_sets(module_dir: &Path, is_android: &mut bool) -> Vec<SourceSet> {
    let mut by_kind: FxHashMap<SourceSetKind, SourceSet> = FxHashMap::default();
    let src_dir = module_dir.join("src");

    if let Ok(entries) = std::fs::read_dir(&src_dir) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let ss_name = entry.file_name().to_string_lossy().to_string();
            let ss_path = entry.path();
            let kind = classify_source_set(&ss_name);

            let ss = by_kind.entry(kind).or_insert_with(|| SourceSet {
                name: match kind {
                    SourceSetKind::Main => "main".to_string(),
                    SourceSetKind::Test => "test".to_string(),
                    SourceSetKind::AndroidTest => "androidTest".to_string(),
                    SourceSetKind::TestFixtures => "testFixtures".to_string(),
                },
                kind,
                source_dirs: Vec::new(),
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
            });

            for lang in ["kotlin", "java"] {
                let d = ss_path.join(lang);
                if d.is_dir() {
                    ss.source_dirs.push(d);
                }
            }
            let res = ss_path.join("res");
            if res.is_dir() {
                *is_android = true;
                ss.resource_dirs.push(res);
            }
            if ss_path.join("AndroidManifest.xml").is_file() {
                *is_android = true;
            }
        }
    }

    // Discover already-generated sources under build/generated/ (KSP, kapt, BuildConfig, ViewBinding, Proto, etc.)
    let gen_root = module_dir.join("build/generated");
    if gen_root.is_dir() {
        let mut gen_dirs: FxHashSet<(SourceSetKind, PathBuf)> = FxHashSet::default();
        for entry in WalkDir::new(&gen_root).max_depth(5).into_iter().flatten() {
            if !entry.file_type().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy();
            if name == "kotlin" || name == "java" {
                let p = entry.path();
                let path_str = p.to_string_lossy();
                let kind = if path_str.contains("AndroidTest") || path_str.contains("androidTest") {
                    SourceSetKind::AndroidTest
                } else if path_str.contains("UnitTest") || path_str.contains("Test") {
                    SourceSetKind::Test
                } else {
                    SourceSetKind::Main
                };
                gen_dirs.insert((kind, p.to_path_buf()));
            }
        }
        for (kind, d) in gen_dirs {
            let ss = by_kind.entry(kind).or_insert_with(|| SourceSet {
                name: format!("{kind:?}").to_lowercase(),
                kind,
                source_dirs: Vec::new(),
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
            });
            ss.generated_dirs.push(d);
        }
    }

    let mut out: Vec<SourceSet> = by_kind.into_values().collect();
    for ss in &mut out {
        ss.source_dirs.sort();
        ss.generated_dirs.sort();
        ss.resource_dirs.sort();
    }
    out.sort_by_key(|s| match s.kind {
        SourceSetKind::Main => 0,
        SourceSetKind::TestFixtures => 1,
        SourceSetKind::Test => 2,
        SourceSetKind::AndroidTest => 3,
    });
    out
}

fn classify_source_set(name: &str) -> SourceSetKind {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("androidtest") || lower.contains("androidtest") {
        SourceSetKind::AndroidTest
    } else if lower == "testfixtures" {
        SourceSetKind::TestFixtures
    } else if lower == "test"
        || lower.starts_with("test")
        || lower.ends_with("test")
        || lower.contains("unittest")
    {
        SourceSetKind::Test
    } else {
        SourceSetKind::Main
    }
}

fn parse_version_catalogs(root: &Path) -> VersionCatalog {
    let mut cat = VersionCatalog::default();
    let gradle_dir = root.join("gradle");
    let mut toml_files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&gradle_dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_file()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .map_or(false, |n| n.ends_with(".versions.toml"))
            {
                toml_files.push(p);
            }
        }
    }
    toml_files.sort();

    let re_kv = Regex::new(r#"^([A-Za-z0-9_.\-]+)\s*=\s*"([^"]+)""#).unwrap();
    let re_inline_group = Regex::new(r#"group\s*=\s*"([^"]+)""#).unwrap();
    let re_inline_name = Regex::new(r#"name\s*=\s*"([^"]+)""#).unwrap();
    let re_inline_module = Regex::new(r#"module\s*=\s*"([^:"]+):([^"]+)""#).unwrap();
    let re_inline_ver = Regex::new(r#"\bversion\s*=\s*"([^"]+)""#).unwrap();
    let re_inline_vref = Regex::new(r#"version\.ref\s*=\s*"([^"]+)""#).unwrap();
    let re_req_ver = Regex::new(r#"require\s*=\s*"([^"]+)""#).unwrap();
    let re_str = Regex::new(r#""([^"]+)""#).unwrap();

    #[derive(PartialEq, Clone, Copy)]
    enum Section {
        None,
        Versions,
        Libraries,
        Bundles,
        Other,
    }

    for toml_path in toml_files {
        let Ok(text) = std::fs::read_to_string(&toml_path) else {
            continue;
        };

        // Pass 1: collect all `[versions]` first so section order never breaks `version.ref`!
        let mut section = Section::None;
        for line in text.lines() {
            let trimmed = strip_toml_comment(line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.starts_with('[') {
                section = match trimmed {
                    "[versions]" => Section::Versions,
                    "[libraries]" => Section::Libraries,
                    "[bundles]" => Section::Bundles,
                    _ => Section::Other,
                };
                continue;
            }
            if section == Section::Versions {
                if let Some(cap) = re_kv.captures(trimmed) {
                    cat.versions.insert(cap[1].to_string(), cap[2].to_string());
                } else if let Some((lhs, rhs)) = trimmed.split_once('=') {
                    if let Some(rc) = re_req_ver.captures(rhs) {
                        cat.versions
                            .insert(lhs.trim().to_string(), rc[1].to_string());
                    }
                }
            }
        }

        // Pass 2: collect `[libraries]` and `[bundles]` (handling multi-line arrays/tables)
        section = Section::None;
        let mut accum = String::new();
        let mut open_braces = 0i32;
        let mut open_brackets = 0i32;

        let flush_entry = |sec: Section,
                           entry: &str,
                           cat: &mut VersionCatalog| {
            let Some((lhs, rhs)) = entry.split_once('=') else {
                return;
            };
            let alias = lhs.trim().replace(['-', '_'], ".");
            let rhs = rhs.trim();
            match sec {
                Section::Libraries => {
                    if let Some(inner) = rhs.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                        let parts: Vec<&str> = inner.split(':').collect();
                        if parts.len() >= 2 {
                            let ver = parts.get(2).map(|s| s.to_string());
                            cat.libraries.insert(
                                alias,
                                (parts[0].to_string(), parts[1].to_string(), ver),
                            );
                        }
                    } else if rhs.starts_with('{') {
                        let ga = if let Some(m) = re_inline_module.captures(rhs) {
                            Some((m[1].to_string(), m[2].to_string()))
                        } else if let (Some(g), Some(n)) =
                            (re_inline_group.captures(rhs), re_inline_name.captures(rhs))
                        {
                            Some((g[1].to_string(), n[1].to_string()))
                        } else {
                            None
                        };
                        if let Some((g, a)) = ga {
                            let ver = re_inline_ver
                                .captures(rhs)
                                .map(|c| c[1].to_string())
                                .or_else(|| {
                                    re_inline_vref
                                        .captures(rhs)
                                        .and_then(|c| cat.versions.get(&c[1]).cloned())
                                });
                            cat.libraries.insert(alias, (g, a, ver));
                        }
                    }
                }
                Section::Bundles => {
                    let members: Vec<String> = re_str
                        .captures_iter(rhs)
                        .map(|c| c[1].replace(['-', '_'], "."))
                        .collect();
                    if !members.is_empty() {
                        cat.bundles.insert(alias, members);
                    }
                }
                _ => {}
            }
        };

        for line in text.lines() {
            let trimmed = strip_toml_comment(line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if open_braces == 0 && open_brackets == 0 && trimmed.starts_with('[') {
                if !accum.is_empty() {
                    flush_entry(section, &accum, &mut cat);
                    accum.clear();
                }
                section = match trimmed {
                    "[versions]" => Section::Versions,
                    "[libraries]" => Section::Libraries,
                    "[bundles]" => Section::Bundles,
                    _ => Section::Other,
                };
                continue;
            }
            if matches!(section, Section::Libraries | Section::Bundles) {
                if !accum.is_empty() {
                    accum.push(' ');
                }
                accum.push_str(trimmed);
                let mut in_double = false;
                let mut in_single = false;
                let mut escaped = false;
                for ch in trimmed.chars() {
                    if escaped {
                        escaped = false;
                        continue;
                    }
                    if in_double {
                        if ch == '\\' {
                            escaped = true;
                        } else if ch == '"' {
                            in_double = false;
                        }
                        continue;
                    }
                    if in_single {
                        if ch == '\'' {
                            in_single = false;
                        }
                        continue;
                    }
                    match ch {
                        '"' => in_double = true,
                        '\'' => in_single = true,
                        '{' => open_braces += 1,
                        '}' => open_braces -= 1,
                        '[' => open_brackets += 1,
                        ']' => open_brackets -= 1,
                        _ => {}
                    }
                }
                if open_braces <= 0 && open_brackets <= 0 {
                    open_braces = 0;
                    open_brackets = 0;
                    flush_entry(section, &accum, &mut cat);
                    accum.clear();
                }
            }
        }
        if !accum.is_empty() {
            flush_entry(section, &accum, &mut cat);
        }
    }

    cat
}

/// Strip `#` comments from a TOML line only when outside single/double quoted strings.
fn strip_toml_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..i],
                _ => {}
            }
        }
    }
    line
}

fn normalize_gradle_path(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.starts_with(':') {
        trimmed.to_string()
    } else {
        format!(":{trimmed}")
    }
}

/// Convert `:core:design-system` -> `core.designSystem` (Gradle type-safe accessor convention).
pub fn gradle_path_to_accessor(gradle_path: &str) -> String {
    gradle_path
        .trim_start_matches(':')
        .split(':')
        .filter(|s| !s.is_empty())
        .map(to_camel_case)
        .collect::<Vec<_>>()
        .join(".")
}

fn to_camel_case(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    let mut upper_next = false;
    for ch in segment.chars() {
        if ch == '-' || ch == '_' {
            upper_next = true;
        } else if upper_next {
            out.extend(ch.to_uppercase());
            upper_next = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn normalize_accessor(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.')
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// UTF-8 safe comment stripper (operates on `char`s so non-ASCII text is never mangled).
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

fn regex_include() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?s)\binclude\s*\(([^)]*)\)"#).unwrap())
}

fn regex_include_groovy() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?m)^\s*include\s+((?:["'][^"']+["']\s*,?\s*)+)"#).unwrap()
    })
}

fn regex_include_build() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bincludeBuild\s*\(?\s*["']([^"']+)["']"#).unwrap())
}

fn regex_project_dir() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"project\s*\(\s*["']([^"']+)["']\s*\)\s*\.projectDir\s*=\s*file\s*\(\s*["']([^"']+)["']\s*\)"#)
            .unwrap()
    })
}

fn regex_project_dir_new_file() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"project\s*\(\s*["']([^"']+)["']\s*\)\s*\.projectDir\s*=\s*new\s+File\s*\([^,]+,\s*["']([^"']+)["']\s*\)"#)
            .unwrap()
    })
}

fn regex_quoted_str() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"["']([^"']+)["']"#).unwrap())
}

fn regex_namespace() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bnamespace\s*(?:=|\s)\s*["']([A-Za-z0-9_.]+)["']"#).unwrap())
}

fn regex_compile_sdk() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bcompileSdk(?:Version)?\s*(?:=|\(|\s)\s*(\d+)"#).unwrap())
}

fn regex_dep_project() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"\b([A-Za-z0-9_]+)\s*(?:\(\s*|\s+)project\s*\(\s*(?:path\s*[:=]\s*)?["']([^"']+)["']\s*\)"#)
            .unwrap()
    })
}

fn regex_dep_accessor() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"\b([A-Za-z0-9_]+)\s*(?:\(\s*|\s+)projects\.([A-Za-z0-9_.]+)"#).unwrap()
    })
}

fn regex_dep_libs() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\blibs\.([A-Za-z0-9_.]+)"#).unwrap())
}

fn regex_dep_maven() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"["']([A-Za-z0-9_.\-]+):([A-Za-z0-9_.\-]+):([A-Za-z0-9_.\-+]+)["']"#).unwrap()
    })
}

fn regex_manifest_pkg() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"package\s*=\s*["']([A-Za-z0-9_.]+)["']"#).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn discovers_multi_module_typesafe_accessors_and_namespaces() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            enableFeaturePreview("TYPESAFE_PROJECT_ACCESSORS")
            include(":app", ":core:model", ":core:design-system", ":feature:for-you")
            "#,
        )
        .unwrap();

        for (p, ns, build) in [
            (
                "app",
                "com.example.app",
                r#"android { namespace = "com.example.app"; compileSdk = 35 }
                   dependencies { implementation(projects.feature.forYou); implementation(project(":core:model")) }"#,
            ),
            (
                "core/model",
                "com.example.core.model",
                r#"android { namespace = "com.example.core.model" }"#,
            ),
            (
                "core/design-system",
                "com.example.core.design",
                r#"android { namespace = "com.example.core.design" }"#,
            ),
            (
                "feature/for-you",
                "com.example.feature.foryou",
                r#"android { namespace = "com.example.feature.foryou" }
                   dependencies { api(projects.core.model); implementation(projects.core.designSystem) }"#,
            ),
        ] {
            let d = root.join(p);
            std::fs::create_dir_all(d.join("src/main/kotlin")).unwrap();
            std::fs::create_dir_all(d.join("src/main/res/values")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), build).unwrap();
            let _ = ns;
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        assert_eq!(model.modules.len(), 4);
        let app_id = model.path_to_id[":app"];
        let fy_id = model.path_to_id[":feature:for-you"];
        let model_id = model.path_to_id[":core:model"];
        let ds_id = model.path_to_id[":core:design-system"];

        assert!(model.is_visible(app_id, fy_id));
        assert!(model.is_visible(app_id, model_id));
        assert!(model.is_visible(fy_id, ds_id));
        assert_eq!(
            model.module(fy_id).unwrap().namespace.as_deref(),
            Some("com.example.feature.foryou")
        );
    }

    #[test]
    fn toml_quoted_brackets_do_not_swallow_libraries() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            r#"[versions]
ranged = "[1.0,2.0)"
compose = "1.7.0"

[libraries]
range-lib = { module = "com.ex:ranged", version = "[1.0,2.0)" }
compose-ui = { module = "androidx.compose.ui:ui", version.ref = "compose" }
"#,
        )
        .unwrap();

        let cat = parse_version_catalogs(root);
        assert_eq!(
            cat.libraries.get("compose.ui"),
            Some(&(
                "androidx.compose.ui".to_string(),
                "ui".to_string(),
                Some("1.7.0".to_string())
            )),
            "compose-ui library after quoted bracket range should parse cleanly"
        );
    }
}

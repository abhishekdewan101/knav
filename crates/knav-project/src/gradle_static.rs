use crate::sdk::PlatformCoordinate;
use crate::{
    BuildScript, CatalogEntryKind, LibraryEntry, ModelTier, ModuleDep, ModuleId, ModuleInfo,
    SourceSet, SourceSetKind, TextSpan, VersionCatalogEntry, VersionCatalogModel, WorkspaceModel,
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
    /// plugin alias -> plugin id (`[plugins] foo = { id = "com.x.foo" }`)
    plugins: FxHashMap<String, String>,
    /// Per-file accessor trees persisted into `WorkspaceModel` (libs.* navigation).
    models: Vec<VersionCatalogModel>,
}

/// Instant Tier-0 static multi-module Gradle + Android discovery.
/// Parses settings.gradle(.kts), libs.versions.toml, and every module's build.gradle(.kts)
/// in parallel without invoking Gradle or starting a JVM.
pub fn discover_static(root: &Path) -> Result<WorkspaceModel> {
    let catalog = parse_version_catalogs(root);
    let (raw_modules, dependency_substitutions) = discover_module_dirs(root);
    // Root `group = "..."` seeds the default Compose resources package
    // (`<group>.<module>.generated.resources`).
    let root_group = discover_root_group(root);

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

    // Top-level string constants declared in `buildSrc`/`build-logic` (e.g.
    // `const val APP_ID = "org.example.app"`) are commonly used as Android namespaces.
    let build_constants = discover_build_constants(root);
    // Project properties (`GROUP`, interpolated dependency versions, ...).
    let gradle_properties = read_gradle_properties(root);
    // Convention plugins (`build-logic`) inject project dependencies and generated-Android
    // artifacts (`viewBinding`, `buildConfigField`, `resValue`) statically.
    let (convention_plugins, convention_artifacts, convention_compile_sdk) =
        discover_convention_plugins(root, &catalog, &build_constants, &gradle_properties);

    // Parse every module's build.gradle(.kts), AndroidManifest.xml, and source roots in parallel.
    let parsed: Vec<(
        ModuleInfo,
        Option<u32>,
        Vec<(String, String, Option<String>)>,
        Vec<PlatformCoordinate>,
    )> = raw_modules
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
                root,
                &path_to_id,
                &accessor_to_id,
                &normalized_to_id,
                &catalog,
                &convention_plugins,
                &convention_artifacts,
                &convention_compile_sdk,
                &build_constants,
                &gradle_properties,
                &dependency_substitutions,
                root_group.as_deref(),
            )
        })
        .collect();

    let mut modules = Vec::with_capacity(parsed.len());
    let mut preferred_sdk: Option<u32> = None;
    let mut all_coords: Vec<(String, String, Option<String>)> = Vec::new();
    // `platform(...)` / `enforcedPlatform(...)` coordinates are constraint platforms (BOMs),
    // not libraries: the artifact report counts them separately (#554).
    let mut all_platforms: FxHashSet<PlatformCoordinate> = FxHashSet::default();
    // Each module's own external coordinates, in ModuleId order. Kept so per-module
    // classpaths can be populated after the workspace-wide artifact resolution below.
    let mut module_coords: Vec<Vec<(String, String, Option<String>)>> =
        Vec::with_capacity(parsed.len());

    for (m, sdk_ver, coords, platforms) in parsed {
        if let Some(v) = sdk_ver {
            preferred_sdk = Some(preferred_sdk.map_or(v, |prev| prev.max(v)));
        }
        all_coords.extend(coords.iter().cloned());
        all_platforms.extend(platforms);
        module_coords.push(coords);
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

    let has_android_module = modules.iter().any(|m| m.is_android);
    let (android_jar, android_sources_dir) =
        crate::sdk::discover_android_sdk_for(root, preferred_sdk, has_android_module);
    let jdk_home = crate::sdk::discover_jdk_home();
    // Cached IDE/compiler/test-tooling JARs are only part of the semantic model when the
    // workspace imports their packages; otherwise indexing them would double the binary index
    // for no resolution benefit (#144, #145, #146).
    let source_dirs: FxHashSet<&Path> = modules
        .iter()
        .flat_map(|m| m.source_sets.iter())
        .flat_map(|ss| ss.source_dirs.iter())
        .map(PathBuf::as_path)
        .collect();
    let root_module = modules.iter().find(|m| m.gradle_path == ":").map(|m| m.id);
    // Two independent filesystem sweeps: overlap their I/O latency.
    let (scoped_imports, build_scripts) = rayon::join(
        || crate::sdk::detect_scoped_imports(root, source_dirs),
        || discover_build_scripts(root, &modules, root_module),
    );
    // A coordinate declared at several versions (typically `:app` on 1.x and
    // `:build-logic` on 2.x) must resolve once per version: the workspace-wide
    // resolution below keeps a single version per group:artifact by design.
    let conflict_coords = conflicting_module_coordinates(&module_coords);
    let mut conflict_entries: FxHashMap<(String, String, Option<String>), Vec<LibraryEntry>> =
        FxHashMap::default();
    for coord in &conflict_coords {
        let resolved = crate::sdk::resolve_cached_libraries_scoped_for_with_platforms(
            root,
            std::slice::from_ref(coord),
            &scoped_imports,
            has_android_module,
            &all_platforms,
        );
        let entries: Vec<LibraryEntry> = resolved
            .into_iter()
            .filter(|entry| coordinate_belongs_to(entry.coordinates.as_deref(), coord))
            .collect();
        conflict_entries.insert(coord.clone(), entries);
    }
    let mut global_libraries = crate::sdk::resolve_cached_libraries_scoped_with_platforms(
        root,
        &all_coords,
        &scoped_imports,
        &all_platforms,
    );
    // Add the extra versions before any platform/JDK entry is inserted so JarId order stays
    // deterministic (sorted by path) regardless of hash-map iteration.
    for coord in &conflict_coords {
        if let Some(entries) = conflict_entries.get(coord) {
            for entry in entries {
                if !global_libraries
                    .iter()
                    .any(|existing| existing.jar_path == entry.jar_path)
                {
                    global_libraries.push(entry.clone());
                }
            }
        }
    }
    global_libraries.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    // Gradle's own API JARs for `build-logic` / `java-gradle-plugin` / `kotlin-dsl` modules.
    let gradle_home = std::env::var("GRADLE_USER_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".gradle"))
        });
    if let Some(gh) = gradle_home {
        for jar in crate::sdk::discover_gradle_api_jars(root, &gh) {
            let fname = jar
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            global_libraries.push(LibraryEntry {
                coordinates: Some(format!("org.gradle:gradle-api:{fname}")),
                jar_path: jar,
                sources_jar: None,
            });
        }
    }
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
    // `jdk_home` was dead data (#195). The JDK's core API is the only source of
    // `java.*`/`javax.*` when `android.jar` is missing; with `android.jar` present it would only
    // duplicate thousands of classes in the binary index (#222).
    for entry in crate::sdk::jdk_fallback_entries(root, jdk_home.as_deref(), android_jar.as_deref())
    {
        global_libraries.insert(0, entry);
    }

    // Per-module resolved classpaths (#490): each module sees the JARs owned by itself and
    // the modules on its compile classpath, and Gradle's own API JARs are gated strictly to
    // build-logic/buildSrc modules.
    let build_logic_modules = build_logic_module_ids(&modules, &build_scripts, root_module);
    populate_module_libraries(
        &mut modules,
        &module_coords,
        &global_libraries,
        &conflict_entries,
        &build_logic_modules,
    );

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
        build_scripts,
        version_catalogs: catalog.models.clone(),
        artifact_resolution: Default::default(),
    })
}

/// Split a resolved library label (`group:artifact:version`) into its parts.
fn split_library_coordinates(coordinates: &str) -> Option<(&str, &str, &str)> {
    let mut parts = coordinates.rsplitn(3, ':');
    let version = parts.next()?;
    let artifact = parts.next()?;
    let group = parts.next()?;
    if group.is_empty() || artifact.is_empty() || version.is_empty() {
        return None;
    }
    Some((group, artifact, version))
}

/// Every `(group, artifact, version)` declared by more than one version across modules.
///
/// Version-less declarations are not conflicts: they intentionally resolve to the newest
/// cached artifact and are matched permissively later.
fn conflicting_module_coordinates(
    module_coords: &[Vec<(String, String, Option<String>)>],
) -> Vec<(String, String, Option<String>)> {
    let mut versions: FxHashMap<(String, String), FxHashSet<String>> = FxHashMap::default();
    for coords in module_coords {
        for (group, artifact, version) in coords {
            if let Some(version) = version {
                versions
                    .entry((group.clone(), artifact.clone()))
                    .or_default()
                    .insert(version.clone());
            }
        }
    }
    let mut out = Vec::new();
    for ((group, artifact), seen) in versions {
        if seen.len() > 1 {
            for version in seen {
                out.push((group.clone(), artifact.clone(), Some(version)));
            }
        }
    }
    out.sort();
    out
}

/// Whether a resolved `group:artifact:version` label belongs to the declared seed coordinate.
/// Variant artifacts (`foo-android`, `foo-jvm`) share the seed's group and version.
fn coordinate_belongs_to(resolved: Option<&str>, seed: &(String, String, Option<String>)) -> bool {
    let Some((group, _artifact, version)) = resolved.and_then(split_library_coordinates) else {
        return false;
    };
    group == seed.0 && seed.2.as_deref().map_or(true, |wanted| wanted == version)
}

/// Whether this module belongs to `buildSrc` / an included `build-logic` build / a
/// convention-plugin project. Their classpath may contain Gradle's own API JARs; regular
/// application and library modules must never see them.
pub fn module_is_build_logic(module: &ModuleInfo) -> bool {
    path_has_build_logic_component(Path::new(&module.gradle_path.replace(':', "/")))
        || path_has_build_logic_component(&module.dir)
}

fn path_has_build_logic_component(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some("build-logic" | "buildSrc" | "convention-plugins")
        )
    })
}

/// Modules whose compile classpath legitimately contains Gradle's own API JARs: modules of an
/// included `build-logic` build, `buildSrc`, convention-plugin projects, and the root project
/// (which owns `settings.gradle.kts` / the root build script).
fn build_logic_module_ids(
    modules: &[ModuleInfo],
    build_scripts: &[BuildScript],
    root_module: Option<ModuleId>,
) -> FxHashSet<ModuleId> {
    let mut ids: FxHashSet<ModuleId> = FxHashSet::default();
    for module in modules {
        if module_is_build_logic(module) {
            ids.insert(module.id);
        }
    }
    for script in build_scripts {
        if path_has_build_logic_component(&script.path) {
            ids.insert(script.module_id);
        }
    }
    if let Some(root) = root_module {
        ids.insert(root);
    }
    ids
}

/// Compile-classpath visibility closure for one module: itself, every direct non-test module
/// dependency, and their transitive non-test dependencies (a superset of Gradle's `api`
/// propagation, which is safe for symbol resolution).
fn visible_module_closure(modules: &[ModuleInfo], start: ModuleId) -> FxHashSet<ModuleId> {
    let mut seen: FxHashSet<ModuleId> = FxHashSet::default();
    seen.insert(start);
    let mut queue = vec![start];
    while let Some(current) = queue.pop() {
        let Some(module) = modules.get(current.0 as usize) else {
            continue;
        };
        for dep in &module.deps {
            if dep.is_test {
                continue;
            }
            if seen.insert(dep.target) {
                queue.push(dep.target);
            }
        }
    }
    seen
}

/// Fill `ModuleInfo.libraries` from the workspace-wide resolved pool (#490).
///
/// A library is owned by every module that declares it (or a conflicting version of it).
/// A module's list is the owned libraries of every module on its compile classpath, so a
/// `:build-logic`-only JAR is never listed for `:app`. Unowned libraries (Android SDK, JDK,
/// catalog defaults) stay in the global pool and are never copied into every module.
fn populate_module_libraries(
    modules: &mut [ModuleInfo],
    module_coords: &[Vec<(String, String, Option<String>)>],
    global_libraries: &[LibraryEntry],
    conflict_entries: &FxHashMap<(String, String, Option<String>), Vec<LibraryEntry>>,
    build_logic_modules: &FxHashSet<ModuleId>,
) {
    let n = modules.len();
    let mut owned: Vec<Vec<usize>> = vec![Vec::new(); n];
    for mi in 0..n {
        let mut ids: Vec<usize> = Vec::new();
        for coord in module_coords.get(mi).into_iter().flatten() {
            if let Some(entries) = conflict_entries.get(coord) {
                for entry in entries {
                    if let Some(gi) = global_libraries
                        .iter()
                        .position(|existing| existing.jar_path == entry.jar_path)
                    {
                        ids.push(gi);
                    }
                }
            } else {
                for (gi, library) in global_libraries.iter().enumerate() {
                    let Some((group, artifact, version)) = library
                        .coordinates
                        .as_deref()
                        .and_then(split_library_coordinates)
                    else {
                        continue;
                    };
                    // KMP/AndroidX artifacts are published under variant names
                    // (`foo-android`, `foo-jvm`) of the declared artifact.
                    let artifact_matches = artifact == coord.1
                        || artifact.starts_with(&format!("{}-", coord.1))
                        || coord.1.starts_with(&format!("{}-", artifact));
                    if group != coord.0 || !artifact_matches {
                        continue;
                    }
                    if coord.2.as_deref().map_or(true, |wanted| wanted == version) {
                        ids.push(gi);
                    }
                }
            }
        }
        if build_logic_modules.contains(&modules[mi].id) {
            for (gi, library) in global_libraries.iter().enumerate() {
                if library
                    .coordinates
                    .as_deref()
                    .is_some_and(|c| c.starts_with("org.gradle:gradle-api:"))
                {
                    ids.push(gi);
                }
            }
        }
        ids.sort_unstable();
        ids.dedup();
        owned[mi] = ids;
    }

    let mut owners: Vec<Vec<ModuleId>> = vec![Vec::new(); global_libraries.len()];
    for (mi, ids) in owned.iter().enumerate() {
        for &gi in ids {
            owners[gi].push(ModuleId(mi as u32));
        }
    }

    let visibility: Vec<FxHashSet<ModuleId>> = (0..n)
        .map(|mi| visible_module_closure(modules, ModuleId(mi as u32)))
        .collect();

    for mi in 0..n {
        let mut libraries: Vec<&LibraryEntry> = Vec::new();
        for (gi, library) in global_libraries.iter().enumerate() {
            let jar_owners = &owners[gi];
            if jar_owners.is_empty() {
                continue;
            }
            if jar_owners
                .iter()
                .any(|owner| visibility[mi].contains(owner))
            {
                libraries.push(library);
            }
        }
        libraries.sort_by(|a, b| {
            (a.coordinates.as_deref(), a.jar_path.as_os_str())
                .cmp(&(b.coordinates.as_deref(), b.jar_path.as_os_str()))
        });
        libraries.dedup_by(|a, b| a.jar_path == b.jar_path);
        modules[mi].libraries = libraries.into_iter().cloned().collect();
    }
}

/// Collect Gradle Kotlin build scripts (`.kts`) under `root`, excluding build output and
/// tool caches. Each script is attributed to its deepest containing module so resolution
/// and visibility behave like the module that owns the script.
pub(crate) fn discover_build_scripts(
    root: &Path,
    modules: &[ModuleInfo],
    root_module: Option<ModuleId>,
) -> Vec<BuildScript> {
    let canonical_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut out: Vec<BuildScript> = Vec::new();
    for entry in WalkDir::new(&canonical_root)
        .max_depth(20)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !matches!(
                name.as_ref(),
                ".git"
                    | ".gradle"
                    | ".idea"
                    | ".knav"
                    | "build"
                    | "target"
                    | "node_modules"
                    | ".bench"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_file()
            || entry.path().extension().and_then(|e| e.to_str()) != Some("kts")
        {
            continue;
        }
        let path = entry.path().to_path_buf();
        let module_id = modules
            .iter()
            .filter(|m| path.starts_with(&m.dir))
            .max_by_key(|m| m.dir.as_os_str().len())
            .map(|m| m.id)
            .or(root_module)
            .unwrap_or(ModuleId(0));
        out.push(BuildScript { path, module_id });
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out.dedup_by(|a, b| a.path == b.path);
    out
}

/// True when `path` is a Gradle Kotlin script admitted by startup discovery: a `.kts` file
/// under `root` that is not inside build output or a tool cache.
pub fn is_gradle_script_path(root: &Path, path: &Path) -> bool {
    if path.extension().and_then(|e| e.to_str()) != Some("kts") {
        return false;
    }
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(rel) = path.strip_prefix(&root) else {
        return false;
    };
    !rel.components().any(|c| {
        matches!(
            c.as_os_str().to_str(),
            Some(".git")
                | Some(".gradle")
                | Some(".idea")
                | Some(".knav")
                | Some("build")
                | Some("target")
                | Some("node_modules")
                | Some(".bench")
        )
    })
}

fn discover_module_dirs(
    root: &Path,
) -> (Vec<(String, PathBuf)>, FxHashMap<(String, String), String>) {
    let mut modules: FxHashMap<String, PathBuf> = FxHashMap::default();
    // `includeBuild(...) { dependencySubstitution { substitute(module("g:a")) } }`:
    // Maven coordinate -> the included build's project path as modelled in this workspace.
    let mut substitutions: FxHashMap<(String, String), String> = FxHashMap::default();
    let mut custom_dirs: FxHashMap<String, PathBuf> = FxHashMap::default();
    // Projects declared through a custom settings DSL (`+"name"` in ktor's `projects { ... }`)
    // as `(project name, nested directory prefix)` pairs.
    let mut custom_projects: Vec<(String, String)> = Vec::new();
    // `project(":old").name = "new"` renames, applied to every discovered project path.
    let mut rename_map: FxHashMap<String, String> = FxHashMap::default();
    // Includes whose project name is only known at Gradle configuration time
    // (`include ":${child.name}"`, `include(line)`); resolved by basename after discovery.
    let mut dynamic_includes = false;
    // Static prefixes of interpolated includes (`:compiler-compat:${it.name}` ->
    // `:compiler-compat`). Unclaimed directories below such a prefix keep it instead of
    // collapsing to a flat `:<basename>` that no build script references.
    let mut dynamic_prefixes: Vec<String> = Vec::new();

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

            // Capture `project(":old").name = "new"` renames (OkHttp renames `:mockwebserver`
            // to `:mockwebserver3`), preserving the original directory.
            for cap in regex_project_name().captures_iter(&cleaned) {
                rename_map.insert(normalize_gradle_path(&cap[1]), cap[2].to_string());
            }

            // Capture include(...) blocks (Kotlin DSL) AND Groovy `include ':a', ':b'` statements
            let re_inc = regex_include();
            let re_str = regex_quoted_str();
            for cap in re_inc.captures_iter(&cleaned) {
                let args = &cap[1];
                for s in re_str.captures_iter(args) {
                    if s[1].contains('$') {
                        dynamic_includes = true;
                        let literal = s[1].split('$').next().unwrap_or("");
                        let prefix = literal
                            .trim_end_matches(':')
                            .trim_start_matches(':')
                            .to_string();
                        if !dynamic_prefixes.contains(&prefix) {
                            dynamic_prefixes.push(prefix);
                        }
                        continue;
                    }
                    let gpath = normalize_gradle_path(&s[1]);
                    let dir = custom_dirs.get(&gpath).cloned().unwrap_or_else(|| {
                        let rel = gpath.trim_start_matches(':').replace(':', "/");
                        root.join(rel)
                    });
                    if dir.is_dir() {
                        modules.insert(apply_project_renames(&gpath, &rename_map), dir);
                    }
                }
                if !args.contains('"')
                    && !args.contains('\'')
                    && args.chars().any(|c| c.is_ascii_alphabetic() || c == '_')
                {
                    // Bare identifier / expression argument such as `include(line)`.
                    dynamic_includes = true;
                }
            }
            let re_inc_groovy = regex_include_groovy();
            for cap in re_inc_groovy.captures_iter(&cleaned) {
                let args = &cap[1];
                for s in re_str.captures_iter(args) {
                    if s[1].contains('$') {
                        dynamic_includes = true;
                        let literal = s[1].split('$').next().unwrap_or("");
                        let prefix = literal
                            .trim_end_matches(':')
                            .trim_start_matches(':')
                            .to_string();
                        if !dynamic_prefixes.contains(&prefix) {
                            dynamic_prefixes.push(prefix);
                        }
                        continue;
                    }
                    let gpath = normalize_gradle_path(&s[1]);
                    let dir = custom_dirs.get(&gpath).cloned().unwrap_or_else(|| {
                        let rel = gpath.trim_start_matches(':').replace(':', "/");
                        root.join(rel)
                    });
                    if dir.is_dir() {
                        modules.insert(apply_project_renames(&gpath, &rename_map), dir);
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
                    // Substitutions live in the includeBuild block, so scope them to it.
                    let match_end = cap.get(0).map(|m| m.end()).unwrap_or(0);
                    let rest = &cleaned[match_end..];
                    let mut trimmed = rest.trim_start();
                    let mut open = match_end + (rest.len() - trimmed.len());
                    // `includeBuild("x") { ... }`: the regex stops at the closing quote.
                    if let Some(after) = trimmed.strip_prefix(')') {
                        open += 1 + (after.len() - after.trim_start().len());
                        trimmed = after.trim_start();
                    }
                    if trimmed.starts_with('{') {
                        if let Some(close) = matching_brace(&cleaned, open) {
                            let block = &cleaned[open + 1..close];
                            for sub in regex_dependency_substitution().captures_iter(block) {
                                let mut parts = sub[1].split(':');
                                let (Some(group), Some(artifact)) = (parts.next(), parts.next())
                                else {
                                    continue;
                                };
                                let target = normalize_gradle_path(&sub[2]);
                                let target = if prefix == ":" {
                                    target
                                } else {
                                    format!("{prefix}{target}")
                                };
                                substitutions
                                    .insert((group.to_string(), artifact.to_string()), target);
                            }
                        }
                    }
                }
            }

            // Custom settings DSLs (ktor: `projects { server { +"ktor-server-core" } }`)
            // declare projects with `+` operators instead of `include(...)`.
            custom_projects = parse_custom_settings_projects(&cleaned);
        }
    }

    // Every directory that looks like a Gradle project (contains a build script). Used both to
    // resolve custom-DSL declarations and as the walk fallback for dynamically included modules.
    let mut build_dirs: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(root)
        .max_depth(5)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            if e.depth() > 0
                && (e.path().join("settings.gradle.kts").is_file()
                    || e.path().join("settings.gradle").is_file())
            {
                // A nested build root owns its own project tree; its modules are discovered
                // through `includeBuild`, never as phantom projects of the main build.
                return false;
            }
            !matches!(
                name.as_ref(),
                ".git"
                    | ".gradle"
                    | ".idea"
                    | ".knav"
                    | "build"
                    | "target"
                    | "node_modules"
                    | "src"
                    | ".bench"
            )
        })
        .flatten()
    {
        if !entry.file_type().is_dir() || entry.path() == root {
            continue;
        }
        let dir = entry.path();
        if dir.join("build.gradle.kts").is_file() || dir.join("build.gradle").is_file() {
            build_dirs.push(dir.to_path_buf());
        }
    }
    build_dirs.sort();

    // Resolve custom-DSL projects to directories. Prefer an explicit `projectDir` override,
    // then the nested prefix implied by the DSL blocks, then a unique basename match.
    let canonical = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut claimed: FxHashSet<PathBuf> = modules.values().map(|p| canonical(p)).collect();
    for (name, prefix) in custom_projects {
        let gpath = format!(":{name}");
        if modules.contains_key(&gpath) || modules.contains_key(&format!(":{}", name)) {
            continue;
        }
        let rel_of = |d: &PathBuf| {
            d.strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default()
        };
        let prefixed = format!("{prefix}/{name}");
        let by_prefix = build_dirs.iter().find(|d| rel_of(d) == prefixed);
        let by_name: Vec<&PathBuf> = build_dirs
            .iter()
            .filter(|d| {
                d.file_name()
                    .map(|n| n.to_string_lossy() == name)
                    .unwrap_or(false)
            })
            .collect();
        let dir = custom_dirs
            .get(&gpath)
            .cloned()
            .or_else(|| by_prefix.cloned())
            .or_else(|| (by_name.len() == 1).then(|| by_name[0].clone()));
        if let Some(dir) = dir {
            if dir.is_dir() {
                claimed.insert(canonical(&dir));
                modules.insert(apply_project_renames(&gpath, &rename_map), dir);
            }
        }
    }

    // Dynamic includes cannot be expanded statically, but Gradle still declares those
    // projects by their flat name (`project(":alpha")`), so map each unclaimed build
    // directory to `:<basename>` instead of the directory-derived path.
    if dynamic_includes {
        for dir in &build_dirs {
            let canon_dir = canonical(dir);
            if claimed.contains(&canon_dir) || !has_source_layout(dir) {
                continue;
            }
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let rel = dir
                .strip_prefix(root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            // Keep the literal prefix of the include template when the directory lives under
            // it; only a template with no static prefix maps to a flat `:<basename>`.
            let gpath = dynamic_prefixes
                .iter()
                .filter(|p| !p.is_empty())
                .find(|p| {
                    let p = p.replace(':', "/");
                    rel == p || rel.starts_with(&format!("{p}/"))
                })
                .map(|p| format!(":{}:{name}", p.replace(':', ":")))
                .unwrap_or_else(|| format!(":{name}"));
            if modules.contains_key(&gpath) {
                continue;
            }
            claimed.insert(canon_dir);
            modules.insert(apply_project_renames(&gpath, &rename_map), dir.clone());
        }
    }

    // Walk fallback: catch modules included dynamically or projects without settings.gradle,
    // without duplicating directories already mapped via settings parsing or custom DSLs.
    for dir in build_dirs {
        let canon_dir = canonical(&dir);
        if claimed.contains(&canon_dir) {
            continue;
        }
        if has_source_layout(&dir) {
            if let Ok(rel) = dir.strip_prefix(root) {
                let gpath = format!(
                    ":{}",
                    rel.components()
                        .map(|c| c.as_os_str().to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(":")
                );
                modules.entry(gpath).or_insert_with(|| dir.clone());
            }
        }
    }

    // Always model the root project: root-level scripts and the version catalog belong to it
    // even when the workspace has no root `src/` (okhttp, thunderbird). An empty-source root is
    // harmless because `has_source_layout` keeps it out of the walk fallback.
    modules
        .entry(":".to_string())
        .or_insert_with(|| root.to_path_buf());

    let mut result: Vec<(String, PathBuf)> = modules.into_iter().collect();
    result.sort_by(|a, b| a.0.cmp(&b.0));
    // A source-less root is a build-script/catalog owner, not a resolution-first module: keep
    // it last so existing module ordering (and ranks) for real projects is unchanged.
    if !root.join("src").is_dir() {
        if let Some(pos) = result.iter().position(|(p, _)| p == ":") {
            let root_entry = result.remove(pos);
            result.push(root_entry);
        }
    }
    (result, substitutions)
}

/// Collect top-level `const val NAME = "literal"` (and simple `val NAME = "literal"`)
/// declarations from `buildSrc`/`build-logic` Kotlin sources so build-script expressions like
/// `namespace = APP_ID` can be resolved without running Gradle.
fn discover_build_constants(root: &Path) -> FxHashMap<String, String> {
    let mut dirs: Vec<PathBuf> = [
        "buildSrc",
        "build-logic",
        "gradle/build-logic",
        "convention-plugins",
    ]
    .iter()
    .map(|rel| root.join(rel))
    .filter(|d| d.is_dir())
    .collect();
    // Constants may live in an included build (`includeBuild("build-plugin")`), not only in
    // the conventional `build-logic` directory.
    if let Ok(settings) = std::fs::read_to_string(root.join("settings.gradle.kts"))
        .or_else(|_| std::fs::read_to_string(root.join("settings.gradle")))
    {
        let cleaned = strip_comments(&settings);
        for cap in regex_include_build().captures_iter(&cleaned) {
            let d = root.join(&cap[1]);
            if d.is_dir() {
                dirs.push(d);
            }
        }
    }
    dirs.sort();
    dirs.dedup();
    let mut sources: Vec<PathBuf> = Vec::new();
    for d in dirs {
        for entry in WalkDir::new(&d)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !matches!(
                    n.as_ref(),
                    "build" | ".gradle" | ".git" | "test" | "node_modules"
                )
            })
            .flatten()
        {
            let path = entry.path();
            if path.is_file()
                && matches!(
                    path.extension().and_then(|e| e.to_str()),
                    Some("kt") | Some("kts")
                )
            {
                sources.push(path.to_path_buf());
            }
        }
    }
    // Deterministic order: duplicate simple names must not depend on filesystem traversal.
    sources.sort();

    // Collect every `const val NAME = <expr>` first, then evaluate to a fixpoint so
    // constants may reference constants declared in other files.
    let mut decls: Vec<(String, String)> = Vec::new();
    for p in sources {
        let Ok(raw) = std::fs::read_to_string(&p) else {
            continue;
        };
        let text = strip_comments(&raw);
        for cap in regex_build_const().captures_iter(&text) {
            let name = cap[1].to_string();
            let after = cap.get(0).map(|m| m.end()).unwrap_or(0);
            // A `+` continuation may span lines, so take the whole expression, not the line.
            let end = scan_gradle_expr_end(&text, after);
            let expr = text[after..end].trim().to_string();
            decls.push((name, expr));
        }
    }

    let mut map: FxHashMap<String, String> = FxHashMap::default();
    let mut ambiguous: FxHashSet<String> = FxHashSet::default();
    for _ in 0..4 {
        let mut changed = false;
        for (name, expr) in &decls {
            let evaluated = eval_gradle_string_expr(expr, 0, &map)
                .and_then(|(value, end)| expr[end..].trim().is_empty().then_some(value));
            // Numeric build constants (`const val SDK = 36`) feed compileSdk resolution.
            let evaluated = evaluated.or_else(|| {
                let e = expr.trim();
                (!e.is_empty() && e.chars().all(|c| c.is_ascii_digit())).then(|| e.to_string())
            });
            let Some(value) = evaluated else {
                continue;
            };
            match map.get(name) {
                None => {
                    map.insert(name.clone(), value);
                    changed = true;
                }
                Some(old) if old != &value => {
                    // Two different declarations share a simple name with different values.
                    ambiguous.insert(name.clone());
                }
                _ => {}
            }
        }
        if !changed {
            break;
        }
    }
    // Drop ambiguous names AND every constant derived from one: a dependent may have been
    // evaluated with an arbitrary one of the conflicting values.
    let mut poisoned = ambiguous;
    loop {
        let mut added = false;
        for (name, expr) in &decls {
            if poisoned.contains(name) {
                continue;
            }
            let references_poisoned =
                ident_tokens_outside_strings(expr).any(|t| poisoned.contains(t));
            if references_poisoned {
                poisoned.insert(name.clone());
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    for name in poisoned {
        map.remove(&name);
    }
    map
}

/// Statically resolve `build-logic` convention plugins to the project dependencies they inject.
/// Maps plugin id (`nowinandroid.android.feature`) -> `[(gradle_path, is_api)]`.
fn discover_convention_plugins(
    root: &Path,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> (
    FxHashMap<String, Vec<(String, bool)>>,
    FxHashMap<String, GeneratedArtifacts>,
    FxHashMap<String, u32>,
) {
    let mut map: FxHashMap<String, Vec<(String, bool)>> = FxHashMap::default();
    let mut artifact_map: FxHashMap<String, GeneratedArtifacts> = FxHashMap::default();
    let mut sdk_map: FxHashMap<String, u32> = FxHashMap::default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    for rel in [
        "build-logic",
        "buildSrc",
        "gradle/build-logic",
        "convention-plugins",
    ] {
        let d = root.join(rel);
        if d.is_dir() {
            dirs.push(d);
        }
    }

    // Follow `includeBuild(...)` declarations from the main build and from included builds
    // themselves: a plugin build may live in any directory name (`build-plugin`, `plugins`, ...).
    let mut pending: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut seen_settings: FxHashSet<PathBuf> = FxHashSet::default();
    while let Some(build_root) = pending.pop() {
        let Some(settings) = ["settings.gradle.kts", "settings.gradle"]
            .iter()
            .map(|f| build_root.join(f))
            .find(|p| p.is_file())
        else {
            continue;
        };
        let key = std::fs::canonicalize(&settings).unwrap_or_else(|_| settings.clone());
        if !seen_settings.insert(key) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&settings) else {
            continue;
        };
        let cleaned = strip_comments(&raw);
        for cap in regex_include_build().captures_iter(&cleaned) {
            let d = build_root.join(&cap[1]);
            if d.is_dir() {
                pending.push(d.clone());
                dirs.push(d);
            }
        }
    }
    dirs.sort();
    dirs.dedup();

    if dirs.is_empty() {
        for entry in WalkDir::new(root)
            .max_depth(4)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !matches!(
                    n.as_ref(),
                    ".git"
                        | ".gradle"
                        | "build"
                        | "src"
                        | "node_modules"
                        | ".bench"
                        | "target"
                        | ".idea"
                )
            })
            .flatten()
        {
            if entry.file_type().is_dir() {
                let n = entry.file_name().to_string_lossy();
                if matches!(
                    n.as_ref(),
                    "build-logic" | "buildSrc" | "convention-plugins"
                ) {
                    dirs.push(entry.path().to_path_buf());
                }
            }
        }
    }

    // Gather every build script / Kotlin source that may register convention plugins, in a
    // deterministic order. The root build script itself can register plugins too.
    let mut sources: Vec<PathBuf> = Vec::new();
    for f in ["build.gradle.kts", "build.gradle"] {
        let p = root.join(f);
        if p.is_file() {
            sources.push(p);
        }
    }
    for d in &dirs {
        for entry in WalkDir::new(d)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !matches!(n.as_ref(), "build" | ".gradle" | ".git" | "target")
            })
            .flatten()
        {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            if matches!(ext, "kt" | "kts" | "gradle") {
                sources.push(p.to_path_buf());
            }
        }
    }
    sources.sort();
    sources.dedup();

    // class simple name -> injected project deps
    let mut class_deps: FxHashMap<String, Vec<(String, bool)>> = FxHashMap::default();
    // class simple name -> generated-Android artifacts declared by that plugin class
    let mut class_artifacts: FxHashMap<String, GeneratedArtifacts> = FxHashMap::default();
    // plugin id -> implementation class
    let mut registrations: Vec<(String, String)> = Vec::new();
    // plugin id -> deps when both live in the same file
    let mut direct: FxHashMap<String, Vec<(String, bool)>> = FxHashMap::default();
    // plugin id -> artifacts when both live in the same file
    let mut direct_artifacts: FxHashMap<String, GeneratedArtifacts> = FxHashMap::default();
    // implementation class -> compileSdk declared by the plugin
    let mut class_sdk: FxHashMap<String, u32> = FxHashMap::default();
    // plugin id -> compileSdk when declared in the same file
    let mut direct_sdk: FxHashMap<String, u32> = FxHashMap::default();

    for p in sources {
        {
            let Ok(raw) = std::fs::read_to_string(&p) else {
                continue;
            };
            let text = strip_comments(&raw);
            let artifacts = parse_artifacts_with_applied(&text, p.parent().unwrap_or(root), root);
            let sdk = parse_compile_sdk(&text, catalog, build_constants, gradle_properties);

            let mut deps: Vec<(String, bool)> = Vec::new();
            for cap in regex_dep_project().captures_iter(&text) {
                let cfg = cap[1].trim_matches(|c| c == '\'' || c == '"');
                deps.push((
                    normalize_gradle_path(&cap[2]),
                    cfg == "api" || cfg.ends_with("Api"),
                ));
            }
            for cap in regex_dep_accessor().captures_iter(&text) {
                let cfg = cap[1].trim_matches(|c| c == '\'' || c == '"');
                deps.push((
                    format!(":{}", cap[2].replace('.', ":")),
                    cfg == "api" || cfg.ends_with("Api"),
                ));
            }

            // Registrations may pair `id =` with `implementationClass =` in any order.
            for cap in regex_impl_then_id().captures_iter(&text) {
                registrations.push((cap[2].to_string(), cap[1].to_string()));
            }
            for cap in regex_id_then_impl().captures_iter(&text) {
                registrations.push((cap[1].to_string(), cap[2].to_string()));
            }
            // Version-catalog expressions: `id = libs.plugins.foo.bar[.asProvider()].get().pluginId`.
            for cap in regex_impl_then_catalog_id().captures_iter(&text) {
                if let Some(id) = catalog.plugins.get(&cap[2].replace(['-', '_'], ".")) {
                    registrations.push((id.clone(), cap[1].to_string()));
                }
            }
            for cap in regex_catalog_id_then_impl().captures_iter(&text) {
                if let Some(id) = catalog.plugins.get(&cap[1].replace(['-', '_'], ".")) {
                    registrations.push((id.clone(), cap[2].to_string()));
                }
            }

            if text.contains("Plugin<") {
                let ids: Vec<String> = regex_declared_id()
                    .captures_iter(&text)
                    .map(|c| c[1].to_string())
                    .filter(|i| i.contains('.'))
                    .collect();
                for cap in regex_java_class_name().captures_iter(&text) {
                    class_deps
                        .entry(cap[1].to_string())
                        .or_default()
                        .extend(deps.iter().cloned());
                    class_artifacts
                        .entry(cap[1].to_string())
                        .or_default()
                        .merge(&artifacts);
                    if let Some(version) = sdk {
                        class_sdk.entry(cap[1].to_string()).or_insert(version);
                    }
                }
                for id in ids {
                    if let Some(version) = sdk {
                        direct_sdk.entry(id.clone()).or_insert(version);
                    }
                    direct
                        .entry(id.clone())
                        .or_default()
                        .extend(deps.iter().cloned());
                    direct_artifacts.entry(id).or_default().merge(&artifacts);
                }
            }

            // Precompiled script plugins (`foo.gradle.kts` in `src/main/kotlin`) register the
            // plugin id `<package>.<file name>` implicitly, with no `gradlePlugin` block.
            if p.file_name()
                .map_or(false, |n| n.to_string_lossy().ends_with(".gradle.kts"))
            {
                let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
                let stem = stem.strip_suffix(".gradle").unwrap_or(stem);
                let pkg = regex_package_decl()
                    .captures(&text)
                    .map(|c| c[1].to_string());
                let id = match pkg {
                    Some(pkg) if !pkg.is_empty() => format!("{pkg}.{stem}"),
                    _ => stem.to_string(),
                };
                if !id.is_empty() {
                    if let Some(version) = sdk {
                        direct_sdk.entry(id.clone()).or_insert(version);
                    }
                    direct
                        .entry(id.clone())
                        .or_default()
                        .extend(deps.iter().cloned());
                    direct_artifacts.entry(id).or_default().merge(&artifacts);
                }
            }
        }
    }

    for (id, deps) in direct {
        map.entry(id).or_default().extend(deps);
    }
    for (id, version) in direct_sdk {
        sdk_map.entry(id).or_insert(version);
    }
    for (id, arts) in direct_artifacts {
        artifact_map.entry(id).or_default().merge(&arts);
    }
    for (id, impl_class) in registrations {
        let simple = impl_class.rsplit('.').next().unwrap_or(&impl_class);
        if let Some(deps) = class_deps.get(simple) {
            map.entry(id.clone())
                .or_default()
                .extend(deps.iter().cloned());
        }
        if let Some(arts) = class_artifacts.get(simple) {
            artifact_map.entry(id.clone()).or_default().merge(arts);
        }
        if let Some(version) = class_sdk.get(simple) {
            sdk_map.entry(id).or_insert(*version);
        }
    }
    // Deterministic, deduplicated deps: the same project may be injected as both api and
    // implementation by different convention plugins, which must collapse to `api`.
    for deps in map.values_mut() {
        deps.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        deps.dedup_by(|a, b| {
            if a.0 == b.0 {
                b.1 |= a.1;
                true
            } else {
                false
            }
        });
    }
    for arts in artifact_map.values_mut() {
        arts.finish();
    }
    (map, artifact_map, sdk_map)
}

/// True when `dir` is itself a Gradle project root (has a build script). Such a directory must
/// never be treated as a KMP source-set container of its parent module: its `src` belongs to the
/// child project. A directory with only `settings.gradle(.kts)` is a build *root*, not a project,
/// so its sources still need to be indexed somewhere.
fn is_nested_gradle_project(dir: &Path) -> bool {
    dir.join("build.gradle.kts").is_file() || dir.join("build.gradle").is_file()
}

/// True when a module directory contains any recognized source layout: the classic
/// `src/`, a KMP source set directly under the module (`common/src`, `jvm/kotlin`, ...),
/// or a root-level language directory.
fn has_source_layout(dir: &Path) -> bool {
    if dir.join("src").is_dir() {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        if !p.is_dir() {
            return false;
        }
        let name = e.file_name().to_string_lossy().to_string();
        if is_non_source_set_container(&name) {
            return false;
        }
        // A nested Gradle project's `src` is not this module's source set.
        if is_nested_gradle_project(&p) {
            return false;
        }
        p.join("src").is_dir() || p.join("kotlin").is_dir() || p.join("java").is_dir()
    })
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

/// True when the plugin application ending at `match_end` is followed by `apply false`.
fn is_apply_false(text: &str, match_end: usize) -> bool {
    let rest = text.get(match_end..).unwrap_or_default().trim_start();
    let rest = rest.strip_prefix(')').unwrap_or(rest).trim_start();
    rest.starts_with("apply false") || rest.starts_with("apply(false)")
}

#[allow(clippy::too_many_arguments)]
fn parse_module(
    id: ModuleId,
    gradle_path: &str,
    accessor_key: &str,
    dir: &Path,
    root: &Path,
    path_to_id: &FxHashMap<String, ModuleId>,
    accessor_to_id: &FxHashMap<String, ModuleId>,
    normalized_to_id: &FxHashMap<String, ModuleId>,
    catalog: &VersionCatalog,
    convention_plugins: &FxHashMap<String, Vec<(String, bool)>>,
    convention_artifacts: &FxHashMap<String, GeneratedArtifacts>,
    convention_compile_sdk: &FxHashMap<String, u32>,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
    dependency_substitutions: &FxHashMap<(String, String), String>,
    root_group: Option<&str>,
) -> (
    ModuleInfo,
    Option<u32>,
    Vec<(String, String, Option<String>)>,
    Vec<PlatformCoordinate>,
) {
    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| dir.join(f))
        .find(|p| p.is_file());
    let variant_override = android_variant_override();

    let mut namespace = None;
    let mut is_android = false;
    let mut compile_sdk = None;
    let mut deps_set: FxHashMap<(ModuleId, bool), bool> = FxHashMap::default();
    let mut coords: Vec<(String, String, Option<String>)> = Vec::new();
    let mut platforms: FxHashSet<PlatformCoordinate> = FxHashSet::default();
    let mut generated = GeneratedArtifacts::default();
    let mut compose_package: Option<String> = None;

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

            if let Some(resolved) = resolve_namespace_expr(&text, build_constants) {
                namespace = Some(resolved);
                is_android = true;
            }

            if let Some(version) =
                parse_compile_sdk(&text, catalog, build_constants, gradle_properties)
            {
                compile_sdk = Some(compile_sdk.map_or(version, |prev: u32| prev.max(version)));
            }

            // Generated Android artifacts declared in build scripts (no prior Gradle build),
            // including scripts applied with `apply from:` and convention plugins applied below.
            generated.merge(&parse_artifacts_with_applied_variant(
                &text,
                dir,
                root,
                variant_override.as_deref(),
            ));
            if let Some(cap) = regex_compose_package().captures(&text) {
                compose_package = Some(cap[1].to_string());
            }

            // Project, catalog, Maven and `kotlin("...")` dependencies (also from applied scripts).
            collect_dependency_coords(
                &text,
                id,
                path_to_id,
                accessor_to_id,
                normalized_to_id,
                catalog,
                build_constants,
                gradle_properties,
                dependency_substitutions,
                &mut deps_set,
                &mut coords,
                &mut platforms,
            );

            // Convention plugins applied by id or version-catalog alias inject project deps.
            // `apply false` only declares a plugin for subprojects and must not inject deps.
            let mut applied_ids: Vec<String> = regex_plugin_apply()
                .captures_iter(&text)
                .filter(|c| !is_apply_false(&text, c.get(0).map(|m| m.end()).unwrap_or_default()))
                .map(|c| c[1].to_string())
                .collect();
            for cap in regex_plugin_alias().captures_iter(&text) {
                if is_apply_false(&text, cap.get(0).map(|m| m.end()).unwrap_or_default()) {
                    continue;
                }
                if let Some(id) = catalog.plugins.get(&cap[1].replace(['-', '_'], ".")) {
                    applied_ids.push(id.clone());
                }
            }
            for pid in applied_ids {
                if let Some(arts) = convention_artifacts.get(&pid) {
                    generated.merge(arts);
                }
                if let Some(cdeps) = convention_plugins.get(&pid) {
                    for (ppath, is_api) in cdeps {
                        if let Some(&target_id) = path_to_id.get(ppath) {
                            if target_id != id {
                                let entry = deps_set.entry((target_id, false)).or_insert(false);
                                *entry = *entry || *is_api;
                            }
                        }
                    }
                }
                if let Some(version) = convention_compile_sdk.get(&pid) {
                    compile_sdk =
                        Some(compile_sdk.map_or(*version, |prev: u32| prev.max(*version)));
                }
            }

            // Dependencies declared in `apply from:` scripts belong to this applying module,
            // exactly as Gradle executes the script in the project context.
            let mut applied_texts = Vec::new();
            collect_applied_script_texts(
                &text,
                dir,
                root,
                &mut FxHashSet::default(),
                0,
                &mut applied_texts,
            );
            for script_text in &applied_texts {
                if let Some(version) =
                    parse_compile_sdk(script_text, catalog, build_constants, gradle_properties)
                {
                    compile_sdk = Some(compile_sdk.map_or(version, |prev: u32| prev.max(version)));
                }
                collect_dependency_coords(
                    script_text,
                    id,
                    path_to_id,
                    accessor_to_id,
                    normalized_to_id,
                    catalog,
                    build_constants,
                    gradle_properties,
                    dependency_substitutions,
                    &mut deps_set,
                    &mut coords,
                    &mut platforms,
                );
            }
        }
    }

    // Dependency-locking files record the exact resolved graph, including test/androidTest
    // configurations and transitive artifacts that no build script names. Merge them last so a
    // locked version wins over a conflicting declaration.
    collect_lockfile_coords(dir, &mut coords);

    // The same coordinate can be declared several ways (`platform(libs.bom)` plus a direct
    // `libs.bom`); resolve each once.
    let mut seen_coords: FxHashSet<(String, String, Option<String>)> = FxHashSet::default();
    coords.retain(|c| seen_coords.insert(c.clone()));
    let mut platforms: Vec<PlatformCoordinate> = platforms.into_iter().collect();
    platforms.sort();

    generated.finish();
    let source_sets =
        discover_source_sets_with_variant(dir, &mut is_android, variant_override.as_deref());

    // Fallback namespace from the manifests of every discovered source set (AGP 8 dropped
    // `package=` from most manifests, so a package-less manifest falls back to the module's
    // own source packages instead of leaving the namespace unknown).
    if namespace.is_none() {
        namespace = namespace_from_source_sets(&source_sets);
    }

    let compose_dirs = discover_compose_dirs(dir);
    if !compose_dirs.is_empty() && compose_package.is_none() {
        compose_package = Some(default_compose_package(root_group, gradle_path, dir));
    }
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
            res_values: generated.res_values,
            build_config_fields: generated.build_config_fields,
            view_binding: generated.view_binding,
            compose_resources_package: compose_package,
            compose_resources_dirs: compose_dirs,
        },
        compile_sdk,
        coords,
        platforms,
    )
}

/// Generated-Android artifacts declared in Gradle scripts (`resValue`, `buildConfigField`,
/// `viewBinding`), including declarations inherited from applied scripts/convention plugins.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GeneratedArtifacts {
    pub res_values: Vec<crate::ResValue>,
    pub build_config_fields: Vec<crate::BuildConfigField>,
    pub view_binding: bool,
}

impl GeneratedArtifacts {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.res_values.extend(other.res_values.iter().cloned());
        self.build_config_fields
            .extend(other.build_config_fields.iter().cloned());
        self.view_binding |= other.view_binding;
    }

    /// Merge only declarations that are not already present. Used when a more specific
    /// scope (the module's own build script) must win over applied scripts.
    fn merge_missing(&mut self, other: &Self) {
        for field in &other.build_config_fields {
            if !self
                .build_config_fields
                .iter()
                .any(|f| f.name == field.name)
            {
                self.build_config_fields.push(field.clone());
            }
        }
        for value in &other.res_values {
            if !self
                .res_values
                .iter()
                .any(|r| r.kind == value.kind && r.name == value.name)
            {
                self.res_values.push(value.clone());
            }
        }
        self.view_binding |= other.view_binding;
    }

    /// Deterministic ordering and dedup. For a field declared both typed and untyped, the
    /// declared type wins; custom fields are sorted by name.
    pub(crate) fn finish(&mut self) {
        self.res_values.sort_by(|a, b| {
            (a.kind.as_str(), a.name.as_str(), a.line).cmp(&(
                b.kind.as_str(),
                b.name.as_str(),
                b.line,
            ))
        });
        self.res_values
            .dedup_by(|a, b| a.kind == b.kind && a.name == b.name);
        self.build_config_fields
            .sort_by(|a, b| a.name.cmp(&b.name).then(a.ty.cmp(&b.ty)));
        let mut fields: Vec<crate::BuildConfigField> =
            Vec::with_capacity(self.build_config_fields.len());
        for field in self.build_config_fields.drain(..) {
            if let Some(existing) = fields.iter_mut().find(|f| f.name == field.name) {
                if existing.ty.is_none() {
                    existing.ty = field.ty;
                }
            } else {
                fields.push(field);
            }
        }
        self.build_config_fields = fields;
    }
}

/// Re-parse the generated-Android-artifact declarations from a module's build script (without
/// root context, so applied scripts resolve relative to the module). Kept for callers/tests that
/// only need names.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_generated_artifacts(
    module_dir: &Path,
) -> (Vec<crate::ResValue>, Vec<String>, bool) {
    let artifacts = parse_generated_artifacts_in(module_dir, module_dir);
    (
        artifacts.res_values,
        artifacts
            .build_config_fields
            .into_iter()
            .map(|f| f.name)
            .collect(),
        artifacts.view_binding,
    )
}

/// Re-parse the generated-Android-artifact declarations, following `apply from:` scripts.
pub(crate) fn parse_generated_artifacts_in(root: &Path, module_dir: &Path) -> GeneratedArtifacts {
    parse_generated_artifacts_in_with_variant(
        root,
        module_dir,
        android_variant_override().as_deref(),
    )
}

/// Variant-aware artifact parse. `variant_override` is the effective active variant
/// (`KNAV_ANDROID_VARIANT` or `.knav/project.json`'s module `activeVariant`).
pub(crate) fn parse_generated_artifacts_in_with_variant(
    root: &Path,
    module_dir: &Path,
    variant_override: Option<&str>,
) -> GeneratedArtifacts {
    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| module_dir.join(f))
        .find(|p| p.is_file());
    let Some(bf) = build_file else {
        return GeneratedArtifacts::default();
    };
    let Ok(raw) = std::fs::read_to_string(&bf) else {
        return GeneratedArtifacts::default();
    };
    let text = strip_comments(&raw);
    parse_artifacts_with_applied_variant(&text, module_dir, root, variant_override)
}

fn parse_artifacts_with_applied(text: &str, module_dir: &Path, root: &Path) -> GeneratedArtifacts {
    let mut out = parse_artifacts_from_text(text);
    let mut visited = FxHashSet::default();
    for script in applied_script_files(text, module_dir, root) {
        out.merge(&collect_script_artifacts(&script, root, &mut visited, 0));
    }
    out.finish();
    out
}

fn collect_script_artifacts(
    path: &Path,
    root: &Path,
    visited: &mut FxHashSet<PathBuf>,
    depth: usize,
) -> GeneratedArtifacts {
    if depth > 8 || !visited.insert(path.to_path_buf()) {
        return GeneratedArtifacts::default();
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return GeneratedArtifacts::default();
    };
    let text = strip_comments(&raw);
    let mut out = parse_artifacts_from_text(&text);
    let dir = path.parent().unwrap_or(root);
    for script in applied_script_files(&text, dir, root) {
        out.merge(&collect_script_artifacts(&script, root, visited, depth + 1));
    }
    out.finish();
    out
}

/// `apply from: "..."` (Groovy) / `apply(from = "...")` (Kotlin) script references.
fn applied_script_files(text: &str, module_dir: &Path, root: &Path) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = regex_apply_from()
        .captures_iter(text)
        .filter_map(|cap| resolve_gradle_script_expr(&cap[1], module_dir, root))
        .filter(|p| p.is_file())
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Transitively collect the stripped text of every `apply from:` script, with cycle/depth guards.
fn collect_applied_script_texts(
    text: &str,
    module_dir: &Path,
    root: &Path,
    visited: &mut FxHashSet<PathBuf>,
    depth: usize,
    out: &mut Vec<String>,
) {
    if depth > 8 {
        return;
    }
    for script in applied_script_files(text, module_dir, root) {
        if !visited.insert(script.clone()) {
            continue;
        }
        let Ok(raw) = std::fs::read_to_string(&script) else {
            continue;
        };
        let script_text = strip_comments(&raw);
        let dir = script.parent().unwrap_or(root).to_path_buf();
        collect_applied_script_texts(&script_text, &dir, root, visited, depth + 1, out);
        out.push(script_text);
    }
}

/// Configuration names that put a dependency on a test (or test-fixture) classpath:
/// `testImplementation`, `androidTestImplementation`, `debugUnitTestApi`, `kspTest`,
/// `testFixturesImplementation`, `testRuntimeOnly`, ... Every variant carries a `test`
/// segment, so the classification is a case-insensitive marker match rather than a fixed
/// list that would silently miss new AGP/KMP configurations.
fn configuration_is_test(cfg: &str) -> bool {
    let cfg = cfg.trim_matches(|c| c == '\'' || c == '"');
    cfg.to_ascii_lowercase().contains("test")
}

/// Dependency-lock files that belong to one module, in deterministic order.
///
/// Supports the modern per-project `gradle.lockfile` (plus its `settings-` / `buildscript-`
/// siblings) and the legacy `gradle/dependency-locks/<configuration>.lockfile` layout.
fn lockfile_paths(module_dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(module_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().ends_with(".lockfile"))
            {
                paths.push(path);
            }
        }
    }
    let legacy = module_dir.join("gradle/dependency-locks");
    if let Ok(entries) = std::fs::read_dir(&legacy) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().is_some_and(|ext| ext == "lockfile") {
                paths.push(path);
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Parse one lockfile line: `group:artifact:version=configuration[,configuration]` (modern)
/// or a bare `group:artifact:version` (legacy per-configuration locks). `empty=...` markers
/// and comments are not coordinates.
fn parse_lockfile_entry(line: &str) -> Option<((String, String), String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let coord = line.split_once('=').map_or(line, |(coord, _)| coord).trim();
    if coord.is_empty() || coord == "empty" {
        return None;
    }
    let mut parts = coord.split(':');
    let group = parts.next()?.trim();
    let artifact = parts.next()?.trim();
    let version = parts.next()?.trim();
    if group.is_empty() || artifact.is_empty() || version.is_empty() || parts.next().is_some() {
        return None;
    }
    Some(((group.to_string(), artifact.to_string()), version.to_string()))
}

/// Merge dependency-lock coordinates into the statically declared ones.
///
/// A lockfile records the exact graph Gradle resolved (all configurations, including test and
/// androidTest, plus transitives no build script names). Lockfile entries are added when the
/// coordinate is otherwise unknown and override a conflicting declared version - a lock is the
/// build's authoritative pin. Ties between locked versions of the same `group:artifact` (one
/// per configuration) are broken by version order, so the merge never depends on file order.
fn collect_lockfile_coords(
    module_dir: &Path,
    coords: &mut Vec<(String, String, Option<String>)>,
) {
    let mut locked: Vec<((String, String), String)> = Vec::new();
    for path in lockfile_paths(module_dir) {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in raw.lines() {
            if let Some(entry) = parse_lockfile_entry(line) {
                locked.push(entry);
            }
        }
    }
    if locked.is_empty() {
        return;
    }
    locked.sort();
    locked.dedup();
    let mut by_ga: FxHashMap<(String, String), String> = FxHashMap::default();
    for ((group, artifact), version) in locked {
        let key = (group, artifact);
        by_ga
            .entry(key)
            .and_modify(|existing| {
                if crate::sdk::compare_versions(&version, existing).is_gt() {
                    *existing = version.clone();
                }
            })
            .or_insert(version);
    }

    for coord in coords.iter_mut() {
        if let Some(locked_version) = by_ga.get(&(coord.0.clone(), coord.1.clone())) {
            coord.2 = Some(locked_version.clone());
        }
    }
    let declared: FxHashSet<(String, String)> =
        coords.iter().map(|c| (c.0.clone(), c.1.clone())).collect();
    let mut additions: Vec<((String, String), String)> = by_ga
        .into_iter()
        .filter(|(ga, _)| !declared.contains(ga))
        .collect();
    additions.sort();
    for ((group, artifact), version) in additions {
        coords.push((group, artifact, Some(version)));
    }
}

/// Record a platform coordinate, keeping exactly one entry per coordinate: an
/// `enforcedPlatform(...)` declaration upgrades a plain `platform(...)` one for the same BOM.
fn record_platform(
    platforms: &mut FxHashSet<PlatformCoordinate>,
    coord: (String, String, Option<String>),
    enforced: bool,
) {
    let key = (coord.0.clone(), coord.1.clone(), coord.2.clone());
    let was_enforced = platforms
        .iter()
        .find(|(g, a, v, _)| (g, a, v) == (&key.0, &key.1, &key.2))
        .is_some_and(|(_, _, _, enforced)| *enforced);
    platforms.retain(|(g, a, v, _)| (g, a, v) != (&key.0, &key.1, &key.2));
    platforms.insert((coord.0, coord.1, coord.2, enforced || was_enforced));
}

/// Extract project/catalog/Maven/`kotlin(...)` dependencies from one Gradle script body and
/// attribute them to `id` (the module that owns or applies the script).
#[allow(clippy::too_many_arguments)]
fn collect_dependency_coords(
    text: &str,
    id: ModuleId,
    path_to_id: &FxHashMap<String, ModuleId>,
    accessor_to_id: &FxHashMap<String, ModuleId>,
    normalized_to_id: &FxHashMap<String, ModuleId>,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
    dependency_substitutions: &FxHashMap<(String, String), String>,
    deps_set: &mut FxHashMap<(ModuleId, bool), bool>,
    coords: &mut Vec<(String, String, Option<String>)>,
    platforms: &mut FxHashSet<PlatformCoordinate>,
) {
    let test_ranges = test_source_set_ranges(text);
    let in_test_source_set = |pos: usize| test_ranges.iter().any(|&(s, e)| pos > s && pos < e);

    // Project dependencies via project(":foo:bar")
    for cap in regex_dep_project().captures_iter(text) {
        let cfg = cap[1].trim_matches(|c| c == '\'' || c == '"');
        let target_path = normalize_gradle_path(&cap[2]);
        if let Some(&target_id) = path_to_id.get(&target_path) {
            if target_id != id {
                let is_api = cfg == "api" || cfg.ends_with("Api");
                let is_test = configuration_is_test(cfg)
                    || in_test_source_set(cap.get(0).unwrap().start());
                let entry = deps_set.entry((target_id, is_test)).or_insert(false);
                *entry = *entry || is_api;
            }
        }
    }

    // Type-safe project accessors: implementation(projects.core.data)
    for cap in regex_dep_accessor().captures_iter(text) {
        let cfg = cap[1].trim_matches(|c| c == '\'' || c == '"');
        let acc = &cap[2];
        let target = accessor_to_id
            .get(acc)
            .or_else(|| normalized_to_id.get(&normalize_accessor(acc)));
        if let Some(&target_id) = target {
            if target_id != id {
                let is_api = cfg == "api" || cfg.ends_with("Api");
                let is_test = configuration_is_test(cfg)
                    || in_test_source_set(cap.get(0).unwrap().start());
                let entry = deps_set.entry((target_id, is_test)).or_insert(false);
                *entry = *entry || is_api;
            }
        }
    }

    // `platform(...)` / `enforcedPlatform(...)` import a BOM whose `dependencyManagement` pins
    // versionless dependents. Record the BOM coordinate explicitly (deduplicated) so SDK
    // resolution can pre-resolve its constraints, and mark it as a platform so it is never
    // reported as an unresolved library (#554).
    for cap in regex_dep_platform().captures_iter(text) {
        let enforced = &cap[1] == "enforcedPlatform";
        let arg = cap[2].trim();
        let coord = if let Some(alias) = arg.strip_prefix("libs.") {
            catalog.libraries.get(alias).cloned()
        } else {
            regex_dep_maven().captures(arg).map(|m| {
                let version = m.get(3).and_then(|vm| {
                    resolve_dependency_version(
                        vm.as_str(),
                        catalog,
                        build_constants,
                        gradle_properties,
                    )
                });
                (m[1].to_string(), m[2].to_string(), version)
            })
        };
        if let Some(coord) = coord {
            record_platform(platforms, coord.clone(), enforced);
            if !coords.contains(&coord) {
                coords.push(coord);
            }
        }
    }

    // External deps via libs.bundles.foo OR libs.foo.bar
    for cap in regex_dep_libs().captures_iter(text) {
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

    // Kotlin Gradle plugin notation: kotlin("test") -> org.jetbrains.kotlin:kotlin-test.
    // Plugin ids (kotlin("jvm"), kotlin("multiplatform"), ...) are deliberately ignored.
    for cap in regex_dep_kotlin().captures_iter(text) {
        let artifact = &cap[1];
        let is_kotlin_artifact =
            matches!(artifact, "test" | "reflect" | "stdlib") || artifact.starts_with("test-");
        if !is_kotlin_artifact {
            continue;
        }
        let name = format!("kotlin-{artifact}");
        if catalog
            .libraries
            .values()
            .any(|(g, a, _)| g == "org.jetbrains.kotlin" && a == &name)
        {
            continue;
        }
        coords.push((
            "org.jetbrains.kotlin".to_string(),
            name,
            catalog.versions.get("kotlin").cloned(),
        ));
    }

    // Direct string Maven coordinates: implementation("group:name:ver"), or version-less
    // "group:name" for BOM-managed / workspace-published artifacts. Interpolated versions are
    // resolved from the catalog/properties when possible, otherwise kept version-less.
    for cap in regex_dep_maven().captures_iter(text) {
        // `includeBuild` dependency substitution turns a Maven coordinate into a project
        // dependency on the included build's module.
        if let Some(target_path) =
            dependency_substitutions.get(&(cap[1].to_string(), cap[2].to_string()))
        {
            if let Some(&target_id) = path_to_id.get(target_path) {
                if target_id != id {
                    let is_test = in_test_source_set(cap.get(0).unwrap().start());
                    deps_set.entry((target_id, is_test)).or_insert(false);
                    continue;
                }
            }
        }
        let version = cap.get(3).and_then(|m| {
            resolve_dependency_version(m.as_str(), catalog, build_constants, gradle_properties)
        });
        coords.push((cap[1].to_string(), cap[2].to_string(), version));
    }

    // Map notation: testImplementation(group = "junit", name = "junit", version = "4.13.2")
    // (also `add("androidTestImplementation", mapOf(...))`-style named arguments). Test
    // configurations use this form as often as the string form, so missing it dropped whole
    // androidTest/test classpaths.
    for cap in regex_dep_maven_map().captures_iter(text) {
        let version = cap.get(3).and_then(|m| {
            resolve_map_notation_version(
                m.as_str(),
                catalog,
                build_constants,
                gradle_properties,
            )
        });
        coords.push((cap[1].to_string(), cap[2].to_string(), version));
    }
}

/// Version expression of a map-notation dependency (`version = "1.0"`,
/// `version = libs.versions.foo.get()` or `version = "$fooVersion"`).
fn resolve_map_notation_version(
    expr: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Option<String> {
    let expr = expr
        .trim()
        .trim_matches(|c| c == '"' || c == '\'')
        .trim();
    if expr.is_empty() {
        return None;
    }
    if expr.contains('$') {
        return resolve_dependency_version(expr, catalog, build_constants, gradle_properties);
    }
    if expr.contains("libs.versions.") || expr.ends_with(".get()") {
        return resolve_version_token(expr, catalog, build_constants, gradle_properties);
    }
    Some(expr.split(':').next().unwrap_or(expr).trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Resolve a Gradle dependency version expression: string literals plus `$name` /
/// `${libs.versions.name.get()}` interpolations. Returns `None` when any part is unknown.
fn resolve_dependency_version(
    expr: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Option<String> {
    let bytes = expr.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'{' {
                let close = expr[i + 2..].find('}')? + i + 2;
                out.push_str(&resolve_version_token(
                    &expr[i + 2..close],
                    catalog,
                    build_constants,
                    gradle_properties,
                )?);
                i = close + 1;
            } else {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric()
                        || bytes[end] == b'_'
                        || bytes[end] == b'.')
                {
                    end += 1;
                }
                if end == start {
                    return None;
                }
                out.push_str(&resolve_version_token(
                    &expr[start..end],
                    catalog,
                    build_constants,
                    gradle_properties,
                )?);
                i = end;
            }
        } else if bytes[i].is_ascii() {
            out.push(bytes[i] as char);
            i += 1;
        } else {
            return None;
        }
    }
    // Maven classifiers (`1.2.3:runtime`) are not part of the version.
    let version = out.split(':').next().unwrap_or_default().trim();
    (!version.is_empty()).then(|| version.to_string())
}

fn resolve_version_token(
    token: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Option<String> {
    let token = token.trim();
    let token = token.strip_suffix(".get()").unwrap_or(token);
    if let Some(rest) = token.strip_prefix("libs.versions.") {
        if let Some(v) = catalog.versions.get(rest) {
            return Some(v.clone());
        }
        // Catalog aliases are stored raw (`compose-bom`) while Gradle exposes them as dotted
        // accessors (`libs.versions.compose.bom`); normalize both sides before matching.
        let want = rest.replace(['-', '_'], ".");
        return catalog
            .versions
            .iter()
            .find(|(k, _)| k.replace(['-', '_'], ".") == want)
            .map(|(_, v)| v.clone());
    }
    let simple = token.rsplit('.').next().unwrap_or(token);
    build_constants
        .get(simple)
        .or_else(|| gradle_properties.get(simple))
        .cloned()
}

fn resolve_gradle_script_expr(expr: &str, module_dir: &Path, root: &Path) -> Option<PathBuf> {
    let lit = first_string_literal(expr)?;
    let root_str = root.to_string_lossy();
    let module_str = module_dir.to_string_lossy();
    let mut path = lit;
    for (token, base) in [
        ("${rootProject.projectDir}", root_str.as_ref()),
        ("$rootProject.projectDir", root_str.as_ref()),
        ("${rootProject.rootDir}", root_str.as_ref()),
        ("$rootProject.rootDir", root_str.as_ref()),
        ("${project.rootDir}", root_str.as_ref()),
        ("$project.rootDir", root_str.as_ref()),
        ("${rootDir}", root_str.as_ref()),
        ("$rootDir", root_str.as_ref()),
        ("${project.projectDir}", module_str.as_ref()),
        ("$project.projectDir", module_str.as_ref()),
        ("${projectDir}", module_str.as_ref()),
        ("$projectDir", module_str.as_ref()),
    ] {
        if path.contains(token) {
            path = path.replace(token, base);
        }
    }
    let p = PathBuf::from(path);
    let joined = if p.is_absolute() {
        p
    } else if expr.contains("rootProject.file") || expr.contains("rootDir") {
        root.join(p)
    } else {
        module_dir.join(p)
    };
    Some(normalize_fs_path(&joined))
}

fn normalize_fs_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Extract the first quoted string literal from `text` (handling escapes).
fn first_string_literal(text: &str) -> Option<String> {
    let mut chars = text.char_indices();
    while let Some((idx, ch)) = chars.next() {
        if ch != '"' && ch != '\'' {
            continue;
        }
        let quote = ch;
        let start = idx + ch.len_utf8();
        let mut end = None;
        let mut escaped = false;
        for (i, c) in chars.by_ref() {
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == quote {
                end = Some(i);
                break;
            }
        }
        if let Some(end) = end {
            return Some(text[start..end].to_string());
        }
    }
    None
}

/// Inner argument text of every `name(...)` call (balanced parentheses, string-aware).
fn call_args_with_offsets(text: &str, name: &str) -> Vec<(usize, String)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find(name) {
        let start = search_from + rel;
        let after = start + name.len();
        search_from = after;
        // Keyword boundary: preceding char must not be an identifier char.
        if start > 0 {
            let prev = bytes[start - 1] as char;
            if prev.is_ascii_alphanumeric() || prev == '_' {
                continue;
            }
        }
        let rest = &text[after..];
        let mut i = 0;
        while i < rest.len() && rest.as_bytes()[i].is_ascii_whitespace() {
            i += 1;
        }
        if rest.as_bytes().get(i) != Some(&b'(') {
            continue;
        }
        let open = after + i;
        let mut depth = 0usize;
        let mut quote: Option<char> = None;
        let mut escaped = false;
        for (offset, ch) in text[open..].char_indices() {
            if let Some(q) = quote {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == q {
                    quote = None;
                }
                continue;
            }
            match ch {
                '"' | '\'' => quote = Some(ch),
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        out.push((start, text[open + 1..open + offset].to_string()));
                        search_from = open + offset + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Parse `key = value` named arguments at the top level of a call's argument list.
fn parse_named_args(args: &str) -> FxHashMap<String, String> {
    let mut out = FxHashMap::default();
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut start = 0;
    let mut parts: Vec<&str> = Vec::new();
    for (i, ch) in args.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(&args[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&args[start..]);
    for part in parts {
        if let Some(eq) = top_level_eq(part) {
            let key = part[..eq].trim();
            if !key.is_empty() && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                out.insert(key.to_string(), part[eq + 1..].trim().to_string());
            }
        }
    }
    out
}

fn top_level_eq(part: &str) -> Option<usize> {
    let mut depth = 0i32;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (i, ch) in part.char_indices() {
        if let Some(q) = quote {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == q {
                quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote = Some(ch),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth -= 1,
            '=' if depth == 0 => {
                let next = part.as_bytes().get(i + 1);
                if next != Some(&b'=') && i > 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

enum ArtifactDecl {
    Field(crate::BuildConfigField),
    Res(crate::ResValue),
}

/// Every `buildConfigField` / `resValue` declaration with its byte offset, so scoped parsing
/// can attribute it to the enclosing variant/flavor/build-type block.
fn extract_artifact_decls(text: &str) -> Vec<(usize, ArtifactDecl)> {
    let mut out = Vec::new();
    for cap in regex_res_value().captures_iter(text) {
        let off = cap.get(0).map(|m| m.start()).unwrap_or(0);
        out.push((
            off,
            ArtifactDecl::Res(crate::ResValue {
                kind: cap[1].to_string(),
                name: cap[2].to_string(),
                line: text[..off].bytes().filter(|&b| b == b'\n').count() as u32,
            }),
        ));
    }
    for cap in regex_build_config_field().captures_iter(text) {
        let off = cap.get(0).map(|m| m.start()).unwrap_or(0);
        out.push((
            off,
            ArtifactDecl::Field(crate::BuildConfigField::typed(
                cap[2].to_string(),
                cap[1].to_string(),
            )),
        ));
    }

    // Named-argument forms: buildConfigField(name = "X", type = "Int", value = ...).
    for (off, args) in call_args_with_offsets(text, "buildConfigField") {
        let named = parse_named_args(&args);
        if let Some(name) = named.get("name").and_then(|v| first_string_literal(v)) {
            let ty = named.get("type").and_then(|v| first_string_literal(v));
            out.push((
                off,
                ArtifactDecl::Field(crate::BuildConfigField { name, ty }),
            ));
        }
    }
    for (off, args) in call_args_with_offsets(text, "resValue") {
        let named = parse_named_args(&args);
        if let Some(name) = named.get("name").and_then(|v| first_string_literal(v)) {
            let kind = named
                .get("type")
                .and_then(|v| first_string_literal(v))
                .unwrap_or_else(|| "string".to_string());
            out.push((
                off,
                ArtifactDecl::Res(crate::ResValue {
                    kind,
                    name,
                    line: 0,
                }),
            ));
        }
    }

    // AGP's map API: buildConfigFields.put("NAME", ...) / buildConfigFields["NAME"] = ...
    for cap in regex_build_config_fields_map().captures_iter(text) {
        let off = cap.get(0).map(|m| m.start()).unwrap_or(0);
        if let Some(name) = cap.get(1).or_else(|| cap.get(2)).map(|m| m.as_str()) {
            out.push((
                off,
                ArtifactDecl::Field(crate::BuildConfigField::untyped(name)),
            ));
        }
    }
    out.sort_by_key(|(off, _)| *off);
    out
}

fn parse_artifacts_from_text(text: &str) -> GeneratedArtifacts {
    let mut out = GeneratedArtifacts::default();
    for (_, decl) in extract_artifact_decls(text) {
        match decl {
            ArtifactDecl::Field(field) => out.build_config_fields.push(field),
            ArtifactDecl::Res(value) => out.res_values.push(value),
        }
    }

    // DataBinding generates binding classes too, and is what enables `<variable>`/
    // `<import>` synthesis (#461).
    if regex_view_binding().is_match(text) || regex_data_binding().is_match(text) {
        out.view_binding = true;
    }
    out.finish();
    out
}

/// Android build-variant declarations (`buildTypes`, `flavorDimensions`, `productFlavors`)
/// parsed from one module's Gradle script.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AndroidVariantModel {
    build_types: Vec<String>,
    flavor_dimensions: Vec<String>,
    flavors: Vec<AndroidFlavor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AndroidFlavor {
    name: String,
    dimension: Option<String>,
}

/// The variant knav treats as active for one Android module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActiveAndroidVariant {
    pub name: String,
    pub flavors: Vec<String>,
    pub build_type: String,
}

/// Precomputed active/inactive classifier for source-set names and generated-tree paths.
#[derive(Debug, Clone)]
pub(crate) struct AndroidVariantSelection {
    pub active: ActiveAndroidVariant,
    active_name: String,
    active_flavors: FxHashSet<String>,
    active_build_type: String,
    known: FxHashSet<String>,
    /// Declared flavor/build-type names, longest first, for segmenting compound source-set
    /// names such as `freePhoneDebug` without resorting to string prefixes.
    component_vocabulary: Vec<String>,
    active_tokens: FxHashSet<String>,
}

/// Explicit runtime override for the active Android variant. Static discovery has no
/// `.knav/project.json`, so the environment variable is its only override.
pub(crate) fn android_variant_override() -> Option<String> {
    android_variant_override_from(std::env::var("KNAV_ANDROID_VARIANT").ok())
}

fn android_variant_override_from(value: Option<String>) -> Option<String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Variant selection inferred from a module's Gradle script, for callers that only have the
/// exported model (`.knav/project.json`) plus the module directory.
pub(crate) fn android_variant_selection_for_module(
    module_dir: &Path,
    override_variant: Option<&str>,
) -> Option<AndroidVariantSelection> {
    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| module_dir.join(f))
        .find(|p| p.is_file())?;
    let raw = std::fs::read_to_string(build_file).ok()?;
    let text = strip_comments(&raw);
    Some(AndroidVariantModel::parse(&text).selection(override_variant))
}

fn normalize_variant_name(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

fn capitalize_build_type(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// Direct `name { ... }` children of every `parent { ... }` block, in source order. Blocks
/// declared through `create("x") { ... }` / `register("x") { ... }` inherit the quoted name.
fn direct_child_blocks(text: &str, parent: &str) -> Vec<(String, usize, usize)> {
    static CREATED: OnceLock<Regex> = OnceLock::new();
    let created = CREATED.get_or_init(|| {
        Regex::new(r#"(?:create|register|getByName|maybeCreate|named)\s*\(\s*["']([^"']+)["']"#)
            .unwrap()
    });
    let blocks = named_brace_blocks(text);
    let mut out: Vec<(String, usize, usize)> = Vec::new();
    for (_, popen, pclose) in blocks
        .iter()
        .filter(|(name, _, _)| name.eq_ignore_ascii_case(parent))
    {
        let mut children: Vec<&(String, usize, usize)> = blocks
            .iter()
            .filter(|(_, open, close)| open > popen && close < pclose)
            .collect();
        children.sort_by_key(|(_, open, close)| (*open, std::cmp::Reverse(*close)));
        let mut kept: Vec<(usize, usize)> = Vec::new();
        for (name, open, close) in children {
            if kept.iter().any(|(ko, kc)| open > ko && close < kc) {
                continue;
            }
            kept.push((*open, *close));
            let resolved = if name.is_empty() {
                created
                    .captures_iter(&text[*popen..*open])
                    .last()
                    .map(|c| c[1].to_string())
            } else {
                Some(name.clone())
            };
            if let Some(name) = resolved {
                out.push((name, *open, *close));
            }
        }
    }
    out.sort_by_key(|(_, open, _)| *open);
    let mut seen: FxHashSet<String> = FxHashSet::default();
    out.retain(|(name, _, _)| seen.insert(name.to_ascii_lowercase()));
    out
}

impl AndroidVariantModel {
    pub(crate) fn parse(text: &str) -> Self {
        static DIMS: OnceLock<Regex> = OnceLock::new();
        static DIMENSION: OnceLock<Regex> = OnceLock::new();
        let dims_re = DIMS
            .get_or_init(|| Regex::new(r"flavorDimensions\s*(?:\+=|=)?\s*([^\n;{}]*)").unwrap());
        let dimension_re = DIMENSION
            .get_or_init(|| Regex::new(r#"dimension\s*(?:=\s*)?["']([^"']+)["']"#).unwrap());
        let mut model = Self::default();
        for cap in dims_re.captures_iter(text) {
            for dimension in string_literals(&cap[1]) {
                if !model
                    .flavor_dimensions
                    .iter()
                    .any(|d| d.eq_ignore_ascii_case(&dimension))
                {
                    model.flavor_dimensions.push(dimension);
                }
            }
        }
        for (name, _, _) in direct_child_blocks(text, "buildTypes") {
            if !model
                .build_types
                .iter()
                .any(|b| b.eq_ignore_ascii_case(&name))
            {
                model.build_types.push(name);
            }
        }
        for (name, open, close) in direct_child_blocks(text, "productFlavors") {
            if model
                .flavors
                .iter()
                .any(|f| f.name.eq_ignore_ascii_case(&name))
            {
                continue;
            }
            let dimension = dimension_re
                .captures(&text[open..close])
                .map(|c| c[1].to_string());
            model.flavors.push(AndroidFlavor { name, dimension });
        }
        model
    }

    pub(crate) fn has_any_declaration(&self) -> bool {
        !self.build_types.is_empty()
            || !self.flavor_dimensions.is_empty()
            || !self.flavors.is_empty()
    }

    fn build_types_with_defaults(&self) -> Vec<String> {
        let mut out = self.build_types.clone();
        for build_type in ["debug", "release"] {
            if !out.iter().any(|b| b.eq_ignore_ascii_case(build_type)) {
                out.push(build_type.to_string());
            }
        }
        out
    }

    fn effective_dimensions(&self) -> Vec<String> {
        if !self.flavor_dimensions.is_empty() {
            return self.flavor_dimensions.clone();
        }
        if self.flavors.is_empty() {
            Vec::new()
        } else {
            vec![String::new()]
        }
    }

    fn flavor_key(flavor: &AndroidFlavor) -> &str {
        flavor.dimension.as_deref().unwrap_or("")
    }

    fn flavor_combinations(&self) -> Vec<Vec<String>> {
        let mut combos: Vec<Vec<String>> = vec![Vec::new()];
        for dimension in self.effective_dimensions() {
            let names: Vec<String> = self
                .flavors
                .iter()
                .filter(|f| Self::flavor_key(f) == dimension)
                .map(|f| f.name.clone())
                .collect();
            if names.is_empty() {
                continue;
            }
            let mut next = Vec::new();
            for combo in &combos {
                for name in &names {
                    let mut extended = combo.clone();
                    extended.push(name.clone());
                    next.push(extended);
                }
            }
            combos = next;
            if combos.len() > 256 {
                combos.truncate(256);
            }
        }
        combos
    }

    /// Every `(flavor combination, build type)` pair, in declaration order.
    fn all_variants(&self) -> Vec<(Vec<String>, String)> {
        let combos = self.flavor_combinations();
        let mut out = Vec::new();
        for build_type in self.build_types_with_defaults() {
            for combo in &combos {
                out.push((combo.clone(), build_type.clone()));
            }
        }
        out
    }

    fn all_variant_names(&self) -> Vec<String> {
        self.all_variants()
            .into_iter()
            .map(|(combo, build_type)| {
                format!("{}{}", combo.concat(), capitalize_build_type(&build_type))
            })
            .collect()
    }

    pub(crate) fn resolve(&self, override_variant: Option<&str>) -> ActiveAndroidVariant {
        let dimensions = self.effective_dimensions();
        let build_types = self.build_types_with_defaults();
        if let Some(raw) = override_variant.map(str::trim).filter(|v| !v.is_empty()) {
            let lower = normalize_variant_name(raw);
            // Exact variant names win outright: the flavor combination is then known rather
            // than guessed from string prefixes (a `demo` flavor must never activate for
            // `demoProDebug`).
            if let Some((flavors, build_type)) = self.all_variants().into_iter().find(
                |(combo, build_type)| {
                    normalize_variant_name(&format!(
                        "{}{}",
                        combo.concat(),
                        capitalize_build_type(build_type)
                    )) == lower
                },
            ) {
                return ActiveAndroidVariant {
                    name: format!(
                        "{}{}",
                        flavors.concat(),
                        capitalize_build_type(&build_type)
                    ),
                    flavors,
                    build_type,
                };
            }
            let build_type = build_types
                .iter()
                .filter(|b| lower.ends_with(&normalize_variant_name(b)))
                .max_by_key(|b| normalize_variant_name(b).len())
                .cloned()
                .unwrap_or_else(|| "debug".to_string());
            let build_type_norm = normalize_variant_name(&build_type);
            let mut prefix = lower.strip_suffix(&build_type_norm).unwrap_or(&lower);
            let mut flavors: Vec<String> = Vec::new();
            for dimension in &dimensions {
                let candidates: Vec<&AndroidFlavor> = self
                    .flavors
                    .iter()
                    .filter(|f| Self::flavor_key(f) == dimension)
                    .collect();
                // Longest exact token only: never fall back to `contains`, and never let a
                // shorter prefix flavor consume the start of a longer sibling's name.
                let best = candidates
                    .iter()
                    .filter(|f| {
                        let normalized = normalize_variant_name(&f.name);
                        !normalized.is_empty() && prefix.starts_with(&normalized)
                    })
                    .max_by_key(|f| normalize_variant_name(&f.name).len());
                if let Some(flavor) = best {
                    let normalized = normalize_variant_name(&flavor.name);
                    prefix = &prefix[normalized.len()..];
                    if !flavors.contains(&flavor.name) {
                        flavors.push(flavor.name.clone());
                    }
                }
            }
            let name = self
                .all_variant_names()
                .into_iter()
                .find(|v| normalize_variant_name(v) == lower)
                .unwrap_or_else(|| raw.to_string());
            return ActiveAndroidVariant {
                name,
                flavors,
                build_type,
            };
        }
        let mut flavors = Vec::new();
        for dimension in &dimensions {
            if let Some(flavor) = self
                .flavors
                .iter()
                .find(|f| Self::flavor_key(f) == dimension)
            {
                flavors.push(flavor.name.clone());
            }
        }
        ActiveAndroidVariant {
            name: format!("{}{}", flavors.concat(), capitalize_build_type("debug")),
            flavors,
            build_type: "debug".to_string(),
        }
    }

    pub(crate) fn selection(&self, override_variant: Option<&str>) -> AndroidVariantSelection {
        let active = self.resolve(override_variant);
        let mut known: FxHashSet<String> = FxHashSet::default();
        let mut component_vocabulary: Vec<String> = Vec::new();
        for build_type in self.build_types_with_defaults() {
            let normalized = normalize_variant_name(&build_type);
            known.insert(normalized.clone());
            component_vocabulary.push(normalized);
        }
        for flavor in &self.flavors {
            let normalized = normalize_variant_name(&flavor.name);
            known.insert(normalized.clone());
            component_vocabulary.push(normalized);
        }
        for variant in self.all_variant_names() {
            known.insert(normalize_variant_name(&variant));
        }
        component_vocabulary.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        component_vocabulary.dedup();
        let mut active_tokens: FxHashSet<String> = active
            .flavors
            .iter()
            .map(|f| normalize_variant_name(f))
            .collect();
        active_tokens.insert(normalize_variant_name(&active.build_type));
        AndroidVariantSelection {
            active_name: normalize_variant_name(&active.name),
            active_build_type: normalize_variant_name(&active.build_type),
            active_flavors: active
                .flavors
                .iter()
                .map(|f| normalize_variant_name(f))
                .collect(),
            active,
            known,
            component_vocabulary,
            active_tokens,
        }
    }
}

impl AndroidVariantSelection {
    fn is_active_component(&self, normalized: &str) -> bool {
        if normalized.is_empty() {
            return true;
        }
        if normalized == self.active_name
            || self.active_flavors.contains(normalized)
            || normalized == self.active_build_type
        {
            return true;
        }
        // A declared component/variant that is not active stays inactive; never re-segment
        // it into a different (active) token combination.
        if self.known.contains(normalized) {
            return false;
        }
        self.tokenizes_to_active_components(normalized)
    }

    /// Whether `name` is exactly a concatenation of active flavor/build-type tokens.
    /// Compound Android source-set names have no separators (`freePhoneDebug`), so a string
    /// prefix is ambiguous (`demo` is a prefix of `demoPro`); segmenting against the declared
    /// vocabulary is exact.
    fn tokenizes_to_active_components(&self, name: &str) -> bool {
        let mut reachable = vec![false; name.len() + 1];
        reachable[0] = true;
        for start in 0..name.len() {
            if !reachable[start] {
                continue;
            }
            for token in &self.component_vocabulary {
                if token.is_empty()
                    || !self.active_tokens.contains(token)
                    || !name[start..].starts_with(token.as_str())
                {
                    continue;
                }
                reachable[start + token.len()] = true;
            }
        }
        reachable[name.len()]
    }

    /// Whether a Gradle source-set name belongs to the active variant. Test/androidTest
    /// source sets keep their existing treatment; unknown names (KMP `androidMain`, or a
    /// flavor directory in a module that declares no flavor model) are never dropped.
    pub(crate) fn is_active_source_set_name(&self, name: &str) -> bool {
        if classify_source_set(name) != SourceSetKind::Main {
            return true;
        }
        let normalized = normalize_variant_name(name);
        if normalized.is_empty() || normalized == "main" {
            return true;
        }
        if self.is_active_component(&normalized) {
            return true;
        }
        !self.known.contains(&normalized)
    }

    /// Whether a generated directory belongs to the active variant. Path components such as
    /// `paid` or `release` that name an inactive flavor/build type exclude the whole subtree.
    pub(crate) fn is_active_generated_path(&self, gen_root: &Path, dir: &Path) -> bool {
        let Ok(rel) = dir.strip_prefix(gen_root) else {
            return true;
        };
        for component in rel.components() {
            let name = component.as_os_str().to_string_lossy();
            let normalized = normalize_variant_name(&name);
            if !normalized.is_empty()
                && self.known.contains(&normalized)
                && !self.is_active_component(&normalized)
            {
                return false;
            }
        }
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScopePriority {
    Inactive,
    Active(u32),
}

/// Declaration scopes for `buildConfigField` / `resValue`, as byte ranges. Variant-level
/// declarations outrank flavors, which outrank build types, which outrank `defaultConfig`.
fn artifact_scope_ranges(
    text: &str,
    selection: &AndroidVariantSelection,
) -> Vec<(usize, usize, ScopePriority)> {
    let mut ranges = Vec::new();
    for (name, open, close) in direct_child_blocks(text, "buildTypes") {
        let priority = if normalize_variant_name(&name) == selection.active_build_type {
            ScopePriority::Active(20)
        } else {
            ScopePriority::Inactive
        };
        ranges.push((open, close, priority));
    }
    for (name, open, close) in direct_child_blocks(text, "productFlavors") {
        let normalized = normalize_variant_name(&name);
        let priority = selection
            .active
            .flavors
            .iter()
            .position(|f| normalize_variant_name(f) == normalized)
            .map(|idx| {
                ScopePriority::Active(30 + (selection.active.flavors.len() as u32 - idx as u32))
            })
            .unwrap_or(ScopePriority::Inactive);
        ranges.push((open, close, priority));
    }
    for (name, open, close) in named_brace_blocks(text) {
        if name == "defaultConfig" {
            ranges.push((open, close, ScopePriority::Active(10)));
        } else if normalize_variant_name(&name) == selection.active_name {
            ranges.push((open, close, ScopePriority::Active(40)));
        }
    }
    for (name, open, close) in direct_child_blocks(text, "sourceSets") {
        let normalized = normalize_variant_name(&name);
        if normalized == selection.active_name {
            ranges.push((open, close, ScopePriority::Active(40)));
        } else if selection.known.contains(&normalized) {
            ranges.push((open, close, ScopePriority::Inactive));
        }
    }
    ranges
}

fn scope_priority_at(
    ranges: &[(usize, usize, ScopePriority)],
    offset: usize,
) -> Option<ScopePriority> {
    ranges
        .iter()
        .filter(|(open, close, _)| *open <= offset && offset < *close)
        .min_by_key(|(open, close, priority)| {
            (
                close - open,
                match priority {
                    ScopePriority::Inactive => 0,
                    ScopePriority::Active(_) => 1,
                },
            )
        })
        .map(|(_, _, priority)| *priority)
}

/// Variant-scoped artifact extraction: a field declared in several scopes keeps the value
/// from the most specific active one (`variant > flavor > buildType > defaultConfig`).
fn parse_artifacts_scoped(
    text: &str,
    model: &AndroidVariantModel,
    override_variant: Option<&str>,
) -> GeneratedArtifacts {
    let selection = model.selection(override_variant);
    let ranges = artifact_scope_ranges(text, &selection);
    let mut fields: FxHashMap<String, (u32, usize, crate::BuildConfigField)> = FxHashMap::default();
    let mut values: FxHashMap<(String, String), (u32, usize, crate::ResValue)> =
        FxHashMap::default();
    for (offset, decl) in extract_artifact_decls(text) {
        let priority = match scope_priority_at(&ranges, offset) {
            Some(ScopePriority::Active(priority)) => priority,
            Some(ScopePriority::Inactive) => continue,
            None => 0,
        };
        match decl {
            ArtifactDecl::Field(field) => {
                let key = field.name.clone();
                let replace = fields.get(&key).is_none_or(|(best, best_off, _)| {
                    priority > *best || (priority == *best && offset < *best_off)
                });
                if replace {
                    fields.insert(key, (priority, offset, field));
                }
            }
            ArtifactDecl::Res(value) => {
                let key = (value.kind.clone(), value.name.clone());
                let replace = values.get(&key).is_none_or(|(best, best_off, _)| {
                    priority > *best || (priority == *best && offset < *best_off)
                });
                if replace {
                    values.insert(key, (priority, offset, value));
                }
            }
        }
    }
    let mut out = GeneratedArtifacts {
        res_values: values.into_values().map(|(_, _, v)| v).collect(),
        build_config_fields: fields.into_values().map(|(_, _, f)| f).collect(),
        view_binding: scoped_view_binding(text, &ranges),
    };
    out.finish();
    out
}

/// Variant-scoped `viewBinding` / `dataBinding`: each feature keeps the value from the
/// highest-priority active (or unscoped) declaration, and either feature enabling synthesis is
/// enough. Declarations in inactive scopes never contribute.
fn scoped_view_binding(text: &str, ranges: &[(usize, usize, ScopePriority)]) -> bool {
    let mut best: [Option<(u32, usize, bool)>; 2] = [None, None];
    for (offset, feature, enabled) in binding_feature_decls(text) {
        let priority = match scope_priority_at(ranges, offset) {
            Some(ScopePriority::Active(priority)) => priority,
            Some(ScopePriority::Inactive) => continue,
            None => 0,
        };
        let slot = match feature {
            BindingFeature::View => 0,
            BindingFeature::Data => 1,
        };
        let replace = best[slot].is_none_or(|(best_priority, best_offset, _)| {
            priority > best_priority || (priority == best_priority && offset < best_offset)
        });
        if replace {
            best[slot] = Some((priority, offset, enabled));
        }
    }
    best.iter().flatten().any(|(_, _, enabled)| *enabled)
}

fn parse_artifacts_with_applied_variant(
    text: &str,
    module_dir: &Path,
    root: &Path,
    override_variant: Option<&str>,
) -> GeneratedArtifacts {
    let model = AndroidVariantModel::parse(text);
    let android_like = model.has_any_declaration()
        || text.contains("defaultConfig")
        || text.contains("buildTypes")
        || text.contains("productFlavors");
    let mut out = if android_like {
        parse_artifacts_scoped(text, &model, override_variant)
    } else {
        parse_artifacts_from_text(text)
    };
    let mut visited = FxHashSet::default();
    for script in applied_script_files(text, module_dir, root) {
        let artifacts =
            collect_script_artifacts_variant(&script, root, &mut visited, 0, override_variant);
        out.merge_missing(&artifacts);
    }
    out.finish();
    out
}

fn collect_script_artifacts_variant(
    path: &Path,
    root: &Path,
    visited: &mut FxHashSet<PathBuf>,
    depth: usize,
    override_variant: Option<&str>,
) -> GeneratedArtifacts {
    if depth > 8 || !visited.insert(path.to_path_buf()) {
        return GeneratedArtifacts::default();
    }
    let Ok(raw) = std::fs::read_to_string(path) else {
        return GeneratedArtifacts::default();
    };
    let text = strip_comments(&raw);
    let model = AndroidVariantModel::parse(&text);
    let mut out = parse_artifacts_scoped(&text, &model, override_variant);
    let dir = path.parent().unwrap_or(root);
    for script in applied_script_files(&text, dir, root) {
        out.merge_missing(&collect_script_artifacts_variant(
            &script,
            root,
            visited,
            depth + 1,
            override_variant,
        ));
    }
    out.finish();
    out
}

fn add_source_set_dependency(
    by_name: &mut FxHashMap<String, SourceSet>,
    child: &str,
    parent: &str,
) {
    let find = |map: &FxHashMap<String, SourceSet>, target: &str| {
        map.keys()
            .find(|key| key.eq_ignore_ascii_case(target))
            .cloned()
    };
    let Some(child_key) = find(by_name, child) else {
        return;
    };
    let Some(parent_key) = find(by_name, parent) else {
        return;
    };
    if child_key == parent_key {
        return;
    }
    let set = by_name
        .get_mut(&child_key)
        .expect("child source set exists");
    if !set.depends_on.contains(&parent_key) {
        set.depends_on.push(parent_key);
    }
}

/// AGP source-set hierarchy for the active variant:
/// `<flavor><BuildType> -> <flavor> -> main` and `<flavor><BuildType> -> <buildType> -> main`.
fn wire_android_variant_hierarchy(
    by_name: &mut FxHashMap<String, SourceSet>,
    selection: &AndroidVariantSelection,
) {
    let active = &selection.active;
    for flavor in &active.flavors {
        add_source_set_dependency(by_name, flavor, "main");
    }
    add_source_set_dependency(by_name, &active.build_type, "main");
    let mut prefix = String::new();
    for (i, flavor) in active.flavors.iter().enumerate() {
        prefix.push_str(flavor);
        if i == 0 {
            continue;
        }
        for parent in &active.flavors[..=i] {
            add_source_set_dependency(by_name, &prefix, parent);
        }
    }
    for flavor in &active.flavors {
        add_source_set_dependency(by_name, &active.name, flavor);
    }
    add_source_set_dependency(by_name, &active.name, &active.build_type);
}

#[cfg_attr(not(test), allow(dead_code))]
fn discover_source_sets(module_dir: &Path, is_android: &mut bool) -> Vec<SourceSet> {
    discover_source_sets_with_variant(module_dir, is_android, None)
}

fn discover_source_sets_with_variant(
    module_dir: &Path,
    is_android: &mut bool,
    variant_override: Option<&str>,
) -> Vec<SourceSet> {
    let mut by_name: FxHashMap<String, SourceSet> = FxHashMap::default();

    fn ensure_set<'a>(
        by_name: &'a mut FxHashMap<String, SourceSet>,
        kind: SourceSetKind,
        name: &str,
    ) -> &'a mut SourceSet {
        by_name
            .entry(name.to_string())
            .or_insert_with(|| SourceSet {
                name: name.to_string(),
                kind,
                source_dirs: Vec::new(),
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
                manifest: None,
                depends_on: Vec::new(),
            })
    }

    fn add_source_dir(
        by_name: &mut FxHashMap<String, SourceSet>,
        kind: SourceSetKind,
        name: &str,
        dir: PathBuf,
    ) {
        let ss = ensure_set(by_name, kind, name);
        if !ss.source_dirs.contains(&dir) {
            ss.source_dirs.push(dir);
        }
    }

    fn add_source_dir_for_kind(
        by_name: &mut FxHashMap<String, SourceSet>,
        kind: SourceSetKind,
        dir: PathBuf,
    ) {
        add_source_dir(by_name, kind, canonical_source_set_name(kind), dir);
    }

    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| module_dir.join(f))
        .find(|p| p.is_file());
    let build_text: Option<String> = build_file
        .as_ref()
        .and_then(|bf| std::fs::read_to_string(bf).ok())
        .map(|raw| strip_comments(&raw));
    let variant_model = build_text
        .as_deref()
        .map(AndroidVariantModel::parse)
        .unwrap_or_default();
    let variant_selection = variant_model.selection(variant_override);

    // Classic Gradle layout: <module>/src/<sourceSet>/<lang> (plus res/ and manifest).
    let src_dir = module_dir.join("src");
    let mut src_has_source_set_child = false;
    if let Ok(entries) = std::fs::read_dir(&src_dir) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let ss_name = entry.file_name().to_string_lossy().to_string();
            let ss_path = entry.path();
            let kind = classify_source_set(&ss_name);
            if kind != SourceSetKind::Main
                || ss_path.join("kotlin").is_dir()
                || ss_path.join("java").is_dir()
                || ss_path.join("src").is_dir()
                || ss_path.join("res").is_dir()
                || ss_path.join("AndroidManifest.xml").is_file()
            {
                src_has_source_set_child = true;
            }

            for lang in ["kotlin", "java"] {
                let d = ss_path.join(lang);
                if d.is_dir() {
                    add_source_dir(&mut by_name, kind, &ss_name, d);
                }
            }
            // Some KMP projects nest another src/ level: src/<sourceSet>/src/<lang>.
            let nested_src = ss_path.join("src");
            if nested_src.is_dir() {
                if contains_source_file(&nested_src) {
                    add_source_dir(&mut by_name, kind, &ss_name, nested_src.clone());
                }
                for lang in ["kotlin", "java"] {
                    let d = nested_src.join(lang);
                    if d.is_dir() {
                        add_source_dir(&mut by_name, kind, &ss_name, d);
                    }
                }
            }
            let res = ss_path.join("res");
            if res.is_dir() {
                *is_android = true;
                ensure_set(&mut by_name, kind, &ss_name)
                    .resource_dirs
                    .push(res);
            }
            let manifest = ss_path.join("AndroidManifest.xml");
            if manifest.is_file() {
                *is_android = true;
                ensure_set(&mut by_name, kind, &ss_name).manifest = Some(manifest);
            }
        }
    }
    // JVM-style modules put sources directly under <module>/src (no source-set level).
    if !src_has_source_set_child && src_dir.is_dir() && contains_source_file(&src_dir) {
        add_source_dir_for_kind(&mut by_name, SourceSetKind::Main, src_dir.clone());
    }

    // KMP layouts with source sets directly under the module root:
    //   <module>/<sourceSet>/src[/<lang>]   (kotlinx.coroutines, ktor)
    //   <module>/<sourceSet>/<lang>         (kotlinx.serialization flat layout)
    if let Ok(entries) = std::fs::read_dir(module_dir) {
        let mut candidates: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.path().is_dir())
            .map(|e| e.path())
            .collect();
        candidates.sort();
        for base in candidates {
            let name = base
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if is_non_source_set_container(&name) {
                continue;
            }
            // Nested Gradle projects under this module own their own `src` trees.
            if is_nested_gradle_project(&base) {
                continue;
            }
            let kind = classify_source_set(&name);
            let src = base.join("src");
            if src.is_dir() {
                let has_source = contains_source_file(&src);
                if has_source {
                    add_source_dir(&mut by_name, kind, &name, src.clone());
                }
                if !has_source {
                    for lang in ["kotlin", "java"] {
                        let d = src.join(lang);
                        if d.is_dir() {
                            add_source_dir(&mut by_name, kind, &name, d);
                        }
                    }
                }
                let res = src.join("res");
                if res.is_dir() {
                    *is_android = true;
                    ensure_set(&mut by_name, kind, &name)
                        .resource_dirs
                        .push(res);
                }
                let manifest = src.join("AndroidManifest.xml");
                if manifest.is_file() {
                    *is_android = true;
                    ensure_set(&mut by_name, kind, &name).manifest = Some(manifest);
                }
                // A nested build ROOT (settings.gradle, no build script) is not a project
                // module, so its standard `<root>/src/<sourceSet>/<lang>` layout would be
                // dropped entirely. Attribute it to the parent instead of losing the files.
                if base.join("settings.gradle.kts").is_file()
                    || base.join("settings.gradle").is_file()
                {
                    if let Ok(ss_entries) = std::fs::read_dir(&src) {
                        for ss in ss_entries.flatten() {
                            let ssp = ss.path();
                            if !ssp.is_dir() {
                                continue;
                            }
                            let ss_kind = classify_source_set(&ss.file_name().to_string_lossy());
                            let ss_name = ss.file_name().to_string_lossy().to_string();
                            for lang in ["kotlin", "java"] {
                                let d = ssp.join(lang);
                                if d.is_dir() {
                                    add_source_dir(&mut by_name, ss_kind, &ss_name, d);
                                }
                            }
                            let r = ssp.join("res");
                            if r.is_dir() {
                                *is_android = true;
                                ensure_set(&mut by_name, ss_kind, &ss_name)
                                    .resource_dirs
                                    .push(r);
                            }
                            let manifest = ssp.join("AndroidManifest.xml");
                            if manifest.is_file() {
                                *is_android = true;
                                ensure_set(&mut by_name, ss_kind, &ss_name).manifest =
                                    Some(manifest);
                            }
                        }
                    }
                }
            }
            // Test sources can live beside `src` inside the source-set directory:
            //   <module>/<sourceSet>/test[/<lang>]   (kotlinx.coroutines, ktor)
            for (test_name, test_kind) in [
                ("test", SourceSetKind::Test),
                ("testFixtures", SourceSetKind::TestFixtures),
                ("androidTest", SourceSetKind::AndroidTest),
            ] {
                let test_dir = base.join(test_name);
                if !test_dir.is_dir() {
                    continue;
                }
                let stem = name.strip_suffix("Main").unwrap_or(&name);
                let test_set_name = format!(
                    "{stem}{}",
                    match test_kind {
                        SourceSetKind::Test => "Test",
                        SourceSetKind::TestFixtures => "TestFixtures",
                        SourceSetKind::AndroidTest => "AndroidTest",
                        SourceSetKind::Main | SourceSetKind::BuildScript => "Main",
                    }
                );
                if contains_source_file(&test_dir) {
                    add_source_dir(&mut by_name, test_kind, &test_set_name, test_dir.clone());
                } else {
                    for lang in ["kotlin", "java"] {
                        let d = test_dir.join(lang);
                        if d.is_dir() {
                            add_source_dir(&mut by_name, test_kind, &test_set_name, d);
                        }
                    }
                }
            }
            for lang in ["kotlin", "java"] {
                let d = base.join(lang);
                if d.is_dir() {
                    add_source_dir(&mut by_name, kind, &name, d);
                }
            }
        }
    }

    // Explicit `kotlin.sourceSets.<name>.kotlin.srcDir("...")` declarations.
    if let Some(text) = build_text.as_deref() {
        for (kind, name, declared) in declared_source_dirs(text) {
            let p = Path::new(&declared);
            let dir = if p.is_absolute() {
                p.to_path_buf()
            } else {
                module_dir.join(p)
            };
            if dir.is_dir() {
                add_source_dir(&mut by_name, kind, &name, dir);
            }
        }
        // Preserve Kotlin's hierarchical source-set structure (#357). Explicit
        // `dependsOn(...)` links are authoritative; `applyDefaultHierarchyTemplate()`
        // adds the standard KMP hierarchy for known source-set names.
        for (child, parent) in declared_source_set_depends_on(&text) {
            if let Some(set) = by_name.get_mut(&child) {
                set.depends_on.push(parent);
            }
        }
        if text.contains("applyDefaultHierarchyTemplate") {
            let existing: FxHashSet<String> = by_name.keys().cloned().collect();
            for name in existing.iter() {
                let mut parent = default_kmp_parent(name);
                while let Some(p) = parent {
                    if existing.contains(p) {
                        by_name
                            .get_mut(name)
                            .expect("existing set")
                            .depends_on
                            .push(p.to_string());
                        break;
                    }
                    parent = default_kmp_parent(p);
                }
            }
        }
    }

    // Discover already-generated sources under build/generated/ (KSP, kapt, Hilt,
    // BuildConfig, ViewBinding, DataBinding, Proto, etc.).
    let gen_root = module_dir.join("build/generated");
    if gen_root.is_dir() {
        let mut gen_dirs: FxHashSet<PathBuf> = FxHashSet::default();
        for entry in WalkDir::new(&gen_root).max_depth(20).into_iter().flatten() {
            if !entry.file_type().is_dir() {
                continue;
            }
            let p = entry.path();
            let name = entry.file_name().to_string_lossy();
            let candidate = if name == "kotlin" || name == "java" {
                Some(p.to_path_buf())
            } else if let Some(root) = generated_source_root(&gen_root, p) {
                Some(root)
            } else if dir_has_direct_source_file(p) {
                // Unknown generator: keep the package directory itself as a source root.
                Some(p.to_path_buf())
            } else {
                None
            };
            let Some(candidate) = candidate else {
                continue;
            };
            // Test/androidTest generated trees keep their existing treatment; only main
            // output of inactive flavors/build types is excluded.
            if *is_android
                && classify_generated_path(&gen_root, &candidate) == SourceSetKind::Main
                && !variant_selection.is_active_generated_path(&gen_root, &candidate)
            {
                continue;
            }
            gen_dirs.insert(candidate);
        }
        // Coalesce nested roots: an ancestor source root already indexes all descendants.
        let mut roots: Vec<PathBuf> = gen_dirs.into_iter().collect();
        roots.sort();
        let mut coalesced: Vec<PathBuf> = Vec::new();
        for root in roots {
            if !coalesced.iter().any(|kept| root.starts_with(kept)) {
                coalesced.push(root);
            }
        }
        for d in coalesced {
            let kind = classify_generated_path(&gen_root, &d);
            ensure_set(&mut by_name, kind, canonical_source_set_name(kind))
                .generated_dirs
                .push(d);
        }
    }

    if *is_android {
        by_name.retain(|name, set| {
            set.kind != SourceSetKind::Main || variant_selection.is_active_source_set_name(name)
        });
        wire_android_variant_hierarchy(&mut by_name, &variant_selection);
    }

    let mut out: Vec<SourceSet> = by_name.into_values().collect();
    let known: FxHashSet<String> = out.iter().map(|s| s.name.clone()).collect();
    for ss in &mut out {
        ss.source_dirs.sort();
        ss.source_dirs.dedup();
        ss.generated_dirs.sort();
        ss.generated_dirs.dedup();
        ss.resource_dirs.sort();
        ss.resource_dirs.dedup();
        ss.depends_on.retain(|p| p != &ss.name && known.contains(p));
        ss.depends_on.sort();
        ss.depends_on.dedup();
    }
    out.sort_by(|a, b| {
        source_set_kind_rank(a.kind)
            .cmp(&source_set_kind_rank(b.kind))
            .then_with(|| a.name.cmp(&b.name))
    });
    out
}

/// Directories under a module that never represent a KMP source set.
/// Namespace fallback from every discovered source-set manifest. `main` wins, then Android
/// variants, then anything else. AGP 8 manifests usually have no `package=` attribute, so the
/// module's own source packages are used as a last resort.
pub(crate) fn namespace_from_source_sets(source_sets: &[SourceSet]) -> Option<String> {
    let mut manifests: Vec<(&str, &PathBuf)> = source_sets
        .iter()
        .filter_map(|ss| ss.manifest.as_ref().map(|m| (ss.name.as_str(), m)))
        .collect();
    manifests.sort_by_key(|(name, _)| {
        let rank = if *name == "main" {
            0
        } else if name.to_ascii_lowercase().contains("android") {
            1
        } else {
            2
        };
        (rank, *name)
    });
    for (_, manifest) in manifests {
        let Ok(xml) = std::fs::read_to_string(manifest) else {
            continue;
        };
        if let Some(cap) = regex_manifest_pkg().captures(&xml) {
            return Some(cap[1].to_string());
        }
    }

    // No manifest declares a package: use the most common package among a bounded sample of
    // the module's own Kotlin/Java sources.
    let mut counts: FxHashMap<String, usize> = FxHashMap::default();
    let mut scanned = 0usize;
    'sets: for ss in source_sets {
        for dir in &ss.source_dirs {
            for entry in WalkDir::new(dir).max_depth(8).into_iter().flatten() {
                let path = entry.path();
                if !path.is_file()
                    || !matches!(
                        path.extension().and_then(|e| e.to_str()),
                        Some("kt") | Some("java")
                    )
                {
                    continue;
                }
                if let Ok(raw) = std::fs::read_to_string(path) {
                    if let Some(cap) = regex_package_decl().captures(&raw) {
                        *counts.entry(cap[1].to_string()).or_default() += 1;
                    }
                }
                scanned += 1;
                if scanned >= 32 {
                    break 'sets;
                }
            }
        }
    }
    counts
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1).then_with(|| b.0.cmp(&a.0)))
        .map(|(pkg, _)| pkg)
}

fn is_non_source_set_container(name: &str) -> bool {
    name.starts_with('.') || matches!(name, "src" | "build" | "gradle" | "target" | "node_modules")
}

fn contains_source_file(dir: &Path) -> bool {
    WalkDir::new(dir)
        .max_depth(16)
        .into_iter()
        .flatten()
        .any(|e| {
            e.file_type().is_file()
                && matches!(
                    e.path().extension().and_then(|x| x.to_str()),
                    Some("kt" | "java")
                )
        })
}

fn dir_has_direct_source_file(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.path().is_file()
            && matches!(
                e.path().extension().and_then(|x| x.to_str()),
                Some("kt" | "java")
            )
    })
}

/// Marker directories emitted by annotation processors / Android codegen whose
/// child directory is the per-variant source root.
fn generated_source_root(gen_root: &Path, dir: &Path) -> Option<PathBuf> {
    let rel = dir.strip_prefix(gen_root).ok()?;
    let comps: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect();
    let marker = comps.iter().position(|c| {
        let norm = c.replace(['_', '-'], "");
        norm.starts_with("kapt")
            || norm == "componentsources"
            || norm == "componenttrees"
            || norm == "buildconfig"
            || norm == "viewbinding"
            || norm == "databinding"
            || norm == "databindingbaseclasssourceout"
            || norm == "navigationargs"
            || norm == "proto"
            || norm == "aidlsourceoutputdir"
            || norm == "ksp"
            || norm == "sqldelight"
            || norm == "apgeneratedsources"
    })?;
    // SQLDelight nests its database name before the variant:
    // build/generated/sqldelight/code/<Database>/<variant>/...
    let marker_name = comps[marker].replace(['_', '-'], "");
    let variant_idx = if marker_name == "sqldelight"
        && comps.get(marker + 1).map(String::as_str) == Some("code")
    {
        marker + 3
    } else {
        marker + 1
    };
    let variant = comps.get(variant_idx)?;
    if variant == "kotlin" || variant == "java" {
        return None;
    }
    // Rebuild with the original (non-lowercased) path components.
    let mut original = gen_root.to_path_buf();
    for c in rel.components().take(variant_idx + 1) {
        original.push(c.as_os_str());
    }
    Some(original)
}

fn classify_generated_path(gen_root: &Path, dir: &Path) -> SourceSetKind {
    let rel = dir.strip_prefix(gen_root).unwrap_or(dir);
    let mut kind = SourceSetKind::Main;
    for comp in rel.components() {
        let name = comp.as_os_str().to_string_lossy();
        match classify_source_set(&name) {
            SourceSetKind::AndroidTest => return SourceSetKind::AndroidTest,
            SourceSetKind::Test => kind = SourceSetKind::Test,
            SourceSetKind::TestFixtures => {
                if kind == SourceSetKind::Main {
                    kind = SourceSetKind::TestFixtures;
                }
            }
            SourceSetKind::Main => {}
            SourceSetKind::BuildScript => {}
        }
    }
    kind
}

/// `sourceSets.<name>.kotlin.srcDir("...")` declarations, tagged with the source-set
/// kind. Every string argument is kept, and the source-set name is inferred from the
/// receiver chain (`sourceSets["androidTest"]`, `sourceSets.getByName("main")`,
/// `sourceSets.commonMain`) so declarations inside unnamed `if { ... }` blocks survive.
fn declared_source_dirs(text: &str) -> Vec<(SourceSetKind, String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"srcDirs?\s*\("#).unwrap());
    let blocks = named_brace_blocks(text);
    let structural = |name: &str| {
        matches!(
            name,
            "sourceSets" | "kotlin" | "java" | "dependencies" | "compilations" | "android"
        )
    };
    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let pos = m.start();
        let args_start = m.end();
        let Some(args_end) = matching_paren(text, args_start) else {
            continue;
        };
        let receiver = receiver_chain_before(text, pos);
        let name = source_set_name_from_receiver(receiver).or_else(|| {
            let mut containing: Vec<&(String, usize, usize)> = blocks
                .iter()
                .filter(|(_, open, close)| *open < pos && pos < *close)
                .collect();
            containing.sort_by_key(|(_, open, close)| close - open);
            containing
                .iter()
                .map(|(n, _, _)| n.as_str())
                .find(|n| !structural(n) && !n.is_empty())
                .map(str::to_string)
        });
        let Some(name) = name else {
            continue;
        };
        let kind = classify_source_set(&name);
        for dir in string_literals(&text[args_start..args_end]) {
            out.push((kind, name.clone(), dir));
        }
    }
    out
}

/// The receiver/statement text immediately preceding `srcDir(s)(` on its line.
fn receiver_chain_before(text: &str, pos: usize) -> &str {
    let start = text[..pos]
        .rfind(|c| matches!(c, '\n' | ';' | '{' | '}'))
        .map(|i| i + 1)
        .unwrap_or(0);
    &text[start..pos]
}

/// Source-set name from a Gradle receiver chain, if the chain names one explicitly.
fn source_set_name_from_receiver(receiver: &str) -> Option<String> {
    static BRACKET: OnceLock<Regex> = OnceLock::new();
    static GET: OnceLock<Regex> = OnceLock::new();
    static DOT: OnceLock<Regex> = OnceLock::new();
    let bracket =
        BRACKET.get_or_init(|| Regex::new(r#"sourceSets\s*\[\s*["']([^"']+)["']\s*\]"#).unwrap());
    if let Some(cap) = bracket.captures(receiver) {
        return Some(cap[1].to_string());
    }
    let get = GET.get_or_init(|| {
        Regex::new(
            r#"sourceSets\s*\.\s*(?:getByName|create|maybeCreate|named)\s*\(\s*["']([^"']+)["']"#,
        )
        .unwrap()
    });
    if let Some(cap) = get.captures(receiver) {
        return Some(cap[1].to_string());
    }
    let dot =
        DOT.get_or_init(|| Regex::new(r#"sourceSets\s*\.\s*([A-Za-z_][A-Za-z0-9_]*)"#).unwrap());
    let cap = dot.captures(receiver)?;
    let name = &cap[1];
    if matches!(
        name,
        "getByName" | "create" | "maybeCreate" | "named" | "configureEach"
    ) {
        return None;
    }
    Some(name.to_string())
}

/// Byte index of the `)` matching the `(` that was just consumed at `from - 1`.
fn matching_paren(text: &str, from: usize) -> Option<usize> {
    let mut depth = 1usize;
    let mut i = from;
    while i < text.len() {
        let c = text[i..].chars().next()?;
        match c {
            '"' | '\'' => {
                i = skip_string_literal(text, i);
                continue;
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

/// Byte index of the `}` matching the `{` at `open`.
fn matching_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open;
    while i < text.len() {
        let c = text[i..].chars().next()?;
        match c {
            '"' | '\'' => {
                i = skip_string_literal(text, i);
                continue;
            }
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += c.len_utf8();
    }
    None
}

/// Byte index just past the string literal starting at `start`.
fn skip_string_literal(text: &str, start: usize) -> usize {
    let quote = text[start..].chars().next().unwrap_or('"');
    let triple = quote == '"' && text[start..].starts_with("\"\"\"");
    let mut i = start + if triple { 3 } else { quote.len_utf8() };
    while i < text.len() {
        if triple {
            if text[i..].starts_with("\"\"\"") {
                return i + 3;
            }
            i += text[i..].chars().next().map_or(1, |c| c.len_utf8());
            continue;
        }
        let c = text[i..].chars().next().unwrap_or(' ');
        if c == '\\' {
            i += c.len_utf8();
            if i < text.len() {
                i += text[i..].chars().next().map_or(1, |x| x.len_utf8());
            }
            continue;
        }
        i += c.len_utf8();
        if c == quote || c == '\n' {
            return i;
        }
    }
    i
}

/// Every string literal value in `text` (quotes stripped).
fn string_literals(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap_or(' ');
        if c == '"' || c == '\'' {
            let end = skip_string_literal(text, i);
            let raw = &text[i..end];
            let triple = c == '"' && raw.starts_with("\"\"\"");
            let inner = if triple {
                raw.strip_prefix("\"\"\"")
                    .and_then(|r| r.strip_suffix("\"\"\""))
                    .unwrap_or("")
            } else {
                raw.strip_prefix(c)
                    .and_then(|r| r.strip_suffix(c))
                    .unwrap_or(raw)
            };
            if !inner.is_empty() {
                out.push(inner.to_string());
            }
            i = end;
        } else {
            i += c.len_utf8();
        }
    }
    out
}

/// Explicit `dependsOn(...)` links between KMP source sets, as `(child, parent)` pairs.
/// Handles `jvmMain { dependsOn(jvmCommonMain) }`, `jvmMain.dependsOn("commonMain")`,
/// `val jvmCommonMain by creating { dependsOn(commonMain) }` and comma-separated parents.
fn declared_source_set_depends_on(text: &str) -> Vec<(String, String)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#"dependsOn\s*\("#).unwrap());
    let blocks = named_brace_blocks(text);
    let structural = |name: &str| {
        matches!(
            name,
            "sourceSets" | "kotlin" | "java" | "dependencies" | "compilations" | "android"
        )
    };
    let mut out = Vec::new();
    for m in re.find_iter(text) {
        let pos = m.start();
        let args_start = m.end();
        let Some(args_end) = matching_paren(text, args_start) else {
            continue;
        };
        let receiver = receiver_chain_before(text, pos);
        let child = source_set_name_from_receiver(receiver)
            .or_else(|| last_identifier_before_dot(receiver))
            .or_else(|| val_by_source_set_before(text, pos))
            .or_else(|| {
                let mut containing: Vec<&(String, usize, usize)> = blocks
                    .iter()
                    .filter(|(_, open, close)| *open < pos && pos < *close)
                    .collect();
                containing.sort_by_key(|(_, open, close)| close - open);
                containing
                    .iter()
                    .map(|(n, _, _)| n.as_str())
                    .find(|n| !structural(n) && !n.is_empty())
                    .map(str::to_string)
            });
        let Some(child) = child else {
            continue;
        };
        for parent in depends_on_args(&text[args_start..args_end]) {
            out.push((child.clone(), parent));
        }
    }
    out
}

/// Trailing identifier of a `foo.bar.` receiver chain (`jvmMain.` in
/// `jvmMain.dependsOn(...)`).
fn last_identifier_before_dot(receiver: &str) -> Option<String> {
    let trimmed = receiver.trim_end().strip_suffix('.')?.trim_end();
    let ident = trimmed
        .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .next()
        .unwrap_or("");
    (!ident.is_empty()).then(|| ident.to_string())
}

/// Source set declared as `val <name> by getting/creating/registering { ... }` enclosing
/// `pos` (the `named_brace_blocks` name is the accessor, not the source set).
fn val_by_source_set_before(text: &str, pos: usize) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"val\s+([A-Za-z_][A-Za-z0-9_]*)\s+by\s+(?:getting|creating|registering)")
            .unwrap()
    });
    let mut enclosing = None;
    for cap in re.captures_iter(&text[..pos]) {
        let after = cap.get(0).map(|m| m.end()).unwrap_or(pos);
        let Some(open) = text[after..pos].find('{').map(|i| after + i) else {
            continue;
        };
        if brace_contains(text, open, pos) {
            enclosing = Some(cap[1].to_string());
        }
    }
    enclosing
}

/// True when `pos` lies inside the `{...}` block opened at `open`.
fn brace_contains(text: &str, open: usize, pos: usize) -> bool {
    let mut depth = 0usize;
    let mut i = open;
    while i < pos {
        let c = text[i..].chars().next().unwrap_or(' ');
        if c == '"' || c == '\'' {
            i = skip_string_literal(text, i);
            continue;
        }
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += c.len_utf8();
    }
    depth > 0
}

/// Source-set names passed to `dependsOn(...)`: string literals, bare identifiers and
/// `someMain.get()` accessors. Unrelated expressions are ignored.
fn depends_on_args(args: &str) -> Vec<String> {
    let mut out = string_literals(args);
    for part in split_top_level_commas(args) {
        let mut expr = part.trim();
        if expr.is_empty() || expr.contains('"') || expr.contains('\'') {
            continue;
        }
        for suffix in [".get()", ".get", "!!"] {
            if let Some(stripped) = expr.strip_suffix(suffix) {
                expr = stripped.trim_end();
            }
        }
        if expr.contains('(') || expr.contains(')') {
            continue;
        }
        let ident = expr.split('.').next_back().unwrap_or("").trim();
        if looks_like_source_set_name(ident) {
            out.push(ident.to_string());
        }
    }
    out
}

fn split_top_level_commas(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' | b'\'' => {
                i = skip_string_literal(text, i);
                continue;
            }
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                out.push(&text[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(&text[start..]);
    out
}

fn looks_like_source_set_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty()
        && (lower.starts_with("common")
            || lower.ends_with("main")
            || lower.ends_with("test")
            || lower.ends_with("testfixtures"))
}

/// Parent of a source set in Kotlin's default KMP hierarchy template. Only consulted when
/// the build script calls `applyDefaultHierarchyTemplate()`.
fn default_kmp_parent(name: &str) -> Option<&'static str> {
    match name {
        "androidMain" => Some("jvmMain"),
        "jvmMain" | "jsMain" | "wasmJsMain" | "wasmWasiMain" => Some("commonMain"),
        "nativeMain" => Some("commonMain"),
        "appleMain" => Some("nativeMain"),
        "iosMain" | "macosMain" | "tvosMain" | "watchosMain" => Some("appleMain"),
        "linuxMain" | "mingwMain" | "androidNativeMain" => Some("nativeMain"),
        "iosArm64Main" | "iosArm32Main" | "iosX64Main" | "iosSimulatorArm64Main" => Some("iosMain"),
        "macosArm64Main" | "macosX64Main" => Some("macosMain"),
        "tvosArm64Main" | "tvosX64Main" | "tvosSimulatorArm64Main" => Some("tvosMain"),
        "watchosArm32Main"
        | "watchosArm64Main"
        | "watchosX64Main"
        | "watchosSimulatorArm64Main"
        | "watchosDeviceArm64Main" => Some("watchosMain"),
        "linuxX64Main" | "linuxArm64Main" => Some("linuxMain"),
        "mingwX64Main" => Some("mingwMain"),
        _ => None,
    }
}

fn classify_source_set(name: &str) -> SourceSetKind {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("testfixtures") {
        SourceSetKind::TestFixtures
    } else if lower.contains("androidtest")
        || lower.contains("androiddevicetest")
        || lower.contains("androidinstrumentedtest")
    {
        SourceSetKind::AndroidTest
    } else if lower.contains("test") {
        SourceSetKind::Test
    } else {
        SourceSetKind::Main
    }
}

/// Default source-set name for a kind when no explicit Gradle name is available.
fn canonical_source_set_name(kind: SourceSetKind) -> &'static str {
    match kind {
        SourceSetKind::Main => "main",
        SourceSetKind::Test => "test",
        SourceSetKind::AndroidTest => "androidTest",
        SourceSetKind::TestFixtures => "testFixtures",
        SourceSetKind::BuildScript => "buildScript",
    }
}

fn source_set_kind_rank(kind: SourceSetKind) -> u8 {
    match kind {
        SourceSetKind::Main => 0,
        SourceSetKind::TestFixtures => 1,
        SourceSetKind::Test => 2,
        SourceSetKind::AndroidTest => 3,
        SourceSetKind::BuildScript => 4,
    }
}

/// Byte ranges of brace blocks that represent test-ish source sets
/// (`commonTest { ... }`, `androidTest { ... }`, `screenshotTest { ... }`) so dependencies
/// declared inside them are classified as `is_test` even when the configuration name
/// (`implementation`, `api`) carries no test marker.
fn test_source_set_ranges(text: &str) -> Vec<(usize, usize)> {
    named_brace_blocks(text)
        .into_iter()
        .filter(|(name, open, _)| {
            let block_is_test = matches!(
                classify_source_set(name),
                SourceSetKind::Test | SourceSetKind::AndroidTest | SourceSetKind::TestFixtures
            );
            // `commonTest.dependencies { ... }` names the block `dependencies`; the source
            // set is the receiver chain in front of the brace.
            block_is_test
                || receiver_chain_before(text, *open)
                    .split('.')
                    .any(|segment| {
                        matches!(
                            classify_source_set(segment.trim()),
                            SourceSetKind::Test
                                | SourceSetKind::AndroidTest
                                | SourceSetKind::TestFixtures
                        )
                    })
        })
        .map(|(_, open, close)| (open, close))
        .collect()
}

/// All `name { ... }` brace blocks in a Gradle script, with byte ranges. Strings and
/// comments (already stripped) are skipped so braces inside literals never confuse it.
fn named_brace_blocks(text: &str) -> Vec<(String, usize, usize)> {
    let mut blocks = Vec::new();
    let mut stack: Vec<(String, usize)> = Vec::new();
    let mut last_ident: Option<String> = None;
    let mut i = 0usize;
    while i < text.len() {
        let c = text[i..].chars().next().unwrap_or(' ');
        if c.is_alphanumeric() || c == '_' || c == '-' {
            let start = i;
            while i < text.len() {
                let ch = text[i..].chars().next().unwrap_or(' ');
                if ch.is_alphanumeric() || ch == '_' || ch == '-' {
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            last_ident = Some(text[start..i].to_string());
            continue;
        }
        match c {
            '"' | '\'' => {
                let quote = c;
                let triple = quote == '"' && text[i..].starts_with("\"\"\"");
                if triple {
                    i += 3;
                    while i < text.len() && !text[i..].starts_with("\"\"\"") {
                        i += text[i..].chars().next().map_or(1, |ch| ch.len_utf8());
                    }
                    i = (i + 3).min(text.len());
                } else {
                    i += quote.len_utf8();
                    while i < text.len() {
                        let ch = text[i..].chars().next().unwrap_or(' ');
                        if ch == '\\' {
                            i += ch.len_utf8();
                            if i < text.len() {
                                i += text[i..].chars().next().map_or(1, |x| x.len_utf8());
                            }
                            continue;
                        }
                        i += ch.len_utf8();
                        if ch == quote || ch == '\n' {
                            break;
                        }
                    }
                }
                last_ident = None;
                continue;
            }
            '{' => stack.push((last_ident.take().unwrap_or_default(), i)),
            '}' => {
                if let Some((name, open)) = stack.pop() {
                    blocks.push((name, open, i));
                }
            }
            ')' | '(' | ',' | ';' => last_ident = None,
            _ => {}
        }
        i += c.len_utf8();
    }
    blocks
}

/// Apply `project(":old").name = "new"` renames to a Gradle project path, preserving any
/// suffix below the renamed project. Longest-prefix match keeps this deterministic.
fn apply_project_renames(p: &str, rename_map: &FxHashMap<String, String>) -> String {
    let mut best: Option<(&String, &String)> = None;
    for (old, new) in rename_map {
        let matches = p == old || p.starts_with(&format!("{old}:"));
        if matches && best.map_or(true, |(bo, _)| old.len() > bo.len()) {
            best = Some((old, new));
        }
    }
    if let Some((old, new)) = best {
        if p == old {
            return format!(":{new}");
        }
        return format!(":{new}:{}", &p[old.len() + 1..]);
    }
    p.to_string()
}

/// Projects declared through a custom settings DSL built on Kotlin operators, e.g. ktor:
///
/// ```text
/// projects {
///     server {
///         +"ktor-server-core"
///         +"ktor-server-jetty" including { +"ktor-server-jetty-test-http2" }
///         nested("ktor-server-plugins") { +"ktor-server-auth" }
///     }
/// }
/// ```
///
/// Returns `(project name, nested directory prefix)` pairs. The Gradle project path is the flat
/// `:<name>` because the common `operator fun String.unaryPlus()` idiom forwards the bare name to
/// `Settings.include(...)`; the prefix only hints at where the project directory lives.
fn parse_custom_settings_projects(text: &str) -> Vec<(String, String)> {
    let blocks = named_brace_blocks(text);
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen: FxHashSet<String> = FxHashSet::default();
    for cap in regex_plus_project().captures_iter(text) {
        // Use the name's position: the match may start on the preceding `{`, which would
        // otherwise exclude the very block the declaration lives in.
        let pos = cap.get(1).map(|m| m.start()).unwrap_or(0);
        let name = cap[1].to_string();
        let mut enclosing: Vec<&(String, usize, usize)> = blocks
            .iter()
            .filter(|(_, open, close)| *open < pos && pos < *close)
            .collect();
        enclosing.sort_by_key(|(_, open, close)| close - open);
        enclosing.reverse();
        let mut prefix: Vec<String> = Vec::new();
        for (bname, open, _) in enclosing {
            match bname.as_str() {
                // `nested("prefix") { ... }` blocks have no identifier name.
                "" => {
                    if let Some(arg) = last_nested_arg(&text[..*open]) {
                        prefix.push(arg);
                    }
                }
                "projects" | "include" => {}
                // `+"parent" including { +"child" }` nests the child under the parent dir.
                "including" => {
                    if let Some(parent) = last_plus_name(&text[..*open]) {
                        prefix.push(parent);
                    }
                }
                other => prefix.push(other.to_string()),
            }
        }
        if seen.insert(name.clone()) {
            out.push((name, prefix.join("/")));
        }
    }
    out
}

fn last_plus_name(text: &str) -> Option<String> {
    regex_plus_project()
        .captures_iter(text)
        .last()
        .map(|c| c[1].to_string())
}

fn last_nested_arg(text: &str) -> Option<String> {
    regex_nested_arg()
        .captures_iter(text)
        .last()
        .map(|c| c[1].to_string())
}

/// Parsed `libs.*` accessor trees for every `*.versions.toml`, shared with the Tier-1 JSON
/// loader so catalog navigation works without re-reading the TOML in the index (#464).
pub(crate) fn discover_version_catalog_models(root: &Path) -> Vec<VersionCatalogModel> {
    parse_version_catalogs(root).models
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

    let re_kv = Regex::new(r#"^([A-Za-z0-9_.\-]+)\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_group = Regex::new(r#"group\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_name = Regex::new(r#"name\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_module = Regex::new(r#"module\s*=\s*["']([^:"']+):([^"']+)["']"#).unwrap();
    let re_inline_ver = Regex::new(r#"\bversion\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_pref =
        Regex::new(r#"\b(?:strictly|prefer|require)\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_vref = Regex::new(r#"\bref\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_inline_id = Regex::new(r#"\bid\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_req_ver = Regex::new(r#"require\s*=\s*["']([^"']+)["']"#).unwrap();
    let re_str = Regex::new(r#"["']([^"']+)["']"#).unwrap();

    #[derive(PartialEq, Clone, Copy)]
    enum Section {
        None,
        Versions,
        Libraries,
        Bundles,
        Plugins,
        Other,
    }

    for toml_path in toml_files {
        let Ok(text) = std::fs::read_to_string(&toml_path) else {
            continue;
        };
        let catalog_name = toml_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_suffix(".versions.toml"))
            .unwrap_or("libs")
            .to_string();
        let line_offsets = line_start_offsets(&text);
        // (section, alias, line, key byte offset, key byte length)
        let mut raw_entries: Vec<(Section, String, u32, u32, u32)> = Vec::new();
        let record_key = |entries: &mut Vec<(Section, String, u32, u32, u32)>,
                          sec: Section,
                          alias: &str,
                          line_no: usize,
                          line_text: &str,
                          offsets: &[usize]| {
            let trimmed_start = line_text.len() - line_text.trim_start().len();
            let raw_key_len = line_text
                .trim_start()
                .split('=')
                .next()
                .unwrap_or(alias)
                .trim()
                .len();
            let start = offsets.get(line_no).copied().unwrap_or(0) + trimmed_start;
            entries.push((
                sec,
                alias.to_string(),
                line_no as u32,
                start as u32,
                raw_key_len as u32,
            ));
        };

        // Pass 1: collect all `[versions]` first so section order never breaks `version.ref`!
        // Entries may be simple strings, rich inline tables (`foo = { strictly = "1.0" }`), or
        // multi-line tables, so accumulate until braces balance just like `[libraries]`.
        let toml_lines: Vec<&str> = text.lines().collect();
        let flush_version = |entry: &str,
                             line_no: usize,
                             entries: &mut Vec<(Section, String, u32, u32, u32)>,
                             cat: &mut VersionCatalog| {
            let Some((lhs, rhs)) = entry.split_once('=') else {
                return;
            };
            let alias = lhs.trim();
            let rhs = rhs.trim();
            let value = if let Some(cap) = re_kv.captures(entry) {
                Some(cap[2].to_string())
            } else {
                re_inline_pref
                    .captures(rhs)
                    .map(|c| c[1].to_string())
                    .or_else(|| re_inline_ver.captures(rhs).map(|c| c[1].to_string()))
                    .or_else(|| re_req_ver.captures(rhs).map(|c| c[1].to_string()))
            };
            if let Some(value) = value {
                record_key(
                    entries,
                    Section::Versions,
                    alias,
                    line_no,
                    toml_lines.get(line_no).copied().unwrap_or(""),
                    &line_offsets,
                );
                cat.versions.insert(alias.to_string(), value);
            }
        };
        let mut section = Section::None;
        let mut v_accum = String::new();
        let mut v_accum_line = 0usize;
        let mut v_open_braces = 0i32;
        for (line_no, line) in text.lines().enumerate() {
            let trimmed = strip_toml_comment(line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if v_open_braces == 0 && trimmed.starts_with('[') {
                if !v_accum.is_empty() {
                    flush_version(&v_accum, v_accum_line, &mut raw_entries, &mut cat);
                    v_accum.clear();
                }
                section = match trimmed {
                    "[versions]" => Section::Versions,
                    "[libraries]" => Section::Libraries,
                    "[bundles]" => Section::Bundles,
                    "[plugins]" => Section::Plugins,
                    _ => Section::Other,
                };
                continue;
            }
            if section == Section::Plugins {
                if let Some((lhs, rhs)) = trimmed.split_once('=') {
                    let alias = lhs.trim().replace(['-', '_'], ".");
                    let id = re_inline_id
                        .captures(rhs)
                        .map(|c| c[1].to_string())
                        .or_else(|| re_str.captures(rhs).map(|c| c[1].to_string()));
                    if let Some(id) = id {
                        record_key(
                            &mut raw_entries,
                            Section::Plugins,
                            &alias,
                            line_no,
                            line,
                            &line_offsets,
                        );
                        cat.plugins.insert(alias, id);
                    }
                }
                continue;
            }
            if section == Section::Versions {
                if v_accum.is_empty() {
                    v_accum_line = line_no;
                } else {
                    v_accum.push(' ');
                }
                v_accum.push_str(trimmed);
                v_open_braces += brace_delta(trimmed);
                if v_open_braces <= 0 {
                    v_open_braces = 0;
                    flush_version(&v_accum, v_accum_line, &mut raw_entries, &mut cat);
                    v_accum.clear();
                }
            }
        }
        if !v_accum.is_empty() {
            flush_version(&v_accum, v_accum_line, &mut raw_entries, &mut cat);
        }

        // Pass 2: collect `[libraries]` and `[bundles]` (handling multi-line arrays/tables)
        section = Section::None;
        let mut accum = String::new();
        let mut open_braces = 0i32;
        let mut open_brackets = 0i32;

        let lines: Vec<&str> = text.lines().collect();
        let flush_entry = |sec: Section,
                           entry: &str,
                           line_no: usize,
                           entries: &mut Vec<(Section, String, u32, u32, u32)>,
                           cat: &mut VersionCatalog| {
            let Some((lhs, rhs)) = entry.split_once('=') else {
                return;
            };
            let alias = lhs.trim().replace(['-', '_'], ".");
            let rhs = rhs.trim();
            match sec {
                Section::Libraries => {
                    if let Some(inner) = rhs
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .or_else(|| rhs.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                    {
                        let parts: Vec<&str> = inner.split(':').collect();
                        if parts.len() >= 2 {
                            let ver = parts.get(2).map(|s| s.to_string());
                            record_key(
                                entries,
                                sec,
                                &alias,
                                line_no,
                                lines.get(line_no).copied().unwrap_or(""),
                                &line_offsets,
                            );
                            cat.libraries
                                .insert(alias, (parts[0].to_string(), parts[1].to_string(), ver));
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
                                })
                                .or_else(|| re_inline_pref.captures(rhs).map(|c| c[1].to_string()));
                            record_key(
                                entries,
                                sec,
                                &alias,
                                line_no,
                                lines.get(line_no).copied().unwrap_or(""),
                                &line_offsets,
                            );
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
                        record_key(
                            entries,
                            sec,
                            &alias,
                            line_no,
                            lines.get(line_no).copied().unwrap_or(""),
                            &line_offsets,
                        );
                        cat.bundles.insert(alias, members);
                    }
                }
                _ => {}
            }
        };

        let mut accum_line = 0usize;
        for (line_no, line) in text.lines().enumerate() {
            let trimmed = strip_toml_comment(line).trim();
            if trimmed.is_empty() {
                continue;
            }
            if open_braces == 0 && open_brackets == 0 && trimmed.starts_with('[') {
                if !accum.is_empty() {
                    flush_entry(section, &accum, accum_line, &mut raw_entries, &mut cat);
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
                if accum.is_empty() {
                    accum_line = line_no;
                } else {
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
                    flush_entry(section, &accum, accum_line, &mut raw_entries, &mut cat);
                    accum.clear();
                }
            }
        }
        if !accum.is_empty() {
            flush_entry(section, &accum, accum_line, &mut raw_entries, &mut cat);
        }

        // Materialize the accessor tree for `libs.*` navigation/completion.
        let mut entries: Vec<VersionCatalogEntry> = Vec::new();
        for (sec, alias, line, start, len) in raw_entries {
            let (prefix, kind) = match sec {
                Section::Versions => ("versions", CatalogEntryKind::Version),
                // Library accessors live directly under the catalog root (`libs.androidx.core.ktx`).
                Section::Libraries => ("", CatalogEntryKind::Library),
                Section::Bundles => ("bundles", CatalogEntryKind::Bundle),
                Section::Plugins => ("plugins", CatalogEntryKind::Plugin),
                Section::None | Section::Other => continue,
            };
            let value = match kind {
                CatalogEntryKind::Version => cat.versions.get(&alias).cloned(),
                CatalogEntryKind::Library => cat.libraries.get(&alias).map(|(g, a, v)| match v {
                    Some(v) => format!("{g}:{a}:{v}"),
                    None => format!("{g}:{a}"),
                }),
                CatalogEntryKind::Bundle => cat.bundles.get(&alias).map(|b| b.join(", ")),
                CatalogEntryKind::Plugin => cat.plugins.get(&alias).cloned(),
            };
            let mut path = Vec::new();
            if !prefix.is_empty() {
                path.push(prefix.to_string());
            }
            path.extend(
                alias
                    .split('.')
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string()),
            );
            entries.push(VersionCatalogEntry {
                path,
                kind,
                span: TextSpan {
                    start_byte: start,
                    end_byte: start + len,
                    start_line: line,
                    start_col: start - line_offsets.get(line as usize).copied().unwrap_or(0) as u32,
                    end_line: line,
                    end_col: start - line_offsets.get(line as usize).copied().unwrap_or(0) as u32
                        + len,
                },
                value,
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        entries.dedup_by(|a, b| a.path == b.path);
        cat.models.push(VersionCatalogModel {
            name: catalog_name,
            toml_path,
            entries,
        });
    }

    cat
}

/// Byte offset of each line start (for TOML key spans).
fn line_start_offsets(text: &str) -> Vec<usize> {
    let mut out = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            out.push(i + 1);
        }
    }
    out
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

/// Net `{`/`}` count of a TOML line, ignoring braces inside quoted strings.
fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for ch in line.chars() {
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
            '{' => delta += 1,
            '}' => delta -= 1,
            _ => {}
        }
    }
    delta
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
    R.get_or_init(|| Regex::new(r#"(?m)^\s*include\s+((?:["'][^"']+["']\s*,?\s*)+)"#).unwrap())
}

fn regex_include_build() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bincludeBuild\s*\(?\s*["']([^"']+)["']"#).unwrap())
}

/// `substitute(module("g:a")).using(project(":x"))` inside an `includeBuild` block.
fn regex_dependency_substitution() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"substitute\s*\(\s*module\s*\(\s*["']([^"']+)["']\s*\)\s*\)\s*\.\s*using\s*\(\s*project\s*\(\s*["']([^"']+)["']\s*\)\s*\)"#,
        )
        .unwrap()
    })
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

fn regex_project_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"project\s*\(\s*["']([^"']+)["']\s*\)\s*\.name\s*=\s*["']([^"']+)["']"#)
            .unwrap()
    })
}

fn regex_plus_project() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"(?m)(?:^|[;{}])\s*\+\s*["']([^"']+)["']"#).unwrap())
}

fn regex_nested_arg() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bnested\s*\(\s*["']([^"']+)["']"#).unwrap())
}

/// Identifier tokens of an expression, skipping string-literal contents.
fn ident_tokens_outside_strings(expr: &str) -> impl Iterator<Item = &str> {
    let bytes = expr.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            _ => {
                if bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' {
                    let st = i;
                    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_')
                    {
                        i += 1;
                    }
                    tokens.push(&expr[st..i]);
                } else {
                    i += 1;
                }
            }
        }
    }
    tokens.into_iter()
}

fn regex_build_const() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"\bconst\s+val\s+([A-Za-z_][A-Za-z0-9_]*)\s*(?::\s*String\s*)?=").unwrap()
    })
}

fn regex_quoted_str() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"["']([^"']+)["']"#).unwrap())
}

fn regex_compose_package() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"packageOfResClass\s*(?:=\s*)?["']([A-Za-z0-9_.]+)["']"#).unwrap()
    })
}

/// Parse the root `gradle.properties` into a plain key/value map. Gradle properties are a
/// `java.util.Properties` file: `key=value`, `key: value`, `#`/`!` comments, and blank lines.
fn read_gradle_properties(root: &Path) -> FxHashMap<String, String> {
    let mut out = FxHashMap::default();
    let Ok(text) = std::fs::read_to_string(root.join("gradle.properties")) else {
        return out;
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('!') {
            continue;
        }
        let split = line.find(['=', ':']);
        let Some(idx) = split else { continue };
        let key = line[..idx].trim();
        let value = line[idx + 1..].trim();
        if !key.is_empty() {
            out.insert(key.to_string(), value.to_string());
        }
    }
    out
}

/// Root project `group = "..."` / `group '...'`, used as the Compose resources package prefix.
/// Falls back to the `GROUP`/`group` Gradle property when the root build script has no literal
/// (the common Compose Multiplatform `GROUP=...` in `gradle.properties` setup).
pub(crate) fn discover_root_group(root: &Path) -> Option<String> {
    let properties = read_gradle_properties(root);
    let build_file = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| root.join(f))
        .find(|p| p.is_file());
    if let Some(build_file) = build_file {
        if let Ok(raw) = std::fs::read_to_string(build_file) {
            let text = strip_comments(&raw);
            let re = Regex::new(r#"(?m)^\s*group\s*(?:=\s*)?["']([A-Za-z0-9_.\-]+)["']"#).ok()?;
            if let Some(cap) = re.captures(&text) {
                return Some(cap[1].to_string());
            }
            // `group = property("GROUP")` / `group = providers.gradleProperty("GROUP").get()`
            let re_prop = Regex::new(
                r#"(?m)^\s*group\s*(?:=\s*)?(?:property|providers\.gradleProperty)\s*\(\s*["']([^"']+)["']"#,
            )
            .ok()?;
            if let Some(cap) = re_prop.captures(&text) {
                if let Some(value) = properties.get(&cap[1]) {
                    return Some(value.clone());
                }
            }
        }
    }
    properties
        .get("GROUP")
        .or_else(|| properties.get("group"))
        .filter(|g| !g.is_empty())
        .cloned()
}

/// `composeResources` directories for a module: the standard `src/<sourceSet>/composeResources`
/// layout plus KMP source sets directly under the module root (`<sourceSet>/src/composeResources`).
fn discover_compose_dirs(module_dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut add = |p: PathBuf| {
        if p.is_dir() {
            out.push(p);
        }
    };
    add(module_dir.join("composeResources"));
    if let Ok(entries) = std::fs::read_dir(module_dir.join("src")) {
        for entry in entries.flatten() {
            if entry.path().is_dir() {
                add(entry.path().join("composeResources"));
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(module_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if p.is_dir() && !is_non_source_set_container(&name) && !is_nested_gradle_project(&p) {
                add(p.join("src/composeResources"));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Compose Multiplatform's default `Res` package: `<group>.<module>.generated.resources`.
fn default_compose_package(root_group: Option<&str>, gradle_path: &str, dir: &Path) -> String {
    let module = gradle_path
        .trim_start_matches(':')
        .rsplit(':')
        .next()
        .filter(|s| !s.is_empty())
        .map(|s| s.replace(['-', '_'], "_"))
        .or_else(|| {
            dir.file_name()
                .map(|n| n.to_string_lossy().replace(['-', '_'], "_"))
        })
        .unwrap_or_else(|| "module".to_string());
    match root_group.filter(|g| !g.is_empty()) {
        Some(group) => {
            // A group like `io.coil-kt.coil3` is not a valid package identifier.
            let group = group.replace(['-', '_'], "_");
            format!("{group}.{module}.generated.resources")
        }
        None => format!("{module}.generated.resources"),
    }
}

/// Re-derive Compose resources package and directories for a module (used by the Tier-1 JSON
/// loader, which may not export them).
pub(crate) fn discover_compose_resources(
    module_dir: &Path,
    gradle_path: &str,
    root_group: Option<&str>,
) -> (Option<String>, Vec<PathBuf>) {
    let dirs = discover_compose_dirs(module_dir);
    let mut package = ["build.gradle.kts", "build.gradle"]
        .iter()
        .map(|f| module_dir.join(f))
        .find(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|raw| {
            let text = strip_comments(&raw);
            regex_compose_package()
                .captures(&text)
                .map(|c| c[1].to_string())
        });
    if !dirs.is_empty() && package.is_none() {
        package = Some(default_compose_package(root_group, gradle_path, module_dir));
    }
    (package, dirs)
}

fn regex_namespace() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bnamespace\s+["']([A-Za-z0-9_.]+)["']"#).unwrap())
}

fn regex_namespace_assign() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bnamespace\s*="#).unwrap())
}

/// Resolve `namespace = <expr>` where `<expr>` is a concatenation of string literals and
/// (possibly qualified) `buildSrc` constants: `APP_ID + ".feature"`, `Config.APP_ID`.
/// Returns `None` for anything it cannot evaluate exactly - a truncated namespace is worse
/// than falling back to AndroidManifest.xml.
fn resolve_namespace_expr(text: &str, consts: &FxHashMap<String, String>) -> Option<String> {
    if let Some(m) = regex_namespace_assign().find(text) {
        let (value, end) = eval_gradle_string_expr(text, m.end(), consts)?;
        let bytes = text.as_bytes();
        let mut i = end;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        // Anything but a statement terminator after the expression means it cannot be
        // evaluated exactly: never return a truncated prefix.
        if i < bytes.len() && !matches!(bytes[i], b'}' | b';' | b'\n' | b'\r' | b')') {
            return None;
        }
        return Some(value);
    }
    // Groovy `namespace 'com.example'` (no `=`).
    regex_namespace()
        .captures(text)
        .and_then(|cap| cap.get(1).map(|m| m.as_str().to_string()))
}

/// End offset of a Gradle-style string expression starting at `start` (literals, identifiers
/// and `+`, where whitespace after `+` may include newlines).
fn scan_gradle_expr_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut i = start;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if q == b'"' && bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
            }
            _ => break,
        }
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'+' {
            i = j + 1;
            continue;
        }
        break;
    }
    i
}

/// Evaluate a Gradle-style string expression starting at `start`: a sequence of string
/// literals and (possibly qualified) constants joined by `+`. Returns the value and the end
/// offset, or `None` if any part is unknown or interpolated. Never yields a partial value.
fn eval_gradle_string_expr(
    text: &str,
    start: usize,
    consts: &FxHashMap<String, String>,
) -> Option<(String, usize)> {
    let bytes = text.as_bytes();
    let mut i = start;
    let mut out = String::new();
    loop {
        // A term may start on the next line after a `+` continuation.
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        match bytes[i] {
            q @ (b'"' | b'\'') => {
                i += 1;
                let mut buf: Vec<u8> = Vec::new();
                while i < bytes.len() && bytes[i] != q {
                    // `"$APP_ID.feature"` is a template, not a literal.
                    if q == b'"' && bytes[i] == b'$' {
                        return None;
                    }
                    if q == b'"' && bytes[i] == b'\\' {
                        i += 1;
                        if i < bytes.len() {
                            buf.push(bytes[i]);
                            i += 1;
                        }
                        continue;
                    }
                    buf.push(bytes[i]);
                    i += 1;
                }
                if i >= bytes.len() || bytes[i] != q {
                    return None;
                }
                i += 1;
                out.push_str(std::str::from_utf8(&buf).ok()?);
            }
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let st = i;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
                {
                    i += 1;
                }
                let ident = &text[st..i];
                let simple = ident.rsplit('.').next().unwrap_or(ident);
                out.push_str(consts.get(simple)?);
            }
            _ => break,
        }
        let mut j = i;
        while j < bytes.len() && matches!(bytes[j], b' ' | b'\t') {
            j += 1;
        }
        if j < bytes.len() && bytes[j] == b'+' {
            i = j + 1;
            continue;
        }
        break;
    }
    (!out.is_empty()).then_some((out, i))
}

fn regex_compile_sdk() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bcompileSdk(?:Version)?\b|\bcompile_sdk\b").unwrap())
}

/// Resolve `compileSdk` / `compileSdkVersion` / `compile_sdk` from a Gradle script. Handles
/// literals, version-catalog accessors, `release(...)` blocks, indexed versions and numeric
/// build constants. Returns the highest value found.
fn parse_compile_sdk(
    text: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Option<u32> {
    let mut best: Option<u32> = None;
    for m in regex_compile_sdk().find_iter(text) {
        let rest = &text[m.end()..];
        let trimmed = rest.trim_start();
        let offset = m.end() + (rest.len() - trimmed.len());
        let mut values: Vec<u32> = Vec::new();
        if trimmed.starts_with('{') {
            if let Some(close) = matching_brace(text, offset) {
                let body = &text[offset + 1..close];
                for cap in Regex::new(r"release\s*\(([^)]*)\)")
                    .unwrap()
                    .captures_iter(body)
                {
                    values.extend(resolve_compile_sdk_expr(
                        &cap[1],
                        catalog,
                        build_constants,
                        gradle_properties,
                    ));
                }
                for cap in Regex::new(r"version\s*=\s*([^\n;}]*)")
                    .unwrap()
                    .captures_iter(body)
                {
                    values.extend(resolve_compile_sdk_expr(
                        &cap[1],
                        catalog,
                        build_constants,
                        gradle_properties,
                    ));
                }
            }
        } else if trimmed.starts_with('[') {
            // `compileSdkVersion[0]` indexes a version list.
            if let Some(close) = trimmed.find(']') {
                if let Ok(idx) = trimmed[1..close].trim().parse::<usize>() {
                    if let Some(value) = resolve_compile_sdk_token(
                        m.as_str(),
                        catalog,
                        build_constants,
                        gradle_properties,
                    ) {
                        if let Some(part) = value.split('.').nth(idx) {
                            values.extend(parse_leading_u32(part));
                        }
                    }
                }
            }
        } else {
            let start = offset + usize::from(trimmed.starts_with('=') || trimmed.starts_with('('));
            let end = text[start..]
                .find(['\n', ';', '}'])
                .map(|i| start + i)
                .unwrap_or(text.len());
            values.extend(resolve_compile_sdk_expr(
                &text[start..end],
                catalog,
                build_constants,
                gradle_properties,
            ));
        }
        for v in values {
            best = Some(best.map_or(v, |prev| prev.max(v)));
        }
    }
    best
}

fn resolve_compile_sdk_expr(
    expr: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Vec<u32> {
    let expr = expr.trim().trim_end_matches(')').trim();
    if let Some(start) = expr.find("release(") {
        if let Some(close) = matching_paren(expr, start + "release(".len()) {
            return resolve_compile_sdk_expr(
                &expr[start + "release(".len()..close],
                catalog,
                build_constants,
                gradle_properties,
            );
        }
    }
    // Split on operators that combine independent values (`?:`, `+`), keeping it simple.
    let mut out = Vec::new();
    for part in expr.split(['+', '?']).filter(|p| !p.trim().is_empty()) {
        if let Some(value) =
            resolve_compile_sdk_token(part, catalog, build_constants, gradle_properties)
        {
            out.extend(parse_leading_u32(&value));
        }
    }
    out
}

fn resolve_compile_sdk_token(
    token: &str,
    catalog: &VersionCatalog,
    build_constants: &FxHashMap<String, String>,
    gradle_properties: &FxHashMap<String, String>,
) -> Option<String> {
    let mut token = token.trim();
    for suffix in [" as int", ".toInt()", ".get()", ".get", "!!"] {
        if let Some(stripped) = token.strip_suffix(suffix) {
            token = stripped.trim_end();
        }
    }
    token = token.trim_matches(|c: char| c == '(' || c == ')' || c == ':');
    if token.is_empty() {
        return None;
    }
    if token.chars().all(|c| c.is_ascii_digit()) {
        return Some(token.to_string());
    }
    if let Some(rest) = token.find("libs.versions.") {
        let alias = &token[rest..];
        return resolve_version_token(alias, catalog, build_constants, gradle_properties);
    }
    let simple = token.rsplit('.').next().unwrap_or(token).trim();
    build_constants
        .get(simple)
        .or_else(|| gradle_properties.get(simple))
        .or_else(|| build_constants.get(token))
        .cloned()
}

fn parse_leading_u32(value: &str) -> Option<u32> {
    let value = value.trim();
    value
        .parse::<u32>()
        .ok()
        .or_else(|| value.split('.').next().and_then(|p| p.parse::<u32>().ok()))
}

fn regex_dep_project() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?:\badd\s*\(\s*)?["']?([A-Za-z0-9_.\-]+)["']?\s*(?:\(\s*|,\s*|\s+)project\s*\(\s*(?:path\s*[:=]\s*)?["']([^"']+)["']\s*\)"#,
        )
        .unwrap()
    })
}

fn regex_dep_accessor() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?:\badd\s*\(\s*)?["']?([A-Za-z0-9_.\-]+)["']?\s*(?:\(\s*|,\s*|\s+)projects\.([A-Za-z0-9_.]+)"#,
        )
        .unwrap()
    })
}

fn regex_dep_platform() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\b(enforcedPlatform|platform)\s*\(\s*([^()]*)\)"#).unwrap())
}

fn regex_dep_libs() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\blibs\.([A-Za-z0-9_.]+)"#).unwrap())
}

fn regex_dep_maven() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"["']([A-Za-z0-9_.\-]+):([A-Za-z0-9_.\-]+)(?::([^"'\s]*))?["']"#).unwrap()
    })
}

/// Map-notation dependencies: `group = "g", name = "a"[, version = "v"]` (named arguments
/// of `implementation(...)`, `add("testImplementation", ...)` or a Kotlin `mapOf(...)`).
fn regex_dep_maven_map() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"group\s*[:=]\s*["']([A-Za-z0-9_.\-]+)["']\s*,\s*name\s*[:=]\s*["']([A-Za-z0-9_.\-]+)["'](?:\s*,\s*version\s*[:=]\s*([^,)]+))?"#,
        )
        .unwrap()
    })
}

fn regex_dep_kotlin() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bkotlin\s*\(\s*["']([A-Za-z0-9_.\-]+)["']\s*\)"#).unwrap())
}

fn regex_res_value() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"resValue\s*(?:\(\s*)?["']([A-Za-z0-9_]+)["']\s*,\s*["']([^"']+)["']"#)
            .unwrap()
    })
}

fn regex_build_config_field() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"buildConfigField\s*(?:\(\s*)?["']([^"']+)["']\s*,\s*["']([^"']+)["']"#)
            .unwrap()
    })
}

fn regex_view_binding() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"viewBinding\s*(?:=\s*)?true\b"#).unwrap())
}

fn regex_data_binding() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"dataBinding\s*(?:=\s*)?true\b"#).unwrap())
}

/// The two AGP build features that synthesize binding classes, with their explicit value.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BindingFeature {
    View,
    Data,
}

fn regex_binding_feature() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"\b(viewBinding|dataBinding)\s*(?:=\s*)?(true|false)\b"#).unwrap()
    })
}

/// `(offset, feature, enabled)` for every `viewBinding`/`dataBinding` declaration, covering
/// both the Groovy (`viewBinding true`) and Kotlin (`viewBinding = true`) spellings.
fn binding_feature_decls(text: &str) -> Vec<(usize, BindingFeature, bool)> {
    regex_binding_feature()
        .captures_iter(text)
        .filter_map(|cap| {
            let offset = cap.get(0)?.start();
            let feature = match &cap[1] {
                "viewBinding" => BindingFeature::View,
                _ => BindingFeature::Data,
            };
            Some((offset, feature, &cap[2] == "true"))
        })
        .collect()
}

/// `apply from: "..."` (Groovy) / `apply(from = "...")` (Kotlin).
fn regex_apply_from() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"apply\s*(?:\(\s*)?from\s*[:=]\s*([^)\n]+)"#).unwrap())
}

/// AGP's `buildConfigFields` map API: `buildConfigFields.put("NAME", ...)` and
/// `buildConfigFields["NAME"] = ...` (including `it.buildConfigFields!!.put(...)`).
fn regex_build_config_fields_map() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"buildConfigFields\s*(?:!!|\?)?\s*(?:\[\s*["']([^"']+)["']\s*\]\s*=|(?:\.|\?\.)put\s*\(\s*["']([^"']+)["'])"#,
        )
        .unwrap()
    })
}

fn regex_plugin_apply() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r#"(?:\bid\s*\(\s*|apply\s+plugin\s*:\s*)["']([^"']+)["']"#).unwrap()
    })
}

fn regex_plugin_alias() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"alias\s*\(\s*libs\.plugins\.([A-Za-z0-9_.\-]+)\s*\)"#).unwrap())
}

fn regex_package_decl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?m)^\s*package\s+([A-Za-z0-9_.]+)").unwrap())
}

fn regex_java_class_name() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\bclass\s+([A-Za-z0-9_]+)").unwrap())
}

fn regex_declared_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"\bid\s*=\s*["']([^"']+)["']"#).unwrap())
}

fn regex_id_then_impl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?s)\bid\s*=\s*["']([^"']+)["'].{0,400}?implementationClass\s*=\s*["']([^"']+)["']"#,
        )
        .unwrap()
    })
}

fn regex_impl_then_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?s)implementationClass\s*=\s*["']([^"']+)["'].{0,400}?\bid\s*=\s*["']([^"']+)["']"#,
        )
        .unwrap()
    })
}

fn regex_catalog_id_then_impl() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?s)\bid\s*=\s*libs\.plugins\.([A-Za-z0-9_.\-]+?)(?:\.asProvider\(\))?\.get\(\)\.pluginId.{0,400}?implementationClass\s*=\s*["']([^"']+)["']"#,
        )
        .unwrap()
    })
}

fn regex_impl_then_catalog_id() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(
            r#"(?s)implementationClass\s*=\s*["']([^"']+)["'].{0,400}?\bid\s*=\s*libs\.plugins\.([A-Za-z0-9_.\-]+?)(?:\.asProvider\(\))?\.get\(\)\.pluginId"#,
        )
        .unwrap()
    })
}

fn regex_manifest_pkg() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"package\s*=\s*["']([A-Za-z0-9_.]+)["']"#).unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source_set_distance;
    use tempfile::tempdir;

    /// Run `parse_module` with minimal lookup tables and return the module, its external
    /// dependency coordinates and its platform (BOM) coordinates.
    fn parse_module_deps(
        root: &Path,
        module_dir: &Path,
        gradle_path: &str,
        catalog: &VersionCatalog,
        build_constants: &FxHashMap<String, String>,
        gradle_properties: &FxHashMap<String, String>,
        projects: &[(&str, ModuleId)],
    ) -> (
        ModuleInfo,
        Vec<(String, String, Option<String>)>,
        Vec<PlatformCoordinate>,
    ) {
        let mut path_to_id: FxHashMap<String, ModuleId> = FxHashMap::default();
        path_to_id.insert(gradle_path.to_string(), ModuleId(0));
        for (path, id) in projects {
            path_to_id.insert((*path).to_string(), *id);
        }
        let accessor = gradle_path_to_accessor(gradle_path);
        let (module, _, coords, platforms) = parse_module(
            ModuleId(0),
            gradle_path,
            &accessor,
            module_dir,
            root,
            &path_to_id,
            &FxHashMap::default(),
            &FxHashMap::default(),
            catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            build_constants,
            gradle_properties,
            &FxHashMap::default(),
            None,
        );
        (module, coords, platforms)
    }

    fn test_module(id: u32, path: &str, deps: Vec<ModuleDep>) -> ModuleInfo {
        ModuleInfo {
            id: ModuleId(id),
            gradle_path: path.to_string(),
            accessor_key: gradle_path_to_accessor(path),
            dir: PathBuf::from(path.trim_start_matches(':')),
            namespace: None,
            is_android: false,
            source_sets: Vec::new(),
            deps,
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        }
    }

    fn test_library(coordinates: &str, jar: &str) -> LibraryEntry {
        LibraryEntry {
            coordinates: Some(coordinates.to_string()),
            jar_path: PathBuf::from(jar),
            sources_jar: None,
        }
    }

    #[test]
    fn module_libraries_are_classpath_scoped_and_gate_gradle_api() {
        let app = test_module(
            0,
            ":app",
            vec![ModuleDep {
                target: ModuleId(2),
                is_api: true,
                is_test: false,
            }],
        );
        let build_logic = test_module(1, ":build-logic", Vec::new());
        let core = test_module(2, ":core", Vec::new());
        let mut modules = vec![app, build_logic, core];

        let app_foo = test_library("com.example:foo:1.0", "/cache/foo-1.0.jar");
        let bl_foo = test_library("com.example:foo:2.0", "/cache/foo-2.0.jar");
        let gradle_api = test_library("org.gradle:gradle-api:8.0.jar", "/cache/gradle-api.jar");
        let android = test_library("com.android:android-sdk", "/cache/android.jar");
        let global = vec![
            app_foo.clone(),
            bl_foo.clone(),
            gradle_api.clone(),
            android.clone(),
        ];
        let module_coords = vec![
            vec![(
                "com.example".to_string(),
                "foo".to_string(),
                Some("1.0".to_string()),
            )],
            vec![(
                "com.example".to_string(),
                "foo".to_string(),
                Some("2.0".to_string()),
            )],
            vec![(
                "com.example".to_string(),
                "foo".to_string(),
                Some("1.0".to_string()),
            )],
        ];
        let mut conflicts: FxHashMap<_, Vec<LibraryEntry>> = FxHashMap::default();
        conflicts.insert(
            (
                "com.example".to_string(),
                "foo".to_string(),
                Some("1.0".to_string()),
            ),
            vec![app_foo.clone()],
        );
        conflicts.insert(
            (
                "com.example".to_string(),
                "foo".to_string(),
                Some("2.0".to_string()),
            ),
            vec![bl_foo.clone()],
        );
        let build_logic_ids: FxHashSet<ModuleId> = [ModuleId(1)].into_iter().collect();

        populate_module_libraries(
            &mut modules,
            &module_coords,
            &global,
            &conflicts,
            &build_logic_ids,
        );

        let jars = |module: &ModuleInfo| -> Vec<PathBuf> {
            module
                .libraries
                .iter()
                .map(|library| library.jar_path.clone())
                .collect()
        };
        // :app sees 1.0 (its own + :core's) and never build-logic's 2.0 or gradle-api.
        assert!(jars(&modules[0]).contains(&app_foo.jar_path));
        assert!(!jars(&modules[0]).contains(&bl_foo.jar_path));
        assert!(!jars(&modules[0]).contains(&gradle_api.jar_path));
        // :build-logic sees its own 2.0 and Gradle's API, never :app's 1.0.
        assert!(jars(&modules[1]).contains(&bl_foo.jar_path));
        assert!(jars(&modules[1]).contains(&gradle_api.jar_path));
        assert!(!jars(&modules[1]).contains(&app_foo.jar_path));
        // Unowned platform JARs are not copied into every module.
        assert!(!jars(&modules[0]).contains(&android.jar_path));
    }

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
        assert_eq!(model.modules.len(), 5);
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
    fn namespace_defined_by_buildsrc_const_is_resolved() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();

        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("buildSrc/src/main/kotlin")).unwrap();
        std::fs::write(
            root.join("buildSrc/src/main/kotlin/ProjectConfig.kt"),
            "package config\n\nconst val APP_ID = \"org.example.app\"\nconst val UNUSED = \"nope\"\n",
        )
        .unwrap();

        let app = root.join("app");
        std::fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        std::fs::write(
            app.join("build.gradle.kts"),
            "android {\n    namespace = APP_ID\n    compileSdk = 35\n}\n",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app_id = model.path_to_id[":app"];
        assert_eq!(
            model.module(app_id).unwrap().namespace.as_deref(),
            Some("org.example.app")
        );
    }

    #[test]
    fn nested_gradle_project_sources_belong_to_the_child_module() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":samples", ":samples:android-app")"#,
        )
        .unwrap();

        let parent = root.join("samples");
        std::fs::create_dir_all(parent.join("src/main/kotlin")).unwrap();
        std::fs::write(parent.join("build.gradle.kts"), "").unwrap();

        let child = parent.join("android-app");
        std::fs::create_dir_all(child.join("src/main/kotlin")).unwrap();
        std::fs::write(
            child.join("build.gradle.kts"),
            r#"android { namespace = "dev.child" }"#,
        )
        .unwrap();
        std::fs::write(
            child.join("src/main/kotlin/Main.kt"),
            "package dev.child\nclass Main\n",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let parent_id = model.path_to_id[":samples"];
        let child_id = model.path_to_id[":samples:android-app"];
        let dirs = |id| -> Vec<PathBuf> {
            model
                .module(id)
                .unwrap()
                .source_sets
                .iter()
                .flat_map(|s| s.source_dirs.iter().cloned())
                .collect()
        };
        let child = std::fs::canonicalize(&child).unwrap();
        assert!(
            dirs(parent_id).iter().all(|d| !d.starts_with(&child)),
            "parent module claimed child project sources: {:?}",
            dirs(parent_id)
        );
        assert!(
            dirs(child_id).iter().any(|d| d.starts_with(&child)),
            "child project lost its sources: {:?}",
            dirs(child_id)
        );
    }

    #[test]
    fn nested_settings_only_build_root_sources_are_still_indexed() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":parent")"#).unwrap();
        let parent = root.join("parent");
        std::fs::create_dir_all(parent.join("src/main/kotlin")).unwrap();
        std::fs::write(parent.join("build.gradle.kts"), "").unwrap();
        // A nested build ROOT (settings only, no build script) is not a project module.
        let nested = parent.join("nested");
        std::fs::create_dir_all(nested.join("src/main/kotlin")).unwrap();
        std::fs::write(nested.join("settings.gradle.kts"), "include(\":x\")").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let parent_id = model.path_to_id[":parent"];
        let dirs: Vec<PathBuf> = model
            .module(parent_id)
            .unwrap()
            .source_sets
            .iter()
            .flat_map(|s| s.source_dirs.iter().cloned())
            .collect();
        assert!(
            dirs.iter().any(|d| d.ends_with("nested/src/main/kotlin")),
            "settings-only nested sources were dropped: {dirs:?}"
        );
    }

    #[test]
    fn namespace_falls_back_to_discovered_source_set_manifests() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":main-wins", ":android-only", ":derived")"#,
        )
        .unwrap();

        // main manifest wins over an android variant manifest.
        let main_wins = root.join("main-wins");
        std::fs::create_dir_all(main_wins.join("src/main")).unwrap();
        std::fs::create_dir_all(main_wins.join("src/androidMain")).unwrap();
        std::fs::write(
            main_wins.join("src/main/AndroidManifest.xml"),
            r#"<manifest package="com.main.wins"/>"#,
        )
        .unwrap();
        std::fs::write(
            main_wins.join("src/androidMain/AndroidManifest.xml"),
            r#"<manifest package="com.android.only"/>"#,
        )
        .unwrap();
        std::fs::write(main_wins.join("build.gradle.kts"), "android {}\n").unwrap();

        // Only an android variant manifest exists (coil/test-utils shape).
        let android_only = root.join("android-only");
        std::fs::create_dir_all(android_only.join("src/androidMain/kotlin")).unwrap();
        std::fs::write(
            android_only.join("src/androidMain/AndroidManifest.xml"),
            r#"<manifest package="com.android.only"/>"#,
        )
        .unwrap();
        std::fs::write(android_only.join("build.gradle.kts"), "android {}\n").unwrap();

        // AGP 8 manifest without package= derives the namespace from the module sources.
        let derived = root.join("derived");
        std::fs::create_dir_all(derived.join("src/androidMain/kotlin/com/example/derived"))
            .unwrap();
        std::fs::write(
            derived.join("src/androidMain/AndroidManifest.xml"),
            r#"<manifest><application/></manifest>"#,
        )
        .unwrap();
        std::fs::write(
            derived.join("src/androidMain/kotlin/com/example/derived/A.kt"),
            "package com.example.derived\nclass A\n",
        )
        .unwrap();
        std::fs::write(derived.join("build.gradle.kts"), "android {}\n").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let ns = |path: &str| {
            model
                .module(model.path_to_id[path])
                .unwrap()
                .namespace
                .clone()
        };
        assert_eq!(ns(":main-wins").as_deref(), Some("com.main.wins"));
        assert_eq!(ns(":android-only").as_deref(), Some("com.android.only"));
        assert_eq!(ns(":derived").as_deref(), Some("com.example.derived"));
    }

    #[test]
    fn compile_sdk_resolves_catalog_constants_blocks_and_indexes() {
        let catalog = VersionCatalog {
            versions: FxHashMap::from_iter([("compileSdk".to_string(), "36".to_string())]),
            libraries: FxHashMap::default(),
            bundles: FxHashMap::default(),
            plugins: FxHashMap::default(),
            models: Vec::new(),
        };
        let consts = FxHashMap::from_iter([
            ("SDK_MAJOR".to_string(), "37".to_string()),
            ("sdkCompile".to_string(), "34".to_string()),
            ("compileSdkVersion".to_string(), "38.1".to_string()),
        ]);
        let props = FxHashMap::from_iter([("compile_sdk".to_string(), "33".to_string())]);
        let parse = |text: &str| parse_compile_sdk(text, &catalog, &consts, &props);

        assert_eq!(parse("android { compileSdk = 35 }"), Some(35));
        assert_eq!(
            parse("android { compileSdk = libs.versions.compileSdk.get() as int }"),
            Some(36)
        );
        assert_eq!(
            parse("android { compileSdk { version = release(37) } }"),
            Some(37)
        );
        assert_eq!(
            parse("android { compileSdk = ProjectConfig.Android.sdkCompile }"),
            Some(34)
        );
        assert_eq!(parse("android { compileSdk = SDK_MAJOR }"), Some(37));
        assert_eq!(parse("android { compileSdkVersion[0] }"), Some(38));
        assert_eq!(parse("android { compileSdkVersion compile_sdk }"), Some(33));
    }

    #[test]
    fn convention_plugin_compile_sdk_is_recorded() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"includeBuild("build-plugin")"#,
        )
        .unwrap();
        let dir = root.join("build-plugin/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("android.gradle.kts"),
            "package com.ex\nandroid { compileSdk = 34 }\n",
        )
        .unwrap();

        let catalog = parse_version_catalogs(root);
        let (_, _, sdk) = discover_convention_plugins(
            root,
            &catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
        );
        assert_eq!(sdk.get("com.ex.android"), Some(&34));
    }

    #[test]
    fn namespace_expression_and_ambiguous_constants() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":qual", ":amb", ":interp", ":groovy", ":trunc", ":concat", ":uni", ":multiline", ":derived", ":literal", ":multi")"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("buildSrc/src/main/kotlin")).unwrap();
        std::fs::write(
            root.join("buildSrc/src/main/kotlin/A.kt"),
            "const val APP_ID = \"org.example\"\nconst val SUFFIX = \".feature\"\nconst val FULL = APP_ID + SUFFIX\nconst val UNI = \"com.exämple\"\nconst val DUP = \"first\"\nconst val DERIVED = DUP + \".x\"\nconst val LITERAL = \"DUP\"\nconst val MULTI = APP_ID +\n        SUFFIX + \".m\"\n",
        )
        .unwrap();
        std::fs::write(
            root.join("buildSrc/src/main/kotlin/B.kt"),
            "const val DUP = \"second\"\n",
        )
        .unwrap();
        for (dir, build, manifest) in [
            (
                "app",
                r#"android { namespace = APP_ID + ".feature" }"#,
                None,
            ),
            ("qual", r#"android { namespace = Config.APP_ID }"#, None),
            (
                "amb",
                r#"android { namespace = DUP }"#,
                Some(r#"<manifest package="com.fallback"/>"#),
            ),
            (
                "interp",
                r#"android { namespace = "$APP_ID.feature" }"#,
                Some(r#"<manifest package="com.interp.fallback"/>"#),
            ),
            (
                "groovy",
                r#"android { namespace = 'com.single.quoted' }"#,
                None,
            ),
            ("concat", r#"android { namespace = FULL }"#, None),
            ("uni", r#"android { namespace = UNI }"#, None),
            (
                "multiline",
                "android { namespace = APP_ID +\n        \".ml\" }",
                None,
            ),
            (
                "derived",
                r#"android { namespace = DERIVED }"#,
                Some(r#"<manifest package="com.derived.fallback"/>"#),
            ),
            ("literal", r#"android { namespace = LITERAL }"#, None),
            ("multi", r#"android { namespace = MULTI }"#, None),
            (
                "trunc",
                r#"android { namespace = APP_ID + NOPE }"#,
                Some(r#"<manifest package="com.trunc.fallback"/>"#),
            ),
        ] {
            let d = root.join(dir);
            std::fs::create_dir_all(d.join("src/main/kotlin")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), build).unwrap();
            if let Some(m) = manifest {
                std::fs::create_dir_all(d.join("src/main")).unwrap();
                std::fs::write(d.join("src/main/AndroidManifest.xml"), m).unwrap();
            }
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let ns = |path: &str| {
            model
                .module(model.path_to_id[path])
                .unwrap()
                .namespace
                .clone()
        };
        assert_eq!(ns(":app").as_deref(), Some("org.example.feature"));
        assert_eq!(ns(":qual").as_deref(), Some("org.example"));
        assert_eq!(
            ns(":amb").as_deref(),
            Some("com.fallback"),
            "an ambiguous constant must not silently pick one value"
        );
        assert_eq!(
            ns(":interp").as_deref(),
            Some("com.interp.fallback"),
            "an interpolated namespace must not be taken literally"
        );
        assert_eq!(ns(":groovy").as_deref(), Some("com.single.quoted"));
        assert_eq!(
            ns(":concat").as_deref(),
            Some("org.example.feature"),
            "constants must be evaluated, not truncated at the first literal"
        );
        assert_eq!(ns(":uni").as_deref(), Some("com.exämple"));
        assert_eq!(
            ns(":multiline").as_deref(),
            Some("org.example.ml"),
            "a `+` continuation on the next line must not be truncated"
        );
        assert_eq!(
            ns(":derived").as_deref(),
            Some("com.derived.fallback"),
            "a constant derived from an ambiguous one must not keep an arbitrary value"
        );
        assert_eq!(
            ns(":literal").as_deref(),
            Some("DUP"),
            "string-literal content must not count as a constant reference"
        );
        assert_eq!(
            ns(":multi").as_deref(),
            Some("org.example.feature.m"),
            "a multi-line constant must not be truncated at the newline"
        );
        assert_eq!(
            ns(":trunc").as_deref(),
            Some("com.trunc.fallback"),
            "an unevaluable expression must not yield a truncated prefix"
        );
    }

    #[test]
    fn kmp_test_source_sets_are_isolated_from_main_visibility() {
        assert_eq!(
            classify_source_set("androidDeviceTest"),
            SourceSetKind::AndroidTest
        );
        assert_eq!(
            classify_source_set("androidInstrumentedTest"),
            SourceSetKind::AndroidTest
        );
        assert_eq!(
            classify_source_set("screenshotTestDefaultDebug"),
            SourceSetKind::Test
        );
        assert_eq!(classify_source_set("androidHostTest"), SourceSetKind::Test);
        assert_eq!(classify_source_set("functionalTest"), SourceSetKind::Test);
        assert_eq!(
            classify_source_set("testFixtures"),
            SourceSetKind::TestFixtures
        );
        assert_eq!(classify_source_set("commonTest"), SourceSetKind::Test);
        assert_eq!(classify_source_set("commonMain"), SourceSetKind::Main);

        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":lib", ":core", ":test-utils")"#,
        )
        .unwrap();
        for p in ["app", "lib", "core", "test-utils"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
        }
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"dependencies {
    implementation(projects.lib)
    testImplementation(projects.core)
}
sourceSets {
    commonTest {
        dependencies { implementation(projects.testUtils) }
    }
}"#,
        )
        .unwrap();
        for p in ["lib", "core", "test-utils"] {
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let lib = model.path_to_id[":lib"];
        let core = model.path_to_id[":core"];
        let tu = model.path_to_id[":test-utils"];

        // Main visibility keeps production deps and drops test deps.
        assert!(model.is_visible(app, lib));
        assert!(
            !model.is_visible(app, core),
            "testImplementation leaked into main"
        );
        assert!(
            !model.is_visible(app, tu),
            "KMP commonTest dep leaked into main"
        );

        let deps = &model.module(app).unwrap().deps;
        assert!(deps.iter().any(|d| d.target == core && d.is_test));
        assert!(deps.iter().any(|d| d.target == tu && d.is_test));
        assert!(deps.iter().any(|d| d.target == lib && !d.is_test));
    }

    #[test]
    fn dotted_source_set_receiver_classifies_dependencies_as_test() {
        // Coil/thunderbird shape: `commonTest.dependencies { ... }` names the block
        // `dependencies`, so the source set must come from the receiver chain.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":main-dep", ":test-dep")"#,
        )
        .unwrap();
        for p in ["app", "main-dep", "test-dep"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"dependencies { implementation(project(":main-dep")) }
commonTest.dependencies { implementation(project(":test-dep")) }
"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let main_dep = model.path_to_id[":main-dep"];
        let test_dep = model.path_to_id[":test-dep"];
        assert!(model.is_visible(app, main_dep));
        assert!(
            !model.is_visible(app, test_dep),
            "commonTest.dependencies leaked into main visibility"
        );
        let deps = &model.module(app).unwrap().deps;
        assert!(deps.iter().any(|d| d.target == test_dep && d.is_test));
    }

    #[test]
    fn non_ascii_build_scripts_do_not_panic_the_source_set_scanner() {
        // Multi-byte UTF-8 outside and inside strings must never be sliced mid-char.
        let text = "val café = \"日本語 { }\"\nsourceSets { commonTest { dependencies { } } }\n";
        let ranges = test_source_set_ranges(text);
        assert_eq!(ranges.len(), 1, "commonTest block should be detected");
        assert!(ranges[0].1 > ranges[0].0);

        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "val café = 1\nsourceSets {\n  commonTest { dependencies { implementation(projects.x) } }\n}\n",
        )
        .unwrap();
        let model = WorkspaceModel::discover_static_only(root).unwrap();
        assert_eq!(model.modules.len(), 2);
    }

    #[test]
    fn project_renames_quoted_configs_add_calls_and_convention_plugins() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            include(":app", ":lib", ":core", ":mockwebserver")
            project(":mockwebserver").name = "mockwebserver3"
            "#,
        )
        .unwrap();
        for p in ["app", "lib", "core", "mockwebserver", "core/ui"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }
        let cb = root.join("build-logic/convention");
        std::fs::create_dir_all(cb.join("src/main/kotlin")).unwrap();
        std::fs::write(
            cb.join("build.gradle.kts"),
            r#"
            gradlePlugin { plugins { register("feature") {
                id = "com.ex.feature"
                implementationClass = "FeatureConventionPlugin"
            } } }
            "#,
        )
        .unwrap();
        std::fs::write(
            cb.join("src/main/kotlin/FeatureConventionPlugin.kt"),
            r#"
            import org.gradle.api.Plugin
            import org.gradle.api.Project
            class FeatureConventionPlugin : Plugin<Project> {
                override fun apply(target: Project) {
                    with(target) {
                        dependencies { "api"(project(":core:ui")) }
                    }
                }
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"
            plugins { id("com.ex.feature") }
            dependencies {
                "friendsApi"(projects.lib)
                add("ksp", project(":core"))
                implementation(projects.mockwebserver3)
            }
            "#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let lib = model.path_to_id[":lib"];
        let core = model.path_to_id[":core"];
        let mws = model.path_to_id[":mockwebserver3"];
        let ui = model.path_to_id[":core:ui"];

        let deps = &model.module(app).unwrap().deps;
        assert!(
            deps.iter().any(|d| d.target == lib && d.is_api),
            "\"friendsApi\" must be api: {deps:?}"
        );
        assert!(
            deps.iter().any(|d| d.target == core && !d.is_api),
            "add(\"ksp\", ...) must be non-api"
        );
        assert!(
            deps.iter().any(|d| d.target == mws),
            "renamed project accessor must resolve"
        );
        assert!(
            deps.iter().any(|d| d.target == ui && d.is_api),
            "convention plugin api dep: {deps:?}"
        );
        assert!(model.is_visible(app, ui));
    }

    #[test]
    fn version_catalog_supports_ref_strictly_prefer_and_single_quotes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            r#"[versions]
kotlin = '2.1.0'

[libraries]
a = { module = 'com.ex:a', version = { ref = "kotlin" } }
b = { module = 'com.ex:b', version = { strictly = "1.5" } }
c = { module = 'com.ex:c', version = { prefer = "2.0" } }
d = { module = 'com.ex:d', version.ref = "kotlin" }

[plugins]
feature = { id = 'com.ex.feature' }
"#,
        )
        .unwrap();

        let cat = parse_version_catalogs(root);
        assert_eq!(cat.libraries.get("a").unwrap().2.as_deref(), Some("2.1.0"));
        assert_eq!(cat.libraries.get("b").unwrap().2.as_deref(), Some("1.5"));
        assert_eq!(cat.libraries.get("c").unwrap().2.as_deref(), Some("2.0"));
        assert_eq!(cat.libraries.get("d").unwrap().2.as_deref(), Some("2.1.0"));
        assert_eq!(
            cat.plugins.get("feature").map(|s| s.as_str()),
            Some("com.ex.feature")
        );
    }

    #[test]
    fn version_catalog_versions_support_inline_and_multiline_tables() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            r#"[versions]
foo = { strictly = "1.0" }
bar = {
    prefer = "2.0"
}
baz = { require = "3.0" }

[libraries]
libfoo = { module = "com.ex:foo", version.ref = "foo" }
libbar = { module = "com.ex:bar", version.ref = "bar" }
"#,
        )
        .unwrap();

        let cat = parse_version_catalogs(root);
        assert_eq!(cat.versions.get("foo").map(String::as_str), Some("1.0"));
        assert_eq!(cat.versions.get("bar").map(String::as_str), Some("2.0"));
        assert_eq!(cat.versions.get("baz").map(String::as_str), Some("3.0"));
        assert!(!cat.versions.contains_key("strictly"));
        assert!(!cat.versions.contains_key("prefer"));
        assert_eq!(
            cat.libraries.get("libfoo").unwrap().2.as_deref(),
            Some("1.0")
        );
        assert_eq!(
            cat.libraries.get("libbar").unwrap().2.as_deref(),
            Some("2.0")
        );

        let model = cat.models.iter().find(|m| m.name == "libs").unwrap();
        let has_path = |path: &[&str]| {
            model
                .entries
                .iter()
                .any(|e| e.path == path.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(has_path(&["versions", "foo"]));
        assert!(has_path(&["versions", "bar"]));
        assert!(!has_path(&["versions", "strictly"]));
        assert!(!has_path(&["versions", "prefer"]));
    }

    #[test]
    fn tier1_export_multi_source_set_and_isapi_load() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        for p in [
            "app/src/main/kotlin",
            "app/src/main/res",
            "app/src/commonTest/kotlin",
            "core/src/main/kotlin",
            "test-utils/src/main/kotlin",
        ] {
            std::fs::create_dir_all(root.join(p)).unwrap();
        }
        std::fs::create_dir_all(root.join(".knav")).unwrap();
        let json = root.join(".knav/project.json");
        std::fs::write(
            &json,
            r#"{
  "version": 1,
  "modules": [
    {
      "path": ":app",
      "directory": "app",
      "namespace": "com.ex.app",
      "isAndroid": true,
      "sourceSets": [
        {"name":"main","kind":"main","sourceDirectories":["app/src/main/kotlin"],"resourceDirectories":["app/src/main/res"],
         "moduleDependencies":[{"module":":core","isApi":true}],"libraries":[]},
        {"name":"commonTest","kind":"test","sourceDirectories":["app/src/commonTest/kotlin"],
         "moduleDependencies":[{"module":":test-utils","isApi":false}]}
      ]
    },
    {"path":":core","directory":"core","sourceSets":[{"name":"main","kind":"main","sourceDirectories":["core/src/main/kotlin"]}]},
    {"path":":test-utils","directory":"test-utils","sourceSets":[{"name":"main","kind":"main","sourceDirectories":["test-utils/src/main/kotlin"]}]}
  ]
}"#,
        )
        .unwrap();

        let mut model = crate::json_model::load_model_json(root, &json).unwrap();
        model.finalize_graphs();
        let app = model.path_to_id[":app"];
        let core = model.path_to_id[":core"];
        let tu = model.path_to_id[":test-utils"];
        let app_mod = model.module(app).unwrap();
        assert_eq!(app_mod.source_sets.len(), 2, "main + commonTest");
        assert!(app_mod.deps.iter().any(|d| d.target == core && d.is_api));
        assert!(app_mod.deps.iter().any(|d| d.target == tu && d.is_test));
        assert!(model.is_visible(app, core));
        assert!(
            !model.is_visible(app, tu),
            "test dep must not leak into main visibility"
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
    #[test]
    fn kmp_source_sets_live_under_module_root_are_discovered() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "common/src/kotlinx/Foo.kt",
            "common/src/Dispatchers.common.kt",
            "jvm/src/kotlinx/Jvm.kt",
            "commonMain/kotlin/kotlinx/Flat.kt",
            "commonTest/src/kotlinx/CommonTest.kt",
            "androidDeviceTest/kotlin/kotlinx/DeviceTest.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let dirs_for = |kind: SourceSetKind| {
            sets.iter()
                .filter(|s| s.kind == kind)
                .flat_map(|s| s.source_dirs.iter().cloned())
                .collect::<Vec<_>>()
        };
        let main = dirs_for(SourceSetKind::Main);
        assert!(main.contains(&module.join("common/src")), "main: {main:?}");
        assert!(main.contains(&module.join("jvm/src")), "main: {main:?}");
        assert!(
            main.contains(&module.join("commonMain/kotlin")),
            "flat KMP layout: {main:?}"
        );
        let test = dirs_for(SourceSetKind::Test);
        assert!(
            test.contains(&module.join("commonTest/src")),
            "test: {test:?}"
        );
        let android_test = dirs_for(SourceSetKind::AndroidTest);
        assert!(
            android_test.contains(&module.join("androidDeviceTest/kotlin")),
            "androidTest: {android_test:?}"
        );
    }

    #[test]
    fn kmp_source_set_test_dirs_beside_src_are_discovered() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "common/src/kotlinx/Foo.kt",
            "common/test/kotlinx/FooTest.kt",
            "jvm/test/kotlinx/JvmTest.kt",
            "jvm/testFixtures/kotlinx/JvmFixture.kt",
            "native/test/kotlin/kotlinx/NativeTest.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let dirs_for = |kind: SourceSetKind| {
            sets.iter()
                .filter(|s| s.kind == kind)
                .flat_map(|s| s.source_dirs.iter().cloned())
                .collect::<Vec<_>>()
        };
        let test = dirs_for(SourceSetKind::Test);
        assert!(
            test.contains(&module.join("common/test")),
            "common/test: {test:?}"
        );
        assert!(
            test.contains(&module.join("jvm/test")),
            "jvm/test: {test:?}"
        );
        assert!(
            test.contains(&module.join("native/test")),
            "nested lang dir under a source root: {test:?}"
        );
        assert!(
            !test.contains(&module.join("native/test/kotlin")),
            "must not add both the source root and its lang child: {test:?}"
        );
        let fixtures = dirs_for(SourceSetKind::TestFixtures);
        assert!(
            fixtures.contains(&module.join("jvm/testFixtures")),
            "jvm/testFixtures: {fixtures:?}"
        );
    }

    /// #357: intermediate KMP source sets must keep their `dependsOn` parents instead of
    /// being flattened to Main/Test, so an `actual` in `jvmCommonMain` stays reachable (and
    /// nearer) from `androidMain` than the `commonMain` `expect`.
    #[test]
    fn kmp_intermediate_source_sets_preserve_depends_on_hierarchy() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "src/commonMain/kotlin/Expect.kt",
            "src/jvmCommonMain/kotlin/Actual.kt",
            "src/jvmMain/kotlin/Jvm.kt",
            "src/androidMain/kotlin/Use.kt",
            "src/nonAndroidMain/kotlin/NonAndroid.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(
                f,
                "expect class WeakReference<T : Any>(referred: T)\nactual typealias WeakReference<T> = java.lang.ref.WeakReference<T>\n",
            )
            .unwrap();
        }
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            kotlin {
                sourceSets {
                    val commonMain by getting
                    val jvmCommonMain by creating { dependsOn(commonMain) }
                    val nonAndroidMain by creating { dependsOn(commonMain) }
                    val jvmMain by getting { dependsOn(jvmCommonMain) }
                    val androidMain by getting { dependsOn(jvmCommonMain) }
                }
            }
            "#,
        )
        .unwrap();

        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let set = |name: &str| {
            sets.iter().find(|s| s.name == name).unwrap_or_else(|| {
                panic!(
                    "missing source set {name} in {:?}",
                    sets.iter().map(|s| &s.name).collect::<Vec<_>>()
                )
            })
        };
        assert_eq!(set("jvmCommonMain").depends_on, vec!["commonMain"]);
        assert!(
            set("jvmMain")
                .depends_on
                .contains(&"jvmCommonMain".to_string())
        );
        assert!(
            set("androidMain")
                .depends_on
                .contains(&"jvmCommonMain".to_string())
        );
        assert_eq!(set("nonAndroidMain").depends_on, vec!["commonMain"]);

        // Ancestor distance is what ranking needs: the intermediate actual is nearer to
        // androidMain than the commonMain expect, and platform siblings stay unrelated.
        assert_eq!(
            source_set_distance(&sets, "androidMain", "jvmCommonMain"),
            Some(1)
        );
        assert_eq!(
            source_set_distance(&sets, "androidMain", "commonMain"),
            Some(2)
        );
        assert_eq!(
            source_set_distance(&sets, "androidMain", "nonAndroidMain"),
            None
        );
        assert_eq!(
            source_set_distance(&sets, "commonMain", "androidMain"),
            None
        );
    }

    /// `applyDefaultHierarchyTemplate()` encodes Kotlin's standard KMP hierarchy; the model
    /// must keep those parent links instead of collapsing every set to `commonMain`.
    #[test]
    fn kmp_default_hierarchy_template_is_recorded() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "src/commonMain/kotlin/Common.kt",
            "src/jvmMain/kotlin/Jvm.kt",
            "src/androidMain/kotlin/Android.kt",
            "src/appleMain/kotlin/Apple.kt",
            "src/iosMain/kotlin/Ios.kt",
            "src/iosArm64Main/kotlin/IosArm64.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        std::fs::write(
            module.join("build.gradle.kts"),
            "kotlin { applyDefaultHierarchyTemplate() }",
        )
        .unwrap();

        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        assert_eq!(
            source_set_distance(&sets, "androidMain", "jvmMain"),
            Some(1)
        );
        assert_eq!(
            source_set_distance(&sets, "androidMain", "commonMain"),
            Some(2)
        );
        assert_eq!(
            source_set_distance(&sets, "iosArm64Main", "commonMain"),
            Some(3)
        );
        assert_eq!(source_set_distance(&sets, "iosMain", "appleMain"), Some(1));
    }

    /// #301: Android product flavors / build types must stay distinct source sets instead of
    /// collapsing into `Main`, while every directory is still indexed.
    #[test]
    fn android_variant_source_sets_stay_distinct() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "src/main/kotlin/Main.kt",
            "src/demo/kotlin/Demo.kt",
            "src/prod/kotlin/Prod.kt",
            "src/demoTest/kotlin/DemoTest.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let main_sets: Vec<_> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .collect();
        let names: Vec<&str> = main_sets.iter().map(|s| s.name.as_str()).collect();
        for expected in ["main", "demo", "prod"] {
            assert!(names.contains(&expected), "missing {expected} in {names:?}");
        }
        let demo = main_sets.iter().find(|s| s.name == "demo").unwrap();
        assert_eq!(demo.source_dirs, vec![module.join("src/demo/kotlin")]);
        let prod = main_sets.iter().find(|s| s.name == "prod").unwrap();
        assert_eq!(prod.source_dirs, vec![module.join("src/prod/kotlin")]);
        // Union behaviour is preserved: all four directories remain indexed.
        let all: Vec<_> = sets.iter().flat_map(|s| s.source_dirs.iter()).collect();
        for p in [
            "src/main/kotlin",
            "src/demo/kotlin",
            "src/prod/kotlin",
            "src/demoTest/kotlin",
        ] {
            assert!(all.contains(&&module.join(p)), "missing {p} in {all:?}");
        }
    }

    fn write_active_variant_project(module: &Path) {
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                flavorDimensions("tier")
                productFlavors {
                    free { dimension = "tier" }
                    paid { dimension = "tier" }
                }
                buildTypes {
                    debug { }
                    release { }
                }
            }
            "#,
        )
        .unwrap();
        for p in [
            "src/main/AndroidManifest.xml",
            "src/main/kotlin/Main.kt",
            "src/free/kotlin/Free.kt",
            "src/paid/kotlin/Paid.kt",
            "src/debug/kotlin/Debug.kt",
            "src/release/kotlin/Release.kt",
            "src/freeDebug/kotlin/FreeDebug.kt",
            "src/paidRelease/kotlin/PaidRelease.kt",
            "build/generated/ksp/freeDebug/kotlin/com/ex/A.kt",
            "build/generated/ksp/paidRelease/kotlin/com/ex/B.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let body = if p.ends_with("AndroidManifest.xml") {
                "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"/>\n"
            } else {
                "class X"
            };
            std::fs::write(f, body).unwrap();
        }
    }

    fn main_source_set_names(sets: &[SourceSet]) -> Vec<String> {
        let mut names: Vec<String> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .map(|s| s.name.clone())
            .collect();
        names.sort();
        names
    }

    /// #483: the first flavor of each dimension plus Debug is the deterministic default, and
    /// inactive sibling flavors/build types are excluded from main source sets and generated
    /// trees.
    #[test]
    fn android_active_variant_defaults_to_first_flavor_debug() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_active_variant_project(module);
        let mut is_android = false;
        let sets = discover_source_sets_with_variant(module, &mut is_android, None);
        assert!(is_android);
        assert_eq!(
            main_source_set_names(&sets),
            vec!["debug", "free", "freeDebug", "main"]
        );
        let main_generated: Vec<&PathBuf> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| s.generated_dirs.iter())
            .collect();
        let expected = module.join("build/generated/ksp/freeDebug");
        let inactive = module.join("build/generated/ksp/paidRelease");
        assert!(main_generated.contains(&&expected), "{main_generated:?}");
        assert!(!main_generated.contains(&&inactive), "{main_generated:?}");
    }

    #[test]
    fn android_active_variant_env_override_switches_flavor_and_build_type() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_active_variant_project(module);
        let mut is_android = false;
        // Same value `KNAV_ANDROID_VARIANT=paidRelease` produces.
        let env_override = android_variant_override_from(Some(" paidRelease ".to_string()));
        let sets =
            discover_source_sets_with_variant(module, &mut is_android, env_override.as_deref());
        assert_eq!(
            main_source_set_names(&sets),
            vec!["main", "paid", "paidRelease", "release"]
        );
        let main_generated: Vec<&PathBuf> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| s.generated_dirs.iter())
            .collect();
        let expected = module.join("build/generated/ksp/paidRelease");
        let inactive = module.join("build/generated/ksp/freeDebug");
        assert!(main_generated.contains(&&expected), "{main_generated:?}");
        assert!(!main_generated.contains(&&inactive), "{main_generated:?}");
    }

    fn write_prefix_flavor_project(module: &Path) {
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                flavorDimensions("tier")
                productFlavors {
                    demo {
                        dimension = "tier"
                        buildConfigField("String", "API_URL", "\"demo\"")
                    }
                    demoPro {
                        dimension = "tier"
                        buildConfigField("Boolean", "API_URL", "true")
                    }
                }
                buildTypes {
                    debug { }
                    release { }
                }
            }
            "#,
        )
        .unwrap();
        for p in [
            "src/main/AndroidManifest.xml",
            "src/demo/kotlin/Demo.kt",
            "src/demoPro/kotlin/DemoPro.kt",
            "src/demoProDebug/kotlin/DemoProDebug.kt",
            "src/debug/kotlin/Debug.kt",
            "build/generated/ksp/demo/kotlin/com/ex/A.kt",
            "build/generated/ksp/demoProDebug/kotlin/com/ex/B.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            let body = if p.ends_with("AndroidManifest.xml") {
                "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"/>\n"
            } else {
                "class X"
            };
            std::fs::write(f, body).unwrap();
        }
    }

    /// #536: a flavor whose name is a prefix of a sibling must not be selected.
    #[test]
    fn android_variant_flavor_selection_uses_longest_exact_match() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_prefix_flavor_project(module);
        let raw = std::fs::read_to_string(module.join("build.gradle.kts")).unwrap();
        let model = AndroidVariantModel::parse(&strip_comments(&raw));
        let active = model.resolve(Some("demoProDebug"));
        assert_eq!(active.flavors, vec!["demoPro".to_string()]);
        assert_eq!(active.build_type, "debug");
        assert_eq!(active.name, "demoProDebug");
    }

    /// #537: an inactive prefix flavor must not keep its source set or generated tree.
    #[test]
    fn android_variant_prefix_flavor_source_sets_are_inactive() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_prefix_flavor_project(module);
        let mut is_android = false;
        let sets =
            discover_source_sets_with_variant(module, &mut is_android, Some("demoProDebug"));
        assert!(is_android);
        let names = main_source_set_names(&sets);
        assert!(names.contains(&"demoPro".to_string()), "{names:?}");
        assert!(names.contains(&"demoProDebug".to_string()), "{names:?}");
        assert!(!names.contains(&"demo".to_string()), "{names:?}");
        let main_generated: Vec<&PathBuf> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| s.generated_dirs.iter())
            .collect();
        let expected = module.join("build/generated/ksp/demoProDebug");
        let inactive = module.join("build/generated/ksp/demo");
        assert!(main_generated.contains(&&expected), "{main_generated:?}");
        assert!(!main_generated.contains(&&inactive), "{main_generated:?}");
    }

    /// #536: declarations from the exactly-named active flavor outrank a prefix sibling.
    #[test]
    fn build_config_field_exact_flavor_beats_prefix_sibling() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_prefix_flavor_project(module);
        let artifacts =
            parse_generated_artifacts_in_with_variant(module, module, Some("demoProDebug"));
        let api_url = artifacts
            .build_config_fields
            .iter()
            .find(|f| f.name == "API_URL")
            .expect("API_URL is declared by both flavors");
        assert_eq!(
            crate::normalize_build_config_type(api_url.ty.as_deref()),
            "Boolean"
        );
    }

    /// Exact matching still composes flavors across every declared dimension.
    #[test]
    fn android_variant_multi_dimension_combination_resolves_exactly() {
        let model = AndroidVariantModel::parse(
            r#"
            android {
                flavorDimensions("market", "device")
                productFlavors {
                    free { dimension = "market" }
                    paid { dimension = "market" }
                    phone { dimension = "device" }
                    tablet { dimension = "device" }
                }
                buildTypes {
                    debug { }
                    release { }
                }
            }
            "#,
        );
        let active = model.resolve(Some("paidTabletRelease"));
        assert_eq!(
            active.flavors,
            vec!["paid".to_string(), "tablet".to_string()]
        );
        assert_eq!(active.build_type, "release");
        assert_eq!(normalize_variant_name(&active.name), "paidtabletrelease");
    }

    /// #483: AGP source-set hierarchy edges for the active variant.
    #[test]
    fn android_active_variant_wires_source_set_hierarchy() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        write_active_variant_project(module);
        let mut is_android = false;
        let sets = discover_source_sets_with_variant(module, &mut is_android, None);
        assert_eq!(source_set_distance(&sets, "freeDebug", "main"), Some(2));
        assert_eq!(source_set_distance(&sets, "freeDebug", "free"), Some(1));
        assert_eq!(source_set_distance(&sets, "freeDebug", "debug"), Some(1));
        assert_eq!(source_set_distance(&sets, "free", "main"), Some(1));
        assert_eq!(source_set_distance(&sets, "debug", "main"), Some(1));
        assert_eq!(source_set_distance(&sets, "freeDebug", "paid"), None);
    }

    /// #483: every known AGP/KSP/SQLDelight generated-source marker becomes a source root.
    #[test]
    fn generated_source_root_expands_android_codegen_markers() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "build/generated/data_binding_base_class_source_out/debug/out/com/ex/A.java",
            "build/generated/navigationArgs/debug/com/ex/B.kt",
            "build/generated/source/proto/debug/java/com/ex/C.java",
            "build/generated/aidl_source_output_dir/debug/out/com/ex/D.java",
            "build/generated/ksp/debug/kotlin/com/ex/E.kt",
            "build/generated/sqldelight/code/Database/debug/com/ex/F.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let generated: Vec<&PathBuf> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| s.generated_dirs.iter())
            .collect();
        for p in [
            "build/generated/data_binding_base_class_source_out/debug",
            "build/generated/navigationArgs/debug",
            "build/generated/source/proto/debug",
            "build/generated/aidl_source_output_dir/debug",
            "build/generated/ksp/debug",
            "build/generated/sqldelight/code/Database/debug",
        ] {
            assert!(
                generated.contains(&&module.join(p)),
                "missing {p} in {generated:?}"
            );
        }
    }

    /// #483: the generated-tree walk is no longer truncated at depth 10.
    #[test]
    fn deep_generated_tree_below_old_depth_limit_is_indexed() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        let deep = (1..=11)
            .map(|i| format!("deep{i}"))
            .collect::<Vec<_>>()
            .join("/");
        let root = format!("build/generated/{deep}/kotlin");
        let f = module.join(&root).join("com/ex/Deep.kt");
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(f, "class X").unwrap();
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let generated: Vec<&PathBuf> = sets.iter().flat_map(|s| s.generated_dirs.iter()).collect();
        assert!(
            generated.contains(&&module.join(&root)),
            "missing {root} in {generated:?}"
        );
    }

    /// #483: `variant > flavor > buildType > defaultConfig` for generated BuildConfig fields.
    #[test]
    fn build_config_field_variant_precedence_beats_flavor_build_type_and_default() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                flavorDimensions("tier")
                defaultConfig {
                    buildConfigField("String", "API_URL", "\"default\"")
                    buildConfigField("String", "RELEASE_OR_DEFAULT", "\"default\"")
                    buildConfigField("String", "DEBUG_OR_DEFAULT", "\"default\"")
                    resValue("string", "app_name", "Default")
                }
                buildTypes {
                    debug {
                        buildConfigField("Int", "API_URL", "1")
                        buildConfigField("Int", "DEBUG_OR_DEFAULT", "1")
                        buildConfigField("String", "DEBUG_ONLY", "\"d\"")
                    }
                    release {
                        buildConfigField("Int", "RELEASE_OR_DEFAULT", "1")
                        buildConfigField("String", "RELEASE_ONLY", "\"r\"")
                        resValue("string", "release_only", "r")
                    }
                }
                productFlavors {
                    free {
                        dimension = "tier"
                        buildConfigField("Boolean", "API_URL", "true")
                        buildConfigField("String", "FREE_ONLY", "\"f\"")
                        resValue("string", "free_only", "f")
                    }
                    paid {
                        dimension = "tier"
                        buildConfigField("Boolean", "API_URL", "true")
                        buildConfigField("String", "PAID_ONLY", "\"p\"")
                    }
                }
                sourceSets {
                    freeDebug {
                        buildConfigField("Long", "API_URL", "1L")
                        buildConfigField("String", "VARIANT_ONLY", "\"v\"")
                    }
                }
            }
            "#,
        )
        .unwrap();

        let default = parse_generated_artifacts_in_with_variant(module, module, None);
        let field = |name: &str| {
            default
                .build_config_fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| crate::normalize_build_config_type(f.ty.as_deref()))
        };
        assert_eq!(field("API_URL"), Some("Long".to_string()));
        assert_eq!(field("DEBUG_OR_DEFAULT"), Some("Int".to_string()));
        assert_eq!(field("RELEASE_OR_DEFAULT"), Some("String".to_string()));
        for present in ["DEBUG_ONLY", "FREE_ONLY", "VARIANT_ONLY"] {
            assert!(field(present).is_some(), "missing {present}");
        }
        for absent in ["RELEASE_ONLY", "PAID_ONLY"] {
            assert!(
                field(absent).is_none(),
                "inactive {absent} must not be emitted"
            );
        }
        assert!(default.res_values.iter().any(|r| r.name == "free_only"));
        assert!(!default.res_values.iter().any(|r| r.name == "release_only"));

        let overridden =
            parse_generated_artifacts_in_with_variant(module, module, Some("paidRelease"));
        let field = |name: &str| {
            overridden
                .build_config_fields
                .iter()
                .find(|f| f.name == name)
                .map(|f| crate::normalize_build_config_type(f.ty.as_deref()))
        };
        // Flavor outranks build type, and the variant block is inactive.
        assert_eq!(field("API_URL"), Some("Boolean".to_string()));
        assert_eq!(field("RELEASE_OR_DEFAULT"), Some("Int".to_string()));
        for present in ["PAID_ONLY", "RELEASE_ONLY"] {
            assert!(field(present).is_some(), "missing {present}");
        }
        for absent in ["FREE_ONLY", "DEBUG_ONLY", "VARIANT_ONLY"] {
            assert!(
                field(absent).is_none(),
                "inactive {absent} must not be emitted"
            );
        }
    }

    #[test]
    fn manifest_only_source_sets_are_discovered() {
        // #431: a variant can own AndroidManifest.xml without any res/ or source dir.
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for variant in ["main", "debug"] {
            let dir = module.join("src").join(variant);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("AndroidManifest.xml"),
                "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\"/>\n",
            )
            .unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        assert!(is_android);
        for variant in ["main", "debug"] {
            let set = sets
                .iter()
                .find(|s| s.name == variant)
                .unwrap_or_else(|| panic!("missing {variant} source set: {sets:?}"));
            assert_eq!(
                set.manifest,
                Some(module.join(format!("src/{variant}/AndroidManifest.xml")))
            );
            assert!(set.resource_dirs.is_empty());
        }
    }

    #[test]
    fn kotlin_source_sets_src_dir_declarations_are_indexed() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in ["shared/main/kotlin", "shared/test/kotlin"] {
            std::fs::create_dir_all(module.join(p)).unwrap();
        }
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            kotlin {
                sourceSets {
                    commonMain { kotlin.srcDir("shared/main/kotlin") }
                    commonTest { kotlin.srcDirs("shared/test/kotlin") }
                }
            }
            "#,
        )
        .unwrap();
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let main: Vec<_> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| &s.source_dirs)
            .collect();
        let test: Vec<_> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Test)
            .flat_map(|s| &s.source_dirs)
            .collect();
        assert!(
            main.contains(&&module.join("shared/main/kotlin")),
            "main: {main:?}"
        );
        assert!(
            test.contains(&&module.join("shared/test/kotlin")),
            "test: {test:?}"
        );
    }

    /// #303: `srcDirs(...)` must contribute every argument, and the source-set name must
    /// come from the receiver chain even inside an unnamed `if { ... }` block.
    #[test]
    fn src_dirs_keep_all_arguments_and_use_receiver_chain() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "extraTest/a",
            "extraTest/b",
            "extraTest/kotlin",
            "extraTest2/c",
        ] {
            std::fs::create_dir_all(module.join(p)).unwrap();
        }
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                sourceSets["androidTest"].java.srcDirs(
                    "extraTest/a",
                    "extraTest/b"
                )
            }
            if (androidBuild) {
                sourceSets.getByName("androidTest").kotlin.srcDir("extraTest2/c")
            }
            kotlin {
                sourceSets {
                    commonMain { kotlin.srcDir("extraTest/kotlin") }
                }
            }
            "#,
        )
        .unwrap();
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let android_test: Vec<_> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::AndroidTest)
            .flat_map(|s| s.source_dirs.iter().cloned())
            .collect();
        for p in ["extraTest/a", "extraTest/b", "extraTest2/c"] {
            assert!(
                android_test.contains(&module.join(p)),
                "missing {p} in androidTest: {android_test:?}"
            );
        }
        let main: Vec<_> = sets
            .iter()
            .filter(|s| s.kind == SourceSetKind::Main)
            .flat_map(|s| s.source_dirs.iter().cloned())
            .collect();
        assert!(
            main.contains(&module.join("extraTest/kotlin")),
            "main: {main:?}"
        );
    }

    /// #302: BOM-managed / workspace-published dependencies are written without a version
    /// and must still be captured so the cache resolver can pick the newest cached version.
    #[test]
    fn versionless_maven_coordinates_are_captured() {
        let text = r#"
            dependencies {
                implementation("dev.zacsweers.metro:metrox-viewmodel-compose")
                api("io.coil-kt.coil3:coil-compose")
                jacocoAggregation("dev.detekt:detekt-gradle-plugin")
                implementation("androidx.core:core-ktx:1.12.0")
                implementation("com.ex:with-classifier:1.0:debug")
            }
        "#;
        let coords: Vec<(String, String, Option<String>)> = regex_dep_maven()
            .captures_iter(text)
            .map(|c| {
                (
                    c[1].to_string(),
                    c[2].to_string(),
                    c.get(3).map(|m| m.as_str().to_string()),
                )
            })
            .collect();
        for (g, a) in [
            ("dev.zacsweers.metro", "metrox-viewmodel-compose"),
            ("io.coil-kt.coil3", "coil-compose"),
            ("dev.detekt", "detekt-gradle-plugin"),
        ] {
            assert!(
                coords.contains(&(g.to_string(), a.to_string(), None)),
                "missing versionless {g}:{a} in {coords:?}"
            );
        }
        assert!(
            coords.contains(&(
                "androidx.core".to_string(),
                "core-ktx".to_string(),
                Some("1.12.0".to_string())
            )),
            "versioned coordinate must keep its version: {coords:?}"
        );
    }

    #[test]
    fn generated_non_language_dirs_kapt_hilt_buildconfig_are_indexed() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        for p in [
            "build/generated/source/kapt/debug/com/ex/KaptGen.java",
            "build/generated/source/kapt/debugUnitTest/com/ex/KaptTest.java",
            "build/generated/hilt/component_sources/debug/com/ex/HiltGen.java",
            "build/generated/source/buildConfig/debug/com/ex/BuildConfig.java",
            "build/generated/source/viewBinding/debug/com/ex/MainBinding.java",
            "build/generated/ksp/debug/kotlin/com/ex/KspGen.kt",
        ] {
            let f = module.join(p);
            std::fs::create_dir_all(f.parent().unwrap()).unwrap();
            std::fs::write(f, "class X").unwrap();
        }
        let mut is_android = false;
        let sets = discover_source_sets(module, &mut is_android);
        let gen_for = |kind: SourceSetKind| {
            sets.iter()
                .filter(|s| s.kind == kind)
                .flat_map(|s| s.generated_dirs.iter().cloned())
                .collect::<Vec<_>>()
        };
        let main = gen_for(SourceSetKind::Main);
        for p in [
            "build/generated/source/kapt/debug",
            "build/generated/hilt/component_sources/debug",
            "build/generated/source/buildConfig/debug",
            "build/generated/source/viewBinding/debug",
            "build/generated/ksp/debug",
        ] {
            assert!(main.contains(&module.join(p)), "missing {p} in {main:?}");
        }
        let test = gen_for(SourceSetKind::Test);
        assert!(
            test.contains(&module.join("build/generated/source/kapt/debugUnitTest")),
            "test generated: {test:?}"
        );
    }

    #[test]
    fn groovy_dsl_space_form_generated_artifacts_are_parsed() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle"),
            r#"
            android {
                buildTypes {
                    debug {
                        buildConfigField "boolean", "IS_PERFORMANCE_TEST", "true"
                        buildConfigField "long", "BUILD_DATE_MILLIS", "${System.currentTimeMillis()}"
                        resValue "string", "app_name", "My App"
                        viewBinding true
                    }
                }
            }
            "#,
        )
        .unwrap();
        let (res_values, fields, view_binding) = parse_generated_artifacts(module);
        assert_eq!(
            fields,
            vec![
                "BUILD_DATE_MILLIS".to_string(),
                "IS_PERFORMANCE_TEST".to_string()
            ]
        );
        assert!(
            res_values
                .iter()
                .any(|r| r.kind == "string" && r.name == "app_name")
        );
        assert!(
            view_binding,
            "Groovy `viewBinding true` must enable binding"
        );

        // Parenthesized Kotlin DSL keeps working, and `viewBinding = false` stays false.
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"android { buildConfigField("String", "KOTLIN_FIELD", ""); resValue("string", "k_name", "K"); viewBinding = false }"#,
        )
        .unwrap();
        let (res_values, fields, view_binding) = parse_generated_artifacts(module);
        assert_eq!(fields, vec!["KOTLIN_FIELD".to_string()]);
        assert!(res_values.iter().any(|r| r.name == "k_name"));
        assert!(!view_binding);
    }

    /// #461: `dataBinding = true` enables binding synthesis just like `viewBinding`.
    #[test]
    fn data_binding_enables_binding_synthesis() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"android { buildFeatures { dataBinding = true } }"#,
        )
        .unwrap();
        let (_, _, view_binding) = parse_generated_artifacts(module);
        assert!(view_binding, "dataBinding must enable binding synthesis");

        std::fs::write(
            module.join("build.gradle.kts"),
            r#"android { buildFeatures { dataBinding = false } }"#,
        )
        .unwrap();
        let (_, _, view_binding) = parse_generated_artifacts(module);
        assert!(
            !view_binding,
            "dataBinding = false must not enable synthesis"
        );
    }

    /// #538: `viewBinding` is variant-scoped: the active build type's value wins, in both
    /// the Groovy (`viewBinding true`) and Kotlin (`viewBinding = true`) spellings.
    #[test]
    fn view_binding_follows_active_build_type() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                buildTypes {
                    debug   { buildFeatures { viewBinding true } }
                    release { buildFeatures { viewBinding = false } }
                }
            }
            "#,
        )
        .unwrap();
        let release = parse_generated_artifacts_in_with_variant(module, module, Some("release"));
        assert!(
            !release.view_binding,
            "release explicitly disables viewBinding"
        );
        let debug = parse_generated_artifacts_in_with_variant(module, module, Some("debug"));
        assert!(debug.view_binding, "debug enables viewBinding");
    }

    /// #538: `dataBinding = true` in an inactive flavor must not enable binding synthesis.
    #[test]
    fn inactive_flavor_data_binding_does_not_enable_binding() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                flavorDimensions("tier")
                productFlavors {
                    free {
                        dimension = "tier"
                        buildFeatures { dataBinding = true }
                    }
                    paid {
                        dimension = "tier"
                        buildFeatures { dataBinding = false }
                    }
                }
                buildTypes {
                    debug { }
                    release { }
                }
            }
            "#,
        )
        .unwrap();
        let paid = parse_generated_artifacts_in_with_variant(module, module, Some("paidDebug"));
        assert!(!paid.view_binding, "inactive free flavor must not enable");
        let free = parse_generated_artifacts_in_with_variant(module, module, Some("freeDebug"));
        assert!(free.view_binding, "active free flavor enables dataBinding");
    }

    /// #538: with no scoped binding declaration, the textual enable is still honored.
    #[test]
    fn unscoped_view_binding_keeps_textual_enable() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                buildFeatures { viewBinding = true }
                buildTypes {
                    debug { }
                    release { }
                }
            }
            "#,
        )
        .unwrap();
        let release = parse_generated_artifacts_in_with_variant(module, module, Some("release"));
        assert!(
            release.view_binding,
            "an unscoped enable applies to every variant"
        );
    }

    /// #154: AGP map-put, named-argument and typed positional field declarations.
    #[test]
    fn build_config_map_put_named_args_and_types_are_parsed() {
        let tmp = tempdir().unwrap();
        let module = tmp.path();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            android {
                buildTypes {
                    debug {
                        buildConfigField("Int", "METADATA_VERSION", "1")
                        buildConfigField(name = "PII_SAFE_PLUGIN_ID", value = "\"com.ex\"")
                        buildConfigField(type = "boolean", name = "NAMED_TYPED", value = "true")
                        resValue(type = "string", name = "named_res", value = "R")
                        it.buildConfigFields!!.put("BACKEND_URL", backendUrl.map { value -> "\"$value\"" })
                        buildConfigFields["MAP_INDEXED"] = "\"indexed\""
                    }
                }
            }
            "#,
        )
        .unwrap();
        let artifacts = parse_generated_artifacts_in(module, module);
        let fields: Vec<(String, String)> = artifacts
            .build_config_fields
            .iter()
            .map(|f| {
                (
                    f.name.clone(),
                    crate::normalize_build_config_type(f.ty.as_deref()),
                )
            })
            .collect();
        assert_eq!(
            fields,
            vec![
                ("BACKEND_URL".to_string(), "String".to_string()),
                ("MAP_INDEXED".to_string(), "String".to_string()),
                ("METADATA_VERSION".to_string(), "Int".to_string()),
                ("NAMED_TYPED".to_string(), "Boolean".to_string()),
                ("PII_SAFE_PLUGIN_ID".to_string(), "String".to_string()),
            ]
        );
        assert!(
            artifacts
                .res_values
                .iter()
                .any(|r| r.kind == "string" && r.name == "named_res")
        );
    }

    /// #200: `apply from:` scripts (and scripts they apply) contribute build features and fields.
    #[test]
    fn applied_gradle_scripts_contribute_generated_artifacts() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let module = root.join("feature");
        std::fs::create_dir_all(module.join("src/main")).unwrap();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/android-library.gradle"),
            r#"
            apply from: "$rootProject.projectDir/gradle/common.gradle"
            android {
                buildFeatures { viewBinding = true }
                buildConfigField "String", "FROM_SCRIPT", "\"x\""
                resValue "string", "script_app_name", "App"
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join("gradle/common.gradle"),
            r#"android { buildConfigField "Boolean", "FROM_NESTED_SCRIPT", "true" }"#,
        )
        .unwrap();
        std::fs::write(
            module.join("build.gradle"),
            r#"apply from: "$rootProject.projectDir/gradle/android-library.gradle""#,
        )
        .unwrap();

        let artifacts = parse_generated_artifacts_in(root, &module);
        assert!(artifacts.view_binding, "viewBinding from applied script");
        let names: Vec<&str> = artifacts
            .build_config_fields
            .iter()
            .map(|f| f.name.as_str())
            .collect();
        assert!(names.contains(&"FROM_SCRIPT"), "{names:?}");
        assert!(names.contains(&"FROM_NESTED_SCRIPT"), "{names:?}");
        assert!(
            artifacts
                .res_values
                .iter()
                .any(|r| r.name == "script_app_name")
        );
    }

    /// #200: a convention plugin that enables `viewBinding` is applied to the module.
    #[test]
    fn convention_plugin_build_features_apply_to_modules() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\", \":lib\")\n",
        )
        .unwrap();
        let cb = root.join("build-logic/convention");
        std::fs::create_dir_all(cb.join("src/main/kotlin/com/ex")).unwrap();
        std::fs::write(
            cb.join("build.gradle.kts"),
            r#"gradlePlugin { plugins { create("androidLibrary") { id = "com.ex.android.library"; implementationClass = "AndroidLibraryConventionPlugin" } } }"#,
        )
        .unwrap();
        std::fs::write(
            cb.join("src/main/kotlin/com/ex/AndroidLibraryConventionPlugin.kt"),
            r#"
            import org.gradle.api.Plugin
            import org.gradle.api.Project
            class AndroidLibraryConventionPlugin : Plugin<Project> {
                override fun apply(target: Project) {
                    with(target) {
                        android { buildFeatures { viewBinding = true } }
                    }
                }
            }
            "#,
        )
        .unwrap();
        for (name, plugins) in [
            ("app", r#"plugins { id("com.ex.android.library") }"#),
            ("lib", r#"plugins { id("com.android.library") }"#),
        ] {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("src/main/kotlin")).unwrap();
            std::fs::write(
                dir.join("build.gradle.kts"),
                format!("{plugins}\nandroid {{ namespace = \"com.ex.{name}\" }}\n"),
            )
            .unwrap();
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let lib = model.path_to_id[":lib"];
        assert!(
            model.module(app).unwrap().view_binding,
            "viewBinding from convention plugin must apply"
        );
        assert!(
            !model.module(lib).unwrap().view_binding,
            "module not applying the plugin must stay false"
        );
    }

    #[test]
    fn kmp_module_without_top_level_src_is_discovered() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            "rootProject.name = \"probe\"\n",
        )
        .unwrap();
        let module = root.join("kmp-only");
        std::fs::create_dir_all(module.join("commonMain/src/kotlinx")).unwrap();
        std::fs::write(module.join("commonMain/src/kotlinx/Foo.kt"), "class Foo").unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            "plugins { kotlin(\"multiplatform\") }",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let id = *model
            .path_to_id
            .get(":kmp-only")
            .expect("KMP module without a top-level src/ must be discovered");
        let dirs: Vec<_> = model
            .module(id)
            .unwrap()
            .source_sets
            .iter()
            .flat_map(|s| &s.source_dirs)
            .collect();
        let expected = std::fs::canonicalize(module.join("commonMain/src")).unwrap();
        assert!(dirs.contains(&&expected), "source dirs: {dirs:?}");
    }

    #[test]
    fn custom_settings_project_dsl_uses_flat_gradle_paths() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            include(":plain")
            projects {
                ktor-server {
                    +"server-core"
                    +"server-jetty" including {
                        +"server-jetty-test-http2"
                    }
                    nested("plugins") {
                        +"server-auth"
                    }
                }
            }
            "#,
        )
        .unwrap();
        // KMP layout (`<module>/<sourceSet>/src`), no top-level `src/`.
        for p in [
            "plain",
            "ktor-server/server-core",
            "ktor-server/server-jetty",
            "ktor-server/server-jetty/server-jetty-test-http2",
            "ktor-server/plugins/server-auth",
            // Decoy: same basename as `server-core`, so only the nested DSL prefix can
            // pick the right directory.
            "other/server-core",
        ] {
            let d = root.join(p);
            std::fs::create_dir_all(d.join("common/src/kotlin")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), "").unwrap();
            std::fs::write(d.join("common/src/kotlin/Foo.kt"), "class Foo").unwrap();
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let dir_of = |p: &str| {
            model
                .path_to_id
                .get(p)
                .map(|id| model.module(*id).unwrap().dir.clone())
        };
        let canon = |p: &str| std::fs::canonicalize(root.join(p)).unwrap();

        assert_eq!(dir_of(":plain"), Some(canon("plain")));
        assert_eq!(
            dir_of(":server-core"),
            Some(canon("ktor-server/server-core")),
            "custom DSL project must use the flat Gradle path"
        );
        assert_eq!(
            dir_of(":server-jetty-test-http2"),
            Some(canon("ktor-server/server-jetty/server-jetty-test-http2")),
            "`including {{ ... }}` nests only the directory"
        );
        assert_eq!(
            dir_of(":server-auth"),
            Some(canon("ktor-server/plugins/server-auth")),
            "`nested(\"prefix\")` nests only the directory"
        );
        assert!(
            !model.path_to_id.contains_key(":ktor-server:server-core"),
            "directory-derived path must not shadow the Gradle path"
        );
    }

    #[test]
    fn custom_settings_project_dsl_respects_project_dir_override() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            projects {
                server {
                    +"server-core"
                }
            }
            project(":server-core").projectDir = file("ktor-server/server-core")
            "#,
        )
        .unwrap();
        for p in ["ktor-server/server-core", "other/server-core"] {
            let d = root.join(p);
            std::fs::create_dir_all(d.join("common/src/kotlin")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), "").unwrap();
            std::fs::write(d.join("common/src/kotlin/Foo.kt"), "class Foo").unwrap();
        }

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let id = *model
            .path_to_id
            .get(":server-core")
            .expect("custom DSL project must be discovered");
        assert_eq!(
            model.module(id).unwrap().dir,
            std::fs::canonicalize(root.join("ktor-server/server-core")).unwrap(),
            "explicit projectDir must win over the nested DSL prefix and basename fallback"
        );
    }

    #[test]
    fn interpolated_includes_keep_flat_gradle_paths_and_resolve_project_deps() {
        // DuckDuckGo shape: the included name comes from a directory loop, so the declared
        // Gradle path is the flat basename (`:alpha`) while the directory is nested.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle"),
            r#"
            rootProject.name = "demo"
            include ":app"
            file("features").eachDir { child ->
                include ":${child.name}"
                project(":${child.name}").projectDir = new File("features/${child.name}")
            }
            "#,
        )
        .unwrap();
        for p in ["app", "features/alpha", "features/beta"] {
            let d = root.join(p);
            std::fs::create_dir_all(d.join("src/main/kotlin")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), "").unwrap();
        }
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "dependencies { implementation(project(\":alpha\")) }\n",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let alpha = *model.path_to_id.get(":alpha").unwrap_or_else(|| {
            panic!(
                "interpolated include must keep the declared flat path, got {:?}",
                model.path_to_id.keys().collect::<Vec<_>>()
            )
        });
        assert!(
            !model.path_to_id.contains_key(":features:alpha"),
            "directory-derived path must not shadow the declared Gradle path"
        );
        assert_eq!(
            model.module(alpha).unwrap().dir,
            std::fs::canonicalize(root.join("features/alpha")).unwrap()
        );
        let app = model.path_to_id[":app"];
        assert!(
            model
                .module(app)
                .unwrap()
                .deps
                .iter()
                .any(|d| d.target == alpha),
            "project(\":alpha\") dependency must resolve: {:?}",
            model.module(app).unwrap().deps
        );
    }

    #[test]
    fn interpolated_includes_keep_the_static_prefix() {
        // Metro shape: `include(":compiler-compat:${it.name}")` while build scripts address
        // `project(":compiler-compat:k2420")`.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            include(":app", ":compiler-compat:latest")
            rootProject.projectDir.resolve("compiler-compat").listFiles()!!.forEach {
                if (it.isDirectory) { include(":compiler-compat:${it.name}") }
            }
            "#,
        )
        .unwrap();
        for p in ["app", "compiler-compat/latest", "compiler-compat/k2420"] {
            let d = root.join(p);
            std::fs::create_dir_all(d.join("src/main/kotlin")).unwrap();
            std::fs::write(d.join("build.gradle.kts"), "").unwrap();
        }
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "dependencies { implementation(project(\":compiler-compat:k2420\")) }\n",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let k2420 = *model
            .path_to_id
            .get(":compiler-compat:k2420")
            .unwrap_or_else(|| {
                panic!(
                    "static include prefix must be preserved, got {:?}",
                    model.path_to_id.keys().collect::<Vec<_>>()
                )
            });
        assert!(!model.path_to_id.contains_key(":k2420"));
        let app = model.path_to_id[":app"];
        assert!(
            model
                .module(app)
                .unwrap()
                .deps
                .iter()
                .any(|d| d.target == k2420),
            "prefixed project dependency must resolve: {:?}",
            model.module(app).unwrap().deps
        );
    }

    #[test]
    fn nested_build_directories_are_not_phantom_modules() {
        // Metro shape: `samples/` is its own build with its own settings file.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let samples = root.join("samples");
        std::fs::create_dir_all(&samples).unwrap();
        std::fs::write(
            samples.join("settings.gradle.kts"),
            r#"include(":screen-home")"#,
        )
        .unwrap();
        std::fs::create_dir_all(samples.join("screen-home/src/main/kotlin")).unwrap();
        std::fs::write(samples.join("screen-home/build.gradle.kts"), "").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        assert!(
            model
                .path_to_id
                .keys()
                .all(|p| !p.ends_with(":screen-home") && p != ":screen-home"),
            "nested build leaked phantom modules: {:?}",
            model.path_to_id.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn include_build_dependency_substitution_becomes_a_project_dependency() {
        // Thunderbird shape: a Maven coordinate is substituted with an included build project.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            include(":app")
            includeBuild("components") {
                dependencySubstitution {
                    substitute(module("net.thunderbird.components.ui.bolt:bolt"))
                        .using(project(":ui:bolt"))
                }
            }
            "#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("components")).unwrap();
        std::fs::write(
            root.join("components/settings.gradle.kts"),
            r#"include(":ui:bolt")"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"dependencies { implementation("net.thunderbird.components.ui.bolt:bolt") }"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("components/ui/bolt/src/main/kotlin")).unwrap();
        std::fs::write(root.join("components/ui/bolt/build.gradle.kts"), "").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let bolt = *model
            .path_to_id
            .get(":components:ui:bolt")
            .unwrap_or_else(|| {
                panic!(
                    "included build project must be modelled, got {:?}",
                    model.path_to_id.keys().collect::<Vec<_>>()
                )
            });
        let app = model.path_to_id[":app"];
        assert!(
            model
                .module(app)
                .unwrap()
                .deps
                .iter()
                .any(|d| d.target == bolt),
            "substituted coordinate must become a project dependency: {:?}",
            model.module(app).unwrap().deps
        );
    }

    #[test]
    fn root_project_is_modelled_without_a_root_src_directory() {
        // OkHttp shape: the root has no `src/`, but root scripts and the catalog belong to `:`.
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let root_id = *model
            .path_to_id
            .get(":")
            .expect("root project must always exist");
        assert_eq!(model.module(root_id).unwrap().gradle_path, ":");
        assert_eq!(
            model.module(root_id).unwrap().dir,
            std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf())
        );
    }

    #[test]
    fn precompiled_script_convention_plugin_deps_are_applied() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":core:nav")"#,
        )
        .unwrap();
        for p in ["app", "core/nav"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }
        let cb = root.join("build-logic/convention/src/main/kotlin/com/ex");
        std::fs::create_dir_all(&cb).unwrap();
        std::fs::write(
            cb.join("feature.gradle.kts"),
            "package com.ex\ndependencies { \"api\"(project(\":core:nav\")) }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"plugins { id("com.ex.feature") }"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let nav = model.path_to_id[":core:nav"];
        let deps = &model.module(app).unwrap().deps;
        assert!(
            deps.iter().any(|d| d.target == nav && d.is_api),
            "precompiled script convention plugin deps must be applied: {deps:?}"
        );
    }

    #[test]
    fn convention_plugin_catalog_id_expressions_inject_deps() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":declarer", ":core:ui", ":core:design-system")"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            r#"[plugins]
feature-impl = { id = "com.ex.feature.impl" }
feature-api = { id = "com.ex.feature.api" }
"#,
        )
        .unwrap();
        for p in ["app", "declarer", "core/ui", "core/design-system"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }
        let cb = root.join("build-logic/convention");
        std::fs::create_dir_all(cb.join("src/main/kotlin")).unwrap();
        std::fs::write(
            cb.join("build.gradle.kts"),
            r#"
            gradlePlugin { plugins {
                register("featureImpl") {
                    id = libs.plugins.feature.impl.get().pluginId
                    implementationClass = "FeatureImplConventionPlugin"
                }
                register("featureApi") {
                    id = libs.plugins.feature.api.asProvider().get().pluginId
                    implementationClass = "FeatureApiConventionPlugin"
                }
            } }
            "#,
        )
        .unwrap();
        std::fs::write(
            cb.join("src/main/kotlin/FeatureImplConventionPlugin.kt"),
            r#"
            import org.gradle.api.Plugin
            import org.gradle.api.Project
            class FeatureImplConventionPlugin : Plugin<Project> {
                override fun apply(target: Project) {
                    with(target) { dependencies { implementation(project(":core:ui")) } }
                }
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            cb.join("src/main/kotlin/FeatureApiConventionPlugin.kt"),
            r#"
            import org.gradle.api.Plugin
            import org.gradle.api.Project
            class FeatureApiConventionPlugin : Plugin<Project> {
                override fun apply(target: Project) {
                    with(target) { dependencies { "api"(project(":core:design-system")) } }
                }
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"
            plugins {
                alias(libs.plugins.feature.impl)
                alias(libs.plugins.feature.api)
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join("declarer/build.gradle.kts"),
            r#"
            plugins {
                alias(libs.plugins.feature.impl) apply false
                id("com.ex.feature.api") apply false
            }
            "#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let ui = model.path_to_id[":core:ui"];
        let ds = model.path_to_id[":core:design-system"];
        let deps = &model.module(app).unwrap().deps;
        assert!(
            deps.iter().any(|d| d.target == ui && !d.is_api),
            "catalog-expression convention plugin implementation dep: {deps:?}"
        );
        assert!(
            deps.iter().any(|d| d.target == ds && d.is_api),
            "asProvider() catalog-expression convention plugin api dep: {deps:?}"
        );

        let declarer = model.path_to_id[":declarer"];
        let declarer_deps = &model.module(declarer).unwrap().deps;
        assert!(
            declarer_deps
                .iter()
                .all(|d| d.target != ui && d.target != ds),
            "`apply false` must not inject convention plugin deps: {declarer_deps:?}"
        );
    }

    #[test]
    fn convention_plugins_from_include_build_roots_inject_deps() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"
            pluginManagement { includeBuild("build-plugin") }
            include(":app", ":library:pii-safe:annotations")
            "#,
        )
        .unwrap();
        for p in ["app", "library/pii-safe/annotations"] {
            std::fs::create_dir_all(root.join(p).join("src/main/kotlin")).unwrap();
            std::fs::write(root.join(p).join("build.gradle.kts"), "").unwrap();
        }
        let plugin = root.join("build-plugin/plugin");
        std::fs::create_dir_all(
            plugin.join("src/main/kotlin/net/thunderbird/gradle/plugin/piisafe"),
        )
        .unwrap();
        std::fs::write(
            plugin.join("build.gradle.kts"),
            r#"
            gradlePlugin { plugins {
                register("PiiSafe") {
                    id = "net.thunderbird.piisafe"
                    implementationClass = "net.thunderbird.gradle.plugin.piisafe.PiiSafeGradleSubplugin"
                }
            } }
            "#,
        )
        .unwrap();
        std::fs::write(
            plugin.join(
                "src/main/kotlin/net/thunderbird/gradle/plugin/piisafe/PiiSafeGradleSubplugin.kt",
            ),
            r#"
            package net.thunderbird.gradle.plugin.piisafe
            import org.gradle.api.Plugin
            import org.gradle.api.Project
            class PiiSafeGradleSubplugin : Plugin<Project> {
                override fun apply(target: Project) {
                    with(target) {
                        dependencies {
                            implementation(project(":library:pii-safe:annotations"))
                        }
                    }
                }
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"plugins { id("net.thunderbird.piisafe") }"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let app = model.path_to_id[":app"];
        let annotations = model.path_to_id[":library:pii-safe:annotations"];
        let deps = &model.module(app).unwrap().deps;
        assert!(
            deps.iter().any(|d| d.target == annotations),
            "includeBuild convention plugin deps must be applied: {deps:?}"
        );
    }

    #[test]
    fn version_catalog_accessors_are_discovered() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();

        let toml = r#"[versions]
kotlin = "2.0.0"

[libraries]
androidx-core-ktx = { group = "androidx.core", name = "core-ktx", version.ref = "kotlin" }

[plugins]
android-application = { id = "com.android.application", version.ref = "kotlin" }
"#;
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(root.join("gradle/libs.versions.toml"), toml).unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();

        assert_eq!(model.version_catalogs.len(), 1);
        let cat = &model.version_catalogs[0];
        assert_eq!(cat.name, "libs");
        let paths: Vec<Vec<String>> = cat.entries.iter().map(|e| e.path.clone()).collect();
        assert!(paths.contains(&vec!["versions".into(), "kotlin".into()]));
        assert!(paths.contains(&vec!["androidx".into(), "core".into(), "ktx".into()]));
        assert!(paths.contains(&vec![
            "plugins".into(),
            "android".into(),
            "application".into()
        ]));
        let lib = cat
            .entries
            .iter()
            .find(|e| e.path == ["androidx", "core", "ktx"])
            .unwrap();
        assert_eq!(lib.value.as_deref(), Some("androidx.core:core-ktx:2.0.0"));
        assert_eq!(
            &toml[lib.span.start_byte as usize..lib.span.end_byte as usize],
            "androidx-core-ktx"
        );
        let plugin = cat
            .entries
            .iter()
            .find(|e| e.path == ["plugins", "android", "application"])
            .unwrap();
        assert_eq!(plugin.value.as_deref(), Some("com.android.application"));
    }

    /// #152: Compose resources package comes from `packageOfResClass` when configured, and
    /// otherwise falls back to `<group>.<module>.generated.resources`.
    #[test]
    fn discovers_compose_resources_package_explicit_and_default() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":shared", ":feature:home")"#,
        )
        .unwrap();
        std::fs::write(root.join("build.gradle.kts"), r#"group = "com.example""#).unwrap();

        let shared = root.join("shared");
        std::fs::create_dir_all(shared.join("src/commonMain/composeResources/values")).unwrap();
        std::fs::write(
            shared.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.res" }"#,
        )
        .unwrap();

        let home = root.join("feature/home");
        std::fs::create_dir_all(home.join("src/commonMain/composeResources/drawable")).unwrap();
        std::fs::write(home.join("build.gradle.kts"), "").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let shared_mod = model.module(model.path_to_id[":shared"]).unwrap();
        assert_eq!(
            shared_mod.compose_resources_package.as_deref(),
            Some("com.example.shared.res")
        );
        assert_eq!(shared_mod.compose_resources_dirs.len(), 1);
        let home_mod = model.module(model.path_to_id[":feature:home"]).unwrap();
        assert_eq!(
            home_mod.compose_resources_package.as_deref(),
            Some("com.example.home.generated.resources")
        );
        assert_eq!(home_mod.compose_resources_dirs.len(), 1);
    }

    /// #326: the default Compose resources package must use the `GROUP` Gradle property when the
    /// root build script has no literal group, and must sanitize dashes into `_`.
    #[test]
    fn compose_default_package_uses_gradle_properties_group_and_sanitizes_dashes() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":samples:compose")"#,
        )
        .unwrap();
        std::fs::write(root.join("gradle.properties"), "GROUP=io.coil-kt.coil3\n").unwrap();

        let compose = root.join("samples/compose");
        std::fs::create_dir_all(compose.join("src/commonMain/composeResources/drawable")).unwrap();
        std::fs::write(compose.join("build.gradle.kts"), "").unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let module = model.module(model.path_to_id[":samples:compose"]).unwrap();
        assert_eq!(
            module.compose_resources_package.as_deref(),
            Some("io.coil_kt.coil3.compose.generated.resources")
        );
    }

    /// #327: Kotlin Gradle plugin notation must map to real Maven coordinates, while plugin ids
    /// such as `kotlin("jvm")` must stay ignored.
    #[test]
    fn kotlin_notation_dependencies_map_to_kotlin_coordinates() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            "[versions]\nkotlin = \"2.0.21\"\n",
        )
        .unwrap();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            plugins { kotlin("jvm") }
            dependencies {
                implementation(kotlin("test"))
                api(kotlin("reflect"))
                implementation(kotlin("test-junit5"))
            }
            "#,
        )
        .unwrap();

        let catalog = parse_version_catalogs(root);
        let (_, coords, _) = parse_module_deps(
            root,
            &module,
            ":app",
            &catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &[],
        );
        for artifact in ["kotlin-test", "kotlin-reflect", "kotlin-test-junit5"] {
            assert!(
                coords.contains(&(
                    "org.jetbrains.kotlin".to_string(),
                    artifact.to_string(),
                    Some("2.0.21".to_string())
                )),
                "missing {artifact} in {coords:?}"
            );
        }
        assert!(
            !coords
                .iter()
                .any(|(_, a, _)| a == "kotlin-jvm" || a == "kotlin-plugin.serialization"),
            "plugin ids must not become dependencies: {coords:?}"
        );
    }

    /// #328: dependencies declared in an `apply from:` script belong to every applying module.
    #[test]
    fn applied_script_dependencies_are_attributed_to_applying_module() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/android-library.gradle"),
            r#"
            dependencies {
                lintChecks project(':lint-rules')
                testImplementation 'org.junit.vintage:junit-vintage-engine:5.10.2'
            }
            "#,
        )
        .unwrap();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle"),
            r#"apply from: "$rootProject.projectDir/gradle/android-library.gradle""#,
        )
        .unwrap();

        let catalog = VersionCatalog::default();
        let (parsed, coords, _) = parse_module_deps(
            root,
            &module,
            ":app",
            &catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &[(":lint-rules", ModuleId(1))],
        );
        assert!(
            parsed.deps.iter().any(|d| d.target == ModuleId(1)),
            "applied-script project dependency must be attributed to the module: {:?}",
            parsed.deps
        );
        assert!(
            coords.contains(&(
                "org.junit.vintage".to_string(),
                "junit-vintage-engine".to_string(),
                Some("5.10.2".to_string())
            )),
            "applied-script Maven dependency missing: {coords:?}"
        );
    }

    /// #329: interpolated versions resolve from the catalog/build constants/Gradle properties,
    /// and an unresolvable version keeps the `group:artifact` coordinate version-less.
    #[test]
    fn interpolated_dependency_versions_are_resolved_or_kept_versionless() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("gradle")).unwrap();
        std::fs::write(
            root.join("gradle/libs.versions.toml"),
            "[versions]\njacoco = \"0.8.12\"\nkotlin = \"2.0.21\"\ncompose-bom = \"2024.09.00\"\n",
        )
        .unwrap();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            dependencies {
                api("io.arrow-kt:arrow-platform:${version}")
                jacocoAgentRuntime("org.jacoco:org.jacoco.agent:${libs.versions.jacoco.get()}:runtime")
                compileOnly("com.android.tools.lint:lint-api:$lint_version")
                classpath("org.jetbrains.kotlin:kotlin-gradle-plugin:${libs.versions.kotlin.get()}")
                implementation("androidx.compose:compose-bom:${libs.versions.compose.bom.get()}")
                implementation("com.ex:unresolved:$unknown")
            }
            "#,
        )
        .unwrap();

        let catalog = parse_version_catalogs(root);
        let mut constants = FxHashMap::default();
        constants.insert("version".to_string(), "1.2.3".to_string());
        let mut properties = FxHashMap::default();
        properties.insert("lint_version".to_string(), "31.0.0".to_string());
        let (_, coords, _) = parse_module_deps(
            root,
            &module,
            ":app",
            &catalog,
            &constants,
            &properties,
            &[],
        );
        let coord = |artifact: &str| {
            coords
                .iter()
                .find(|(_, a, _)| a == artifact)
                .map(|(_, _, v)| v.clone())
        };
        assert_eq!(coord("arrow-platform"), Some(Some("1.2.3".to_string())));
        assert_eq!(coord("org.jacoco.agent"), Some(Some("0.8.12".to_string())));
        assert_eq!(coord("lint-api"), Some(Some("31.0.0".to_string())));
        assert_eq!(
            coord("kotlin-gradle-plugin"),
            Some(Some("2.0.21".to_string()))
        );
        // Dashed/multi-segment aliases (`compose-bom` -> `libs.versions.compose.bom`).
        assert_eq!(coord("compose-bom"), Some(Some("2024.09.00".to_string())));
        assert_eq!(coord("unresolved"), Some(None));
    }

    /// #482: `platform(...)`/`enforcedPlatform(...)` BOM coordinates are recorded (exactly
    /// once) so SDK resolution can pre-resolve their `dependencyManagement` constraints.
    #[test]
    fn platform_bom_coordinates_are_recorded_once() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            dependencies {
                implementation(platform(libs.androidx.compose.bom))
                implementation(libs.androidx.compose.bom)
                implementation(enforcedPlatform("com.ex:other-bom:1.2.3"))
                implementation("androidx.compose.material3:material3")
            }
            "#,
        )
        .unwrap();

        let mut catalog = VersionCatalog::default();
        catalog.libraries.insert(
            "androidx.compose.bom".to_string(),
            (
                "androidx.compose".to_string(),
                "compose-bom".to_string(),
                Some("2024.09.00".to_string()),
            ),
        );
        let (_, coords, platforms) = parse_module_deps(
            root,
            &module,
            ":app",
            &catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &[],
        );
        let count = |artifact: &str| coords.iter().filter(|(_, a, _)| a == artifact).count();
        assert_eq!(count("compose-bom"), 1, "{coords:?}");
        assert_eq!(count("other-bom"), 1, "{coords:?}");
        assert!(
            platforms
                .iter()
                .any(|(g, a, v, enforced)| g == "androidx.compose"
                    && a == "compose-bom"
                    && v.as_deref() == Some("2024.09.00")
                    && !enforced),
            "catalog platform alias must be marked as a plain platform: {platforms:?}"
        );
        assert!(
            platforms
                .iter()
                .any(|(g, a, _, enforced)| g == "com.ex" && a == "other-bom" && *enforced),
            "enforcedPlatform must be marked as an enforced platform: {platforms:?}"
        );
        assert_eq!(
            platforms.len(),
            2,
            "only BOM coordinates are platforms: {platforms:?}"
        );
        assert!(
            coords.contains(&(
                "androidx.compose.material3".to_string(),
                "material3".to_string(),
                None,
            )),
            "versionless dependent must stay version-less for BOM pre-resolution: {coords:?}"
        );
    }

    /// #518: test / androidTest / debug configurations are discovered like main ones, BOMs
    /// declared on a test configuration pin versionless test dependencies, and map notation is
    /// read as a coordinate.
    #[test]
    fn test_configuration_dependencies_bom_and_map_notation_are_discovered() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            dependencies {
                testImplementation(platform(libs.junit.bom))
                testImplementation("org.junit.jupiter:junit-jupiter-api")
                androidTestImplementation("androidx.test.ext:junit:1.1.5")
                androidTestImplementation(libs.espresso.core)
                debugImplementation("com.squareup.leakcanary:leakcanary-android:2.14")
                testImplementation(group = "com.willowtreeapps.assertk", name = "assertk", version = "0.28.1")
                kspTest("com.google.devtools.ksp:symbol-processing-api:2.0.0")
                testRuntimeOnly("org.junit.platform:junit-platform-launcher:1.10.0")
            }
            "#,
        )
        .unwrap();

        let mut catalog = VersionCatalog::default();
        catalog.libraries.insert(
            "junit.bom".to_string(),
            ("org.junit".to_string(), "junit-bom".to_string(), Some("5.10.0".to_string())),
        );
        catalog.libraries.insert(
            "espresso.core".to_string(),
            (
                "androidx.test.espresso".to_string(),
                "espresso-core".to_string(),
                Some("3.6.1".to_string()),
            ),
        );
        let (_, coords, _) = parse_module_deps(
            root,
            &module,
            ":app",
            &catalog,
            &FxHashMap::default(),
            &FxHashMap::default(),
            &[],
        );
        let has = |g: &str, a: &str, v: Option<&str>| {
            coords.contains(&(g.to_string(), a.to_string(), v.map(str::to_string)))
        };
        assert!(has("org.junit", "junit-bom", Some("5.10.0")), "{coords:?}");
        assert!(
            has("org.junit.jupiter", "junit-jupiter-api", None),
            "testImplementation string coordinate: {coords:?}"
        );
        assert!(
            has("androidx.test.ext", "junit", Some("1.1.5")),
            "androidTestImplementation: {coords:?}"
        );
        assert!(
            has("androidx.test.espresso", "espresso-core", Some("3.6.1")),
            "androidTestImplementation catalog alias: {coords:?}"
        );
        assert!(
            has("com.squareup.leakcanary", "leakcanary-android", Some("2.14")),
            "debugImplementation: {coords:?}"
        );
        assert!(
            has("com.willowtreeapps.assertk", "assertk", Some("0.28.1")),
            "map notation: {coords:?}"
        );
        assert!(
            has("com.google.devtools.ksp", "symbol-processing-api", Some("2.0.0")),
            "kspTest: {coords:?}"
        );
        assert!(
            has("org.junit.platform", "junit-platform-launcher", Some("1.10.0")),
            "testRuntimeOnly: {coords:?}"
        );
    }

    /// #518: a lockfile coordinate overrides a conflicting declared version and contributes
    /// transitives no build script names. Duplicate locks for one `group:artifact` (one per
    /// configuration) resolve to the highest version, independent of file order.
    #[test]
    fn lockfile_coordinates_override_declared_versions_and_add_transitives() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let module = root.join("app");
        std::fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
        std::fs::write(
            module.join("build.gradle.kts"),
            r#"
            dependencies {
                testImplementation("com.willowtreeapps.assertk:assertk:0.28.0")
            }
            "#,
        )
        .unwrap();
        std::fs::write(
            module.join("gradle.lockfile"),
            "# Gradle generated\n\
             com.willowtreeapps.assertk:assertk:0.28.1=testCompileClasspath,testRuntimeClasspath\n\
             org.junit.jupiter:junit-jupiter-api:5.10.2=testCompileClasspath\n\
             com.ex:multi:1.0=testCompileClasspath\n\
             com.ex:multi:1.2=compileClasspath\n\
             empty=annotationProcessor\n",
        )
        .unwrap();
        std::fs::create_dir_all(module.join("gradle/dependency-locks")).unwrap();
        std::fs::write(
            module.join("gradle/dependency-locks/compileClasspath.lockfile"),
            "com.squareup.okio:okio:3.6.0\n",
        )
        .unwrap();

        let (_, coords, _) = parse_module_deps(
            root,
            &module,
            ":app",
            &VersionCatalog::default(),
            &FxHashMap::default(),
            &FxHashMap::default(),
            &[],
        );
        let versions = |a: &str| -> Vec<Option<String>> {
            coords
                .iter()
                .filter(|(_, artifact, _)| artifact == a)
                .map(|(_, _, v)| v.clone())
                .collect()
        };
        assert_eq!(
            versions("assertk"),
            vec![Some("0.28.1".to_string())],
            "lockfile must win over the declared version: {coords:?}"
        );
        assert_eq!(
            versions("junit-jupiter-api"),
            vec![Some("5.10.2".to_string())],
            "lockfile-only transitive: {coords:?}"
        );
        assert_eq!(
            versions("okio"),
            vec![Some("3.6.0".to_string())],
            "legacy dependency-locks layout: {coords:?}"
        );
        assert_eq!(
            versions("multi"),
            vec![Some("1.2".to_string())],
            "per-configuration locks resolve deterministically: {coords:?}"
        );
        assert!(
            !coords.iter().any(|(_, _, v)| v.as_deref() == Some("0.28.0")),
            "conflicting declared version must be replaced: {coords:?}"
        );
    }

    /// #135: Gradle Kotlin scripts are discovered as build scripts (never build output), and
    /// each script is attributed to its deepest containing module.
    #[test]
    fn gradle_kts_build_scripts_are_discovered_and_module_scoped() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        std::fs::write(root.join("build.gradle.kts"), "plugins {}\n").unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "plugins {}\n").unwrap();
        std::fs::create_dir_all(root.join("build-logic/src/main/kotlin")).unwrap();
        std::fs::write(
            root.join("build-logic/src/main/kotlin/convention.gradle.kts"),
            "package com.ex\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("app/build/generated/source")).unwrap();
        std::fs::write(
            root.join("app/build/generated/source/Ignored.gradle.kts"),
            "// build output must never be indexed\n",
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(root).unwrap();
        let canon_root = std::fs::canonicalize(root).unwrap();
        let scripts: Vec<String> = model
            .build_scripts
            .iter()
            .map(|b| {
                b.path
                    .strip_prefix(&canon_root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert!(
            scripts.contains(&"settings.gradle.kts".to_string()),
            "{scripts:?}"
        );
        assert!(
            scripts.contains(&"build.gradle.kts".to_string()),
            "{scripts:?}"
        );
        assert!(
            scripts.contains(&"app/build.gradle.kts".to_string()),
            "{scripts:?}"
        );
        assert!(
            scripts.contains(&"build-logic/src/main/kotlin/convention.gradle.kts".to_string()),
            "{scripts:?}"
        );
        assert!(
            !scripts.iter().any(|s| s.contains("/build/")),
            "build output must be excluded: {scripts:?}"
        );
        let app = model.path_to_id[":app"];
        let app_script = model
            .build_scripts
            .iter()
            .find(|b| b.path.ends_with("app/build.gradle.kts"))
            .unwrap();
        assert_eq!(
            app_script.module_id, app,
            "script must belong to its module"
        );
    }
}

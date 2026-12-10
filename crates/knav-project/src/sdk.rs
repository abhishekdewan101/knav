use crate::LibraryEntry;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};

/// Locate Android SDK `android.jar` and optional `sources/android-XX` directory.
pub fn discover_android_sdk(
    workspace_root: &Path,
    preferred_compile_sdk: Option<u32>,
) -> (Option<PathBuf>, Option<PathBuf>) {
    let sdk_root = find_sdk_root(workspace_root);
    let Some(sdk_root) = sdk_root else {
        return (None, None);
    };

    let platforms_dir = sdk_root.join("platforms");
    let mut candidates: Vec<(u32, PathBuf)> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&platforms_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(ver_str) = name.strip_prefix("android-") {
                let ver_num: u32 = ver_str
                    .split('.')
                    .next()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                let jar = entry.path().join("android.jar");
                if jar.is_file() {
                    candidates.push((ver_num, jar));
                }
            }
        }
    }
    candidates.sort_by_key(|(v, _)| *v);

    let selected = if let Some(pref) = preferred_compile_sdk {
        candidates
            .iter()
            .find(|(v, _)| *v == pref)
            .or_else(|| candidates.last())
            .cloned()
    } else {
        candidates.last().cloned()
    };

    let (android_jar, sources_dir) = match selected {
        Some((ver, jar)) => {
            let src = sdk_root.join("sources").join(format!("android-{ver}"));
            let src_opt = if src.is_dir() { Some(src) } else { None };
            (Some(jar), src_opt)
        }
        None => (None, None),
    };

    (android_jar, sources_dir)
}

fn find_sdk_root(workspace_root: &Path) -> Option<PathBuf> {
    // 1. Check local.properties sdk.dir
    let local_props = workspace_root.join("local.properties");
    if let Ok(content) = std::fs::read_to_string(&local_props) {
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("sdk.dir=") {
                let unescaped = val.trim().replace("\\:", ":").replace("\\\\", "\\");
                let p = PathBuf::from(unescaped);
                if p.is_dir() {
                    return Some(p);
                }
            }
        }
    }

    // 2. Environment variables
    for var in ["ANDROID_HOME", "ANDROID_SDK_ROOT"] {
        if let Ok(val) = std::env::var(var) {
            let p = PathBuf::from(val);
            if p.is_dir() {
                return Some(p);
            }
        }
    }

    // 3. Common macOS / Linux defaults
    if let Ok(home) = std::env::var("HOME") {
        let home = PathBuf::from(home);
        for rel in ["Library/Android/sdk", "Android/Sdk"] {
            let p = home.join(rel);
            if p.is_dir() {
                return Some(p);
            }
        }
    }
    None
}

pub fn discover_jdk_home() -> Option<PathBuf> {
    if let Ok(val) = std::env::var("JAVA_HOME") {
        let p = PathBuf::from(val);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub fn gradle_cache_modules_dir() -> Option<PathBuf> {
    let base = std::env::var("GRADLE_USER_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".gradle"))
        })?;
    let dir = base.join("caches/modules-2/files-2.1");
    if dir.is_dir() { Some(dir) } else { None }
}

/// Resolve declared Maven coordinates (`group:artifact:version` or `group:artifact`)
/// against the local Gradle cache without running Gradle or hitting the network.
pub fn resolve_cached_libraries(
    coordinates: &[(String, String, Option<String>)],
) -> Vec<LibraryEntry> {
    let Some(cache_root) = gradle_cache_modules_dir() else {
        return Vec::new();
    };
    resolve_cached_libraries_with_root(coordinates, &cache_root)
}

fn resolve_cached_libraries_with_root(
    coordinates: &[(String, String, Option<String>)],
    cache_root: &Path,
) -> Vec<LibraryEntry> {
    let mut seen_jars = FxHashSet::default();

    // Always include core Kotlin / Coroutines / Compose / AndroidX / Test artifacts if cached.
    let mut query: Vec<(String, String, Option<String>)> = coordinates.to_vec();
    let defaults = [
        ("org.jetbrains.kotlin", "kotlin-stdlib"),
        ("org.jetbrains.kotlin", "kotlin-test"),
        ("org.jetbrains.kotlin", "kotlin-test-junit"),
        ("org.jetbrains.kotlinx", "kotlinx-coroutines-core-jvm"),
        ("org.jetbrains.kotlinx", "kotlinx-coroutines-android"),
        ("org.jetbrains.kotlinx", "kotlinx-coroutines-test-jvm"),
        ("org.jetbrains.kotlinx", "kotlinx-datetime-jvm"),
        ("org.jetbrains.kotlinx", "kotlinx-serialization-core-jvm"),
        ("org.jetbrains.kotlinx", "kotlinx-serialization-json-jvm"),
        ("androidx.compose.runtime", "runtime-android"),
        ("androidx.compose.runtime", "runtime-annotation-android"),
        ("androidx.compose.runtime", "runtime-saveable-android"),
        ("androidx.compose.ui", "ui-android"),
        ("androidx.compose.ui", "ui-unit-android"),
        ("androidx.compose.ui", "ui-graphics-android"),
        ("androidx.compose.ui", "ui-text-android"),
        ("androidx.compose.ui", "ui-tooling-preview-android"),
        ("androidx.compose.ui", "ui-test-android"),
        ("androidx.compose.ui", "ui-test-junit4-android"),
        ("androidx.compose.foundation", "foundation-android"),
        ("androidx.compose.foundation", "foundation-layout-android"),
        ("androidx.compose.material3", "material3-android"),
        ("androidx.compose.material", "material-icons-core-android"),
        (
            "androidx.compose.material",
            "material-icons-extended-android",
        ),
        ("androidx.compose.animation", "animation-android"),
        ("androidx.compose.animation", "animation-core-android"),
        ("androidx.lifecycle", "lifecycle-viewmodel-android"),
        ("androidx.lifecycle", "lifecycle-viewmodel-ktx"),
        ("androidx.lifecycle", "lifecycle-runtime-compose-android"),
        ("androidx.navigation", "navigation-compose"),
        ("androidx.navigation", "navigation-common-android"),
        ("androidx.navigation", "navigation-runtime-android"),
        ("androidx.activity", "activity"),
        ("androidx.activity", "activity-ktx"),
        ("androidx.activity", "activity-compose"),
        ("androidx.annotation", "annotation"),
        ("androidx.annotation", "annotation-experimental"),
        ("androidx.core", "core-ktx"),
        ("androidx.core", "core"),
        ("androidx.room", "room-runtime-android"),
        ("androidx.room", "room-common-jvm"),
        ("com.google.dagger", "hilt-android"),
        ("com.google.dagger", "dagger"),
        ("javax.inject", "javax.inject"),
        ("junit", "junit"),
        // Hamcrest matchers are used directly by tests across the corpus. `junit`'s POM is
        // frequently absent from the Gradle cache, so it can never be recovered transitively.
        ("org.hamcrest", "hamcrest-core"),
        ("org.hamcrest", "hamcrest"),
        // Small, ubiquitous compile-time annotations/tooling APIs used by Gradle plugins.
        // `kotlin-gradle-plugin` pulls these transitively, but its POM graph is deliberately
        // skipped, so seed them directly from the local cache.
        ("org.jetbrains", "annotations"),
        ("org.jetbrains.kotlin", "kotlin-tooling-core"),
        // Kotlin compiler plugin API (`ClassId`, `IrClass`, `KtFile`, ...) used by compiler
        // plugins such as Metro and Detekt. Only the public API surface is indexed by
        // `knav-binary`, which drops non-public classes.
        ("org.jetbrains.kotlin", "kotlin-compiler-embeddable"),
        // IntelliJ platform core (`com.intellij.openapi.*`, `psi`, ...) used by IDEA plugins
        // and test fixtures. Test-framework classes are not in this JAR and stay unresolved.
        ("com.android.tools.external.com-intellij", "intellij-core"),
    ];
    for (g, a) in defaults {
        query.push((g.to_string(), a.to_string(), None));
    }

    // Merge explicit (catalog/module) coordinates with the default library list. Only explicit
    // entries expand cached `.pom` transitive dependencies.
    let mut merged: FxHashMap<(String, String), (Option<String>, bool)> = FxHashMap::default();
    for (g, a, v) in coordinates {
        let e = merged
            .entry((g.clone(), a.clone()))
            .or_insert((None, false));
        e.1 = true;
        if e.0.is_none() && v.is_some() {
            e.0 = v.clone();
        }
    }
    let mut by_ga: FxHashMap<(String, String), Option<String>> = FxHashMap::default();
    for (g, a, v) in query {
        let e = by_ga.entry((g, a)).or_insert(None);
        if e.is_none() && v.is_some() {
            *e = v;
        }
    }
    for ((g, a), v) in by_ga {
        let e = merged.entry((g, a)).or_insert((None, false));
        if e.0.is_none() {
            e.0 = v;
        }
    }

    let mut out = resolve_cached_libraries_in(&merged, cache_root, &mut seen_jars);
    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    out
}

fn resolve_cached_libraries_in(
    entries: &FxHashMap<(String, String), (Option<String>, bool)>,
    cache_root: &Path,
    seen_jars: &mut FxHashSet<PathBuf>,
) -> Vec<LibraryEntry> {
    let mut out = Vec::new();
    // Bound total transitive expansion so a large monorepo can never inflate the binary index
    // (and the startup/RSS gates) without limit.
    const MAX_POM_EXPANSIONS: usize = 64;
    let mut pom_expansions = 0usize;
    let mut seen: FxHashSet<((String, String), Option<String>)> = FxHashSet::default();
    let mut queue: std::collections::VecDeque<((String, String), Option<String>, u8, bool)> =
        std::collections::VecDeque::new();
    for ((g, a), (v, expand)) in entries {
        let key = ((g.clone(), a.clone()), v.clone());
        if seen.insert(key) {
            queue.push_back(((g.clone(), a.clone()), v.clone(), 0, *expand));
        }
    }

    while let Some(((group, artifact), version_opt, hop, can_expand)) = queue.pop_front() {
        // KMP/AndroidX artifacts often publish empty compatibility shells or metadata-only JARs at the
        // bare coordinate while actual JVM/Android bytecode lives in `-android`, `-jvm`, or `-desktop`!
        let artifact_candidates: Vec<String> = if artifact.ends_with("-android")
            || artifact.ends_with("-jvm")
            || artifact.ends_with("-desktop")
        {
            vec![artifact.clone()]
        } else {
            vec![
                format!("{artifact}-android"),
                format!("{artifact}-jvm"),
                format!("{artifact}-desktop"),
                artifact.clone(),
            ]
        };
        'cand_loop: for cand_art in artifact_candidates {
            let artifact_dir = cache_root.join(&group).join(&cand_art);
            if !artifact_dir.is_dir() {
                continue;
            }

            let candidate_versions = sorted_version_dirs(&artifact_dir, version_opt.as_deref());
            for (ver, vdir) in candidate_versions {
                if let Some((bin_path, src_path)) = find_artifact_files(&vdir, &artifact_dir) {
                    if seen_jars.insert(bin_path.clone()) {
                        out.push(LibraryEntry {
                            coordinates: Some(format!("{group}:{cand_art}:{ver}")),
                            jar_path: bin_path,
                            sources_jar: src_path,
                        });
                    }
                    if can_expand && hop < 2 && !skip_pom_expansion(&group, &artifact) {
                        for (cga, cver) in pom_transitive_deps(&vdir) {
                            if skip_pom_expansion(&cga.0, &cga.1) {
                                continue;
                            }
                            let key = (cga.clone(), cver.clone());
                            if cver.is_some()
                                && seen.insert(key)
                                && pom_expansions < MAX_POM_EXPANSIONS
                            {
                                pom_expansions += 1;
                                queue.push_back((cga, cver, hop + 1, true));
                            }
                        }
                    }
                    break 'cand_loop;
                }
            }
        }
    }

    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    out
}

/// Build-tooling artifacts (AGP, the Kotlin Gradle plugin, lint) are not part of the
/// application's semantic model and would add tens of thousands of classes for no resolution
/// benefit. The embeddable Kotlin compiler is intentionally NOT skipped: it is seeded from the
/// cache for compiler-plugin codebases (Metro/Detekt) so `ClassId`/`IrClass`/`KtFile` resolve.
fn skip_pom_expansion(group: &str, artifact: &str) -> bool {
    group.starts_with("com.android.tools")
        || (group == "org.jetbrains.kotlin"
            && (artifact.contains("gradle-plugin") || artifact == "kotlin-compiler"))
        || matches!(artifact, "uast" | "lint-api" | "lint-checks")
}

/// Read compile-scope `<dependencies>` from the cached `.pom` beside an artifact, resolving
/// `<dependencyManagement>` BOM versions and `${property}` placeholders.
fn pom_transitive_deps(version_dir: &Path) -> Vec<((String, String), Option<String>)> {
    let mut pom_path: Option<PathBuf> = None;
    if let Ok(hashes) = std::fs::read_dir(version_dir) {
        for h in hashes.flatten() {
            if !h.path().is_dir() {
                continue;
            }
            if let Ok(files) = std::fs::read_dir(h.path()) {
                for f in files.flatten() {
                    if f.file_name().to_string_lossy().ends_with(".pom") {
                        pom_path = Some(f.path());
                    }
                }
            }
        }
    }
    let Some(pom_path) = pom_path else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&pom_path) else {
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        return Vec::new();
    };

    let child_text = |n: roxmltree::Node, tag: &str| -> Option<String> {
        n.children()
            .find(|c| c.is_element() && c.tag_name().name() == tag)
            .and_then(|c| c.text())
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
    };

    let mut props: FxHashMap<String, String> = FxHashMap::default();
    if let Some(proj) = doc
        .root_element()
        .children()
        .find(|n| n.tag_name().name() == "properties")
    {
        for n in proj.children().filter(|n| n.is_element()) {
            if let Some(t) = n.text() {
                props.insert(n.tag_name().name().to_string(), t.trim().to_string());
            }
        }
    }
    if let Some(proj) = doc
        .root_element()
        .children()
        .find(|n| n.tag_name().name() == "version")
    {
        if let Some(t) = proj.text() {
            props.insert("project.version".to_string(), t.trim().to_string());
        }
    }
    let resolve_props = |v: &str, props: &FxHashMap<String, String>| -> String {
        let mut out = v.to_string();
        for _ in 0..4 {
            let Some(start) = out.find("${") else { break };
            let Some(end) = out[start..].find('}') else {
                break;
            };
            let name = &out[start + 2..start + end];
            let Some(val) = props.get(name) else { break };
            out = format!("{}{}{}", &out[..start], val, &out[start + end + 1..]);
        }
        out
    };

    let in_dep_mgmt = |n: &roxmltree::Node| {
        n.ancestors()
            .any(|a| a.tag_name().name() == "dependencyManagement")
    };
    let mut managed: FxHashMap<(String, String), String> = FxHashMap::default();
    for n in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "dependency" && in_dep_mgmt(n))
    {
        if let (Some(g), Some(a)) = (child_text(n, "groupId"), child_text(n, "artifactId")) {
            if let Some(v) = child_text(n, "version") {
                managed.insert((g, a), resolve_props(&v, &props));
            }
        }
    }

    let mut out = Vec::new();
    for n in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "dependency" && !in_dep_mgmt(n))
    {
        let scope = child_text(n, "scope").unwrap_or_else(|| "compile".to_string());
        if scope != "compile" {
            continue;
        }
        if child_text(n, "optional").as_deref() == Some("true") {
            continue;
        }
        let (Some(g), Some(a)) = (child_text(n, "groupId"), child_text(n, "artifactId")) else {
            continue;
        };
        let ver = child_text(n, "version")
            .or_else(|| managed.get(&(g.clone(), a.clone())).cloned())
            .map(|v| resolve_props(&v, &props));
        out.push(((g, a), ver));
    }
    out
}

/// Discover Gradle's own API JARs for plugin modules (`build-logic`, `buildSrc`, `java-gradle-plugin`,
/// `kotlin-dsl`) from the wrapper distribution version and the local Gradle cache. Zero JVM, zero network.
///
/// The raw `gradle-api-*.jar` is ~180 MB, so only the build-script API surface is extracted into a
/// cached subset JAR under `<root>/.knav/cache/` to keep startup and RSS within the performance gate.
pub fn discover_gradle_api_jars(root: &Path, gradle_home: &Path) -> Vec<PathBuf> {
    if !has_plugin_modules(root) {
        return Vec::new();
    }
    let version = gradle_wrapper_version(root);
    let mut api_sources: Vec<PathBuf> = Vec::new();
    let mut testkit_sources: Vec<PathBuf> = Vec::new();

    let caches = gradle_home.join("caches");
    if let Some(v) = &version {
        api_sources.push(
            caches
                .join(v)
                .join("generated-gradle-jars")
                .join(format!("gradle-api-{v}.jar")),
        );
    }
    if let Ok(entries) = std::fs::read_dir(&caches) {
        let mut found: Vec<PathBuf> = Vec::new();
        for e in entries.flatten() {
            if let Ok(files) = std::fs::read_dir(e.path().join("generated-gradle-jars")) {
                for f in files.flatten() {
                    let n = f.file_name().to_string_lossy().to_string();
                    if n.starts_with("gradle-api-") && n.ends_with(".jar") {
                        found.push(f.path());
                    }
                }
            }
        }
        found.sort();
        found.reverse();
        api_sources.extend(found);
    }
    // Wrapper distribution: `lib/gradle-core-api-*.jar` as an API fallback and
    // `lib/plugins/gradle-test-kit-*.jar` for functional-test sources.
    if let Ok(entries) = std::fs::read_dir(gradle_home.join("wrapper/dists")) {
        for e in entries.flatten() {
            let Ok(subs) = std::fs::read_dir(e.path()) else {
                continue;
            };
            for sub in subs.flatten() {
                let Ok(dists) = std::fs::read_dir(sub.path()) else {
                    continue;
                };
                for d in dists.flatten() {
                    let lib = d.path().join("lib");
                    if let Ok(files) = std::fs::read_dir(&lib) {
                        for f in files.flatten() {
                            let n = f.file_name().to_string_lossy().to_string();
                            if n.starts_with("gradle-core-api-") && n.ends_with(".jar") {
                                api_sources.push(f.path());
                            }
                        }
                    }
                    if let Ok(files) = std::fs::read_dir(lib.join("plugins")) {
                        for f in files.flatten() {
                            let n = f.file_name().to_string_lossy().to_string();
                            if n.starts_with("gradle-test-kit-") && n.ends_with(".jar") {
                                testkit_sources.push(f.path());
                            }
                        }
                    }
                }
            }
        }
    }

    // Deterministic newest-first selection across cached distributions.
    testkit_sources.sort();
    testkit_sources.reverse();

    let mut out = Vec::new();
    for src in api_sources {
        if !src.is_file() {
            continue;
        }
        if let Some(sub) = materialize_gradle_subset(root, &src, GradleSubset::Api) {
            out.push(sub);
            break;
        }
    }
    for src in testkit_sources {
        if !src.is_file() {
            continue;
        }
        if let Some(sub) = materialize_gradle_subset(root, &src, GradleSubset::TestKit) {
            out.push(sub);
            break;
        }
    }
    out
}

/// Package prefixes of the Gradle API that build scripts and convention plugins actually use.
const GRADLE_API_PREFIXES: &[&str] = &[
    "org/gradle/api/",
    "org/gradle/kotlin/dsl/",
    "org/gradle/model/",
    "org/gradle/plugin/use/",
    "org/gradle/plugin/management/",
    "org/gradle/process/",
    "org/gradle/util/",
    "org/gradle/work/",
];

/// Gradle TestKit's public runner API shipped in the wrapper distribution's `lib/plugins`.
const GRADLE_TESTKIT_PREFIXES: &[&str] = &["org/gradle/testkit/"];

/// Internal implementation packages add thousands of classes with no user-facing API value.
const GRADLE_API_EXCLUDE: &[&str] = &[
    "org/gradle/api/internal/",
    "org/gradle/model/internal/",
    "org/gradle/kotlin/dsl/support/",
];

#[derive(Clone, Copy)]
enum GradleSubset {
    Api,
    TestKit,
}

fn gradle_subset_includes(kind: GradleSubset, name: &str) -> bool {
    match kind {
        GradleSubset::Api => {
            if GRADLE_API_EXCLUDE.iter().any(|p| name.starts_with(p)) {
                return false;
            }
            if GRADLE_API_PREFIXES.iter().any(|p| name.starts_with(p)) {
                return true;
            }
            // Public API classes living directly in the root `org/gradle/` package
            // (`StartParameter`, `GradleVersion`, ...) have no further path segment.
            name.strip_prefix("org/gradle/")
                .is_some_and(|rest| !rest.contains('/'))
        }
        GradleSubset::TestKit => GRADLE_TESTKIT_PREFIXES.iter().any(|p| name.starts_with(p)),
    }
}

/// Bump whenever `gradle_subset_includes` changes: the materialized subset JAR is cached on disk
/// under a key that must encode the filter version, or an upgraded knav keeps reusing an old subset
/// forever (the source jar's size/mtime never change).
const GRADLE_SUBSET_FILTER_VERSION: u32 = 2;

fn materialize_gradle_subset(root: &Path, src: &Path, kind: GradleSubset) -> Option<PathBuf> {
    let stem = src.file_stem()?.to_string_lossy().to_string();
    let meta = std::fs::metadata(src).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let cache = root.join(".knav/cache");
    let dest = cache.join(format!(
        "{stem}-{}-{mtime}-v{GRADLE_SUBSET_FILTER_VERSION}-subset.jar",
        meta.len()
    ));
    if dest.is_file() {
        return Some(dest);
    }
    std::fs::create_dir_all(&cache).ok()?;

    // Clean stale subsets/temp files for this Gradle API jar (never the live one).
    if let Ok(entries) = std::fs::read_dir(&cache) {
        for e in entries.flatten() {
            let n = e.file_name().to_string_lossy().to_string();
            // Only reclaim old finalized subsets; never another process's live temp file.
            let is_stale = n.starts_with(&format!("{stem}-")) && n.ends_with("-subset.jar");
            if is_stale && e.path() != dest {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }

    let file = std::fs::File::open(src).ok()?;
    let mut zin = zip::ZipArchive::new(file).ok()?;
    let tmp = cache.join(format!(
        "{stem}-{}-subset.jar.{}.tmp",
        meta.len(),
        std::process::id()
    ));
    let out = std::fs::File::create(&tmp).ok()?;
    let mut zout = zip::ZipWriter::new(out);
    let opts = zip::write::SimpleFileOptions::default();
    for i in 0..zin.len() {
        let Ok(mut e) = zin.by_index(i) else { continue };
        if !e.is_file() {
            continue;
        }
        let name = e.name().to_string();
        if !gradle_subset_includes(kind, &name) {
            continue;
        }
        zout.start_file(name, opts).ok()?;
        std::io::copy(&mut e, &mut zout).ok()?;
    }
    zout.finish().ok()?;
    if std::fs::rename(&tmp, &dest).is_err() {
        // Another process may have won the race: use its artifact if it is complete.
        let _ = std::fs::remove_file(&tmp);
        if !dest.is_file() {
            return None;
        }
    }
    Some(dest)
}

fn has_plugin_modules(root: &Path) -> bool {
    // Fast path: the overwhelmingly common layout.
    for rel in [
        "build-logic",
        "buildSrc",
        "gradle/build-logic",
        "gradle-plugin",
    ] {
        if root.join(rel).is_dir() {
            return true;
        }
    }
    for entry in walkdir::WalkDir::new(root)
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
        if !entry.file_type().is_dir() {
            continue;
        }
        let dir = entry.path();
        let n = entry.file_name().to_string_lossy();
        if matches!(n.as_ref(), "build-logic" | "buildSrc" | "gradle-plugin") {
            return true;
        }
        for bf in ["build.gradle.kts", "build.gradle"] {
            if let Ok(t) = std::fs::read_to_string(dir.join(bf)) {
                if t.contains("java-gradle-plugin") || t.contains("kotlin-dsl") {
                    return true;
                }
            }
        }
    }
    false
}

fn gradle_wrapper_version(root: &Path) -> Option<String> {
    let text =
        std::fs::read_to_string(root.join("gradle/wrapper/gradle-wrapper.properties")).ok()?;
    let cap = regex_lite_dist_version(&text)?;
    Some(cap)
}

fn regex_lite_dist_version(text: &str) -> Option<String> {
    // distributionUrl=https\://services.gradle.org/distributions/gradle-8.10-bin.zip
    for tok in text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-')) {
        if let Some(rest) = tok.strip_prefix("gradle-") {
            if let Some((ver, _)) = rest.split_once('-') {
                if ver.chars().any(|c| c == '.') {
                    return Some(ver.to_string());
                }
            }
        }
    }
    None
}

/// Returns all cached version directories sorted in descending SemVer order,
/// with an exact match to `preferred_version` prepended first if present.
fn sorted_version_dirs(
    artifact_dir: &Path,
    preferred_version: Option<&str>,
) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(artifact_dir) else {
        return Vec::new();
    };
    let mut versions: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    // Sort descending (newest first)
    versions.sort_by(|a, b| compare_versions(&b.0, &a.0));
    if let Some(pref) = preferred_version {
        if let Some(idx) = versions.iter().position(|(v, _)| v == pref) {
            let exact = versions.remove(idx);
            versions.insert(0, exact);
        }
    }
    versions
}

/// SemVer-aware version comparison where stable releases (`1.0.0`) sort higher than
/// pre-releases (`1.0.0-alpha01`, `1.0.0-beta02`, `1.0.0-rc01`).
fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let (a_core, a_pre) = a.split_once('-').map_or((a, None), |(c, p)| (c, Some(p)));
    let (b_core, b_pre) = b.split_once('-').map_or((b, None), |(c, p)| (c, Some(p)));

    let pa: Vec<&str> = a_core.split('.').collect();
    let pb: Vec<&str> = b_core.split('.').collect();
    for (xa, xb) in pa.iter().zip(pb.iter()) {
        let ord = match (xa.parse::<u64>(), xb.parse::<u64>()) {
            (Ok(na), Ok(nb)) => na.cmp(&nb),
            _ => xa.cmp(xb),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
    }
    if pa.len() != pb.len() {
        return pa.len().cmp(&pb.len());
    }
    // Stable (None) beats pre-release (Some)
    match (a_pre, b_pre) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(ap), Some(bp)) => ap.cmp(bp),
    }
}

fn is_auxiliary_jar(fname: &str) -> bool {
    fname.ends_with("-sources.jar")
        || fname.ends_with("-samples-sources.jar")
        || fname.ends_with("-javadoc.jar")
        || fname.ends_with("-lint.jar")
        || fname.ends_with("-api.jar")
        || fname.contains("-kotlin-tooling-metadata")
        || fname.ends_with("-metadata.jar")
        || fname.contains("-metadata-")
        || fname.ends_with("-all.jar")
}

/// Lightweight ZIP central-directory check (zero decompression) ensuring an `.aar`
/// contains `classes.jar` (or `libs/*.jar`) and a `.jar` contains at least one `.class` entry.
fn archive_has_bytecode(path: &Path) -> bool {
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    if path.extension().and_then(|e| e.to_str()) == Some("aar") {
        archive
            .file_names()
            .any(|n| n == "classes.jar" || (n.starts_with("libs/") && n.ends_with(".jar")))
    } else {
        archive
            .file_names()
            .any(|n| n.ends_with(".class") && !n.ends_with("module-info.class"))
    }
}

fn find_artifact_files(
    version_dir: &Path,
    artifact_dir: &Path,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let mut bin_jar: Option<PathBuf> = None;
    let mut bin_aar: Option<PathBuf> = None;
    let mut sources: Option<PathBuf> = None;

    for hash_entry in std::fs::read_dir(version_dir).ok()?.flatten() {
        if !hash_entry.path().is_dir() {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(hash_entry.path()) {
            for f in files.flatten() {
                let fname = f.file_name().to_string_lossy().to_string();
                let path = f.path();
                if fname.ends_with("-sources.jar") && !fname.contains("-samples-sources.jar") {
                    sources = Some(path);
                } else if is_auxiliary_jar(&fname) {
                    continue;
                } else if fname.ends_with(".aar") {
                    if archive_has_bytecode(&path) {
                        bin_aar = Some(path);
                    }
                } else if fname.ends_with(".jar") {
                    if !archive_has_bytecode(&path) {
                        continue;
                    }
                    // Prefer the primary artifact JAR (e.g. `kotlin-stdlib-2.4.21.jar`) or largest JAR
                    // deterministically instead of depending on filesystem iteration order.
                    let replace = match &bin_jar {
                        None => true,
                        Some(prev) => {
                            let new_sz = std::fs::metadata(&path).map_or(0, |m| m.len());
                            let old_sz = std::fs::metadata(prev).map_or(0, |m| m.len());
                            new_sz > old_sz
                        }
                    };
                    if replace {
                        bin_jar = Some(path);
                    }
                }
            }
        }
    }

    // Prefer `.aar` when present in an Android artifact directory so metadata jars never shadow it;
    // otherwise use the regular `.jar`.
    let bin = bin_aar.or(bin_jar);

    // If this version doesn't have `-sources.jar`, check sibling cached versions in descending SemVer order!
    if bin.is_some() && sources.is_none() {
        'outer: for (_, vpath) in sorted_version_dirs(artifact_dir, None) {
            if let Ok(hashes) = std::fs::read_dir(&vpath) {
                for he in hashes.flatten() {
                    if let Ok(files) = std::fs::read_dir(he.path()) {
                        for f in files.flatten() {
                            let fname = f.file_name().to_string_lossy().to_string();
                            if fname.ends_with("-sources.jar")
                                && !fname.contains("-samples-sources.jar")
                            {
                                sources = Some(f.path());
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
    }

    bin.map(|b| (b, sources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for &(name, data) in entries {
            zip.start_file(name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn kmp_metadata_jars_and_shell_aars_do_not_shadow_platform_bytecode() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // 1. Empty shell AAR at bare coordinate vs real `-android` AAR with `classes.jar`
        write_zip(
            &root.join(
                "androidx.lifecycle/lifecycle-viewmodel/2.11.0/h1/lifecycle-viewmodel-2.11.0.aar",
            ),
            &[("AndroidManifest.xml", b"<manifest/>")],
        );
        write_zip(
            &root.join("androidx.lifecycle/lifecycle-viewmodel-android/2.11.0/h2/lifecycle-viewmodel-2.11.0.aar"),
            &[("AndroidManifest.xml", b"<manifest/>"), ("classes.jar", b"PK")],
        );

        // 2. KMP versioned `-metadata-3.6.1.jar` at bare coordinate vs real `-jvm` JAR with `.class`
        write_zip(
            &root.join("io.ktor/ktor-client-core/3.6.1/h1/ktor-client-core-metadata-3.6.1.jar"),
            &[("META-INF/MANIFEST.MF", b"")],
        );
        write_zip(
            &root.join("io.ktor/ktor-client-core-jvm/3.6.1/h2/ktor-client-core-jvm-3.6.1.jar"),
            &[("io/ktor/client/HttpClient.class", b"\xCA\xFE\xBA\xBE")],
        );

        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            (
                "androidx.lifecycle".to_string(),
                "lifecycle-viewmodel".to_string(),
            ),
            (Some("2.11.0".to_string()), false),
        );
        by_ga.insert(
            ("io.ktor".to_string(), "ktor-client-core".to_string()),
            (Some("3.6.1".to_string()), false),
        );
        let mut seen = FxHashSet::default();
        let libs = resolve_cached_libraries_in(&by_ga, root, &mut seen);
        assert_eq!(
            libs.len(),
            2,
            "expected both KMP artifacts resolved: {libs:?}"
        );
        assert!(libs.iter().any(|l| l.coordinates.as_deref()
            == Some("androidx.lifecycle:lifecycle-viewmodel-android:2.11.0")));
        assert!(
            libs.iter()
                .any(|l| l.coordinates.as_deref() == Some("io.ktor:ktor-client-core-jvm:3.6.1"))
        );
    }

    #[test]
    fn cached_pom_compile_dependencies_are_resolved_transitively() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let pom_dir = root.join("com.ex/parent/1.0/h1");
        std::fs::create_dir_all(&pom_dir).unwrap();
        std::fs::write(
            pom_dir.join("parent-1.0.pom"),
            r#"<project>
  <properties><child.version>1.0</child.version></properties>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>managed</artifactId><version>3.3</version></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>child</artifactId><version>${child.version}</version></dependency>
    <dependency><groupId>com.ex</groupId><artifactId>managed</artifactId></dependency>
    <dependency><groupId>com.ex</groupId><artifactId>testonly</artifactId><version>1.0</version><scope>test</scope></dependency>
    <dependency><groupId>com.ex</groupId><artifactId>optout</artifactId><version>1.0</version><optional>true</optional></dependency>
  </dependencies>
</project>"#,
        )
        .unwrap();
        write_zip(
            &root.join("com.ex/parent/1.0/h2/parent-1.0.jar"),
            &[("com/ex/Parent.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("com.ex/child/1.0/h3/child-1.0.jar"),
            &[("com/ex/X.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("com.ex/managed/3.3/h3/managed-3.3.jar"),
            &[("com/ex/X.class", b"\xCA\xFE\xBA\xBE")],
        );

        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "parent".to_string()),
            (Some("1.0".to_string()), true),
        );
        let libs = resolve_cached_libraries_in(&by_ga, root, &mut FxHashSet::default());
        let coords: Vec<_> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            coords.iter().any(|c| c == "com.ex:parent:1.0"),
            "{coords:?}"
        );
        assert!(
            coords.iter().any(|c| c == "com.ex:child:1.0"),
            "pom dep + property: {coords:?}"
        );
        assert!(
            coords.iter().any(|c| c == "com.ex:managed:3.3"),
            "dependencyManagement: {coords:?}"
        );
        assert!(
            !coords.iter().any(|c| c.starts_with("com.ex:testonly")),
            "test scope leaked"
        );
        assert!(
            !coords.iter().any(|c| c.starts_with("com.ex:optout")),
            "optional leaked"
        );
    }

    #[test]
    fn discovers_gradle_api_jars_for_plugin_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build-logic")).unwrap();
        std::fs::write(
            root.join("build-logic/build.gradle.kts"),
            "plugins { `java-gradle-plugin` }",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("gradle/wrapper")).unwrap();
        std::fs::write(
            root.join("gradle/wrapper/gradle-wrapper.properties"),
            "distributionUrl=https\\://services.gradle.org/distributions/gradle-8.10-bin.zip\n",
        )
        .unwrap();
        let gh = root.join("gradle-home");
        write_zip(
            &gh.join("caches/8.10/generated-gradle-jars/gradle-api-8.10.jar"),
            &[
                ("org/gradle/api/Project.class", b"x"),
                ("org/gradle/api/internal/Internal.class", b"x"),
                ("org/gradle/work/DisableCachingByDefault.class", b"x"),
                ("org/gradle/StartParameter.class", b"x"),
            ],
        );

        let jars = discover_gradle_api_jars(root, &gh);
        assert_eq!(jars.len(), 1, "{jars:?}");
        assert!(
            jars[0].to_string_lossy().ends_with("-subset.jar"),
            "expected filtered subset jar, got {jars:?}"
        );
        assert!(jars[0].is_file());
        // The subset must actually contain the build-script API surface, including
        // `org.gradle.work` and public root-package classes (issue #52).
        let file = std::fs::File::open(&jars[0]).unwrap();
        let mut z = zip::ZipArchive::new(file).unwrap();
        assert!(z.by_name("org/gradle/api/Project.class").is_ok());
        assert!(
            z.by_name("org/gradle/work/DisableCachingByDefault.class")
                .is_ok()
        );
        assert!(z.by_name("org/gradle/StartParameter.class").is_ok());
        assert!(z.by_name("org/gradle/api/internal/Internal.class").is_err());

        // The cache key must encode the filter version: a subset materialized by an older
        // filter must never be reused just because the source jar's size/mtime are unchanged.
        let src = gh.join("caches/8.10/generated-gradle-jars/gradle-api-8.10.jar");
        let meta = std::fs::metadata(&src).unwrap();
        let mtime = meta
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let stale = root.join(format!(
            ".knav/cache/gradle-api-8.10-{}-{mtime}-subset.jar",
            meta.len()
        ));
        write_zip(&stale, &[("org/gradle/api/Project.class", b"stale")]);
        let jars = discover_gradle_api_jars(root, &gh);
        assert_ne!(jars[0], stale, "unversioned subset was reused");
        let file = std::fs::File::open(&jars[0]).unwrap();
        let mut z = zip::ZipArchive::new(file).unwrap();
        assert!(
            z.by_name("org/gradle/work/DisableCachingByDefault.class")
                .is_ok(),
            "reused a subset built with a stale filter"
        );

        let tmp2 = tempfile::tempdir().unwrap();
        assert!(discover_gradle_api_jars(tmp2.path(), &gh).is_empty());
    }

    #[test]
    fn discovers_test_kit_and_wrapper_core_api_jars() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build-logic")).unwrap();
        std::fs::write(
            root.join("build-logic/build.gradle.kts"),
            "plugins { `java-gradle-plugin` }",
        )
        .unwrap();

        let gh = root.join("gradle-home");
        let dist = gh.join("wrapper/dists/gradle-9.9.2-bin/hash/gradle-9.9.2");
        // No generated-gradle-jars: the wrapper `lib/gradle-core-api` fallback must be used.
        write_zip(
            &dist.join("lib/gradle-core-api-9.9.2.jar"),
            &[("org/gradle/api/Project.class", b"x")],
        );
        write_zip(
            &dist.join("lib/plugins/gradle-test-kit-9.9.2.jar"),
            &[
                ("org/gradle/testkit/runner/TaskOutcome.class", b"x"),
                ("org/gradle/testkit/runner/BuildResult.class", b"x"),
                ("org/gradle/testkit/runner/GradleRunner.class", b"x"),
                // Must not leak non-TestKit classes through the TestKit subset.
                ("org/gradle/api/Project.class", b"x"),
            ],
        );

        let jars = discover_gradle_api_jars(root, &gh);
        assert_eq!(jars.len(), 2, "expected API + TestKit subsets: {jars:?}");

        let api = jars
            .iter()
            .find(|j| j.to_string_lossy().contains("gradle-core-api"))
            .unwrap();
        let api_file = std::fs::File::open(api).unwrap();
        let mut api_zip = zip::ZipArchive::new(api_file).unwrap();
        assert!(api_zip.by_name("org/gradle/api/Project.class").is_ok());

        let testkit = jars
            .iter()
            .find(|j| j.to_string_lossy().contains("gradle-test-kit"))
            .unwrap();
        let tk_file = std::fs::File::open(testkit).unwrap();
        let mut tk_zip = zip::ZipArchive::new(tk_file).unwrap();
        assert!(
            tk_zip
                .by_name("org/gradle/testkit/runner/TaskOutcome.class")
                .is_ok()
        );
        assert!(
            tk_zip
                .by_name("org/gradle/testkit/runner/BuildResult.class")
                .is_ok()
        );
        assert!(
            tk_zip
                .by_name("org/gradle/testkit/runner/GradleRunner.class")
                .is_ok()
        );
        assert!(tk_zip.by_name("org/gradle/api/Project.class").is_err());
    }

    #[test]
    fn default_coordinates_index_annotations_and_kotlin_tooling_core() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join("org.jetbrains/annotations/23.0.0/h1/annotations-23.0.0.jar"),
            &[(
                "org/jetbrains/annotations/NotNull.class",
                b"\xCA\xFE\xBA\xBE",
            )],
        );
        write_zip(
            &root.join(
                "org.jetbrains.kotlin/kotlin-tooling-core/2.4.20/h2/kotlin-tooling-core-2.4.20.jar",
            ),
            &[(
                "org/jetbrains/kotlin/tooling/core/KotlinToolingVersion.class",
                b"\xCA\xFE\xBA\xBE",
            )],
        );
        // AndroidX annotations are ubiquitous transitively (NonNull/Nullable) and are published
        // under the KMP `-jvm` suffix rather than the bare `annotation` coordinate.
        write_zip(
            &root.join(
                "androidx.annotation/annotation-jvm/1.10.0/h3/annotation-jvm-1.10.0.jar",
            ),
            &[("androidx/annotation/NonNull.class", b"\xCA\xFE\xBA\xBE")],
        );

        let libs = resolve_cached_libraries_with_root(&[], root);
        let coords: Vec<_> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            coords
                .iter()
                .any(|c| c == "org.jetbrains:annotations:23.0.0"),
            "{coords:?}"
        );
        assert!(
            coords
                .iter()
                .any(|c| c == "org.jetbrains.kotlin:kotlin-tooling-core:2.4.20"),
            "{coords:?}"
        );
        assert!(
            coords
                .iter()
                .any(|c| c == "androidx.annotation:annotation-jvm:1.10.0"),
            "{coords:?}"
        );
    }

    #[test]
    fn default_coordinates_seed_cached_compiler_intellij_and_hamcrest_jars() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // Kotlin compiler plugin API (Metro/Detekt): the embeddable compiler JAR is cached but
        // was previously excluded by name, leaving `ClassId`/`IrClass`/`KtFile` unresolved.
        write_zip(
            &root.join(
                "org.jetbrains.kotlin/kotlin-compiler-embeddable/2.4.21/h1/kotlin-compiler-embeddable-2.4.21.jar",
            ),
            &[
                ("org/jetbrains/kotlin/name/ClassId.class", b"\xCA\xFE\xBA\xBE"),
                ("org/jetbrains/kotlin/ir/IrClass.class", b"\xCA\xFE\xBA\xBE"),
                ("org/jetbrains/kotlin/psi/KtFile.class", b"\xCA\xFE\xBA\xBE"),
            ],
        );

        // IntelliJ platform core (IDEA plugins/tests): cached JAR + POM under a non-obvious group.
        write_zip(
            &root.join(
                "com.android.tools.external.com-intellij/intellij-core/32.5.0/h2/intellij-core-32.5.0.jar",
            ),
            &[
                ("com/intellij/openapi/project/Project.class", b"\xCA\xFE\xBA\xBE"),
                ("com/intellij/psi/PsiFile.class", b"\xCA\xFE\xBA\xBE"),
            ],
        );
        let pom_dir = root.join("com.android.tools.external.com-intellij/intellij-core/32.5.0/h3");
        std::fs::create_dir_all(&pom_dir).unwrap();
        std::fs::write(pom_dir.join("intellij-core-32.5.0.pom"), b"<project/>").unwrap();

        // Hamcrest: junit's POM is absent from the cache, so it can only be recovered directly.
        write_zip(
            &root.join("org.hamcrest/hamcrest-core/1.3/h4/hamcrest-core-1.3.jar"),
            &[("org/hamcrest/MatcherAssert.class", b"\xCA\xFE\xBA\xBE")],
        );

        let libs = resolve_cached_libraries_with_root(&[], root);
        let coords: Vec<_> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            coords
                .iter()
                .any(|c| c == "org.jetbrains.kotlin:kotlin-compiler-embeddable:2.4.21"),
            "{coords:?}"
        );
        assert!(
            coords
                .iter()
                .any(|c| c == "com.android.tools.external.com-intellij:intellij-core:32.5.0"),
            "{coords:?}"
        );
        assert!(
            coords.iter().any(|c| c == "org.hamcrest:hamcrest-core:1.3"),
            "{coords:?}"
        );
    }

    #[test]
    fn kmp_all_jar_is_still_auxiliary_when_primary_jar_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join("org.jetbrains.kotlin/kotlin-stdlib/2.4.21/h1/kotlin-stdlib-2.4.21-all.jar"),
            &[("kotlin/Unit.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("org.jetbrains.kotlin/kotlin-stdlib/2.4.21/h2/kotlin-stdlib-2.4.21.jar"),
            &[("kotlin/Unit.class", b"\xCA\xFE\xBA\xBE")],
        );

        let libs = resolve_cached_libraries_with_root(&[], root);
        let stdlib = libs
            .iter()
            .find(|l| l.coordinates.as_deref() == Some("org.jetbrains.kotlin:kotlin-stdlib:2.4.21"))
            .expect("stdlib seeded");
        assert!(
            stdlib
                .jar_path
                .to_string_lossy()
                .ends_with("kotlin-stdlib-2.4.21.jar"),
            "metadata/all jar shadowed the primary jar: {}",
            stdlib.jar_path.display()
        );
    }

    #[test]
    fn pom_only_exact_or_newest_version_falls_back_to_sibling_binary_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        // 2.0.0 is .pom-only; 1.9.0 has real bytecode JAR
        let pom_dir = root.join("com.ex/lib/2.0.0/h1");
        std::fs::create_dir_all(&pom_dir).unwrap();
        std::fs::write(pom_dir.join("lib-2.0.0.pom"), b"<project/>").unwrap();
        write_zip(
            &root.join("com.ex/lib/1.9.0/h2/lib-1.9.0.jar"),
            &[("com/ex/Lib.class", b"\xCA\xFE\xBA\xBE")],
        );

        // Case A: version_opt = None (newest 2.0.0 is pom-only -> falls back to 1.9.0)
        let mut by_ga = FxHashMap::default();
        by_ga.insert(("com.ex".to_string(), "lib".to_string()), (None, false));
        let libs_none = resolve_cached_libraries_in(&by_ga, root, &mut FxHashSet::default());
        assert_eq!(libs_none.len(), 1);
        assert_eq!(
            libs_none[0].coordinates.as_deref(),
            Some("com.ex:lib:1.9.0")
        );

        // Case B: version_opt = Some("2.0.0") (exact 2.0.0 is pom-only -> falls back to 1.9.0)
        by_ga.insert(
            ("com.ex".to_string(), "lib".to_string()),
            (Some("2.0.0".to_string()), false),
        );
        let libs_exact = resolve_cached_libraries_in(&by_ga, root, &mut FxHashSet::default());
        assert_eq!(libs_exact.len(), 1);
        assert_eq!(
            libs_exact[0].coordinates.as_deref(),
            Some("com.ex:lib:1.9.0")
        );
    }
}

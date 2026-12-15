//! Stamp-validated disk cache for the static [`WorkspaceModel`].
//!
//! Static Gradle discovery re-reads every build script and re-resolves the whole Maven
//! artifact graph on every startup (~326 ms with a populated Gradle cache). The result only
//! depends on the project's build files, the environment that selects the SDK/caches, and the
//! contents of the Maven modules cache, so it can be cached with a stamp over exactly those
//! inputs.
//!
//! The stamp is deliberately conservative: any settings/build script, version catalog,
//! `gradle.properties`, `build-logic` file, `.knav/project.json`, relevant environment
//! variable, or Maven cache `group/artifact` directory change invalidates the entry. A stale
//! classpath is worse than a slow startup, so a missing or unreadable input is treated as a
//! change, never as a hit.

use crate::WorkspaceModel;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// Bump whenever [`WorkspaceModel`]'s serialized layout or the stamp inputs change.
pub const PROJECT_MODEL_CACHE_VERSION: u32 = 1;

const CACHE_MAGIC: &[u8; 8] = b"KNAVPMD1";
const CACHE_REL: &str = ".knav/cache/workspace_model.json";
/// Environment variables that change module/SDK/artifact discovery.
const STAMP_ENV: &[&str] = &[
    "HOME",
    "PATH",
    "ANDROID_HOME",
    "ANDROID_SDK_ROOT",
    "ANDROID_USER_HOME",
    "GRADLE_USER_HOME",
    "JAVA_HOME",
    "JDK_HOME",
    "MAVEN_REPO_LOCAL",
    "maven.repo.local",
    "MAVEN_USER_HOME",
    "XDG_CACHE_HOME",
    "KNAV_CACHE_DIR",
    "KNAV_ANDROID_VARIANT",
    "KNAV_BAZEL_SURVEY_ROOT",
];

fn cache_path(root: &Path) -> PathBuf {
    root.join(CACHE_REL)
}

/// True when the user opted out (`KNAV_NO_PROJECT_CACHE`) or the root is not a disk path.
fn cache_enabled() -> bool {
    !matches!(
        std::env::var_os("KNAV_NO_PROJECT_CACHE").as_deref(),
        Some(v) if !v.is_empty() && v != "0"
    )
}

fn update_meta_stat(hasher: &mut Sha256, path: &Path) {
    hasher.update(path.as_os_str().as_encoded_bytes());
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(epoch.as_secs().to_le_bytes());
                    hasher.update(epoch.subsec_nanos().to_le_bytes());
                }
            }
        }
        Err(_) => hasher.update(b"missing"),
    }
}

fn update_meta(hasher: &mut Sha256, path: &Path) {
    hasher.update(path.as_os_str().as_encoded_bytes());
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            // Hash the content, not mtime: a same-size rewrite inside one timestamp tick
            // would otherwise be invisible and serve a stale classpath.
            match std::fs::read(path) {
                Ok(bytes) => hasher.update(bytes),
                Err(_) => hasher.update(b"unreadable"),
            }
        }
        Ok(meta) => {
            hasher.update(meta.len().to_le_bytes());
            if let Ok(modified) = meta.modified() {
                if let Ok(epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
                    hasher.update(epoch.as_secs().to_le_bytes());
                    hasher.update(epoch.subsec_nanos().to_le_bytes());
                }
            }
        }
        // A path that disappeared must not look like the previous hit.
        Err(_) => hasher.update(b"missing"),
    }
}

fn is_build_input(name: &str) -> bool {
    name == "settings.gradle"
        || name == "settings.gradle.kts"
        || name == "build.gradle"
        || name == "build.gradle.kts"
        || name == "gradle.properties"
        || name == "local.properties"
        || name == "AndroidManifest.xml"
        || name.starts_with("gradle-wrapper.")
        || matches!(
            name,
            "BUILD" | "BUILD.bazel" | "WORKSPACE" | "WORKSPACE.bazel" | "MODULE.bazel"
                | ".bazelrc" | ".bazelversion"
        )
        || name.ends_with(".bzl")
        || name.ends_with(".lockfile")
        || name.ends_with(".versions.toml")
}

/// Project inputs split by validation cost: `content` files are small and hashed, `stat`
/// entries (directories and source files) are validated by size + mtime.
///
/// Source files are stat-only because scoped-import detection reads their import lines: a
/// content change must invalidate, but hashing every source file would be far too expensive.
fn project_inputs(root: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut files = Vec::new();
    let mut stat_only = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        // Deep multi-module source trees are normal; scoped-import detection has no depth
        // limit of its own.
        .max_depth(32)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            !(e.file_type().is_dir()
                && matches!(
                    name.as_ref(),
                    "build" | ".gradle" | ".git" | ".knav" | "node_modules" | "target" | ".bench"
                ))
        })
        .flatten()
    {
        let path = entry.path();
        if entry.file_type().is_dir() {
            // Directory mtimes track added/removed source sets, manifests and resource
            // dirs, which change the model even when no build script is edited.
            stat_only.push(path.to_path_buf());
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        let in_build_logic = path
            .components()
            .any(|c| c.as_os_str() == "build-logic" || c.as_os_str() == "buildSrc");
        if is_build_input(&name) || in_build_logic {
            files.push(path.to_path_buf());
        } else if matches!(path.extension().and_then(|e| e.to_str()), Some("kt" | "java")) {
            // Scoped-import detection reads source import lines to decide which compiler
            // JARs enter the classpath.
            stat_only.push(path.to_path_buf());
        }
    }
    if let Some(json) = crate::json_model::find_model_json(root) {
        files.push(json);
    }
    // `build/generated` source roots are part of the cached model even though the rest of
    // `build` is disposable output. Only directory structure matters (new generated roots),
    // so walk directories only and never hash generated files.
    let module_dirs: Vec<PathBuf> = files
        .iter()
        .filter(|f| {
            f.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("build.gradle"))
        })
        .filter_map(|f| f.parent().map(Path::to_path_buf))
        .collect();
    for dir in module_dirs {
        let generated = dir.join("build/generated");
        if !generated.is_dir() {
            continue;
        }
        for entry in walkdir::WalkDir::new(&generated)
            .max_depth(6)
            .sort_by_file_name()
            .into_iter()
            .flatten()
        {
            if entry.file_type().is_dir() {
                files.push(entry.path().to_path_buf());
            }
        }
    }
    let extras = external_build_inputs(&files);
    files.extend(extras);
    files.sort();
    files.dedup();
    stat_only.sort();
    stat_only.dedup();
    (files, stat_only)
}

/// Android SDK and Gradle distribution inputs. These trees contain very large binary
/// archives (`android.jar` is ~100 MB), so they are validated by size + mtime, never hashed.
fn toolchain_inputs(root: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(sdk) = crate::sdk::find_sdk_root(root) {
        paths.push(sdk.clone());
        for sub in ["platforms", "sources"] {
            let dir = sdk.join(sub);
            if !dir.is_dir() {
                continue;
            }
            paths.push(dir.clone());
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    if !entry.path().is_dir() {
                        continue;
                    }
                    paths.push(entry.path());
                    let jar = entry.path().join("android.jar");
                    if jar.is_file() {
                        paths.push(jar);
                    }
                }
            }
        }
    }
    if let Some(jdk) = crate::sdk::discover_jdk_home() {
        paths.push(jdk.clone());
        for sub in ["lib", "jmods", "jre/lib"] {
            let dir = jdk.join(sub);
            if !dir.is_dir() {
                continue;
            }
            paths.push(dir.clone());
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    paths.push(entry.path());
                }
            }
        }
    }
    if let Some(home) = std::env::var_os("GRADLE_USER_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".gradle")))
    {
        let dists = home.join("wrapper/dists");
        if dists.is_dir() {
            for entry in walkdir::WalkDir::new(&dists)
                .max_depth(6)
                .sort_by_file_name()
                .into_iter()
                .flatten()
            {
                if entry.file_type().is_dir() {
                    paths.push(entry.path().to_path_buf());
                }
            }
        }
        let caches = home.join("caches");
        if let Ok(entries) = std::fs::read_dir(&caches) {
            for entry in entries.flatten() {
                let jars = entry.path().join("generated-gradle-jars");
                if !jars.is_dir() {
                    continue;
                }
                paths.push(jars.clone());
                if let Ok(files) = std::fs::read_dir(&jars) {
                    for file in files.flatten() {
                        paths.push(file.path());
                    }
                }
            }
        }
    }
    paths.sort();
    paths.dedup();
    paths
}

/// Quoted path literals that follow `marker` in `text` (Gradle `includeBuild("...")`,
/// `apply(from = "...")`). Fragments and URLs are skipped.
fn quoted_references(text: &str, marker: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find(marker) {
        let after = &rest[at + marker.len()..];
        if let Some(q) = after.find(['"', '\'']) {
            let quote = after.as_bytes()[q] as char;
            if let Some(end) = after[q + 1..].find(quote) {
                let value = &after[q + 1..q + 1 + end];
                if !value.contains('$') && !value.starts_with("http") {
                    out.push(value.to_string());
                }
            }
        }
        rest = after;
    }
    out
}

/// Build-logic that lives outside the workspace root: `includeBuild("../build-logic")` in a
/// settings script and `apply(from = "../gradle/convention.gradle.kts")` in any build script.
/// Their file contents change the model, so they must be stamped too.
fn external_build_inputs(files: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for file in files {
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if !(name.starts_with("settings.gradle") || name.starts_with("build.gradle")) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        let mut refs = quoted_references(&text, "includeBuild");
        refs.extend(quoted_references(&text, "apply(from"));
        for reference in refs {
            let path = file
                .parent()
                .map(|parent| parent.join(&reference))
                .unwrap_or_else(|| PathBuf::from(&reference));
            if path.is_file() {
                out.push(path);
            } else if path.is_dir() {
                for entry in walkdir::WalkDir::new(&path)
                    .max_depth(10)
                    .sort_by_file_name()
                    .into_iter()
                    .filter_entry(|e| {
                        let name = e.file_name().to_string_lossy();
                        !(e.file_type().is_dir()
                            && matches!(
                                name.as_ref(),
                                "build" | ".gradle" | ".git" | ".knav" | "node_modules" | "target"
                            ))
                    })
                    .flatten()
                {
                    if entry.file_type().is_file() || entry.file_type().is_dir() {
                        out.push(entry.path().to_path_buf());
                    }
                }
            }
        }
    }
    out
}

/// Maven modules cache `group/artifact` directories. A new artifact or version changes one
/// of these directory mtimes, which invalidates the cached artifact pool.
fn repository_tree_inputs(root: &Path, dirs: &mut Vec<PathBuf>) {
    dirs.push(root.to_path_buf());
    if let Ok(groups) = std::fs::read_dir(root) {
        for group in groups.flatten() {
            if !group.path().is_dir() {
                continue;
            }
            dirs.push(group.path());
            if let Ok(artifacts) = std::fs::read_dir(group.path()) {
                for artifact in artifacts.flatten() {
                    if !artifact.path().is_dir() {
                        continue;
                    }
                    dirs.push(artifact.path());
                    // Version directories: completing a partially cached artifact
                    // (adding a JAR/POM inside an existing version) changes only these.
                    if let Ok(versions) = std::fs::read_dir(artifact.path()) {
                        for version in versions.flatten() {
                            if !version.path().is_dir() {
                                continue;
                            }
                            dirs.push(version.path());
                            // Hash directories: completing a partially cached file
                            // changes only these.
                            if let Ok(hashes) = std::fs::read_dir(version.path()) {
                                for hash in hashes.flatten() {
                                    if hash.path().is_dir() {
                                        dirs.push(hash.path());
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn maven_inputs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(modules) = crate::sdk::gradle_cache_modules_dir() {
        repository_tree_inputs(&modules, &mut dirs);
    }
    // `mavenLocal()` is the documented fallback when the Gradle cache misses.
    if let Some(local) = crate::sdk::maven_local_repository_dir() {
        repository_tree_inputs(&local, &mut dirs);
    }
    dirs.sort();
    dirs
}

/// Hash of every input that can change [`WorkspaceModel`] discovery.
pub fn stamp(root: &Path) -> u64 {
    stamp_for(root, 0)
}

/// [`stamp`] for a specific discovery mode. `discover` (0) and `discover_static_only` (1)
/// produce different models for the same tree and must never share a cache entry.
pub fn stamp_for(root: &Path, mode: u8) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(PROJECT_MODEL_CACHE_VERSION.to_le_bytes());
    hasher.update([mode]);
    // A new knav release invalidates entries even if a layout bump was forgotten.
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    for var in STAMP_ENV {
        hasher.update(var.as_bytes());
        match std::env::var_os(var) {
            Some(value) => hasher.update(value.as_encoded_bytes()),
            None => hasher.update(b"unset"),
        }
    }
    let (content_inputs, stat_inputs) = project_inputs(root);
    for path in content_inputs {
        update_meta(&mut hasher, &path);
    }
    for path in stat_inputs {
        update_meta_stat(&mut hasher, &path);
    }
    for path in toolchain_inputs(root) {
        update_meta_stat(&mut hasher, &path);
    }
    for path in maven_inputs() {
        update_meta_stat(&mut hasher, &path);
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 prefix"))
}

/// Load a cached model when the stamp still matches. Corrupt or outdated entries are ignored.
pub fn load(root: &Path) -> Option<WorkspaceModel> {
    let stamp = stamp(root);
    load_with_stamp(root, stamp)
}

/// [`load`] with a stamp computed before discovery started. Reusing that stamp on save means a
/// concurrent input change can never persist a stale model under a fresh stamp.
pub fn load_with_stamp(root: &Path, stamp: u64) -> Option<WorkspaceModel> {
    if !cache_enabled() {
        return None;
    }
    let path = cache_path(root);
    let debug = std::env::var_os("KNAV_DEBUG_MODEL_CACHE").is_some();
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) => {
            if debug {
                eprintln!("model cache: read {}: {err}", path.display());
            }
            return None;
        }
    };
    if bytes.len() < CACHE_MAGIC.len() + 4 + 8 {
        return None;
    }
    if &bytes[..CACHE_MAGIC.len()] != CACHE_MAGIC {
        return None;
    }
    let mut offset = CACHE_MAGIC.len();
    let version = u32::from_le_bytes(bytes[offset..offset + 4].try_into().ok()?);
    offset += 4;
    if version != PROJECT_MODEL_CACHE_VERSION {
        return None;
    }
    let recorded = u64::from_le_bytes(bytes[offset..offset + 8].try_into().ok()?);
    offset += 8;
    let current = stamp;
    if recorded != current {
        if debug {
            eprintln!("model cache: stamp {recorded} != {current}");
        }
        return None;
    }
    let mut model: WorkspaceModel = match serde_json::from_slice(&bytes[offset..]) {
        Ok(value) => value,
        Err(err) => {
            if debug {
                eprintln!("model cache: decode: {err}");
            }
            return None;
        }
    };
    if model.root != root {
        if debug {
            eprintln!("model cache: root {:?} != {:?}", model.root, root);
        }
        return None;
    }
    // Derived graph fields are `#[serde(skip)]`; rebuild them from the cached modules.
    model.finalize_graphs();
    Some(model)
}

/// Persist `model` under the current stamp. Failures are non-fatal (read-only checkouts).
pub fn save(root: &Path, model: &WorkspaceModel) {
    let stamp = stamp(root);
    save_with_stamp(root, model, stamp);
}

/// [`save`] with the stamp that was in force before discovery began.
pub fn save_with_stamp(root: &Path, model: &WorkspaceModel, stamp: u64) {
    if !cache_enabled() {
        return;
    }
    let path = cache_path(root);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let mut bytes = Vec::with_capacity(64 * 1024);
    bytes.extend_from_slice(CACHE_MAGIC);
    bytes.extend_from_slice(&PROJECT_MODEL_CACHE_VERSION.to_le_bytes());
    bytes.extend_from_slice(&stamp.to_le_bytes());
    let Ok(payload) = serde_json::to_vec(model) else {
        return;
    };
    bytes.extend_from_slice(&payload);
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, &bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return;
    }
    if std::fs::rename(&tmp, &path).is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn stamp_changes_when_a_build_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let first = stamp(root);
        assert_eq!(first, stamp(root), "stamp must be stable");
        std::thread::sleep(std::time::Duration::from_millis(10));
        write(&root.join("settings.gradle.kts"), "include(\":app\", \":core\")\n");
        assert_ne!(first, stamp(root), "settings change must invalidate");
    }

    #[test]
    fn save_reuses_the_pre_discovery_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let before = stamp(&root);
        write(&root.join("settings.gradle.kts"), "include(\":app\", \":core\")\n");
        // The stamp in force when discovery began must be the one persisted.
        save_with_stamp(&root, &model, before);
        assert!(
            load(&root).is_none(),
            "a model discovered under an older stamp must not load"
        );
    }

    #[test]
    fn stamp_changes_when_source_imports_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let src = root.join("app/src/main/kotlin/A.kt");
        write(&src, "package a\nimport kotlin.Int\n");
        let first = stamp(root);
        std::thread::sleep(std::time::Duration::from_millis(10));
        write(&src, "package a\nimport kotlin.String\n");
        assert_ne!(first, stamp(root), "source change must invalidate scoped imports");
    }

    #[test]
    fn stamp_changes_when_a_manifest_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let manifest = root.join("app/src/main/AndroidManifest.xml");
        write(&manifest, "<manifest package=\"a\"/>\n");
        let first = stamp(root);
        write(&manifest, "<manifest package=\"b\"/>\n");
        assert_ne!(first, stamp(root), "manifest change must invalidate");
    }

    #[test]
    fn stamp_changes_when_the_gradle_wrapper_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        write(&root.join("gradle/wrapper/gradle-wrapper.properties"), "distributionUrl=a\n");
        let first = stamp(root);
        write(&root.join("gradle/wrapper/gradle-wrapper.properties"), "distributionUrl=b\n");
        assert_ne!(first, stamp(root), "wrapper change must invalidate");
    }

    #[test]
    fn stamp_changes_when_a_generated_source_root_appears() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        write(&root.join("app/build.gradle.kts"), "");
        let first = stamp(root);
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::create_dir_all(root.join("app/build/generated/ksp/main/kotlin")).unwrap();
        assert_ne!(first, stamp(root), "a new generated root must invalidate");
    }

    #[test]
    fn stamp_separates_discovery_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        assert_ne!(stamp_for(root, 0), stamp_for(root, 1));
    }

    #[test]
    fn stamp_changes_when_a_lockfile_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let lock = root.join("gradle.lockfile");
        write(&lock, "com.example:lib:1.0\n");
        let first = stamp(root);
        write(&lock, "com.example:lib:2.0\n");
        assert_ne!(first, stamp(root), "lockfile change must invalidate");
    }

    #[test]
    fn stamp_changes_when_local_properties_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        write(&root.join("local.properties"), "sdk.dir=/tmp/sdk-a\n");
        let first = stamp(root);
        write(&root.join("local.properties"), "sdk.dir=/tmp/sdk-b\n");
        assert_ne!(first, stamp(root), "sdk.dir change must invalidate");
    }

    #[test]
    fn stamp_changes_when_an_included_build_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(
            &root.join("settings.gradle.kts"),
            "include(\":app\")\nincludeBuild(\"../external-build-logic\")\n",
        );
        let external = root.parent().unwrap().join("external-build-logic");
        write(&external.join("src/main/kotlin/Convention.kt"), "class A\n");
        let first = stamp(root);
        write(
            &external.join("src/main/kotlin/Convention.kt"),
            "class A\nclass B\n",
        );
        assert_ne!(first, stamp(root), "included build change must invalidate");
        std::fs::remove_dir_all(&external).unwrap();
    }

    #[test]
    fn stamp_changes_when_a_source_directory_appears() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let first = stamp(root);
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::create_dir_all(root.join("app/src/main/res")).unwrap();
        assert_ne!(first, stamp(root), "a new source dir must invalidate");
    }

    #[test]
    fn round_trips_a_model_and_rejects_a_stale_stamp() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        write(&root.join("settings.gradle.kts"), "include(\":app\")\n");
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        save(&root, &model);
        let loaded = load(&root).expect("fresh cache must load");
        assert_eq!(loaded.modules.len(), model.modules.len());
        assert_eq!(loaded.root, model.root);
        std::thread::sleep(std::time::Duration::from_millis(10));
        write(&root.join("settings.gradle.kts"), "include(\":app\", \":core\")\n");
        assert!(load(&root).is_none(), "stale stamp must be rejected");
    }
}

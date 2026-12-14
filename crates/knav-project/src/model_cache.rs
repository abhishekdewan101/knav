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
    "MAVEN_REPO_LOCAL",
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
        || name.ends_with(".versions.toml")
}

/// Every project file whose content can change discovery, in deterministic order.
fn project_inputs(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .max_depth(10)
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
            files.push(path.to_path_buf());
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        let in_build_logic = path
            .components()
            .any(|c| c.as_os_str() == "build-logic" || c.as_os_str() == "buildSrc");
        if is_build_input(&name) || in_build_logic {
            files.push(path.to_path_buf());
        }
    }
    if let Some(json) = crate::json_model::find_model_json(root) {
        files.push(json);
    }
    files.sort();
    files.dedup();
    files
}

/// Maven modules cache `group/artifact` directories. A new artifact or version changes one
/// of these directory mtimes, which invalidates the cached artifact pool.
fn maven_inputs() -> Vec<PathBuf> {
    let Some(modules) = crate::sdk::gradle_cache_modules_dir() else {
        return Vec::new();
    };
    let mut dirs = vec![modules.clone()];
    if let Ok(groups) = std::fs::read_dir(&modules) {
        for group in groups.flatten() {
            if !group.path().is_dir() {
                continue;
            }
            dirs.push(group.path());
            if let Ok(artifacts) = std::fs::read_dir(group.path()) {
                for artifact in artifacts.flatten() {
                    if artifact.path().is_dir() {
                        dirs.push(artifact.path());
                    }
                }
            }
        }
    }
    dirs.sort();
    dirs
}

/// Hash of every input that can change [`WorkspaceModel`] discovery.
pub fn stamp(root: &Path) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update(PROJECT_MODEL_CACHE_VERSION.to_le_bytes());
    // A new knav release invalidates entries even if a layout bump was forgotten.
    hasher.update(env!("CARGO_PKG_VERSION").as_bytes());
    for var in STAMP_ENV {
        hasher.update(var.as_bytes());
        match std::env::var_os(var) {
            Some(value) => hasher.update(value.as_encoded_bytes()),
            None => hasher.update(b"unset"),
        }
    }
    for path in project_inputs(root) {
        update_meta(&mut hasher, &path);
    }
    for path in maven_inputs() {
        update_meta(&mut hasher, &path);
    }
    let digest = hasher.finalize();
    u64::from_le_bytes(digest[..8].try_into().expect("sha256 prefix"))
}

/// Load a cached model when the stamp still matches. Corrupt or outdated entries are ignored.
pub fn load(root: &Path) -> Option<WorkspaceModel> {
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
    let current = stamp(root);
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
    bytes.extend_from_slice(&stamp(root).to_le_bytes());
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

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
        .or_else(|| std::env::var("HOME").ok().map(|h| PathBuf::from(h).join(".gradle")))?;
    let dir = base.join("caches/modules-2/files-2.1");
    if dir.is_dir() {
        Some(dir)
    } else {
        None
    }
}

/// Resolve declared Maven coordinates (`group:artifact:version` or `group:artifact`)
/// against the local Gradle cache without running Gradle or hitting the network.
pub fn resolve_cached_libraries(
    coordinates: &[(String, String, Option<String>)],
) -> Vec<LibraryEntry> {
    let Some(cache_root) = gradle_cache_modules_dir() else {
        return Vec::new();
    };

    let mut seen_jars = FxHashSet::default();
    let mut out = Vec::new();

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
        ("androidx.compose.material", "material-icons-extended-android"),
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
        ("androidx.core", "core-ktx"),
        ("androidx.core", "core"),
        ("androidx.room", "room-runtime-android"),
        ("androidx.room", "room-common-jvm"),
        ("com.google.dagger", "hilt-android"),
        ("com.google.dagger", "dagger"),
        ("javax.inject", "javax.inject"),
        ("junit", "junit"),
    ];
    for (g, a) in defaults {
        query.push((g.to_string(), a.to_string(), None));
    }

    // Deduplicate (group, artifact) preferring entries with explicit versions.
    let mut by_ga: FxHashMap<(String, String), Option<String>> = FxHashMap::default();
    for (g, a, v) in query {
        let entry = by_ga.entry((g, a)).or_insert(None);
        if entry.is_none() && v.is_some() {
            *entry = v;
        }
    }

    for ((group, artifact), version_opt) in by_ga {
        // KMP/AndroidX artifacts often publish actual bytecode under `-android` or `-jvm` suffix!
        let artifact_candidates = [
            artifact.clone(),
            format!("{artifact}-android"),
            format!("{artifact}-jvm"),
        ];
        for cand_art in artifact_candidates {
            let artifact_dir = cache_root.join(&group).join(&cand_art);
            if !artifact_dir.is_dir() {
                continue;
            }

            let version_dir = if let Some(ref v) = version_opt {
                let exact = artifact_dir.join(v);
                if exact.is_dir() {
                    Some((v.clone(), exact))
                } else {
                    pick_latest_version_dir(&artifact_dir)
                }
            } else {
                pick_latest_version_dir(&artifact_dir)
            };

            let Some((ver, vdir)) = version_dir else {
                continue;
            };

            if let Some((bin_path, src_path)) = find_artifact_files(&vdir, &artifact_dir) {
                if seen_jars.insert(bin_path.clone()) {
                    out.push(LibraryEntry {
                        coordinates: Some(format!("{group}:{cand_art}:{ver}")),
                        jar_path: bin_path,
                        sources_jar: src_path,
                    });
                }
                break;
            }
        }
    }

    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    out
}

fn pick_latest_version_dir(artifact_dir: &Path) -> Option<(String, PathBuf)> {
    let mut versions: Vec<(String, PathBuf)> = std::fs::read_dir(artifact_dir)
        .ok()?
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| (e.file_name().to_string_lossy().to_string(), e.path()))
        .collect();
    versions.sort_by(|a, b| compare_versions(&a.0, &b.0));
    versions.pop()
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
        || fname.ends_with("-kotlin-tooling-metadata.jar")
        || fname.ends_with("-metadata.jar")
        || fname.ends_with("-all.jar")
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
                    bin_aar = Some(path);
                } else if fname.ends_with(".jar") {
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

    // If this version doesn't have `-sources.jar`, check sibling cached versions for go-to-source!
    if bin.is_some() && sources.is_none() {
        if let Ok(ver_entries) = std::fs::read_dir(artifact_dir) {
            'outer: for ve in ver_entries.flatten() {
                if !ve.path().is_dir() {
                    continue;
                }
                if let Ok(hashes) = std::fs::read_dir(ve.path()) {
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
    }

    bin.map(|b| (b, sources))
}

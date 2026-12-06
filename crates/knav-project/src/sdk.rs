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

    resolve_cached_libraries_in(&by_ga, &cache_root, &mut seen_jars)
}

fn resolve_cached_libraries_in(
    by_ga: &FxHashMap<(String, String), Option<String>>,
    cache_root: &Path,
    seen_jars: &mut FxHashSet<PathBuf>,
) -> Vec<LibraryEntry> {
    let mut out = Vec::new();
    for ((group, artifact), version_opt) in by_ga {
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
            let artifact_dir = cache_root.join(group).join(&cand_art);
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
                    break 'cand_loop;
                }
            }
        }
    }

    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    out
}

/// Returns all cached version directories sorted in descending SemVer order,
/// with an exact match to `preferred_version` prepended first if present.
fn sorted_version_dirs(artifact_dir: &Path, preferred_version: Option<&str>) -> Vec<(String, PathBuf)> {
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
            &root.join("androidx.lifecycle/lifecycle-viewmodel/2.11.0/h1/lifecycle-viewmodel-2.11.0.aar"),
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
            ("androidx.lifecycle".to_string(), "lifecycle-viewmodel".to_string()),
            Some("2.11.0".to_string()),
        );
        by_ga.insert(
            ("io.ktor".to_string(), "ktor-client-core".to_string()),
            Some("3.6.1".to_string()),
        );
        let mut seen = FxHashSet::default();
        let libs = resolve_cached_libraries_in(&by_ga, root, &mut seen);
        assert_eq!(libs.len(), 2, "expected both KMP artifacts resolved: {libs:?}");
        assert!(libs.iter().any(|l| l.coordinates.as_deref() == Some("androidx.lifecycle:lifecycle-viewmodel-android:2.11.0")));
        assert!(libs.iter().any(|l| l.coordinates.as_deref() == Some("io.ktor:ktor-client-core-jvm:3.6.1")));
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
        by_ga.insert(("com.ex".to_string(), "lib".to_string()), None);
        let libs_none = resolve_cached_libraries_in(&by_ga, root, &mut FxHashSet::default());
        assert_eq!(libs_none.len(), 1);
        assert_eq!(libs_none[0].coordinates.as_deref(), Some("com.ex:lib:1.9.0"));

        // Case B: version_opt = Some("2.0.0") (exact 2.0.0 is pom-only -> falls back to 1.9.0)
        by_ga.insert(("com.ex".to_string(), "lib".to_string()), Some("2.0.0".to_string()));
        let libs_exact = resolve_cached_libraries_in(&by_ga, root, &mut FxHashSet::default());
        assert_eq!(libs_exact.len(), 1);
        assert_eq!(libs_exact[0].coordinates.as_deref(), Some("com.ex:lib:1.9.0"));
    }
}

use crate::LibraryEntry;
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
#[cfg(test)]
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// A `platform(...)` / `enforcedPlatform(...)` coordinate.
///
/// The final flag is `true` for `enforcedPlatform`: both kinds are platforms for reporting, but
/// an enforced platform's constraints override a plain platform's for the same managed
/// coordinate (#557).
pub type PlatformCoordinate = (String, String, Option<String>, bool);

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
    // Keep the platform entry's real directory name (`android-37.0`) alongside the numeric
    // API level used for `android.jar` selection: the sources directory mirrors the platform
    // name, and reconstructing it from the truncated level misses `sources/android-37.0`.
    let mut candidates: Vec<(u32, String, PathBuf)> = Vec::new();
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
                    candidates.push((ver_num, name, jar));
                }
            }
        }
    }
    candidates.sort_by_key(|(v, _, _)| *v);

    let selected = if let Some(pref) = preferred_compile_sdk {
        candidates
            .iter()
            .find(|(v, _, _)| *v == pref)
            .or_else(|| candidates.last())
            .cloned()
    } else {
        candidates.last().cloned()
    };

    let (android_jar, sources_dir) = match selected {
        Some((ver, platform_name, jar)) => {
            let sources = sdk_root.join("sources");
            // Prefer the platform's exact directory name; keep the numeric name as a
            // fallback for SDKs whose `sources/` uses the truncated API level.
            let src = [platform_name.as_str(), &format!("android-{ver}")]
                .into_iter()
                .map(|name| sources.join(name))
                .find(|p| p.is_dir());
            (Some(jar), src)
        }
        None => (None, None),
    };

    (android_jar, sources_dir)
}

/// Android SDK discovery for a workspace, gated on whether it actually has an Android module.
///
/// A pure-JVM workspace must resolve `java.*` against the JDK, never against `android.jar`
/// stubs, even on a machine with an Android SDK installed (#426).
pub fn discover_android_sdk_for(
    workspace_root: &Path,
    preferred_compile_sdk: Option<u32>,
    has_android_module: bool,
) -> (Option<PathBuf>, Option<PathBuf>) {
    if !has_android_module {
        return (None, None);
    }
    discover_android_sdk(workspace_root, preferred_compile_sdk)
}

pub(crate) fn find_sdk_root(workspace_root: &Path) -> Option<PathBuf> {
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

/// Locate a JDK installation without starting a JVM.
///
/// `JAVA_HOME`/`JDK_HOME` win when set; otherwise the standard per-user, system-wide,
/// and package-manager locations are searched (macOS `JavaVirtualMachines`, Linux
/// `/usr/lib/jvm`, Homebrew `opt/openjdk*`). When several JDKs are installed the newest
/// one is preferred, deterministically.
pub fn discover_jdk_home() -> Option<PathBuf> {
    let get = |k: &str| std::env::var(k).ok();
    let home = get("HOME").map(PathBuf::from);
    discover_jdk_home_with(&get, home.as_deref())
}

fn discover_jdk_home_with(
    get_env: &dyn Fn(&str) -> Option<String>,
    home: Option<&Path>,
) -> Option<PathBuf> {
    // Explicit environment variables always win, in declaration order.
    for var in ["JAVA_HOME", "JDK_HOME"] {
        if let Some(val) = get_env(var) {
            let p = PathBuf::from(val);
            if is_jdk_home(&p) {
                return Some(p);
            }
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        candidates.extend(versioned_homes(
            &h.join("Library/Java/JavaVirtualMachines"),
            "Contents/Home",
        ));
        for base in ["/opt/homebrew/opt", "/usr/local/opt"] {
            candidates.extend(brew_jdk_homes(Path::new(base)));
        }
    }
    candidates.extend(versioned_homes(
        Path::new("/Library/Java/JavaVirtualMachines"),
        "Contents/Home",
    ));
    for base in ["/usr/lib/jvm", "/usr/java", "/opt/java"] {
        candidates.extend(versioned_homes(Path::new(base), ""));
    }

    // Deduplicate, keep only real JDK layouts, and prefer the newest release.
    let mut seen = FxHashSet::default();
    let mut valid: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|p| is_jdk_home(p) && seen.insert(p.clone()))
        .collect();
    valid.sort_by(|a, b| jdk_version(b).cmp(&jdk_version(a)).then_with(|| a.cmp(b)));
    valid.into_iter().next()
}

/// Every `<entry>/<suffix>` under `base`, sorted by entry name for determinism.
fn versioned_homes(base: &Path, suffix: &str) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    dirs.into_iter()
        .map(|d| if suffix.is_empty() { d } else { d.join(suffix) })
        .collect()
}

/// Homebrew kegs (`openjdk`, `openjdk@17`, `openjdk@21`, ...) expose the bundle under
/// `libexec/openjdk.jdk/Contents/Home`.
fn brew_jdk_homes(base: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(base) else {
        return Vec::new();
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("openjdk"))
        .map(|e| e.path())
        .collect();
    names.sort();
    names
        .into_iter()
        .map(|p| p.join("libexec/openjdk.jdk/Contents/Home"))
        .collect()
}

/// A directory is a JDK home when it carries classes we can index: `jmods/` (JDK 9+) or a
/// legacy `rt.jar` (JDK 8). A jimage-only image (`lib/modules` + launcher, e.g. a stripped
/// JRE) is deliberately rejected: [`jdk_class_sources`] cannot read it without a JVM, so
/// accepting it would let an unusable newest JDK shadow a usable older one (#425).
pub(crate) fn is_jdk_home(p: &Path) -> bool {
    p.is_dir()
        && (p.join("jmods").is_dir()
            || p.join("lib/rt.jar").is_file()
            || p.join("jre/lib/rt.jar").is_file())
}

/// Numeric JDK version from `release` (`JAVA_VERSION="17.0.21"`), falling back to digits
/// in the path. Used only to pick deterministically between multiple installed JDKs.
fn jdk_version(home: &Path) -> (u32, u32, u32) {
    let mut text = String::new();
    if let Ok(release) = std::fs::read_to_string(home.join("release")) {
        for line in release.lines() {
            if let Some(rest) = line.trim().strip_prefix("JAVA_VERSION=") {
                text = rest.trim_matches(['\"', '\'']).to_string();
                break;
            }
        }
    }
    if text.is_empty() {
        text = home.to_string_lossy().to_string();
    }
    let mut nums = text
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<u32>().ok());
    (
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
        nums.next().unwrap_or(0),
    )
}

/// JDK modules whose standard `java.*`/`javax.*` API is indexed for JVM workspaces.
/// `java.desktop` supplies `javax.swing`, `java.awt`, `javax.imageio` and `javax.print`;
/// the remaining `javax.*` modules are small and complete the JDK 9+ surface that a JDK 8
/// `rt.jar` already provided via [`JDK_SUBSET_PREFIXES`]. The subset filter still drops
/// JDK internals (`sun.*`, `jdk.internal.*`), so only the public API is materialized (#318).
const JDK_CORE_MODULES: &[&str] = &[
    "java.base",
    "java.compiler",
    "java.datatransfer",
    "java.desktop",
    "java.instrument",
    "java.logging",
    "java.management",
    "java.management.rmi",
    "java.naming",
    "java.net.http",
    "java.prefs",
    "java.rmi",
    "java.scripting",
    "java.security.jgss",
    "java.security.sasl",
    "java.smartcardio",
    "java.sql",
    "java.sql.rowset",
    "java.transaction.xa",
    "java.xml",
    "java.xml.crypto",
];

/// Packages kept from the JDK modules: the platform API surface, never JDK internals
/// (`sun.*`, `jdk.internal.*`, `com.sun.*` implementation classes).
const JDK_SUBSET_PREFIXES: &[&str] = &[
    "java/",
    "javax/",
    "org/w3c/dom/",
    "org/xml/sax/",
    "org/ietf/jgss/",
];

/// Bump whenever [`jdk_subset_includes`] or [`JDK_CORE_MODULES`] changes: the materialized
/// subset JAR is cached under a key that must encode the filter version.
const JDK_SUBSET_FILTER_VERSION: u32 = 3;

/// Materialized JDK core-API libraries for a workspace.
///
/// A JDK ships its classes as `jmods/*.jmod` (JDK 9+) or one giant `rt.jar` (JDK 8); both
/// are ZIP archives that also contain non-class payloads and, for jmods, every JDK internal.
/// Indexing them wholesale would add tens of thousands of classes to the binary index, so a
/// filtered subset JAR (standard `java.*`/`javax.*` API only) is materialized into the
/// shared user cache, mirroring [`discover_gradle_api_jars`]. Because a JDK subset is
/// workspace-independent, every workspace reuses the same cached JAR.
///
/// Returns an empty vector for JDK images that only ship `lib/modules` (a jimage, not a
/// ZIP archive): those cannot be read without a JVM or a full jimage parser.
pub fn jdk_library_entries(root: &Path, jdk_home: &Path) -> Vec<LibraryEntry> {
    let Some(subset) = materialize_jdk_subset(root, jdk_home) else {
        return Vec::new();
    };
    let (major, minor, patch) = jdk_version(jdk_home);
    vec![LibraryEntry {
        coordinates: Some(format!("jdk:core:{major}.{minor}.{patch}")),
        jar_path: subset,
        sources_jar: None,
    }]
}

/// JDK core-API libraries for a workspace, unless `android.jar` already supplies them.
///
/// `android.jar` contains the full `java.*`/`javax.*` surface, so indexing the JDK subset on
/// top of it would only duplicate thousands of classes and inflate startup/RSS. The decision
/// is keyed on the *actual* classpath (is `android.jar` present?), never on whether some
/// module merely looks Android: an Android workspace whose SDK could not be located still
/// needs the JDK subset, otherwise `java.*` stays unresolved (#222).
pub fn jdk_fallback_entries(
    root: &Path,
    jdk_home: Option<&Path>,
    android_jar: Option<&Path>,
) -> Vec<LibraryEntry> {
    if android_jar.is_some() {
        return Vec::new();
    }
    jdk_home
        .map(|jh| jdk_library_entries(root, jh))
        .unwrap_or_default()
}

fn jdk_class_sources(jdk_home: &Path) -> Vec<PathBuf> {
    let jmods = jdk_home.join("jmods");
    if jmods.is_dir() {
        return JDK_CORE_MODULES
            .iter()
            .map(|m| jmods.join(format!("{m}.jmod")))
            .filter(|p| p.is_file())
            .collect();
    }
    ["lib/rt.jar", "jre/lib/rt.jar"]
        .iter()
        .map(|rel| jdk_home.join(rel))
        .filter(|p| p.is_file())
        .collect()
}

fn jdk_subset_includes(name: &str) -> bool {
    let name = name.strip_prefix("classes/").unwrap_or(name);
    if !name.ends_with(".class") || name.ends_with("module-info.class") {
        return false;
    }
    JDK_SUBSET_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// Shared cache directory for materialized JAR subsets: `KNAV_CACHE_DIR`, then
/// `XDG_CACHE_HOME`, then `$HOME/.cache/knav`, falling back to the workspace's own
/// `.knav/cache`.
fn subset_cache_dir(root: &Path) -> PathBuf {
    if let Some(dir) = std::env::var_os("KNAV_CACHE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("knav");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache").join("knav");
    }
    root.join(".knav/cache")
}

fn materialize_jdk_subset(root: &Path, jdk_home: &Path) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};

    let sources = jdk_class_sources(jdk_home);
    let mut present: Vec<(&Path, std::fs::Metadata, u128)> = Vec::new();
    for src in &sources {
        let Ok(meta) = std::fs::metadata(src) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        present.push((src.as_path(), meta, mtime));
    }
    if present.is_empty() {
        return None;
    }

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "jdk-core".hash(&mut hasher);
    JDK_SUBSET_FILTER_VERSION.hash(&mut hasher);
    for (src, meta, mtime) in &present {
        src.file_name().hash(&mut hasher);
        meta.len().hash(&mut hasher);
        mtime.hash(&mut hasher);
    }
    let key = hasher.finish();

    // The JDK subset is workspace-independent, so it lives in the user cache and is shared by
    // every workspace (and every test binary). Fall back to the project cache when no home
    // directory is available.
    let mut cache = subset_cache_dir(root);
    if std::fs::create_dir_all(&cache).is_err() {
        cache = root.join(".knav/cache");
        std::fs::create_dir_all(&cache).ok()?;
    }
    let dest = cache.join(format!(
        "jdk-core-{key:016x}-v{JDK_SUBSET_FILTER_VERSION}-subset.jar"
    ));
    if dest.is_file() {
        return Some(dest);
    }

    // Unique per call so concurrent builders in the same process never share a temp path.
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = cache.join(format!(
        "jdk-core-{key:016x}-subset.jar.{}.{seq}.tmp",
        std::process::id()
    ));
    let out = std::fs::File::create(&tmp).ok()?;
    let mut zout = zip::ZipWriter::new(out);
    let opts = zip::write::SimpleFileOptions::default();
    let mut written: FxHashSet<String> = FxHashSet::default();
    for (src, _, _) in &present {
        let file = std::fs::File::open(src).ok()?;
        let mut zin = zip::ZipArchive::new(file).ok()?;
        for i in 0..zin.len() {
            let Ok(mut e) = zin.by_index(i) else { continue };
            if !e.is_file() {
                continue;
            }
            let raw = e.name().to_string();
            if !jdk_subset_includes(&raw) {
                continue;
            }
            let name = raw.strip_prefix("classes/").unwrap_or(&raw).to_string();
            if !written.insert(name.clone()) {
                continue;
            }
            zout.start_file(name, opts).ok()?;
            std::io::copy(&mut e, &mut zout).ok()?;
        }
    }
    zout.finish().ok()?;
    if std::fs::rename(&tmp, &dest).is_err() {
        // Another process may have won the race: reuse its complete artifact.
        let _ = std::fs::remove_file(&tmp);
        if !dest.is_file() {
            return None;
        }
    }
    Some(dest)
}

/// Local Maven repository (`.m2`) used for `mavenLocal()` dependencies.
///
/// `MAVEN_REPO_LOCAL`/`maven.repo.local` pin the repository itself, `MAVEN_USER_HOME` is the
/// Maven equivalent of `GRADLE_USER_HOME` (its repository lives under `repository/`), and the
/// default is `~/.m2/repository`.
pub fn maven_local_repository_dir() -> Option<PathBuf> {
    let candidate = std::env::var_os("MAVEN_REPO_LOCAL")
        .or_else(|| std::env::var_os("maven.repo.local"))
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("MAVEN_USER_HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join("repository"))
        })
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".m2").join("repository"))
        })?;
    if candidate.is_dir() {
        Some(candidate)
    } else {
        None
    }
}

fn gradle_user_home() -> Option<PathBuf> {
    std::env::var("GRADLE_USER_HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| PathBuf::from(h).join(".gradle"))
        })
}

pub fn gradle_cache_modules_dir() -> Option<PathBuf> {
    let dir = gradle_user_home()?.join("caches/modules-2/files-2.1");
    if dir.is_dir() { Some(dir) } else { None }
}

/// Filesystem roots consulted when a declared Maven coordinate is resolved.
///
/// This is the single description of "where artifacts can come from": the Gradle modules
/// cache is authoritative, `mavenLocal()` is the fallback, and the Android SDK / JDK /
/// Gradle distribution API are non-coordinate roots reported for availability only.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactRoots {
    pub android_sdk: Option<PathBuf>,
    pub jdk_home: Option<PathBuf>,
    pub gradle_modules: Option<PathBuf>,
    pub maven_local: Option<PathBuf>,
    pub gradle_home: Option<PathBuf>,
}

impl ArtifactRoots {
    /// Discover the roots for `workspace_root` (or the process defaults when `None`).
    pub fn discover(workspace_root: Option<&Path>) -> Self {
        Self {
            android_sdk: workspace_root.and_then(find_sdk_root),
            jdk_home: discover_jdk_home(),
            gradle_modules: gradle_cache_modules_dir(),
            maven_local: maven_local_repository_dir(),
            gradle_home: gradle_user_home(),
        }
    }

    /// The roots that exist on this machine, in a stable order.
    pub fn scanned_roots(&self) -> Vec<ScannedRoot> {
        let mut out = Vec::new();
        for (name, path) in [
            ("android_sdk", &self.android_sdk),
            ("jdk", &self.jdk_home),
            ("gradle_modules", &self.gradle_modules),
            ("maven_local", &self.maven_local),
            ("gradle_home", &self.gradle_home),
        ] {
            if let Some(path) = path {
                out.push(ScannedRoot {
                    name: name.to_string(),
                    path: path.clone(),
                });
            }
        }
        out
    }
}

/// One root that was inspected while resolving artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScannedRoot {
    pub name: String,
    pub path: PathBuf,
}

/// Which artifact root satisfied a coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArtifactRootKind {
    GradleModules,
    MavenLocal,
}

/// Declared/resolved/unresolved coordinates for one artifact root.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRootReport {
    pub name: String,
    pub path: PathBuf,
    pub declared: usize,
    pub resolved: usize,
    pub unresolved: Vec<String>,
    /// Requested coordinates satisfied by a different cached version (`requested -> actual`).
    #[serde(default)]
    pub version_substituted: Vec<String>,
}

/// Availability of declared Maven coordinates for a workspace.
///
/// Reported only: it explains missing binary symbols, it never changes which JARs are
/// selected for the binary index and it is never part of a benchmark score.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactResolution {
    pub declared: usize,
    pub resolved: usize,
    pub unresolved: Vec<String>,
    /// Requested coordinates satisfied by a different cached version (`requested -> actual`).
    /// They are reported here instead of `resolved`, so a version skew is never silent.
    #[serde(default)]
    pub version_substituted: Vec<String>,
    /// `platform(...)` / `enforcedPlatform(...)` coordinates. They are constraint platforms
    /// (BOMs), not libraries, so they never enter `declared`/`resolved`/`unresolved` (#554).
    #[serde(default)]
    pub platforms_declared: usize,
    /// Platforms whose POM was found and parses. A platform without a POM pins nothing.
    #[serde(default)]
    pub platforms_resolved: usize,
    #[serde(default)]
    pub platforms_unresolved: Vec<String>,
    /// Every declared `platform(...)` / `enforcedPlatform(...)` coordinate, sorted. The
    /// benchmark dependency warmer needs the BOM POMs to pin versionless transitives.
    #[serde(default)]
    pub platform_coordinates: Vec<String>,
    /// Coordinates whose cached POM or `.module` metadata exists but could not be read or
    /// parsed. The artifact itself may still resolve, but its transitive graph (or managed
    /// versions) is dropped, so this is reported instead of silently disappearing (#559).
    #[serde(default)]
    pub malformed: Vec<String>,
    /// Transitive coordinates whose dependency graph was skipped because their POM/module
    /// metadata was malformed (#559).
    #[serde(default)]
    pub skipped_transitive: Vec<String>,
    #[serde(default)]
    pub roots: Vec<ArtifactRootReport>,
    #[serde(default)]
    pub scanned_roots: Vec<ScannedRoot>,
}

/// Malformed-metadata diagnostics collected while resolving one coordinate set.
///
/// Kept separate from [`ArtifactResolution`] so the helpers deep in POM/module expansion can
/// report without knowing the final declared/resolved counters. Entries are deduplicated and
/// sorted before they reach the report, so filesystem or hash-map order never leaks out.
#[derive(Debug, Default)]
struct ArtifactDiagnostics {
    malformed: Vec<String>,
    skipped_transitive: Vec<String>,
}

impl ArtifactDiagnostics {
    fn malformed(&mut self, label: impl Into<String>) {
        self.malformed.push(label.into());
    }

    fn skipped_transitive(&mut self, label: impl Into<String>) {
        self.skipped_transitive.push(label.into());
    }

    fn finish(&mut self) {
        self.malformed.sort();
        self.malformed.dedup();
        self.skipped_transitive.sort();
        self.skipped_transitive.dedup();
    }
}

thread_local! {
    /// Report from the most recent coordinate resolution on this thread. Discovery runs on
    /// the caller's thread (never inside the rayon parse), so [`crate::WorkspaceModel::discover`]
    /// can drain it without racing another workspace.
    static LAST_ARTIFACT_RESOLUTION: RefCell<Option<ArtifactResolution>> = const { RefCell::new(None) };
}

fn record_artifact_resolution(report: ArtifactResolution) {
    LAST_ARTIFACT_RESOLUTION.with(|slot| *slot.borrow_mut() = Some(report));
}

/// Take the artifact report recorded by the most recent coordinate resolution on this thread.
///
/// Drained exactly once by [`crate::WorkspaceModel::discover`] / `discover_static_only`.
pub fn take_last_artifact_resolution() -> Option<ArtifactResolution> {
    LAST_ARTIFACT_RESOLUTION.with(|slot| slot.borrow_mut().take())
}

fn declared_label(group: &str, artifact: &str, version: Option<&str>) -> String {
    match version {
        Some(v) => format!("{group}:{artifact}:{v}"),
        None => format!("{group}:{artifact}"),
    }
}

/// Build the report from the declared coordinates and the artifacts that actually resolved.
///
/// The Gradle modules cache is authoritative, so the `maven_local` funnel only sees the
/// coordinates the Gradle cache missed - exactly the lookup order used by resolution.
fn build_artifact_resolution(
    coordinates: &[(String, String, Option<String>)],
    platforms: &FxHashSet<PlatformCoordinate>,
    cache_root: Option<&Path>,
    maven_root: Option<&Path>,
    resolved_via: &FxHashMap<((String, String), Option<String>), (ArtifactRootKind, String)>,
    bom_managed: &FxHashMap<(String, String), String>,
) -> ArtifactResolution {
    // Both platform kinds count as platforms for the report: ignore the enforced flag here.
    let platform_coords: FxHashSet<(String, String, Option<String>)> = platforms
        .iter()
        .map(|(g, a, v, _)| (g.clone(), a.clone(), v.clone()))
        .collect();
    let mut declared: Vec<(String, String, Option<String>)> = Vec::new();
    let mut seen = FxHashSet::default();
    for (g, a, v) in coordinates {
        if seen.insert((g.clone(), a.clone(), v.clone())) {
            declared.push((g.clone(), a.clone(), v.clone()));
        }
    }

    let mut report = ArtifactResolution::default();
    // A platform is satisfied when its POM is cached (that is what supplies the managed
    // versions). It never counts as a library, with or without a POM (#554).
    for coord in &declared {
        if !platform_coords.contains(coord) {
            continue;
        }
        let (g, a, v) = coord;
        report.platforms_declared += 1;
        let pom = match v {
            Some(version) => cache_root
                .and_then(|root| find_cached_pom(root, g, a, version))
                .or_else(|| maven_root.and_then(|root| find_cached_pom(root, g, a, version))),
            None => None,
        };
        if pom.is_some() {
            report.platforms_resolved += 1;
        } else {
            report
                .platforms_unresolved
                .push(declared_label(g, a, v.as_deref()));
        }
    }
    declared.retain(|coord| !platform_coords.contains(coord));
    report.platform_coordinates = platform_coords
        .iter()
        .map(|(g, a, v)| declared_label(g, a, v.as_deref()))
        .collect();
    report.platform_coordinates.sort();

    let mut gradle = cache_root.map(|path| ArtifactRootReport {
        name: "gradle_modules".to_string(),
        path: path.to_path_buf(),
        declared: declared.len(),
        ..ArtifactRootReport::default()
    });
    let mut maven = maven_root.map(|path| ArtifactRootReport {
        name: "maven_local".to_string(),
        path: path.to_path_buf(),
        ..ArtifactRootReport::default()
    });

    let mut missed_gradle: Vec<String> = Vec::new();
    for (g, a, v) in &declared {
        let label = declared_label(g, a, v.as_deref());
        report.declared += 1;
        // A versionless coordinate pinned by a `platform(...)` BOM resolves under the
        // pinned version, not under `None`: report it as resolved instead of unresolved.
        let effective_v = v
            .clone()
            .or_else(|| bom_managed.get(&(g.clone(), a.clone())).cloned());
        match resolved_via.get(&((g.clone(), a.clone()), effective_v)) {
            Some((root_kind, actual_label)) => {
                // The cache may satisfy a coordinate from another cached version. That is
                // useful (a nearby version beats no classes at all), but it is not the
                // requested version resolving, so it is reported separately (#555).
                let actual_version = actual_label
                    .rsplit_once(':')
                    .map(|(_, version)| version)
                    .unwrap_or(actual_label.as_str());
                let substituted = v.as_deref().is_some_and(|requested| {
                    requested != actual_version
                        && !(is_version_range(requested)
                            && version_satisfies_range(actual_version, requested))
                });
                if substituted {
                    let entry = format!("{label} -> {actual_version}");
                    report.version_substituted.push(entry.clone());
                    match *root_kind {
                        ArtifactRootKind::GradleModules => {
                            if let Some(root) = gradle.as_mut() {
                                root.version_substituted.push(entry);
                            }
                        }
                        ArtifactRootKind::MavenLocal => {
                            if let Some(root) = gradle.as_mut() {
                                root.unresolved.push(label.clone());
                            }
                            missed_gradle.push(label);
                            if let Some(root) = maven.as_mut() {
                                root.version_substituted.push(entry);
                            }
                        }
                    }
                } else {
                    report.resolved += 1;
                    match *root_kind {
                        ArtifactRootKind::GradleModules => {
                            if let Some(root) = gradle.as_mut() {
                                root.resolved += 1;
                            }
                        }
                        ArtifactRootKind::MavenLocal => {
                            if let Some(root) = gradle.as_mut() {
                                root.unresolved.push(label.clone());
                            }
                            missed_gradle.push(label);
                            if let Some(root) = maven.as_mut() {
                                root.resolved += 1;
                            }
                        }
                    }
                }
            }
            None => {
                report.unresolved.push(label.clone());
                if let Some(root) = gradle.as_mut() {
                    root.unresolved.push(label.clone());
                }
                missed_gradle.push(label);
            }
        }
    }
    if let Some(root) = maven.as_mut() {
        root.declared = missed_gradle.len();
        root.unresolved = missed_gradle
            .into_iter()
            .filter(|label| report.unresolved.contains(label))
            .collect();
    }
    report.roots.extend(gradle);
    report.roots.extend(maven);
    report
}

fn all_unresolved(
    coordinates: &[(String, String, Option<String>)],
    platforms: &FxHashSet<PlatformCoordinate>,
    roots: &ArtifactRoots,
) -> ArtifactResolution {
    let mut report = build_artifact_resolution(
        coordinates,
        platforms,
        roots.gradle_modules.as_deref(),
        roots.maven_local.as_deref(),
        &FxHashMap::default(),
        &FxHashMap::default(),
    );
    report.scanned_roots = roots.scanned_roots();
    report
}

/// Resolve declared Maven coordinates (`group:artifact:version` or `group:artifact`)
/// against the local Gradle cache without running Gradle or hitting the network.
///
/// This keeps the historical Android-first artifact selection. A workspace that knows it has
/// no Android module should call [`resolve_cached_libraries_for`] with `has_android_module =
/// false` so `-jvm` artifacts are preferred.
pub fn resolve_cached_libraries(
    coordinates: &[(String, String, Option<String>)],
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_for(coordinates, true)
}

/// [`resolve_cached_libraries`] with an explicit workspace platform decision.
///
/// `has_android_module` selects `android`/`androidJvm` Gradle Module Metadata variants (and
/// `-android` suffix probing) when true, and `jvm`/`standard-jvm` variants (`-jvm` first) when
/// false.
pub fn resolve_cached_libraries_for(
    coordinates: &[(String, String, Option<String>)],
    has_android_module: bool,
) -> Vec<LibraryEntry> {
    let roots = ArtifactRoots::discover(None);
    let Some(cache_root) = roots.gradle_modules.as_deref() else {
        record_artifact_resolution(all_unresolved(coordinates, &FxHashSet::default(), &roots));
        return Vec::new();
    };
    let (out, mut report) = resolve_cached_libraries_with_roots_reporting(
        coordinates,
        &FxHashSet::default(),
        cache_root,
        roots.maven_local.as_deref(),
        has_android_module,
    );
    report.scanned_roots = roots.scanned_roots();
    record_artifact_resolution(report);
    out
}

#[cfg(test)]
fn resolve_cached_libraries_with_root(
    coordinates: &[(String, String, Option<String>)],
    cache_root: &Path,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_with_roots(coordinates, cache_root, None)
}

#[cfg(test)]
fn resolve_cached_libraries_with_roots(
    coordinates: &[(String, String, Option<String>)],
    cache_root: &Path,
    maven_root: Option<&Path>,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_with_roots_reporting(
        coordinates,
        &FxHashSet::default(),
        cache_root,
        maven_root,
        true,
    )
    .0
}

/// Resolve coordinates and describe which declared ones were satisfied by which root.
/// The library selection is identical to [`resolve_cached_libraries_with_roots`].
fn resolve_cached_libraries_with_roots_reporting(
    coordinates: &[(String, String, Option<String>)],
    platforms: &FxHashSet<PlatformCoordinate>,
    cache_root: &Path,
    maven_root: Option<&Path>,
    has_android_module: bool,
) -> (Vec<LibraryEntry>, ArtifactResolution) {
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
        // Small, ubiquitous compile-time annotations/tooling APIs used by Gradle plugins.
        // `kotlin-gradle-plugin` pulls these transitively, but its POM graph is deliberately
        // skipped, so seed them directly from the local cache.
        ("org.jetbrains", "annotations"),
        ("org.jetbrains.kotlin", "kotlin-tooling-core"),
    ];
    for (g, a) in defaults {
        query.push((g.to_string(), a.to_string(), None));
    }

    // Merge explicit (catalog/module) coordinates with the default library list. Only explicit
    // entries expand cached `.pom` transitive dependencies. Every declared version of a
    // `group:artifact` is kept: collapsing them to one would report the others unresolved even
    // when they are cached (#556).
    let mut merged: FxHashMap<(String, String), Vec<(Option<String>, bool)>> =
        FxHashMap::default();
    for (g, a, v) in coordinates {
        let versions = merged.entry((g.clone(), a.clone())).or_default();
        match versions.iter_mut().find(|(declared, _)| declared == v) {
            Some(entry) => entry.1 = true,
            None => versions.push((v.clone(), true)),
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
        merged.entry((g, a)).or_insert_with(|| vec![(v, false)]);
    }

    // `platform(...)` / `enforcedPlatform(...)` BOMs pin versionless dependencies. Their POMs
    // have no JAR/AAR, so resolve them directly here before the artifact walk would otherwise
    // fall back to the newest cached version.
    let mut diagnostics = ArtifactDiagnostics::default();
    let bom = bom_managed_versions(
        coordinates,
        platforms,
        cache_root,
        maven_root,
        &mut diagnostics,
    );
    if !bom.is_empty() {
        for ((g, a), versions) in merged.iter_mut() {
            for (v, _) in versions.iter_mut() {
                if v.is_none() {
                    if let Some(pinned) = bom.get(&(g.clone(), a.clone())) {
                        *v = Some(pinned.clone());
                    }
                }
            }
        }
    }

    let mut resolved_via: FxHashMap<((String, String), Option<String>), (ArtifactRootKind, String)> =
        FxHashMap::default();
    let mut out = resolve_cached_libraries_multi_in(
        &merged,
        cache_root,
        maven_root,
        &mut seen_jars,
        &mut resolved_via,
        has_android_module,
        &bom,
        &mut diagnostics,
    );
    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    let mut report = build_artifact_resolution(
        coordinates,
        platforms,
        Some(cache_root),
        maven_root,
        &resolved_via,
        &bom,
    );
    diagnostics.finish();
    report.malformed = diagnostics.malformed;
    report.skipped_transitive = diagnostics.skipped_transitive;
    (out, report)
}

/// Package roots of compiler-plugin APIs in `kotlin-compiler-embeddable` that make the JAR part
/// of a project's semantic model (`ClassId`, `IrClass`, `KtFile`, `KtTokens`, `ClassDescriptor`,
/// `KotlinType`, ...).
///
/// Keep this to compiler-internal packages: build-tooling roots such as `gradle` and the
/// separately-artifacted `analysis` API are deliberately absent so ordinary Gradle scripts never
/// materialize the compiler subset.
///
/// `fir` is deliberately absent as well. FIR interfaces are the receiver types of workspace
/// extension functions in compiler plugins (Metro: `FirSession.metroFirBuiltIns`). Seeding a
/// *partial* FIR hierarchy resolves those receivers to binary symbols whose supertypes and
/// members are outside the per-JAR budget; extension dispatch then changes, which both drops
/// previously resolved extensions (`isNotEmpty`) and cascades new workspace resolutions. That
/// shifts the strict-resolution correctness sample the bench ratchet fingerprints (metro
/// `I4_negative_control` 41 -> 37), even though the raw KNAV Score rises. #243 is therefore
/// bounded to the lexer/descriptor/type roots, which keep the fingerprint stable.
const KOTLIN_COMPILER_IMPORT_ROOTS: &[&str] = &[
    "ir",
    "name",
    "psi",
    "resolve",
    "config",
    "cli",
    "backend",
    "lexer",
    "descriptors",
    "types",
];

/// Imported package roots that pull otherwise-excluded build-tooling JARs into the project.
///
/// Cached `kotlin-compiler-embeddable`, `intellij-core` and `hamcrest-core` JARs contain tens of
/// thousands of classes and are only meaningful to projects that actually import their packages.
/// Detecting those imports keeps the binary index proportional to real usage instead of eagerly
/// doubling it (the reverted #144/#145/#146 attempt).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopedImportRoots {
    /// Slash-separated package roots imported from `intellij-core` (`com/intellij/psi`).
    pub intellij: Vec<String>,
    /// Fully qualified types imported from `intellij-core` (`com/intellij/psi/PsiMethod`).
    /// These are indexed first when the per-JAR class budget is applied.
    pub intellij_types: Vec<String>,
    /// Slash-separated package roots imported from `kotlin-compiler-embeddable`
    /// (`org/jetbrains/kotlin/ir`).
    pub kotlin_compiler: Vec<String>,
    /// Fully qualified types imported from `kotlin-compiler-embeddable`.
    pub kotlin_compiler_types: Vec<String>,
    /// `org.hamcrest.*` is imported (the JAR is tiny, so the whole package is indexed).
    pub hamcrest: bool,
}

impl ScopedImportRoots {
    pub fn is_empty(&self) -> bool {
        self.intellij.is_empty() && self.kotlin_compiler.is_empty() && !self.hamcrest
    }
}

/// Scan the workspace's Kotlin/Java sources for imports of the scoped tooling APIs.
///
/// Only `import` lines are inspected, each file is read once, and the scan is bounded by source
/// bytes - it never opens the cached JARs. Generated sources (which dwarf handwritten code and
/// never import IDE/compiler APIs in practice) are skipped by size. The result is cached in
/// `.knav/cache/scoped_imports.json` against the exact file manifest, so a warm start that
/// only changes unrelated source bodies reads no source file at all.
pub fn detect_scoped_imports<'a>(
    root: &Path,
    source_dirs: impl IntoIterator<Item = &'a Path>,
) -> ScopedImportRoots {
    const MAX_SCANNED_FILE_BYTES: u64 = 4 * 1024 * 1024;

    // Nested/overlapping source dirs (e.g. `src/main` and `src/main/kotlin`) would otherwise be
    // walked and parsed twice; keep only the outermost roots.
    let mut roots: Vec<&Path> = source_dirs.into_iter().filter(|d| d.is_dir()).collect();
    roots.sort_unstable();
    let mut deduped: Vec<&Path> = Vec::with_capacity(roots.len());
    for dir in roots {
        if !deduped.iter().any(|kept| dir.starts_with(kept)) {
            deduped.push(dir);
        }
    }

    // The walk has to happen on every start to notice added/removed files, but the file
    // contents only change when a stamp changes: keep the previous scan result keyed by the
    // exact file manifest so warm startup reads no source file at all.
    let cache_path = root.join(".knav/cache/scoped_imports.json");
    let manifest: Vec<ScopedFileStamp> = {
        let mut files: Vec<ScopedFileStamp> = deduped
            .par_iter()
            .map(|dir| {
                let mut local = Vec::new();
                for entry in WalkDir::new(dir)
                    .follow_links(false)
                    .into_iter()
                    .filter_map(|e| e.ok())
                    .filter(|entry| entry.file_type().is_file())
                {
                    let path = entry.path();
                    if !matches!(
                        path.extension().and_then(|e| e.to_str()).unwrap_or(""),
                        "kt" | "java" | "kts"
                    ) {
                        continue;
                    }
                    let Some(stamp) = scoped_file_stamp(path) else {
                        continue;
                    };
                    if stamp.size > MAX_SCANNED_FILE_BYTES {
                        continue;
                    }
                    local.push(ScopedFileStamp {
                        path: path.to_path_buf(),
                        ..stamp
                    });
                }
                local
            })
            .flatten()
            .collect();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
    };
    if let Some(cached) = load_scoped_import_cache(&cache_path, &manifest) {
        return cached;
    }

    // Read each source file in parallel; the kept roots are disjoint, so the per-file
    // results merge to the same set as a global sort+dedup.
    let scanned: Vec<ScopedImportRoots> = manifest
        .par_iter()
        .map(|file| scan_scoped_imports_in_file(&file.path))
        .collect();
    let mut roots = ScopedImportRoots::default();
    for found in scanned {
        roots.intellij.extend(found.intellij);
        roots.intellij_types.extend(found.intellij_types);
        roots.kotlin_compiler.extend(found.kotlin_compiler);
        roots
            .kotlin_compiler_types
            .extend(found.kotlin_compiler_types);
        roots.hamcrest |= found.hamcrest;
    }
    roots.intellij.sort_unstable();
    roots.intellij.dedup();
    roots.kotlin_compiler.sort_unstable();
    roots.kotlin_compiler.dedup();
    roots.intellij_types.sort_unstable();
    roots.intellij_types.dedup();
    roots.kotlin_compiler_types.sort_unstable();
    roots.kotlin_compiler_types.dedup();
    save_scoped_import_cache(&cache_path, &manifest, &roots);
    roots
}

/// Format version of `.knav/cache/scoped_imports.json`.
const SCOPED_IMPORT_CACHE_VERSION: u32 = 1;

/// Stat stamp of one scanned source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ScopedFileStamp {
    path: PathBuf,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    ctime_secs: u64,
    ctime_nanos: u32,
    inode: u64,
}

impl ScopedFileStamp {
    /// Whether the stamp alone can prove the file unchanged. Without ctime/inode or with
    /// coarse timestamps a same-size rewrite inside one tick is invisible, so the cache is
    /// simply not used in that case.
    fn is_trusted(&self) -> bool {
        self.ctime_secs != 0
            && self.inode != 0
            && self.mtime_nanos != 0
            && self.ctime_nanos != 0
    }
}

fn scoped_file_stamp(path: &Path) -> Option<ScopedFileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let (ctime_secs, ctime_nanos, inode) = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                meta.ctime().max(0) as u64,
                meta.ctime_nsec().max(0) as u32,
                meta.ino(),
            )
        }
        #[cfg(not(unix))]
        {
            let _ = &meta;
            (0, 0, 0)
        }
    };
    Some(ScopedFileStamp {
        path: path.to_path_buf(),
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        ctime_secs,
        ctime_nanos,
        inode,
    })
}

#[derive(Serialize, Deserialize)]
struct ScopedImportCache {
    version: u32,
    files: Vec<ScopedFileStamp>,
    result: ScopedImportRoots,
}

fn load_scoped_import_cache(
    cache_path: &Path,
    manifest: &[ScopedFileStamp],
) -> Option<ScopedImportRoots> {
    let bytes = std::fs::read(cache_path).ok()?;
    let cache: ScopedImportCache = serde_json::from_slice(&bytes).ok()?;
    if cache.version != SCOPED_IMPORT_CACHE_VERSION
        || cache.files.len() != manifest.len()
        || !cache.files.iter().zip(manifest).all(|(a, b)| a == b)
        || !manifest.iter().all(ScopedFileStamp::is_trusted)
    {
        return None;
    }
    Some(cache.result)
}

fn save_scoped_import_cache(
    cache_path: &Path,
    manifest: &[ScopedFileStamp],
    result: &ScopedImportRoots,
) {
    if !manifest.iter().all(ScopedFileStamp::is_trusted) {
        return;
    }
    let Some(parent) = cache_path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let cache = ScopedImportCache {
        version: SCOPED_IMPORT_CACHE_VERSION,
        files: manifest.to_vec(),
        result: result.clone(),
    };
    let Ok(bytes) = serde_json::to_vec(&cache) else {
        return;
    };
    let tmp = cache_path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(&tmp, cache_path);
    }
}

fn scan_scoped_imports_in_file(path: &Path) -> ScopedImportRoots {
    // Callers cap the file size (`MAX_SCANNED_FILE_BYTES`), and only the header matters:
    // reading the whole file in one syscall and scanning it in place avoids the per-line
    // `String` allocation of `BufRead::lines` on the warm-startup hot path.
    let Ok(bytes) = std::fs::read(path) else {
        return ScopedImportRoots::default();
    };
    scan_scoped_imports_in_bytes(&bytes)
}

/// Allocation-free equivalent of [`scan_scoped_imports_in_reader`] over an in-memory file.
fn scan_scoped_imports_in_bytes(bytes: &[u8]) -> ScopedImportRoots {
    const MAX_HEADER_BYTES: usize = 64 * 1024;

    let mut found = ScopedImportRoots::default();
    let mut header_bytes = 0usize;
    let mut seen_import = false;
    for raw in bytes.split(|&b| b == b'\n') {
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        let len = line.len() + 1;
        let trimmed = trim_ascii_start(line);
        if let Some(rest) = trimmed.strip_prefix(b"import ") {
            let Ok(rest) = std::str::from_utf8(rest) else {
                break;
            };
            seen_import = true;
            header_bytes = header_bytes.saturating_add(len);
            record_scoped_import(rest, &mut found);
            continue;
        }
        header_bytes = header_bytes.saturating_add(len);
        let is_header = trimmed.is_empty()
            || trimmed.starts_with(b"//")
            || trimmed.starts_with(b"/*")
            || trimmed.starts_with(b"*")
            || trimmed.starts_with(b"package")
            || trimmed.starts_with(b"@")
            || trimmed.starts_with(b"#!");
        if is_header {
            if !seen_import && header_bytes > MAX_HEADER_BYTES {
                break;
            }
            continue;
        }
        break;
    }
    found
}

fn trim_ascii_start(mut bytes: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = bytes {
        if !first.is_ascii_whitespace() {
            break;
        }
        bytes = rest;
    }
    bytes
}

/// Stream a source file line by line instead of loading it whole: only the import block is
/// interesting, and generated/legacy sources can be megabytes with a tiny header. Reading stops
/// as soon as the header ends, so a huge body after the imports is never consumed (#382).
#[cfg(test)]
fn scan_scoped_imports_in_reader<R: BufRead>(reader: R) -> ScopedImportRoots {
    // Guard pathological header-less files (e.g. a multi-megabyte comment block).
    const MAX_HEADER_BYTES: usize = 64 * 1024;

    let mut found = ScopedImportRoots::default();
    let mut header_bytes = 0usize;
    let mut seen_import = false;
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        header_bytes = header_bytes.saturating_add(line.len() + 1);
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("import ") {
            seen_import = true;
            record_scoped_import(rest, &mut found);
            continue;
        }
        // Still inside the file header: comments, the package clause, file annotations, or a
        // shebang. Blank lines between imports are normal Kotlin/Java formatting.
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
            || trimmed.starts_with("package")
            || trimmed.starts_with('@')
            || trimmed.starts_with("#!")
        {
            if !seen_import && header_bytes > MAX_HEADER_BYTES {
                break;
            }
            continue;
        }
        // A declaration (or any other statement) starts here: imports cannot follow it.
        break;
    }
    found
}

fn record_scoped_import(rest: &str, found: &mut ScopedImportRoots) {
    let fqn = rest
        .split(|c: char| c.is_whitespace() || c == ';' || c == '*')
        .next()
        .unwrap_or("")
        .trim_end_matches('.');
    let segs: Vec<&str> = fqn.split('.').filter(|s| !s.is_empty()).collect();
    if segs.len() >= 3 && segs[0] == "com" && segs[1] == "intellij" {
        found.intellij.push(segs[..3].join("/"));
        if segs
            .last()
            .is_some_and(|s| s.starts_with(|c: char| c.is_uppercase()))
        {
            found.intellij_types.push(segs.join("/"));
        }
    } else if segs.len() >= 4
        && segs[0] == "org"
        && segs[1] == "jetbrains"
        && segs[2] == "kotlin"
        && KOTLIN_COMPILER_IMPORT_ROOTS.contains(&segs[3])
    {
        found.kotlin_compiler.push(segs[..4].join("/"));
        if segs
            .last()
            .is_some_and(|s| s.starts_with(|c: char| c.is_uppercase()))
        {
            found.kotlin_compiler_types.push(segs.join("/"));
        }
    } else if segs.len() >= 2 && segs[0] == "org" && segs[1] == "hamcrest" {
        found.hamcrest = true;
    }
}

/// Resolve declared/default libraries plus the project-scoped subsets of cached tooling JARs.
pub fn resolve_cached_libraries_scoped(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    scopes: &ScopedImportRoots,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_scoped_for(root, coordinates, scopes, true)
}

/// [`resolve_cached_libraries_scoped`] that also knows which coordinates are
/// `platform(...)` BOMs, so they are reported as platforms instead of unresolved libraries.
pub fn resolve_cached_libraries_scoped_with_platforms(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    scopes: &ScopedImportRoots,
    platforms: &FxHashSet<PlatformCoordinate>,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_scoped_for_with_platforms(root, coordinates, scopes, true, platforms)
}

/// [`resolve_cached_libraries_scoped`] with an explicit workspace platform decision.
pub fn resolve_cached_libraries_scoped_for(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    scopes: &ScopedImportRoots,
    has_android_module: bool,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_scoped_for_with_platforms(
        root,
        coordinates,
        scopes,
        has_android_module,
        &FxHashSet::default(),
    )
}

/// [`resolve_cached_libraries_scoped_for`] with the workspace's platform coordinates.
pub fn resolve_cached_libraries_scoped_for_with_platforms(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    scopes: &ScopedImportRoots,
    has_android_module: bool,
    platforms: &FxHashSet<PlatformCoordinate>,
) -> Vec<LibraryEntry> {
    let roots = ArtifactRoots::discover(Some(root));
    let Some(cache_root) = roots.gradle_modules.as_deref() else {
        record_artifact_resolution(all_unresolved(coordinates, platforms, &roots));
        return Vec::new();
    };
    let (out, mut report) = resolve_cached_libraries_scoped_reporting(
        root,
        coordinates,
        platforms,
        cache_root,
        roots.maven_local.as_deref(),
        scopes,
        has_android_module,
    );
    report.scanned_roots = roots.scanned_roots();
    record_artifact_resolution(report);
    out
}

#[cfg(test)]
fn resolve_cached_libraries_scoped_with_root(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    cache_root: &Path,
    scopes: &ScopedImportRoots,
) -> Vec<LibraryEntry> {
    resolve_cached_libraries_scoped_with_roots(root, coordinates, cache_root, None, scopes)
}

#[cfg(test)]
fn resolve_cached_libraries_scoped_with_roots(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    cache_root: &Path,
    maven_root: Option<&Path>,
    scopes: &ScopedImportRoots,
) -> Vec<LibraryEntry> {
    let (out, mut report) = resolve_cached_libraries_scoped_reporting(
        root,
        coordinates,
        &FxHashSet::default(),
        cache_root,
        maven_root,
        scopes,
        true,
    );
    report.scanned_roots = ArtifactRoots::discover(Some(root)).scanned_roots();
    record_artifact_resolution(report);
    out
}

fn resolve_cached_libraries_scoped_reporting(
    root: &Path,
    coordinates: &[(String, String, Option<String>)],
    platforms: &FxHashSet<PlatformCoordinate>,
    cache_root: &Path,
    maven_root: Option<&Path>,
    scopes: &ScopedImportRoots,
    has_android_module: bool,
) -> (Vec<LibraryEntry>, ArtifactResolution) {
    let (mut out, report) = resolve_cached_libraries_with_roots_reporting(
        coordinates,
        platforms,
        cache_root,
        maven_root,
        has_android_module,
    );
    if scopes.is_empty() {
        return (out, report);
    }
    let mut seen: FxHashSet<PathBuf> = out.iter().map(|l| l.jar_path.clone()).collect();

    push_scoped_subset(
        root,
        cache_root,
        "com.android.tools.external.com-intellij",
        "intellij-core",
        &slash_terminated(&scopes.intellij),
        &scopes.intellij_types,
        &mut out,
        &mut seen,
    );
    push_scoped_subset(
        root,
        cache_root,
        "org.jetbrains.kotlin",
        "kotlin-compiler-embeddable",
        &slash_terminated(&scopes.kotlin_compiler),
        &scopes.kotlin_compiler_types,
        &mut out,
        &mut seen,
    );
    let hamcrest = if scopes.hamcrest {
        vec!["org/hamcrest/".to_string()]
    } else {
        Vec::new()
    };
    push_scoped_subset(
        root,
        cache_root,
        "org.hamcrest",
        "hamcrest-core",
        &hamcrest,
        &[],
        &mut out,
        &mut seen,
    );

    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    (out, report)
}

fn slash_terminated(prefixes: &[String]) -> Vec<String> {
    prefixes.iter().map(|p| format!("{p}/")).collect()
}

/// Materialize (or reuse) the `prefixes` subset of a cached JAR as a standalone JAR.
fn push_scoped_subset(
    root: &Path,
    cache_root: &Path,
    group: &str,
    artifact: &str,
    prefixes: &[String],
    priority_types: &[String],
    out: &mut Vec<LibraryEntry>,
    seen: &mut FxHashSet<PathBuf>,
) {
    if prefixes.is_empty() {
        return;
    }
    let Some((ver, bin, sources)) = find_scoped_artifact(cache_root, group, artifact) else {
        return;
    };
    // An explicitly declared coordinate already indexes the full JAR: a subset would only
    // duplicate its classes.
    if out.iter().any(|l| l.jar_path == bin) {
        return;
    }
    let Some(subset) = materialize_scoped_subset(root, &bin, artifact, prefixes, priority_types)
    else {
        return;
    };
    if seen.insert(subset.clone()) {
        out.push(LibraryEntry {
            coordinates: Some(format!("{group}:{artifact}:{ver}-scoped")),
            jar_path: subset,
            sources_jar: sources,
        });
    }
}

/// Locate a cached artifact's primary JAR without opening the archive.
///
/// [`find_artifact_files`] validates bytecode by parsing every candidate JAR's central directory,
/// which costs tens of milliseconds for the huge tooling JARs this subsetting targets. The scoped
/// artifacts are known-good JARs, so a filename-based lookup is enough.
fn find_scoped_artifact(
    cache_root: &Path,
    group: &str,
    artifact: &str,
) -> Option<(String, PathBuf, Option<PathBuf>)> {
    let artifact_dir = cache_root.join(group).join(artifact);
    if !artifact_dir.is_dir() {
        return None;
    }
    for (ver, vdir) in sorted_version_dirs(&artifact_dir, None) {
        let mut bin: Option<PathBuf> = None;
        let mut sources: Option<PathBuf> = None;
        for hash_entry in std::fs::read_dir(&vdir).ok()?.flatten() {
            if !hash_entry.path().is_dir() {
                continue;
            }
            for f in std::fs::read_dir(hash_entry.path()).ok()?.flatten() {
                let fname = f.file_name().to_string_lossy().to_string();
                if fname.ends_with("-sources.jar") && !fname.contains("-samples-sources.jar") {
                    sources = Some(f.path());
                } else if fname.ends_with(".jar") && !is_auxiliary_jar(&fname, &f.path()) {
                    let exact = fname == format!("{artifact}-{ver}.jar");
                    let replace = match &bin {
                        None => true,
                        Some(prev) => {
                            exact
                                || (!prev
                                    .file_name()
                                    .map(|n| n.to_string_lossy() == format!("{artifact}-{ver}.jar"))
                                    .unwrap_or(false)
                                    && std::fs::metadata(f.path()).map_or(0, |m| m.len())
                                        > std::fs::metadata(prev).map_or(0, |m| m.len()))
                        }
                    };
                    if replace {
                        bin = Some(f.path());
                    }
                }
            }
        }
        if let Some(bin) = bin {
            return Some((ver, bin, sources));
        }
    }
    None
}

/// Bump whenever [`scoped_subset_includes`], the prefix selection or the class budget changes:
/// materialized subsets are cached by a hash of the source JAR metadata and the prefixes.
const SCOPED_SUBSET_FILTER_VERSION: u32 = 5;

/// Upper bound on materialized classes per scoped JAR.
///
/// The full JARs add tens of thousands of classes and blow the startup/RSS budget (the reverted
/// eager seeding doubled NowInAndroid's binary index). Entries are sorted by name before the
/// budget is applied, which keeps the public API types - `PsiElement` sorts before
/// `PsiElementVisitor` and `PsiMethodImpl` - and bounds the warm-start deserialization cost.
const MAX_SCOPED_CLASSES_PER_JAR: usize = 256;

fn scoped_subset_includes(name: &str, prefixes: &[String]) -> bool {
    name.ends_with(".class")
        && !name.ends_with("module-info.class")
        && prefixes.iter().any(|p| name.starts_with(p.as_str()))
}

fn materialize_scoped_subset(
    root: &Path,
    src: &Path,
    label: &str,
    prefixes: &[String],
    priority_types: &[String],
) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};

    let meta = std::fs::metadata(src).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "scoped-subset".hash(&mut hasher);
    SCOPED_SUBSET_FILTER_VERSION.hash(&mut hasher);
    label.hash(&mut hasher);
    meta.len().hash(&mut hasher);
    mtime.hash(&mut hasher);
    prefixes.hash(&mut hasher);
    priority_types.hash(&mut hasher);
    MAX_SCOPED_CLASSES_PER_JAR.hash(&mut hasher);
    let key = hasher.finish();

    let mut cache = subset_cache_dir(root);
    if std::fs::create_dir_all(&cache).is_err() {
        cache = root.join(".knav/cache");
        std::fs::create_dir_all(&cache).ok()?;
    }
    let dest = cache.join(format!(
        "{label}-{key:016x}-v{SCOPED_SUBSET_FILTER_VERSION}-subset.jar"
    ));
    if dest.is_file() {
        return Some(dest);
    }

    // Unique per call so concurrent builders in the same process never share a temp path.
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = cache.join(format!(
        "{label}-{key:016x}-subset.jar.{}.{seq}.tmp",
        std::process::id()
    ));
    let out = std::fs::File::create(&tmp).ok()?;
    let mut zout = zip::ZipWriter::new(out);
    let opts = zip::write::SimpleFileOptions::default();
    {
        let file = std::fs::File::open(src).ok()?;
        let mut zin = zip::ZipArchive::new(file).ok()?;
        let mut selected: Vec<String> = zin
            .file_names()
            .filter(|n| scoped_subset_includes(n, prefixes))
            .map(str::to_string)
            .collect();
        // Imported types first (their members/definition must resolve), then the rest of the
        // package alphabetically so the budget keeps the public API surface.
        let is_priority = |name: &str| {
            let normalized = name
                .trim_end_matches(".class")
                .replace('/', ".")
                .replace('$', ".");
            priority_types
                .iter()
                .any(|t| t.replace('/', ".") == normalized)
        };
        selected.sort_by(|a, b| is_priority(b).cmp(&is_priority(a)).then_with(|| a.cmp(b)));
        selected.dedup();
        selected.truncate(MAX_SCOPED_CLASSES_PER_JAR);
        for name in selected {
            let Ok(mut e) = zin.by_name(&name) else {
                continue;
            };
            if !e.is_file() {
                continue;
            }
            zout.start_file(name, opts).ok()?;
            std::io::copy(&mut e, &mut zout).ok()?;
        }
    }
    zout.finish().ok()?;
    if std::fs::rename(&tmp, &dest).is_err() {
        // Another process may have won the race: reuse its complete artifact.
        let _ = std::fs::remove_file(&tmp);
        if !dest.is_file() {
            return None;
        }
    }
    Some(dest)
}

/// One pending POM-expansion node.
///
/// Ordering is `(rank, hop, seq)`: `rank == 0` is an `api`/`compile` edge (or a declared seed),
/// `rank == 1` is an `implementation`/`runtime` edge. A lower rank always wins, so a 3-hop
/// `compile` chain is expanded before 64 `runtime` decoys; `seq` makes the order total and
/// deterministic instead of depending on hash-map iteration.
struct PomQueueEntry {
    rank: u8,
    hop: u8,
    seq: u64,
    group: String,
    artifact: String,
    version: Option<String>,
    can_expand: bool,
}

impl PartialEq for PomQueueEntry {
    fn eq(&self, other: &Self) -> bool {
        (self.rank, self.hop, self.seq) == (other.rank, other.hop, other.seq)
    }
}
impl Eq for PomQueueEntry {}
impl PartialOrd for PomQueueEntry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for PomQueueEntry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Reversed for a min-heap: `BinaryHeap` pops the greatest element.
        other
            .rank
            .cmp(&self.rank)
            .then(other.hop.cmp(&self.hop))
            .then(other.seq.cmp(&self.seq))
    }
}

/// Lightweight Gradle Module Metadata (`.module`, JSON format 1.1) reader.
///
/// Modern KMP/AndroidX/Compose publications describe their platform artifacts as variants
/// (`android`, `jvm`, ...) and may redirect the root component to a platform-specific module
/// with `available-at`. Reading that metadata is what lets `knav` pick the right artifact
/// without guessing `-android`/`-jvm` suffixes, and it exposes `dependencyConstraints` that
/// behave like a BOM's managed versions.
mod gradle_module_meta {
    use super::{find_artifact_files, sorted_hash_dirs, sorted_version_dirs};
    use std::path::{Path, PathBuf};

    /// Upper bound on `available-at` redirects (root module -> platform module -> ...).
    const MAX_AVAILABLE_AT_DEPTH: u8 = 4;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Platform {
        Android,
        Jvm,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Coordinates {
        pub group: String,
        pub module: String,
        pub version: String,
    }

    #[derive(Debug, Clone, Default)]
    pub(super) struct ModuleMeta {
        pub variants: Vec<Variant>,
    }

    #[derive(Debug, Clone, Default)]
    pub(super) struct Variant {
        pub name: String,
        pub platform: Option<Platform>,
        pub usage: Option<String>,
        pub files: Vec<FileRef>,
        pub dependencies: Vec<Dependency>,
        pub constraints: Vec<Dependency>,
        pub available_at: Option<Coordinates>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct FileRef {
        pub name: String,
        pub url: String,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) struct Dependency {
        pub group: String,
        pub module: String,
        pub version: Option<String>,
        pub api: bool,
    }

    /// Outcome of looking for a `.module` file. `Unusable` is a soft miss: the caller must
    /// still fall back to suffix probing, because metadata that selects nothing locally must
    /// never hide an artifact that probing would have found (#482).
    pub(super) enum ModuleLookup {
        NoModule,
        Resolved(ResolvedModule),
        Unusable,
    }

    pub(super) struct ResolvedModule {
        pub coordinates: Coordinates,
        pub version_dir: PathBuf,
        pub binary: PathBuf,
        pub sources: Option<PathBuf>,
        /// Base artifacts kept alongside an `available-at` redirect, with their coordinate
        /// label. The redirect is additive: a platform module must not hide the classes that
        /// the original artifact already had cached (#482).
        pub additional: Vec<(PathBuf, String)>,
        pub dependencies: Vec<((String, String), Option<String>, bool)>,
        pub constraints: Vec<((String, String), String)>,
    }

    fn attribute<'a>(attributes: &'a serde_json::Value, key: &str) -> Option<&'a str> {
        attributes.get(key).and_then(|v| v.as_str())
    }

    /// Platform classification from the variant attributes, with a conservative name fallback
    /// for fixtures/publications that predate the standard attribute set.
    fn variant_platform(attributes: &serde_json::Value, name: &str) -> Option<Platform> {
        let kotlin_platform = attribute(attributes, "org.jetbrains.kotlin.platform.type");
        let jvm_environment = attribute(attributes, "org.gradle.jvm.environment");
        if kotlin_platform == Some("androidJvm") || jvm_environment == Some("android") {
            return Some(Platform::Android);
        }
        if matches!(kotlin_platform, Some("jvm")) || jvm_environment == Some("standard-jvm") {
            return Some(Platform::Jvm);
        }
        let lower = name.to_ascii_lowercase();
        if lower.contains("android") {
            Some(Platform::Android)
        } else if lower.contains("jvm") || lower.contains("desktop") {
            Some(Platform::Jvm)
        } else {
            None
        }
    }

    fn dependency(value: &serde_json::Value, api: bool) -> Option<Dependency> {
        let group = value.get("group")?.as_str()?.to_string();
        let module = value.get("module")?.as_str()?.to_string();
        let version = match value.get("version") {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Object(o)) => {
                o.get("requires").and_then(|v| v.as_str()).map(str::to_string)
            }
            _ => None,
        };
        Some(Dependency {
            group,
            module,
            version,
            api,
        })
    }

    /// Parse Gradle Module Metadata format 1.1 (unknown fields are ignored).
    pub(super) fn parse(bytes: &[u8]) -> Option<ModuleMeta> {
        let root: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let format = root.get("formatVersion").and_then(|v| v.as_str());
        if !matches!(format, Some("1.0") | Some("1.1")) {
            return None;
        }
        let variants = root.get("variants")?.as_array()?;
        let mut parsed = Vec::with_capacity(variants.len());
        for variant in variants {
            let name = variant
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let attributes = variant
                .get("attributes")
                .cloned()
                .unwrap_or(serde_json::Value::Null);
            let usage = attribute(&attributes, "org.gradle.usage").map(str::to_string);
            let api = !matches!(usage.as_deref(), Some("java-runtime") | Some("kotlin-runtime"));
            let files = variant
                .get("files")
                .and_then(|v| v.as_array())
                .map(|files| {
                    files
                        .iter()
                        .filter_map(|f| {
                            Some(FileRef {
                                name: f.get("name")?.as_str()?.to_string(),
                                url: f.get("url")?.as_str()?.to_string(),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            let dependencies = variant
                .get("dependencies")
                .and_then(|v| v.as_array())
                .map(|deps| deps.iter().filter_map(|d| dependency(d, api)).collect())
                .unwrap_or_default();
            let constraints = variant
                .get("dependencyConstraints")
                .and_then(|v| v.as_array())
                .map(|deps| deps.iter().filter_map(|d| dependency(d, api)).collect())
                .unwrap_or_default();
            let available_at = variant.get("available-at").and_then(|at| {
                Some(Coordinates {
                    group: at.get("group")?.as_str()?.to_string(),
                    module: at.get("module")?.as_str()?.to_string(),
                    version: at.get("version")?.as_str()?.to_string(),
                })
            });
            parsed.push(Variant {
                name: name.clone(),
                platform: variant_platform(&attributes, &name),
                usage,
                files,
                dependencies,
                constraints,
                available_at,
            });
        }
        Some(ModuleMeta { variants: parsed })
    }

    fn usage_rank(usage: Option<&str>) -> u8 {
        match usage {
            Some("java-api") => 0,
            Some("kotlin-api") => 1,
            Some("java-runtime") => 2,
            Some("kotlin-runtime") => 3,
            _ => 4,
        }
    }

    /// Pick the variant for a platform, preferring the compile (`api`) view. Ties break on the
    /// variant name so the choice never depends on JSON ordering.
    pub(super) fn select_variant(meta: &ModuleMeta, platform: Platform) -> Option<Variant> {
        let mut candidates: Vec<&Variant> = meta
            .variants
            .iter()
            .filter(|v| v.platform == Some(platform))
            .collect();
        candidates.sort_by(|a, b| {
            usage_rank(a.usage.as_deref())
                .cmp(&usage_rank(b.usage.as_deref()))
                .then_with(|| a.name.cmp(&b.name))
        });
        candidates.first().map(|v| (*v).clone())
    }

    /// Every `dependencyConstraints` entry across all variants, deduplicated deterministically.
    pub(super) fn all_constraints(meta: &ModuleMeta) -> Vec<Dependency> {
        let mut constraints: Vec<Dependency> = meta
            .variants
            .iter()
            .flat_map(|v| v.constraints.iter().cloned())
            .collect();
        constraints.sort_by(|a, b| {
            (&a.group, &a.module, &a.version).cmp(&(&b.group, &b.module, &b.version))
        });
        constraints.dedup();
        constraints
    }

    /// Find `<artifact>-<version>.module` in a Gradle hash directory, deterministically.
    pub(super) fn find_module_in_version_dir(version_dir: &Path) -> Option<PathBuf> {
        for dir in sorted_hash_dirs(version_dir) {
            let mut modules: Vec<PathBuf> = std::fs::read_dir(&dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("module"))
                .collect();
            modules.sort();
            if let Some(module) = modules.into_iter().next() {
                return Some(module);
            }
        }
        None
    }

    fn find_file_in_version_dir(version_dir: &Path, name: &str) -> Option<PathBuf> {
        for dir in sorted_hash_dirs(version_dir) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        None
    }

    fn load_module(
        cache_root: &Path,
        group: &str,
        module: &str,
        version: &str,
        diagnostics: &mut super::ArtifactDiagnostics,
    ) -> Option<ModuleMeta> {
        let artifact_dir = cache_root.join(group).join(module);
        for (ver, version_dir) in sorted_version_dirs(&artifact_dir, Some(version)) {
            if ver != version {
                continue;
            }
            let module_path = find_module_in_version_dir(&version_dir)?;
            let label = format!("{group}:{module}:{version}");
            let bytes = match std::fs::read(module_path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    diagnostics.malformed(label);
                    return None;
                }
            };
            let meta = match parse(&bytes) {
                Some(meta) => meta,
                None => {
                    diagnostics.malformed(label);
                    diagnostics.skipped_transitive(format!("{group}:{module}:{version}"));
                    return None;
                }
            };
            return Some(meta);
        }
        None
    }

    fn variant_files(
        variant: &Variant,
        version_dir: &Path,
        artifact_dir: &Path,
        version: &str,
    ) -> Option<(PathBuf, Option<PathBuf>)> {
        let mut sources: Option<PathBuf> = None;
        let mut binaries: Vec<&FileRef> = Vec::new();
        for file in &variant.files {
            // `url` is the published file name; `name` can be a Gradle-internal alias
            // (`foundation-release.aar` for `foundation-android-<v>.aar`).
            let name = if file.url.is_empty() {
                file.name.as_str()
            } else {
                file.url.rsplit('/').next().unwrap_or_default()
            };
            if name.ends_with("-sources.jar") && !name.contains("-samples-sources.jar") {
                sources = find_file_in_version_dir(version_dir, name).or(sources);
            } else if name.ends_with(".jar") || name.ends_with(".aar") {
                binaries.push(file);
            }
        }
        binaries.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.url.cmp(&b.url)));
        for file in binaries {
            let name = if file.url.is_empty() {
                file.name.as_str()
            } else {
                file.url.rsplit('/').next().unwrap_or_default()
            };
            let Some(path) = find_file_in_version_dir(version_dir, name) else {
                continue;
            };
            if super::archive_has_bytecode(&path) {
                return Some((path, sources));
            }
        }
        // Metadata may list a classifier we cannot map; the version directory still holds the
        // primary artifact, so reuse the bytecode-validated lookup.
        find_artifact_files(version_dir, artifact_dir, version)
            .map(|(bin, src)| (bin, sources.or(src)))
    }

    fn resolve_meta(
        cache_root: &Path,
        group: &str,
        artifact: &str,
        version: &str,
        version_dir: &Path,
        meta: ModuleMeta,
        platform: Platform,
        diagnostics: &mut super::ArtifactDiagnostics,
    ) -> Option<ResolvedModule> {
        let mut coordinates = Coordinates {
            group: group.to_string(),
            module: artifact.to_string(),
            version: version.to_string(),
        };
        let mut version_dir = version_dir.to_path_buf();
        let mut meta = meta;
        let mut additional: Vec<(PathBuf, String)> = Vec::new();
        for depth in 0..=MAX_AVAILABLE_AT_DEPTH {
            let variant = select_variant(&meta, platform)?;
            if let Some(target) = variant.available_at.clone() {
                if depth == MAX_AVAILABLE_AT_DEPTH {
                    return None;
                }
                // The redirect points at a platform module, but the base artifact may hold
                // classes the platform module does not (`window` -> `window-core`). Keep the
                // base artifact when it is cached; the final `variant_files` still decides the
                // primary binary, so this only ever adds artifacts (#482).
                let original_dir = cache_root.join(&coordinates.group).join(&coordinates.module);
                if let Some((base_binary, _)) = variant_files(
                    &variant,
                    &version_dir,
                    &original_dir,
                    &coordinates.version,
                ) {
                    if !additional.iter().any(|(path, _)| path == &base_binary) {
                        additional.push((
                            base_binary,
                            format!(
                                "{}:{}:{}",
                                coordinates.group, coordinates.module, coordinates.version
                            ),
                        ));
                    }
                }
                let target_meta = load_module(
                    cache_root,
                    &target.group,
                    &target.module,
                    &target.version,
                    diagnostics,
                )?;
                let target_dir = cache_root.join(&target.group).join(&target.module);
                let target_version_dir = sorted_version_dirs(&target_dir, Some(&target.version))
                    .into_iter()
                    .find(|(v, _)| v == &target.version)
                    .map(|(_, p)| p)?;
                coordinates = target;
                version_dir = target_version_dir;
                meta = target_meta;
                continue;
            }
            let artifact_dir = cache_root.join(&coordinates.group).join(&coordinates.module);
            let vf = variant_files(
                &variant,
                &version_dir,
                &artifact_dir,
                &coordinates.version,
            );
            let (binary, sources) = vf?;
            // Never index the primary artifact twice via the redirect trail.
            additional.retain(|(path, _)| path != &binary);
            let constraints = all_constraints(&meta)
                .into_iter()
                .filter_map(|d| d.version.map(|v| ((d.group, d.module), v)))
                .collect();
            let dependencies = variant
                .dependencies
                .iter()
                .map(|d| ((d.group.clone(), d.module.clone()), d.version.clone(), !d.api))
                .collect();
            return Some(ResolvedModule {
                coordinates,
                version_dir,
                binary,
                sources,
                additional,
                dependencies,
                constraints,
            });
        }
        None
    }

    /// Resolve a cached artifact through its Gradle Module Metadata, if any is published.
    /// An exact `version_opt` that is cached is authoritative; another cached version is only
    /// considered when the requested one is absent (the caller records the chosen version).
    pub(super) fn resolve(
        cache_root: &Path,
        group: &str,
        artifact: &str,
        version_opt: Option<&str>,
        platform: Platform,
        diagnostics: &mut super::ArtifactDiagnostics,
    ) -> ModuleLookup {
        let artifact_dir = cache_root.join(group).join(artifact);
        let mut saw_module = false;
        let mut versions = sorted_version_dirs(&artifact_dir, version_opt);
        // A cached exact version is authoritative: never borrow a newer cached version's
        // `.module` for it. Only an absent requested version falls back to another cached
        // version (newest first), and the resolved label always names the version actually used.
        if let Some(preferred) = version_opt {
            if versions.iter().any(|(v, _)| v == preferred) {
                versions.retain(|(v, _)| v == preferred);
            }
        }
        for (version, version_dir) in versions {
            let Some(module_path) = find_module_in_version_dir(&version_dir) else {
                continue;
            };
            saw_module = true;
            let label = format!("{group}:{artifact}:{version}");
            let bytes = match std::fs::read(module_path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    diagnostics.malformed(label);
                    continue;
                }
            };
            let Some(meta) = parse(&bytes) else {
                diagnostics.malformed(label);
                diagnostics.skipped_transitive(format!("{group}:{artifact}:{version}"));
                continue;
            };
            if let Some(resolved) = resolve_meta(
                cache_root,
                group,
                artifact,
                &version,
                &version_dir,
                meta,
                platform,
                diagnostics,
            ) {
                return ModuleLookup::Resolved(resolved);
            }
        }
        if saw_module {
            ModuleLookup::Unusable
        } else {
            ModuleLookup::NoModule
        }
    }

    /// Managed versions contributed by an artifact's `.module` metadata.
    pub(super) fn managed_constraints(
        cache_root: &Path,
        group: &str,
        artifact: &str,
        version: &str,
        diagnostics: &mut super::ArtifactDiagnostics,
    ) -> Vec<((String, String), String)> {
        let artifact_dir = cache_root.join(group).join(artifact);
        for (ver, version_dir) in sorted_version_dirs(&artifact_dir, Some(version)) {
            if ver != version {
                continue;
            }
            let Some(module_path) = find_module_in_version_dir(&version_dir) else {
                continue;
            };
            let label = format!("{group}:{artifact}:{version}");
            let bytes = match std::fs::read(module_path) {
                Ok(bytes) => bytes,
                Err(_) => {
                    diagnostics.malformed(label);
                    continue;
                }
            };
            let Some(meta) = parse(&bytes) else {
                diagnostics.malformed(label);
                continue;
            };
            return all_constraints(&meta)
                .into_iter()
                .filter_map(|d| d.version.map(|v| ((d.group, d.module), v)))
                .collect();
        }
        Vec::new()
    }
}

/// Candidate artifact names to probe when no `.module` metadata is available.
///
/// Android workspaces keep the historical `-android` first order; pure-JVM workspaces must try
/// `-jvm` first so an Android-only sibling can never shadow the JVM bytecode.
fn artifact_suffix_candidates(artifact: &str, platform: gradle_module_meta::Platform) -> Vec<String> {
    if artifact.ends_with("-android")
        || artifact.ends_with("-jvm")
        || artifact.ends_with("-desktop")
    {
        return vec![artifact.to_string()];
    }
    match platform {
        gradle_module_meta::Platform::Android => vec![
            format!("{artifact}-android"),
            format!("{artifact}-jvm"),
            format!("{artifact}-desktop"),
            artifact.to_string(),
        ],
        gradle_module_meta::Platform::Jvm => vec![
            format!("{artifact}-jvm"),
            format!("{artifact}-android"),
            format!("{artifact}-desktop"),
            artifact.to_string(),
        ],
    }
}

/// Test convenience wrapper around [`resolve_cached_libraries_multi_in`] for a seed map with a
/// single version per `group:artifact`.
#[cfg(test)]
fn resolve_cached_libraries_in(
    entries: &FxHashMap<(String, String), (Option<String>, bool)>,
    cache_root: &Path,
    maven_root: Option<&Path>,
    seen_jars: &mut FxHashSet<PathBuf>,
    resolved_via: &mut FxHashMap<((String, String), Option<String>), (ArtifactRootKind, String)>,
    has_android_module: bool,
) -> Vec<LibraryEntry> {
    let entries: FxHashMap<(String, String), Vec<(Option<String>, bool)>> = entries
        .iter()
        .map(|((g, a), (v, expand))| ((g.clone(), a.clone()), vec![(v.clone(), *expand)]))
        .collect();
    resolve_cached_libraries_multi_in(
        &entries,
        cache_root,
        maven_root,
        seen_jars,
        resolved_via,
        has_android_module,
        &FxHashMap::default(),
        &mut ArtifactDiagnostics::default(),
    )
}

fn resolve_cached_libraries_multi_in(
    entries: &FxHashMap<(String, String), Vec<(Option<String>, bool)>>,
    cache_root: &Path,
    maven_root: Option<&Path>,
    seen_jars: &mut FxHashSet<PathBuf>,
    resolved_via: &mut FxHashMap<((String, String), Option<String>), (ArtifactRootKind, String)>,
    has_android_module: bool,
    platform_managed: &FxHashMap<(String, String), String>,
    diagnostics: &mut ArtifactDiagnostics,
) -> Vec<LibraryEntry> {
    let mut out = Vec::new();
    // Bound total transitive expansion so a large monorepo can never inflate the binary index
    // (and the startup/RSS gates) without limit. `api` edges get their own (larger) budget so
    // they can never be starved by a flood of `runtime` decoys.
    const MAX_POM_EXPANSIONS: usize = 64;
    const MAX_API_EXPANSIONS: usize = 192;
    let platform = if has_android_module {
        gradle_module_meta::Platform::Android
    } else {
        gradle_module_meta::Platform::Jvm
    };
    let mut pom_expansions = 0usize;
    let mut api_expansions = 0usize;
    let mut seq = 0u64;
    let mut seen: FxHashSet<((String, String), Option<String>)> = FxHashSet::default();
    let mut queue: std::collections::BinaryHeap<PomQueueEntry> =
        std::collections::BinaryHeap::new();
    // Sort the seeds: `entries` is a hash map, and its iteration order must never influence
    // which POMs win the bounded expansion budget.
    let mut seeds: Vec<((String, String), Option<String>, bool)> = entries
        .iter()
        .flat_map(|((g, a), versions)| {
            versions
                .iter()
                .map(move |(v, expand)| ((g.clone(), a.clone()), v.clone(), *expand))
        })
        .collect();
    seeds.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(b.2.cmp(&a.2))
    });
    for ((g, a), v, expand) in seeds {
        if seen.insert(((g.clone(), a.clone()), v.clone())) {
            queue.push(PomQueueEntry {
                rank: 0,
                hop: 0,
                seq,
                group: g,
                artifact: a,
                version: v,
                can_expand: expand,
            });
            seq += 1;
        }
    }

    while let Some(PomQueueEntry {
        rank,
        hop,
        group,
        artifact,
        version: version_opt,
        can_expand,
        ..
    }) = queue.pop()
    {
        // KMP/AndroidX artifacts often publish empty compatibility shells or metadata-only JARs at the
        // bare coordinate while actual JVM/Android bytecode lives in `-android`, `-jvm`, or `-desktop`!
        // Gradle Module Metadata (when published) decides this from variant attributes; suffix
        // probing remains the fallback whenever metadata exists but selects no usable artifact
        // (`Unusable`), so `.module` selection can never index FEWER classes than probing did (#482).
        let artifact_candidates = artifact_suffix_candidates(&artifact, platform);
        'cand_loop: for cand_art in artifact_candidates {
            let artifact_dir = cache_root.join(&group).join(&cand_art);
            let mut resolved: Option<(
                String,
                PathBuf,
                Option<PathBuf>,
                PathBuf,
                ArtifactRootKind,
                String,
                Vec<(PathBuf, String)>,
            )> = None;
            let mut module_deps: Option<Vec<((String, String), Option<String>, bool)>> = None;
            let mut module_constraints: FxHashMap<(String, String), String> =
                FxHashMap::default();
            if artifact_dir.is_dir() {
                match gradle_module_meta::resolve(
                    cache_root,
                    &group,
                    &cand_art,
                    version_opt.as_deref(),
                    platform,
                    diagnostics,
                ) {
                    gradle_module_meta::ModuleLookup::Resolved(module) => {
                        module_constraints.extend(module.constraints);
                        module_deps = Some(module.dependencies);
                        resolved = Some((
                            module.coordinates.version,
                            module.binary,
                            module.sources,
                            module.version_dir,
                            ArtifactRootKind::GradleModules,
                            module.coordinates.module,
                            module.additional,
                        ));
                    }
                    // No metadata, or metadata that selected no usable variant (missing
                    // platform variant, absent `available-at` target, artifact file not cached):
                    // fall back to exactly the pre-`.module` suffix probing.
                    gradle_module_meta::ModuleLookup::Unusable
                    | gradle_module_meta::ModuleLookup::NoModule => {
                        for (ver, vdir) in
                            sorted_version_dirs(&artifact_dir, version_opt.as_deref())
                        {
                            if let Some((bin_path, src_path)) =
                                find_artifact_files(&vdir, &artifact_dir, &ver)
                            {
                                resolved = Some((
                                    ver,
                                    bin_path,
                                    src_path,
                                    vdir,
                                    ArtifactRootKind::GradleModules,
                                    cand_art.clone(),
                                    Vec::new(),
                                ));
                                break;
                            }
                        }
                    }
                }
            }
            // `mavenLocal()` artifacts live in the flat Maven layout
            // (`<group>/<artifact>/<version>/<artifact>-<version>.jar`), so only consult
            // `~/.m2/repository` when the Gradle cache has no usable artifact (#316).
            if resolved.is_none() {
                if let Some(maven_root) = maven_root {
                    // A Maven repository stores `org.example` as `org/example`; the Gradle
                    // modules cache uses the dotted groupId.
                    let maven_dir = maven_root
                        .join(group.replace('.', "/"))
                        .join(&cand_art);
                    if maven_dir.is_dir() {
                        for (ver, vdir) in
                            sorted_version_dirs(&maven_dir, version_opt.as_deref())
                        {
                            if let Some((bin_path, src_path)) =
                                find_maven_artifact_files(&vdir, &cand_art, &ver)
                            {
                                resolved = Some((
                                    ver,
                                    bin_path,
                                    src_path,
                                    vdir,
                                    ArtifactRootKind::MavenLocal,
                                    cand_art.clone(),
                                    Vec::new(),
                                ));
                                break;
                            }
                        }
                    }
                }
            }
            if let Some((ver, bin_path, src_path, vdir, root_kind, label_art, additional)) = resolved {
                resolved_via
                    .entry(((group.clone(), artifact.clone()), version_opt.clone()))
                    .or_insert((root_kind, format!("{group}:{label_art}:{ver}")));
                if seen_jars.insert(bin_path.clone()) {
                    out.push(LibraryEntry {
                        coordinates: Some(format!("{group}:{label_art}:{ver}")),
                        jar_path: bin_path,
                        sources_jar: src_path,
                    });
                }
                // Base artifacts retained across an `available-at` redirect are additive and
                // sorted so filesystem order can never change the indexed set.
                let mut additional = additional;
                additional.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
                for (path, label) in additional {
                    if seen_jars.insert(path.clone()) {
                        out.push(LibraryEntry {
                            coordinates: Some(label),
                            jar_path: path,
                            sources_jar: None,
                        });
                    }
                }
                // `api` chains may run deeper (Compose BOM -> material3 -> foundation -> ui);
                // `implementation` chains stay at the historical depth to bound the index.
                let max_hop = if rank == 0 { 4 } else { 2 };
                if can_expand && hop < max_hop && !skip_pom_expansion(&group, &artifact) {
                    // A variant dependency list is additive with the POM transitives, never a
                    // replacement: publications frequently omit POM-only edges from their
                    // `.module` variants (#482). Dedupe by coordinate, keeping the module
                    // version when both describe the same dependency.
                    let pom_deps = pom_transitive_deps(
                        &vdir,
                        cache_root,
                        &format!("{group}:{label_art}:{ver}"),
                        platform_managed,
                        diagnostics,
                    );
                    let mut deps: Vec<((String, String), Option<String>, bool)> = Vec::new();
                    let mut dep_index: FxHashMap<(String, String), usize> = FxHashMap::default();
                    for dep in module_deps.into_iter().flatten().chain(pom_deps) {
                        match dep_index.get(&dep.0) {
                            Some(&idx) => {
                                let entry = &mut deps[idx];
                                if entry.1.is_none() {
                                    entry.1 = dep.1;
                                }
                                // `api` (false) wins over `runtime` so a compile edge is
                                // never demoted by its runtime duplicate.
                                entry.2 = entry.2 && dep.2;
                            }
                            None => {
                                dep_index.insert(dep.0.clone(), deps.len());
                                deps.push(dep);
                            }
                        }
                    }
                    // `.module` dependencies may omit a version and rely on a sibling
                    // `dependencyConstraints` entry; fill it from the same metadata.
                    for (dep, dep_version, _) in deps.iter_mut() {
                        if dep_version.is_none() {
                            *dep_version = module_constraints.get(dep).cloned();
                        }
                        // A platform BOM is a Gradle constraint, not just a default: it
                        // raises a transitive's explicitly requested version when the
                        // platform pins something newer.
                        if let Some(pinned) = platform_managed.get(dep) {
                            let wins = match dep_version.as_deref() {
                                None => true,
                                Some(requested) => {
                                    compare_versions(pinned, requested)
                                        == std::cmp::Ordering::Greater
                                }
                            };
                            if wins {
                                *dep_version = Some(pinned.clone());
                            }
                        }
                    }
                    // Document order is stable, but sort so a malformed/duplicated POM cannot
                    // make the bounded budget pick a different dependency run to run.
                    deps.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
                    for (cga, cver, is_runtime) in deps {
                        if skip_pom_expansion(&cga.0, &cga.1) {
                            continue;
                        }
                        let child_hop = hop + 1;
                        let child_rank = if child_hop < 4 && is_runtime { 1 } else { 0 };
                        let key = (cga.clone(), cver.clone());
                        let budget_ok = if child_rank == 0 {
                            api_expansions < MAX_API_EXPANSIONS
                        } else {
                            pom_expansions < MAX_POM_EXPANSIONS
                        };
                        // Keep versionless transitives queued: a BOM imported from the
                        // dependencyManagement may fill the version during expansion.
                        if budget_ok && seen.insert(key) {
                            if child_rank == 0 {
                                api_expansions += 1;
                            } else {
                                pom_expansions += 1;
                            }
                            queue.push(PomQueueEntry {
                                rank: child_rank,
                                hop: child_hop,
                                seq,
                                group: cga.0,
                                artifact: cga.1,
                                version: cver,
                                can_expand: true,
                            });
                            seq += 1;
                        }
                    }
                }
                break 'cand_loop;
            }
        }
    }

    out.sort_by(|a, b| a.jar_path.cmp(&b.jar_path));
    out
}

/// Build-tooling artifacts (AGP, Kotlin compiler/Gradle plugin, lint, IntelliJ core) are not part of
/// the application's semantic model and would add tens of thousands of classes for no resolution benefit.
fn skip_pom_expansion(group: &str, artifact: &str) -> bool {
    group.starts_with("com.android.tools")
        || (group == "org.jetbrains.kotlin"
            && (artifact.contains("gradle-plugin")
                || artifact == "kotlin-compiler"
                || artifact == "kotlin-compiler-embeddable"))
        || matches!(
            artifact,
            "intellij-core" | "uast" | "lint-api" | "lint-checks"
        )
}

fn pom_child_text(n: roxmltree::Node<'_, '_>, tag: &str) -> Option<String> {
    n.children()
        .find(|c| c.is_element() && c.tag_name().name() == tag)
        .and_then(|c| c.text())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
}

fn resolve_pom_props(v: &str, props: &FxHashMap<String, String>) -> String {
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
}

/// `<parent>` coordinates of a POM, resolving `${property}` placeholders against `props`.
fn pom_parent(
    doc: &roxmltree::Document<'_>,
    props: &FxHashMap<String, String>,
) -> Option<(String, String, String)> {
    let parent = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "parent")?;
    let group = pom_child_text(parent, "groupId")?;
    let artifact = pom_child_text(parent, "artifactId")?;
    let version = resolve_pom_props(&pom_child_text(parent, "version")?, props);
    Some((group, artifact, version))
}

/// This POM's properties merged over its `<parent>` chain (nearest POM wins).
fn pom_properties_with_parent(
    doc: &roxmltree::Document<'_>,
    cache_root: &Path,
    depth: u8,
) -> FxHashMap<String, String> {
    let own = pom_properties(doc);
    let mut props = FxHashMap::default();
    if depth < 4 {
        if let Some((group, artifact, version)) = pom_parent(doc, &own) {
            if let Some(parent_pom) = find_cached_pom(cache_root, &group, &artifact, &version) {
                if let Ok(text) = std::fs::read_to_string(&parent_pom) {
                    if let Ok(parent_doc) = roxmltree::Document::parse(&text) {
                        props = pom_properties_with_parent(&parent_doc, cache_root, depth + 1);
                    }
                }
            }
        }
    }
    props.extend(own);
    props
}

fn pom_properties(doc: &roxmltree::Document<'_>) -> FxHashMap<String, String> {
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
    props
}

/// Hash directories of one cache version, sorted.
///
/// The Gradle cache is content-addressed, so filesystem order is arbitrary and a version
/// directory can legitimately hold more than one publication (platform variants, classifier
/// re-runs, partially cleaned caches). Every lookup that has to choose between them goes
/// through this sorted list instead of raw `read_dir` order.
fn sorted_hash_dirs(version_dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(version_dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.path())
        .collect();
    dirs.sort();
    dirs
}

fn find_pom_in_version_dir(version_dir: &Path) -> Option<PathBuf> {
    for dir in sorted_hash_dirs(version_dir) {
        if let Ok(files) = std::fs::read_dir(&dir) {
            let mut poms: Vec<PathBuf> = files
                .flatten()
                .map(|f| f.path())
                .filter(|p| p.to_string_lossy().ends_with(".pom"))
                .collect();
            poms.sort();
            if let Some(pom) = poms.into_iter().next() {
                return Some(pom);
            }
        }
    }
    // mavenLocal() uses the flat Maven layout (`<version>/<artifact>-<version>.pom`).
    let mut flat: Vec<PathBuf> = std::fs::read_dir(version_dir)
        .ok()?
        .flatten()
        .map(|f| f.path())
        .filter(|p| p.to_string_lossy().ends_with(".pom"))
        .collect();
    flat.sort();
    flat.into_iter().next()
}

fn find_cached_pom(cache_root: &Path, group: &str, artifact: &str, version: &str) -> Option<PathBuf> {
    // Gradle's modules cache uses the dotted groupId; a Maven repository (mavenLocal) uses
    // slashes. Try both so the same helper serves either root.
    let mut artifact_dirs = vec![cache_root.join(group).join(artifact)];
    if group.contains('.') {
        let slashed = cache_root.join(group.replace('.', "/")).join(artifact);
        if slashed != artifact_dirs[0] {
            artifact_dirs.push(slashed);
        }
    }
    for artifact_dir in artifact_dirs {
        for (v, vdir) in sorted_version_dirs(&artifact_dir, Some(version)) {
            if v == version {
                if let Some(pom) = find_pom_in_version_dir(&vdir) {
                    return Some(pom);
                }
            }
        }
    }
    None
}

/// Managed versions from a POM's `<dependencyManagement>`, recursively merging BOMs imported
/// with `<scope>import</scope><type>pom</type>` (depth-bounded). Explicit entries in this POM
/// always win over imported ones.
fn pom_managed_versions(
    pom_path: &Path,
    cache_root: &Path,
    depth: u8,
    label: &str,
    diagnostics: &mut ArtifactDiagnostics,
) -> FxHashMap<(String, String), String> {
    let mut managed: FxHashMap<(String, String), String> = FxHashMap::default();
    let Ok(text) = std::fs::read_to_string(pom_path) else {
        diagnostics.malformed(label.to_string());
        return managed;
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        diagnostics.malformed(label.to_string());
        return managed;
    };
    let props = pom_properties_with_parent(&doc, cache_root, depth);
    // Inherited `<parent>` dependencyManagement is the weakest layer: this POM's own explicit
    // entries and imported BOMs override it.
    if depth < 4 {
        if let Some((group, artifact, version)) = pom_parent(&doc, &props) {
            if let Some(parent_pom) = find_cached_pom(cache_root, &group, &artifact, &version) {
                let parent_label = format!("{group}:{artifact}:{version}");
                managed = pom_managed_versions(
                    &parent_pom,
                    cache_root,
                    depth + 1,
                    &parent_label,
                    diagnostics,
                );
            }
        }
    }
    let in_dep_mgmt = |n: &roxmltree::Node| {
        n.ancestors()
            .any(|a| a.tag_name().name() == "dependencyManagement")
    };
    let mut imports: Vec<(String, String, String)> = Vec::new();
    for n in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "dependency" && in_dep_mgmt(n))
    {
        let (Some(g), Some(a)) = (
            pom_child_text(n, "groupId"),
            pom_child_text(n, "artifactId"),
        ) else {
            continue;
        };
        let Some(v) = pom_child_text(n, "version").map(|v| resolve_pom_props(&v, &props)) else {
            continue;
        };
        let is_import = pom_child_text(n, "scope").as_deref() == Some("import")
            && pom_child_text(n, "type").as_deref() == Some("pom");
        if is_import {
            imports.push((g, a, v));
        } else {
            managed.insert((g, a), v);
        }
    }
    if depth < 4 {
        for (g, a, v) in imports {
            let Some(bom) = find_cached_pom(cache_root, &g, &a, &v) else {
                continue;
            };
            let bom_label = format!("{g}:{a}:{v}");
            for (key, val) in
                pom_managed_versions(&bom, cache_root, depth + 1, &bom_label, diagnostics)
            {
                managed.entry(key).or_insert(val);
            }
        }
    }
    managed
}

/// Whether a cached POM describes a BOM/constraint platform rather than a library.
fn pom_is_bom(pom_path: &Path, label: &str, diagnostics: &mut ArtifactDiagnostics) -> bool {
    let Ok(text) = std::fs::read_to_string(pom_path) else {
        diagnostics.malformed(label.to_string());
        return false;
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        diagnostics.malformed(label.to_string());
        return false;
    };
    let packaging = doc
        .root_element()
        .children()
        .find(|n| n.is_element() && n.tag_name().name() == "packaging")
        .and_then(|n| n.text())
        .map(|t| t.trim().to_string());
    if packaging.as_deref() == Some("pom") {
        return true;
    }
    let has_dep_mgmt = doc
        .descendants()
        .any(|n| n.is_element() && n.tag_name().name() == "dependencyManagement");
    if !has_dep_mgmt {
        return false;
    }
    // Gradle `platform()` BOMs are POM-only even when `packaging` is omitted.
    let Some(version_dir) = pom_path.parent().and_then(|p| p.parent()) else {
        return false;
    };
    !version_dir_has_binary(version_dir)
}

fn version_dir_has_binary(version_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(version_dir) else {
        return false;
    };
    for e in entries.flatten() {
        if !e.path().is_dir() {
            continue;
        }
        if let Ok(files) = std::fs::read_dir(e.path()) {
            for f in files.flatten() {
                let name = f.file_name().to_string_lossy().to_string();
                if name.ends_with(".jar") || name.ends_with(".aar") {
                    return true;
                }
            }
        }
    }
    false
}

/// Managed versions from every declared BOM coordinate, in a deterministic order.
///
/// Plain `platform(...)` constraints are applied first and `enforcedPlatform(...)` ones last,
/// overriding them: Gradle gives an enforced platform strict precedence, so its managed version
/// wins for a coordinate both kinds pin (#557). Sorting within each kind keeps the result
/// independent of declaration order.
fn bom_managed_versions(
    coordinates: &[(String, String, Option<String>)],
    platforms: &FxHashSet<PlatformCoordinate>,
    cache_root: &Path,
    maven_root: Option<&Path>,
    diagnostics: &mut ArtifactDiagnostics,
) -> FxHashMap<(String, String), String> {
    let mut out: FxHashMap<(String, String), String> = FxHashMap::default();
    let is_enforced = |group: &str, artifact: &str, version: &str| {
        platforms.iter().any(|(g, a, v, enforced)| {
            *enforced && g == group && a == artifact && v.as_deref() == Some(version)
        })
    };
    // `false` sorts before `true`, so every plain platform is merged before any enforced one.
    let mut candidates: Vec<(bool, String, String, String)> = coordinates
        .iter()
        .filter_map(|(g, a, v)| v.as_ref().map(|v| (g.clone(), a.clone(), v.clone())))
        .map(|(g, a, v)| (is_enforced(&g, &a, &v), g, a, v))
        .collect();
    // Highest version first within one GA: plain platform constraints lose to a newer
    // one exactly like Gradle conflict resolution, and `or_insert` keeps that winner.
    candidates.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| compare_versions(&b.3, &a.3))
    });
    candidates.dedup();
    let mut enforced_keys: FxHashSet<(String, String)> = FxHashSet::default();
    for (enforced, group, artifact, version) in candidates {
        let label = format!("{group}:{artifact}:{version}");
        // POM dependencyManagement wins over module-metadata constraints within one BOM.
        let mut managed: FxHashMap<(String, String), String> = FxHashMap::default();
        if let Some(pom) = find_cached_pom(cache_root, &group, &artifact, &version)
            .or_else(|| maven_root.and_then(|root| find_cached_pom(root, &group, &artifact, &version)))
        {
            if pom_is_bom(&pom, &label, diagnostics) {
                for (key, val) in
                    pom_managed_versions(&pom, cache_root, 0, &label, diagnostics)
                {
                    managed.entry(key).or_insert(val);
                }
            }
        }
        // Gradle Module Metadata publishes constraints on its platform/API variants even when
        // the component has no POM (or a POM that is not recognisable as a BOM).
        for (key, val) in gradle_module_meta::managed_constraints(
            cache_root,
            &group,
            &artifact,
            &version,
            diagnostics,
        ) {
            managed.entry(key).or_insert(val);
        }
        for (key, val) in managed {
            if enforced {
                // Enforced platforms override every earlier plain constraint, but among
                // several enforced BOMs the highest version wins (candidates are sorted
                // newest-first), so never let a later, older one overwrite it.
                if enforced_keys.insert(key.clone()) {
                    out.insert(key, val);
                }
            } else {
                out.entry(key).or_insert(val);
            }
        }
    }
    out
}

/// Read `compile`/`runtime`-scope `<dependencies>` from the cached `.pom` beside an artifact,
/// resolving `<dependencyManagement>` BOM versions (including imported BOMs) and
/// `${property}` placeholders.
///
/// The final `bool` is `true` for a `runtime`-scope edge. `compile` is Gradle's `api`
/// configuration (part of the consumer's compile classpath) while `runtime` is
/// `implementation`; both are needed for a complete binary index, but `api` edges must win
/// when the POM-expansion budget is bounded.
fn pom_transitive_deps(
    version_dir: &Path,
    cache_root: &Path,
    label: &str,
    platform_managed: &FxHashMap<(String, String), String>,
    diagnostics: &mut ArtifactDiagnostics,
) -> Vec<((String, String), Option<String>, bool)> {
    let Some(pom_path) = find_pom_in_version_dir(version_dir) else {
        return Vec::new();
    };
    let Ok(text) = std::fs::read_to_string(&pom_path) else {
        diagnostics.malformed(label.to_string());
        diagnostics.skipped_transitive(label.to_string());
        return Vec::new();
    };
    let Ok(doc) = roxmltree::Document::parse(&text) else {
        diagnostics.malformed(label.to_string());
        diagnostics.skipped_transitive(label.to_string());
        return Vec::new();
    };
    let props = pom_properties_with_parent(&doc, cache_root, 0);
    let managed = pom_managed_versions(&pom_path, cache_root, 0, label, diagnostics);
    // Only the consumer classpath counts: dependencyManagement, plugin dependencies and
    // Maven profile dependencies (Gradle does not activate profiles) are not transitives.
    let off_classpath = |n: &roxmltree::Node| {
        n.ancestors().any(|a| {
            matches!(
                a.tag_name().name(),
                "dependencyManagement" | "profiles" | "build" | "plugin"
            )
        })
    };

    let mut out = Vec::new();
    for n in doc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "dependency" && !off_classpath(n))
    {
        let scope = pom_child_text(n, "scope").unwrap_or_else(|| "compile".to_string());
        let is_runtime = match scope.as_str() {
            "compile" => false,
            "runtime" => true,
            // `test`, `provided`, `system` and `import` are not on the consumer classpath.
            _ => continue,
        };
        if pom_child_text(n, "optional").as_deref() == Some("true") {
            continue;
        }
        let (Some(g), Some(a)) = (
            pom_child_text(n, "groupId"),
            pom_child_text(n, "artifactId"),
        ) else {
            continue;
        };
        let ver = pom_child_text(n, "version")
            .or_else(|| managed.get(&(g.clone(), a.clone())).cloned())
            .or_else(|| platform_managed.get(&(g.clone(), a.clone())).cloned())
            .map(|v| resolve_pom_props(&v, &props));
        out.push(((g, a), ver, is_runtime));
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
    // Wrapper distribution: `lib/gradle-core-api-*.jar` as an API fallback,
    // `lib/gradle-kotlin-dsl-*.jar` for the `org.gradle.kotlin.dsl` build-script helpers
    // (`apply`/`configure`/`dependencies`/`invoke`, issue #158), and
    // `lib/plugins/gradle-test-kit-*.jar` for functional-test sources.
    let mut wrapper_api_sources: Vec<PathBuf> = Vec::new();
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
                            let is_api = (n.starts_with("gradle-core-api-")
                                || n.starts_with("gradle-kotlin-dsl-"))
                                && n.ends_with(".jar");
                            if is_api {
                                wrapper_api_sources.push(f.path());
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

    // Deterministic newest-first selection across cached distributions. Wrapper jars come
    // after the generated `gradle-api` jar so the canonical API surface wins on duplicates.
    wrapper_api_sources.sort();
    wrapper_api_sources.reverse();
    api_sources.extend(wrapper_api_sources);
    testkit_sources.sort();
    testkit_sources.reverse();

    let mut out = Vec::new();
    if let Some(sub) = materialize_gradle_subset(root, &api_sources, GradleSubset::Api) {
        out.push(sub);
    }
    if let Some(sub) = materialize_gradle_subset(root, &testkit_sources, GradleSubset::TestKit) {
        out.push(sub);
    }
    out
}

/// Gradle TestKit's public runner API shipped in the wrapper distribution's `lib/plugins`.
const GRADLE_TESTKIT_PREFIXES: &[&str] = &["org/gradle/testkit/"];

/// Implementation trees that add thousands of classes with no user-facing API value. Every
/// other `org/gradle/**` package is part of the public build-script surface: convention
/// plugins import `org.gradle.jvm.toolchain`, `org.gradle.plugins.*`, `org.gradle.language.*`
/// and `org.gradle.testing.*`, and a prefix allowlist silently dropped them (#425).
fn gradle_api_excluded(rest: &str) -> bool {
    rest.split('/').any(|seg| seg == "internal" || seg == "support")
}

#[derive(Clone, Copy)]
enum GradleSubset {
    Api,
    TestKit,
}

impl GradleSubset {
    fn label(self) -> &'static str {
        match self {
            GradleSubset::Api => "api",
            GradleSubset::TestKit => "testkit",
        }
    }
}

fn gradle_subset_includes(kind: GradleSubset, name: &str) -> bool {
    match kind {
        GradleSubset::Api => name
            .strip_prefix("org/gradle/")
            .is_some_and(|rest| !gradle_api_excluded(rest)),
        GradleSubset::TestKit => GRADLE_TESTKIT_PREFIXES.iter().any(|p| name.starts_with(p)),
    }
}

/// Bump whenever `gradle_subset_includes` changes: the materialized subset JAR is cached on disk
/// under a key that must encode the filter version, or an upgraded knav keeps reusing an old subset
/// forever (the source jar's size/mtime never change).
const GRADLE_SUBSET_FILTER_VERSION: u32 = 3;

fn materialize_gradle_subset(
    root: &Path,
    sources: &[PathBuf],
    kind: GradleSubset,
) -> Option<PathBuf> {
    use std::hash::{Hash, Hasher};

    // Only real files participate, and the cache key must cover every source: a new Gradle
    // distribution or an updated `gradle-kotlin-dsl` jar must invalidate the merged subset.
    let mut present: Vec<(&Path, std::fs::Metadata, u128)> = Vec::new();
    for src in sources {
        let Ok(meta) = std::fs::metadata(src) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        present.push((src.as_path(), meta, mtime));
    }
    if present.is_empty() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    kind.label().hash(&mut hasher);
    GRADLE_SUBSET_FILTER_VERSION.hash(&mut hasher);
    for (src, meta, mtime) in &present {
        src.file_name().hash(&mut hasher);
        meta.len().hash(&mut hasher);
        mtime.hash(&mut hasher);
    }
    let key = hasher.finish();
    let stem = format!("gradle-{}", kind.label());
    let cache = root.join(".knav/cache");
    let dest = cache.join(format!(
        "{stem}-{key:016x}-v{GRADLE_SUBSET_FILTER_VERSION}-subset.jar"
    ));
    if dest.is_file() {
        return Some(dest);
    }
    std::fs::create_dir_all(&cache).ok()?;

    // Subset JARs are content-addressed and immutable: the name encodes the source JARs'
    // metadata and the filter version, and the file is only ever created by an atomic rename.
    // Nothing here may delete a *different* subset JAR - another build (or another workspace)
    // may have just returned that exact path and still be indexing it (#222). Superseded
    // subsets are left for the user's cache eviction; a returned path stays valid forever.

    let tmp = cache.join(format!(
        "{stem}-{key:016x}-subset.jar.{}.tmp",
        std::process::id()
    ));
    let out = std::fs::File::create(&tmp).ok()?;
    let mut zout = zip::ZipWriter::new(out);
    let opts = zip::write::SimpleFileOptions::default();
    let mut written: FxHashSet<String> = FxHashSet::default();
    for (src, _, _) in &present {
        let file = std::fs::File::open(src).ok()?;
        let mut zin = zip::ZipArchive::new(file).ok()?;
        for i in 0..zin.len() {
            let Ok(mut e) = zin.by_index(i) else { continue };
            if !e.is_file() {
                continue;
            }
            let name = e.name().to_string();
            if !gradle_subset_includes(kind, &name) || !written.insert(name.clone()) {
                continue;
            }
            zout.start_file(name, opts).ok()?;
            std::io::copy(&mut e, &mut zout).ok()?;
        }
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
///
/// A Maven range/soft requirement (`[1.0,2.0)`, `1.2.+`, `latest.release`) filters the
/// candidates to its bounds first, so a transitive pin like `[1.0.0]` can never silently
/// resolve to the newest cached version (#427).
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
    if let Some(spec) = preferred_version.filter(|s| is_version_range(s)) {
        versions.retain(|(v, _)| version_satisfies_range(v, spec));
    }
    // Sort descending (newest first)
    versions.sort_by(|a, b| compare_versions(&b.0, &a.0));
    if let Some(pref) = preferred_version.filter(|s| !is_version_range(s)) {
        if let Some(idx) = versions.iter().position(|(v, _)| v == pref) {
            let exact = versions.remove(idx);
            versions.insert(0, exact);
        }
    }
    versions
}

/// Whether a Maven version spec is a range or soft requirement rather than a literal version.
fn is_version_range(spec: &str) -> bool {
    let s = spec.trim();
    s.starts_with('[')
        || s.starts_with('(')
        || s.ends_with(".+")
        || s == "+"
        || matches!(
            s,
            "latest.release" | "latest.integration" | "release" | "latest"
        )
}

/// Does `version` satisfy a Maven version spec?
///
/// Supports exact (`[1.0.0]`), bounded (`[1.0,2.0)`, `(,2.0]`), soft (`1.2.+`) and
/// `latest.*`/`+` (unbounded - the newest cached version already wins).
fn version_satisfies_range(version: &str, spec: &str) -> bool {
    let spec = spec.trim();
    if let Some(prefix) = spec.strip_suffix(".+") {
        return version == prefix || version.starts_with(&format!("{prefix}."));
    }
    if spec == "+"
        || matches!(
            spec,
            "latest.release" | "latest.integration" | "release" | "latest"
        )
    {
        return true;
    }
    if !(spec.starts_with('[') || spec.starts_with('('))
        || !(spec.ends_with(']') || spec.ends_with(')'))
    {
        return true;
    }
    let lower_inclusive = spec.starts_with('[');
    let upper_inclusive = spec.ends_with(']');
    let inner = &spec[1..spec.len() - 1];
    let (lower, upper, has_comma) = inner
        .split_once(',')
        .map_or((inner, "", false), |(a, b)| (a, b, true));
    let lower = lower.trim();
    let upper = upper.trim();
    if lower.is_empty() && upper.is_empty() {
        return true;
    }
    if upper.is_empty() && !has_comma {
        // `[1.0.0]` is an exact pin, not a lower bound. `[1.0,)` keeps its lower bound.
        return version == lower;
    }
    if !lower.is_empty() {
        let ord = compare_versions(version, lower);
        if lower_inclusive {
            if ord == std::cmp::Ordering::Less {
                return false;
            }
        } else if ord != std::cmp::Ordering::Greater {
            return false;
        }
    }
    if !upper.is_empty() {
        let ord = compare_versions(version, upper);
        if upper_inclusive {
            if ord == std::cmp::Ordering::Greater {
                return false;
            }
        } else if ord != std::cmp::Ordering::Less {
            return false;
        }
    }
    true
}

/// SemVer-aware version comparison where stable releases (`1.0.0`) sort higher than
/// pre-releases (`1.0.0-alpha01`, `1.0.0-beta02`, `1.0.0-rc01`).
pub(crate) fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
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
        // A release beats a pre-release qualifier but loses to `sp`/unknown ones.
        (None, Some(bp)) => qualifier_rest_cmp(bp).reverse(),
        (Some(ap), None) => qualifier_rest_cmp(ap),
        (Some(ap), Some(bp)) => compare_pre_release(ap, bp),
    }
}

/// Maven-style qualifier comparison: numeric runs compare numerically (`alpha10` > `alpha2`)
/// and a longer qualifier sorts after its prefix.
fn compare_pre_release(a: &str, b: &str) -> std::cmp::Ordering {
    fn run_end(bytes: &[u8], start: usize, digits: bool) -> usize {
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_digit() == digits {
            end += 1;
        }
        end
    }
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let (mut ai, mut bi) = (0, 0);
    while ai < ab.len() && bi < bb.len() {
        let a_digits = ab[ai].is_ascii_digit();
        let b_digits = bb[bi].is_ascii_digit();
        let a_end = run_end(ab, ai, a_digits);
        let b_end = run_end(bb, bi, b_digits);
        let ord = match (a_digits, b_digits) {
            (true, true) => {
                let an = a[ai..a_end].trim_start_matches('0');
                let bn = b[bi..b_end].trim_start_matches('0');
                an.len().cmp(&bn.len()).then_with(|| an.cmp(bn))
            }
            _ => qualifier_cmp(&a[ai..a_end], &b[bi..b_end]),
        };
        if ord != std::cmp::Ordering::Equal {
            return ord;
        }
        ai = a_end;
        bi = b_end;
    }
    let a_rest = &a[ai..];
    let b_rest = &b[bi..];
    match (a_rest.is_empty(), b_rest.is_empty()) {
        (true, true) => std::cmp::Ordering::Equal,
        // A pre-release qualifier sorts before the release, `sp`/unknown after it.
        (true, false) => qualifier_rest_cmp(b_rest).reverse(),
        (false, true) => qualifier_rest_cmp(a_rest),
        (false, false) => qualifier_cmp(a_rest, b_rest),
    }
}

/// Maven qualifier precedence: alpha < beta < milestone < rc < snapshot < release < sp,
/// with unknown qualifiers after `sp` and compared case-insensitively.
fn qualifier_rank(qualifier: &str) -> u8 {
    match qualifier.to_ascii_lowercase().as_str() {
        "alpha" | "a" => 0,
        "beta" | "b" => 1,
        "milestone" | "m" => 2,
        "rc" | "cr" => 3,
        "snapshot" => 4,
        "" => 5,
        "sp" => 6,
        _ => 7,
    }
}

fn qualifier_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    qualifier_rank(a)
        .cmp(&qualifier_rank(b))
        .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
}

/// How a leftover qualifier compares to the bare release.
fn qualifier_rest_cmp(rest: &str) -> std::cmp::Ordering {
    let first: String = rest
        .chars()
        .take_while(|c| !c.is_ascii_digit())
        .collect();
    if qualifier_rank(&first) < qualifier_rank("") {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Greater
    }
}

fn is_auxiliary_jar(fname: &str, path: &Path) -> bool {
    if fname.ends_with("-sources.jar")
        || fname.ends_with("-samples-sources.jar")
        || fname.ends_with("-javadoc.jar")
        || fname.ends_with("-lint.jar")
        || fname.ends_with("-api.jar")
        || fname.contains("-kotlin-tooling-metadata")
        || fname.ends_with("-all.jar")
    {
        return true;
    }
    // KMP publishes metadata-only `<artifact>-metadata-<version>.jar`, but real bytecode JARs
    // carry the same marker (`tensorflow-lite-metadata-0.2.0.jar`, `kotlinx-metadata-jvm-0.9.0.jar`).
    // Only classify an ambiguous name as auxiliary when the archive really has no bytecode.
    if fname.ends_with("-metadata.jar") || fname.contains("-metadata-") {
        return !archive_has_bytecode(path);
    }
    false
}

/// Lightweight ZIP central-directory check (zero decompression) ensuring an `.aar`
/// contains `classes.jar` (or `libs/*.jar`) and a `.jar` contains at least one `.class` entry.
fn archive_has_bytecode(path: &Path) -> bool {
    let is_aar = path.extension().and_then(|e| e.to_str()) == Some("aar");
    let has_entry = |name: &[u8]| -> bool {
        if is_aar {
            name == b"classes.jar" || (name.starts_with(b"libs/") && name.ends_with(b".jar"))
        } else {
            name.ends_with(b".class") && !name.ends_with(b"module-info.class")
        }
    };
    // Scanning the ZIP central directory directly avoids materializing every entry (name,
    // metadata, extra fields) just to test a suffix; this runs for every cached artifact
    // candidate during startup. Fall back to the full parser for exotic archives (ZIP64,
    // prepended data, ...) where the raw layout cannot be trusted.
    if let Some(found) = zip_central_directory_has(path, has_entry) {
        return found;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let Ok(archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    if is_aar {
        archive
            .file_names()
            .any(|n| n == "classes.jar" || (n.starts_with("libs/") && n.ends_with(".jar")))
    } else {
        archive
            .file_names()
            .any(|n| n.ends_with(".class") && !n.ends_with("module-info.class"))
    }
}

/// Walk the ZIP central directory without allocating per-entry metadata, returning
/// `Some(predicate(name))` or `None` when the archive uses a layout we do not handle
/// (ZIP64, truncated/embedded archives).
fn zip_central_directory_has(path: &Path, mut predicate: impl FnMut(&[u8]) -> bool) -> Option<bool> {
    use std::io::{Read, Seek, SeekFrom};

    const EOCD_SIG: [u8; 4] = [0x50, 0x4b, 0x05, 0x06];
    const CENTRAL_SIG: [u8; 4] = [0x50, 0x4b, 0x01, 0x02];
    const EOCD_MIN: usize = 22;
    const MAX_COMMENT: usize = 0xffff;

    let mut file = std::fs::File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len() as usize;
    if file_len < EOCD_MIN {
        return None;
    }
    let tail_len = file_len.min(EOCD_MIN + MAX_COMMENT);
    let mut tail = vec![0u8; tail_len];
    file.seek(SeekFrom::Start((file_len - tail_len) as u64)).ok()?;
    file.read_exact(&mut tail).ok()?;

    // The EOCD sits at the end, but an archive comment may itself contain the signature.
    let mut eocd_pos = None;
    let mut search_end = tail.len();
    while let Some(found) = tail[..search_end]
        .windows(4)
        .rposition(|w| w == EOCD_SIG)
    {
        let comment_len = if found + EOCD_MIN <= tail.len() {
            u16::from_le_bytes([tail[found + 20], tail[found + 21]]) as usize
        } else {
            search_end = found;
            continue;
        };
        if found + EOCD_MIN + comment_len == tail.len() {
            eocd_pos = Some(found);
            break;
        }
        search_end = found;
    }
    let eocd = eocd_pos?;
    let read_u16 = |off: usize| u16::from_le_bytes([tail[eocd + off], tail[eocd + off + 1]]) as usize;
    let read_u32 = |off: usize| {
        u32::from_le_bytes([
            tail[eocd + off],
            tail[eocd + off + 1],
            tail[eocd + off + 2],
            tail[eocd + off + 3],
        ]) as usize
    };
    let entries = read_u16(10);
    let cd_size = read_u32(12);
    let cd_offset = read_u32(16);
    // ZIP64 sentinels (and multi-disk archives) need the full parser.
    if entries == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return None;
    }
    if cd_offset.checked_add(cd_size)? > file_len {
        return None;
    }
    let mut cd = vec![0u8; cd_size];
    file.seek(SeekFrom::Start(cd_offset as u64)).ok()?;
    file.read_exact(&mut cd).ok()?;

    let mut pos = 0usize;
    for _ in 0..entries {
        let header = cd.get(pos..pos + 46)?;
        if header[..4] != CENTRAL_SIG {
            return None;
        }
        let name_len = u16::from_le_bytes([header[28], header[29]]) as usize;
        let extra_len = u16::from_le_bytes([header[30], header[31]]) as usize;
        let comment_len = u16::from_le_bytes([header[32], header[33]]) as usize;
        let name_start = pos + 46;
        let name = cd.get(name_start..name_start + name_len)?;
        if predicate(name) {
            return Some(true);
        }
        pos = name_start
            .checked_add(name_len)?
            .checked_add(extra_len)?
            .checked_add(comment_len)?;
    }
    Some(false)
}

/// One candidate file inside a cache version directory.
#[derive(Debug)]
struct ArtifactCandidate {
    path: PathBuf,
    /// File name is the coordinate's primary name (`<artifact>-<version>.aar|.jar`, or
    /// `<artifact>-<version>-sources.jar`), i.e. it carries no classifier/variant suffix.
    exact: bool,
    size: u64,
}

impl ArtifactCandidate {
    fn new(path: PathBuf, exact: bool) -> Self {
        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
        Self { path, exact, size }
    }
}

/// Total order for cached artifact files: exact primary name first, then the larger file,
/// then the lexicographically smallest path.
///
/// The path tie-break makes the choice a total order, so two publications with the same name
/// and size in different content-addressed hash directories resolve identically on every
/// machine and on every run, independent of `read_dir` (creation) order.
fn artifact_preference(a: &ArtifactCandidate, b: &ArtifactCandidate) -> std::cmp::Ordering {
    b.exact
        .cmp(&a.exact)
        .then_with(|| b.size.cmp(&a.size))
        .then_with(|| a.path.cmp(&b.path))
}

fn best_artifact(candidates: Vec<ArtifactCandidate>) -> Option<PathBuf> {
    candidates
        .into_iter()
        .min_by(artifact_preference)
        .map(|c| c.path)
}

/// Collect `-sources.jar` candidates from every hash directory of one version.
fn sources_candidates(version_dir: &Path, primary_sources: &str) -> Vec<ArtifactCandidate> {
    let mut out = Vec::new();
    for dir in sorted_hash_dirs(version_dir) {
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            if fname.ends_with("-sources.jar") && !fname.contains("-samples-sources.jar") {
                out.push(ArtifactCandidate::new(f.path(), fname == primary_sources));
            }
        }
    }
    out
}

/// Resolve the binary and sources artifacts of one Maven-local version directory.
///
/// Unlike the Gradle cache, Maven stores the files directly under
/// `<group>/<artifact>/<version>/` with no hash subdirectory. Selection uses the same total
/// order as [`find_artifact_files`]: exact primary name, then largest file, then path. AARs
/// still win over JARs so an Android publication is never replaced by its metadata JAR.
fn find_maven_artifact_files(
    version_dir: &Path,
    artifact: &str,
    version: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let primary_jar = format!("{artifact}-{version}.jar");
    let primary_aar = format!("{artifact}-{version}.aar");
    let primary_sources = format!("{artifact}-{version}-sources.jar");
    let mut aars = Vec::new();
    let mut jars = Vec::new();
    let mut sources = Vec::new();

    for entry in std::fs::read_dir(version_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().to_string();
        if fname.ends_with("-sources.jar") && !fname.contains("-samples-sources.jar") {
            sources.push(ArtifactCandidate::new(path, fname == primary_sources));
            continue;
        }
        if is_auxiliary_jar(&fname, &path) || !archive_has_bytecode(&path) {
            continue;
        }
        if fname.ends_with(".aar") {
            aars.push(ArtifactCandidate::new(path, fname == primary_aar));
        } else if fname.ends_with(".jar") {
            jars.push(ArtifactCandidate::new(path, fname == primary_jar));
        }
    }

    let bin = best_artifact(aars).or_else(|| best_artifact(jars))?;
    Some((bin, best_artifact(sources)))
}

fn find_artifact_files(
    version_dir: &Path,
    artifact_dir: &Path,
    version: &str,
) -> Option<(PathBuf, Option<PathBuf>)> {
    let artifact = artifact_dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let primary_jar = format!("{artifact}-{version}.jar");
    let primary_aar = format!("{artifact}-{version}.aar");
    let primary_sources = format!("{artifact}-{version}-sources.jar");
    let mut aars = Vec::new();
    let mut jars = Vec::new();
    let mut sources = Vec::new();

    for hash_dir in sorted_hash_dirs(version_dir) {
        let Ok(files) = std::fs::read_dir(&hash_dir) else {
            continue;
        };
        for f in files.flatten() {
            let fname = f.file_name().to_string_lossy().to_string();
            let path = f.path();
            if fname.ends_with("-sources.jar") && !fname.contains("-samples-sources.jar") {
                sources.push(ArtifactCandidate::new(path, fname == primary_sources));
            } else if is_auxiliary_jar(&fname, &path) {
                continue;
            } else if fname.ends_with(".aar") {
                if archive_has_bytecode(&path) {
                    aars.push(ArtifactCandidate::new(path, fname == primary_aar));
                }
            } else if fname.ends_with(".jar") && archive_has_bytecode(&path) {
                jars.push(ArtifactCandidate::new(path, fname == primary_jar));
            }
        }
    }

    // Prefer `.aar` when present in an Android artifact directory so metadata jars never shadow it;
    // otherwise use the regular `.jar`.
    let bin = best_artifact(aars).or_else(|| best_artifact(jars));
    let mut sources = best_artifact(sources);

    // If this version doesn't have `-sources.jar`, check sibling cached versions by distance
    // to the selected binary version: exact first, then the nearest older version. A newer
    // sources JAR must never be paired with an older binary (#317).
    if bin.is_some() && sources.is_none() {
        for (sibling, vpath) in sorted_version_dirs(artifact_dir, Some(version)) {
            if compare_versions(&sibling, version) == std::cmp::Ordering::Greater {
                continue;
            }
            let primary = format!("{artifact}-{sibling}-sources.jar");
            if let Some(found) = best_artifact(sources_candidates(&vpath, &primary)) {
                sources = Some(found);
                break;
            }
        }
    }

    bin.map(|b| (b, sources))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read, Write};

    /// Counts only the bytes actually consumed through `BufRead::consume`, so a streaming scan
    /// can be asserted to stop early instead of reading the whole file.
    struct CountingReader<R> {
        inner: R,
        consumed: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.consumed += n;
            Ok(n)
        }
    }

    impl<R: BufRead> BufRead for CountingReader<R> {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            self.inner.fill_buf()
        }

        fn consume(&mut self, amt: usize) {
            self.consumed += amt;
            self.inner.consume(amt);
        }
    }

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

    /// Write an artifact whose ZIP payload size is controlled, so selection between two
    /// cached publications can be asserted by file size.
    fn write_sized_artifact(path: &Path, payload: usize) {
        let data = vec![b'x'; payload];
        let fname = path.file_name().unwrap().to_string_lossy().to_string();
        if fname.ends_with(".aar") {
            write_zip(
                path,
                &[
                    ("AndroidManifest.xml", b"<manifest/>"),
                    ("classes.jar", data.as_slice()),
                ],
            );
        } else if fname.ends_with("-sources.jar") {
            write_zip(path, &[("Demo.kt", data.as_slice())]);
        } else {
            write_zip(path, &[("com/ex/Demo.class", data.as_slice())]);
        }
    }

    /// Relative path of the selected binary/sources pair, for order-independent assertions.
    fn selected_artifact_paths(
        version_dir: &Path,
        artifact_dir: &Path,
        version: &str,
    ) -> (String, Option<String>) {
        let (bin, src) = find_artifact_files(version_dir, artifact_dir, version).unwrap();
        let rel = |p: &Path| {
            p.strip_prefix(version_dir)
                .unwrap()
                .to_string_lossy()
                .into_owned()
        };
        (rel(&bin), src.as_deref().map(rel))
    }

    /// #558: one cache version directory can hold several content-addressed hash directories.
    /// Selection is exact primary name, then largest file, then path - never readdir order.
    #[test]
    fn gradle_artifact_selection_is_stable_across_hash_dir_creation_order() {
        fn populate(root: &Path, reverse: bool) {
            let vdir = root.join("com.ex/demo/1.0");
            let writes: [(PathBuf, usize); 4] = [
                (vdir.join("hash-a/demo-1.0.aar"), 8),
                (vdir.join("hash-z/demo-1.0.aar"), 64),
                (vdir.join("hash-a/demo-1.0-sources.jar"), 8),
                (vdir.join("hash-z/demo-1.0-sources.jar"), 64),
            ];
            let writes: Box<dyn Iterator<Item = (PathBuf, usize)>> = if reverse {
                Box::new(writes.into_iter().rev())
            } else {
                Box::new(writes.into_iter())
            };
            for (path, payload) in writes {
                write_sized_artifact(&path, payload);
            }
        }

        let first_tmp = tempfile::tempdir().unwrap();
        populate(first_tmp.path(), false);
        let first = selected_artifact_paths(
            &first_tmp.path().join("com.ex/demo/1.0"),
            &first_tmp.path().join("com.ex/demo"),
            "1.0",
        );
        for _ in 0..3 {
            assert_eq!(
                selected_artifact_paths(
                    &first_tmp.path().join("com.ex/demo/1.0"),
                    &first_tmp.path().join("com.ex/demo"),
                    "1.0",
                ),
                first,
                "selection changed between identical runs"
            );
        }
        assert_eq!(first.0, "hash-z/demo-1.0.aar");
        assert_eq!(first.1.as_deref(), Some("hash-z/demo-1.0-sources.jar"));

        let second_tmp = tempfile::tempdir().unwrap();
        populate(second_tmp.path(), true);
        let second = selected_artifact_paths(
            &second_tmp.path().join("com.ex/demo/1.0"),
            &second_tmp.path().join("com.ex/demo"),
            "1.0",
        );
        assert_eq!(
            second, first,
            "selection depended on hash directory creation order"
        );
    }

    #[test]
    fn gradle_artifact_selection_breaks_size_ties_by_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let vdir = root.join("com.ex/demo/2.0");
        // Create the lexicographically larger hash directory first: selection must ignore order.
        write_sized_artifact(&vdir.join("hash-z/demo-2.0.aar"), 32);
        write_sized_artifact(&vdir.join("hash-a/demo-2.0.aar"), 32);
        write_sized_artifact(&vdir.join("hash-z/demo-2.0-sources.jar"), 32);
        write_sized_artifact(&vdir.join("hash-a/demo-2.0-sources.jar"), 32);
        let (bin, src) = find_artifact_files(&vdir, &root.join("com.ex/demo"), "2.0").unwrap();
        assert!(bin.ends_with("hash-a/demo-2.0.aar"), "{bin:?}");
        assert!(src.unwrap().ends_with("hash-a/demo-2.0-sources.jar"));
    }

    #[test]
    fn gradle_artifact_selection_prefers_exact_primary_name_over_larger_classifier() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let vdir = root.join("com.ex/demo/3.0");
        write_sized_artifact(&vdir.join("hash-a/demo-3.0.jar"), 8);
        write_sized_artifact(&vdir.join("hash-z/demo-3.0-debug.jar"), 256);
        let (bin, _) = find_artifact_files(&vdir, &root.join("com.ex/demo"), "3.0").unwrap();
        assert!(bin.ends_with("hash-a/demo-3.0.jar"), "{bin:?}");
    }

    /// #558: the flat Maven-local layout has no hash directories, but `readdir` order still
    /// depends on file creation order, so the same total order must apply.
    #[test]
    fn maven_artifact_selection_is_stable_across_file_creation_order() {
        fn populate(root: &Path, reverse: bool) {
            let vdir = root.join("com.ex/demo/1.0");
            let writes: [(PathBuf, usize); 4] = [
                (vdir.join("demo-1.0-sources.jar"), 8),
                (vdir.join("demo-1.0-extra-sources.jar"), 64),
                (vdir.join("demo-1.0-debug.aar"), 16),
                (vdir.join("demo-1.0-release.aar"), 128),
            ];
            let writes: Box<dyn Iterator<Item = (PathBuf, usize)>> = if reverse {
                Box::new(writes.into_iter().rev())
            } else {
                Box::new(writes.into_iter())
            };
            for (path, payload) in writes {
                write_sized_artifact(&path, payload);
            }
        }

        let first_tmp = tempfile::tempdir().unwrap();
        populate(first_tmp.path(), false);
        let first =
            find_maven_artifact_files(&first_tmp.path().join("com.ex/demo/1.0"), "demo", "1.0")
                .unwrap();
        assert!(first.0.ends_with("demo-1.0-release.aar"), "{:?}", first.0);
        assert!(first.1.as_ref().unwrap().ends_with("demo-1.0-sources.jar"));

        let second_tmp = tempfile::tempdir().unwrap();
        populate(second_tmp.path(), true);
        let second =
            find_maven_artifact_files(&second_tmp.path().join("com.ex/demo/1.0"), "demo", "1.0")
                .unwrap();
        assert_eq!(
            first
                .0
                .strip_prefix(first_tmp.path())
                .unwrap()
                .to_string_lossy(),
            second
                .0
                .strip_prefix(second_tmp.path())
                .unwrap()
                .to_string_lossy(),
            "selection depended on file creation order"
        );
    }

    #[test]
    fn maven_artifact_selection_prefers_exact_then_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let vdir = root.join("com.ex/demo/2.0");
        write_sized_artifact(&vdir.join("demo-2.0-fat.jar"), 64);
        write_sized_artifact(&vdir.join("demo-2.0.jar"), 8);
        let (bin, _) = find_maven_artifact_files(&vdir, "demo", "2.0").unwrap();
        assert!(bin.ends_with("demo-2.0.jar"), "{bin:?}");

        // No exact name and equal sizes: path is the final tie-break.
        let vdir = root.join("com.ex/demo/3.0");
        write_sized_artifact(&vdir.join("demo-3.0-zzz.jar"), 32);
        write_sized_artifact(&vdir.join("demo-3.0-aaa.jar"), 32);
        let (bin, _) = find_maven_artifact_files(&vdir, "demo", "3.0").unwrap();
        assert!(bin.ends_with("demo-3.0-aaa.jar"), "{bin:?}");
    }

    fn write_fake_android_sdk(workspace: &Path, platform: &str, sources: &[&str]) -> PathBuf {
        let sdk = workspace.join("android-sdk");
        std::fs::create_dir_all(sdk.join("platforms").join(platform)).unwrap();
        std::fs::write(sdk.join("platforms").join(platform).join("android.jar"), b"jar")
            .unwrap();
        for src in sources {
            std::fs::create_dir_all(sdk.join("sources").join(src)).unwrap();
        }
        std::fs::create_dir_all(workspace).unwrap();
        std::fs::write(
            workspace.join("local.properties"),
            format!("sdk.dir={}\n", sdk.display()),
        )
        .unwrap();
        sdk
    }

    /// #426: `platforms/android-37.0` pairs with `sources/android-37.0`; reconstructing the
    /// sources path from the truncated API level (`android-37`) misses it.
    #[test]
    fn android_sources_dir_uses_the_real_platform_directory_name() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        let sdk = write_fake_android_sdk(&workspace, "android-37.0", &["android-37.0"]);

        let (jar, sources) = discover_android_sdk(&workspace, Some(37));
        assert!(jar.is_some_and(|j| j.ends_with("platforms/android-37.0/android.jar")));
        assert_eq!(sources, Some(sdk.join("sources/android-37.0")));
    }

    /// #426: a pure-JVM workspace must not index `android.jar` just because the machine has an
    /// Android SDK installed - that would resolve `java.*` against Android stubs.
    #[test]
    fn android_sdk_is_only_discovered_for_android_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("ws");
        write_fake_android_sdk(&workspace, "android-34", &["android-34"]);

        assert_eq!(discover_android_sdk_for(&workspace, None, false), (None, None));
        let (jar, sources) = discover_android_sdk_for(&workspace, None, true);
        assert!(jar.is_some());
        assert!(sources.is_some());
    }

    /// #382: startup must not read every source file in full just to see its imports. The scan
    /// streams the header and stops at the first declaration, leaving a huge body untouched.
    #[test]
    fn scoped_import_scan_reuses_its_warm_cache_until_a_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        std::fs::write(&file, "import com.intellij.psi.PsiMethod\n").unwrap();

        let first = detect_scoped_imports(root, [src.as_path()]);
        assert_eq!(first.intellij, vec!["com/intellij/psi".to_string()]);
        assert!(root.join(".knav/cache/scoped_imports.json").is_file());

        // Unchanged stamps: the cached result is returned.
        let second = detect_scoped_imports(root, [src.as_path()]);
        assert_eq!(first, second);

        // A changed file invalidates the manifest and is rescanned.
        std::thread::sleep(std::time::Duration::from_millis(10));
        std::fs::write(&file, "import org.hamcrest.Matcher\n").unwrap();
        let third = detect_scoped_imports(root, [src.as_path()]);
        assert!(third.hamcrest);
        assert!(third.intellij.is_empty());
    }

    #[test]
    fn scoped_import_scan_stops_after_the_import_block() {
        let body = format!(
            "// license\npackage com.example\n\nimport com.intellij.psi.PsiMethod\n\nclass Huge {{\n{}\n}}\n",
            "// filler\n".repeat(200_000)
        );
        let total = body.len();
        let mut reader = CountingReader {
            inner: BufReader::with_capacity(4096, Cursor::new(body.into_bytes())),
            consumed: 0,
        };

        let scopes = scan_scoped_imports_in_reader(&mut reader);
        assert_eq!(scopes.intellij, vec!["com/intellij/psi".to_string()]);
        assert_eq!(
            scopes.intellij_types,
            vec!["com/intellij/psi/PsiMethod".to_string()]
        );
        assert!(
            reader.consumed < total / 100,
            "read {} of {} bytes",
            reader.consumed,
            total
        );
    }

    #[test]
    fn central_directory_bytecode_check_matches_zip_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let jar = root.join("plain.jar");
        write_zip(
            &jar,
            &[
                ("module-info.class", b"x"),
                ("META-INF/MANIFEST.MF", b"x"),
                ("com/example/Main.class", b"x"),
            ],
        );
        assert!(archive_has_bytecode(&jar));

        let empty_jar = root.join("empty.jar");
        write_zip(&empty_jar, &[("module-info.class", b"x"), ("README.txt", b"x")]);
        assert!(!archive_has_bytecode(&empty_jar));

        let aar = root.join("library.aar");
        write_zip(&aar, &[("AndroidManifest.xml", b"x"), ("classes.jar", b"x")]);
        assert!(archive_has_bytecode(&aar));

        let empty_aar = root.join("empty.aar");
        write_zip(&empty_aar, &[("AndroidManifest.xml", b"x")]);
        assert!(!archive_has_bytecode(&empty_aar));
    }

    #[test]
    fn gradle_subset_materialization_is_immutable_across_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        let a = root.join("gradle-home/8.10/generated-gradle-jars/gradle-api-8.10.jar");
        write_zip(&a, &[("org/gradle/api/Project.class", b"a")]);
        let first = materialize_gradle_subset(root, std::slice::from_ref(&a), GradleSubset::Api)
            .expect("first subset");
        assert!(first.is_file());

        // A second Gradle distribution materializes a different content key. The first path may
        // still be in use by another build, so it must never be unlinked (#222).
        let b = root.join("gradle-home/8.11/generated-gradle-jars/gradle-api-8.11.jar");
        write_zip(&b, &[("org/gradle/api/Project.class", b"b")]);
        let second = materialize_gradle_subset(root, &[b], GradleSubset::Api).expect("second");
        assert_ne!(first, second);
        assert!(
            first.is_file(),
            "a returned subset JAR was unlinked by a later materialization"
        );
        assert!(second.is_file());
    }

    /// #425: convention plugins import public Gradle packages outside the old allowlist
    /// (`org.gradle.jvm.toolchain.JavaLanguageVersion`), while implementation trees stay out.
    #[test]
    fn gradle_api_subset_keeps_every_public_org_gradle_package() {
        for name in [
            "org/gradle/jvm/toolchain/JavaLanguageVersion.class",
            "org/gradle/plugins/application/ApplicationPlugin.class",
            "org/gradle/language/java/JavaSourceSet.class",
            "org/gradle/testing/jacoco/tasks/JacocoReport.class",
            "org/gradle/api/Project.class",
            "org/gradle/StartParameter.class",
        ] {
            assert!(
                gradle_subset_includes(GradleSubset::Api, name),
                "{name} must be part of the Gradle API subset"
            );
        }
        for name in [
            "org/gradle/api/internal/Internal.class",
            "org/gradle/internal/impl/Thing.class",
            "org/gradle/kotlin/dsl/support/KotlinDslSupport.class",
            "org/gradle/api/support/Unsupported.class",
        ] {
            assert!(
                !gradle_subset_includes(GradleSubset::Api, name),
                "{name} must stay out of the Gradle API subset"
            );
        }
    }

    /// #425: `java.smartcardio` completes the `javax.*` surface the JDK subset promises.
    #[test]
    fn jdk_subset_includes_smartcardio() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.smartcardio.jmod"),
            &[("classes/javax/smartcardio/CardTerminal.class", b"x")],
        );
        let entries = jdk_library_entries(root, &jdk);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let file = std::fs::File::open(&entries[0].jar_path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        assert!(zip.by_name("javax/smartcardio/CardTerminal.class").is_ok());
    }

    #[test]
    fn jdk_subset_includes_java_desktop_swing_and_awt() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.base.jmod"),
            &[("classes/java/lang/Object.class", b"x")],
        );
        write_zip(
            &jdk.join("jmods/java.desktop.jmod"),
            &[
                ("classes/javax/swing/Icon.class", b"x"),
                ("classes/java/awt/Component.class", b"x"),
                ("classes/java/awt/datatransfer/StringSelection.class", b"x"),
                ("classes/sun/awt/NotPublic.class", b"x"),
            ],
        );

        let entries = jdk_library_entries(root, &jdk);
        assert_eq!(entries.len(), 1, "{entries:?}");
        let file = std::fs::File::open(&entries[0].jar_path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        assert!(zip.by_name("javax/swing/Icon.class").is_ok());
        assert!(zip.by_name("java/awt/Component.class").is_ok());
        assert!(zip
            .by_name("java/awt/datatransfer/StringSelection.class")
            .is_ok());
        assert!(
            zip.by_name("sun/awt/NotPublic.class").is_err(),
            "JDK internals must stay filtered out"
        );
    }

    #[test]
    fn jdk_fallback_is_used_only_when_android_jar_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.base.jmod"),
            &[("classes/java/lang/Object.class", b"x")],
        );
        let android_jar = root.join("android.jar");
        std::fs::write(&android_jar, b"x").unwrap();

        assert!(
            jdk_fallback_entries(root, Some(&jdk), Some(&android_jar)).is_empty(),
            "android.jar already supplies java.*"
        );
        let entries = jdk_fallback_entries(root, Some(&jdk), None);
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert!(
            entries[0]
                .coordinates
                .as_deref()
                .is_some_and(|c| c.starts_with("jdk:core:"))
        );
        assert!(entries[0].jar_path.is_file());
        assert!(jdk_fallback_entries(root, None, None).is_empty());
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
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut seen,
            &mut FxHashMap::default(),
            true,
        );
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

    const GRADLE_MODULE_FIXTURE: &str = r#"{
      "formatVersion": "1.1",
      "component": {"group": "androidx.compose.material3", "module": "material3", "version": "1.3.0", "attributes": {"org.gradle.status": "release"}},
      "variants": [
        {
          "name": "androidApiElements-published",
          "attributes": {"org.gradle.jvm.environment": "android", "org.jetbrains.kotlin.platform.type": "androidJvm", "org.gradle.usage": "java-api"},
          "files": [{"name": "material3-android-1.3.0.aar", "url": "material3-android-1.3.0.aar"}],
          "dependencies": [{"group": "androidx.compose.ui", "module": "ui", "version": {"requires": "1.7.0"}}],
          "dependencyConstraints": [{"group": "androidx.compose.foundation", "module": "foundation", "version": {"requires": "1.7.0"}}],
          "available-at": {"group": "androidx.compose.material3", "module": "material3-android", "version": "1.3.0"}
        },
        {
          "name": "jvmApiElements-published",
          "attributes": {"org.gradle.jvm.environment": "standard-jvm", "org.jetbrains.kotlin.platform.type": "jvm", "org.gradle.usage": "java-api"},
          "files": [{"name": "material3-jvm-1.3.0.jar", "url": "material3-jvm-1.3.0.jar"}]
        },
        {
          "name": "jvmRuntimeElements-published",
          "attributes": {"org.gradle.jvm.environment": "standard-jvm", "org.gradle.usage": "java-runtime"},
          "files": [{"name": "material3-jvm-1.3.0.jar", "url": "material3-jvm-1.3.0.jar"}]
        }
      ]
    }"#;

    /// The published file is named by `url`; `name` may be a Gradle-internal alias.
    #[test]
    fn gradle_module_metadata_uses_the_published_file_url() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let version_dir = root.join("g/lib/1.0");
        std::fs::create_dir_all(version_dir.join("h1")).unwrap();
        std::fs::write(
            version_dir.join("h1/lib-1.0.module"),
            r#"{
              "formatVersion": "1.1",
              "component": {"group": "g", "module": "lib", "version": "1.0"},
              "variants": [{
                "name": "jvmApiElements-published",
                "attributes": {"org.jetbrains.kotlin.platform.type": "jvm", "org.gradle.usage": "java-api"},
                "files": [{"name": "lib-release.jar", "url": "lib-jvm-1.0.jar"}]
              }]
            }"#,
        )
        .unwrap();
        write_bytecode_jar(&version_dir.join("h2/lib-jvm-1.0.jar"), "g/lib/Real.class");
        // The stale alias must never shadow the published artifact.
        write_bytecode_jar(&version_dir.join("h3/lib-release.jar"), "g/lib/Alias.class");
        let resolved = gradle_module_meta::resolve(
            root,
            "g",
            "lib",
            Some("1.0"),
            gradle_module_meta::Platform::Jvm,
            &mut ArtifactDiagnostics::default(),
        );
        match resolved {
            gradle_module_meta::ModuleLookup::Resolved(module) => assert!(
                module.binary.ends_with("lib-jvm-1.0.jar"),
                "selected {:?}",
                module.binary
            ),
            _ => panic!("metadata did not resolve the published artifact"),
        }
    }

    /// #482: parse real-shaped Gradle Module Metadata 1.1 and prefer the `java-api` variant.
    #[test]
    fn gradle_module_metadata_parses_v1_1_variants() {
        let meta = gradle_module_meta::parse(GRADLE_MODULE_FIXTURE.as_bytes()).unwrap();
        assert_eq!(meta.variants.len(), 3);
        let android = &meta.variants[0];
        assert_eq!(
            android.platform,
            Some(gradle_module_meta::Platform::Android)
        );
        assert_eq!(
            android.available_at.as_ref().map(|c| c.module.as_str()),
            Some("material3-android")
        );
        assert_eq!(android.constraints.len(), 1);
        assert_eq!(
            gradle_module_meta::select_variant(&meta, gradle_module_meta::Platform::Jvm)
                .unwrap()
                .name,
            "jvmApiElements-published"
        );
    }

    /// #482: `available-at` redirects the root component to the platform module, and each
    /// platform selects only its own variants.
    #[test]
    fn gradle_module_metadata_follows_available_at_per_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/root/1.0/h1/root-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"root","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"androidJvm","org.gradle.usage":"java-api"},"available-at":{"group":"com.ex","module":"root-android","version":"1.0"}},
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"root-jvm-1.0.jar","url":"root-jvm-1.0.jar"}]}
            ]}"#,
        );
        write_module(
            &root.join("com.ex/root-android/1.0/h2/root-android-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"root-android","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"androidJvm","org.gradle.usage":"java-api"},"files":[{"name":"root-android-1.0.aar","url":"root-android-1.0.aar"}]}
            ]}"#,
        );
        write_zip(
            &root.join("com.ex/root/1.0/h3/root-jvm-1.0.jar"),
            &[("com/ex/Root.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("com.ex/root-android/1.0/h4/root-android-1.0.aar"),
            &[("classes.jar", b"PK")],
        );

        match gradle_module_meta::resolve(
            root,
            "com.ex",
            "root",
            Some("1.0"),
            gradle_module_meta::Platform::Android,
            &mut ArtifactDiagnostics::default(),
        ) {
            gradle_module_meta::ModuleLookup::Resolved(module) => {
                assert_eq!(module.coordinates.module, "root-android");
                assert!(module.binary.to_string_lossy().ends_with("root-android-1.0.aar"));
            }
            _ => panic!("android variant did not follow available-at"),
        }
        match gradle_module_meta::resolve(
            root,
            "com.ex",
            "root",
            Some("1.0"),
            gradle_module_meta::Platform::Jvm,
            &mut ArtifactDiagnostics::default(),
        ) {
            gradle_module_meta::ModuleLookup::Resolved(module) => {
                assert_eq!(module.coordinates.module, "root");
                assert!(module.binary.to_string_lossy().ends_with("root-jvm-1.0.jar"));
            }
            _ => panic!("jvm variant was not selected"),
        }
    }

    /// #482: the workspace platform decides which `.module` variant is indexed when both are
    /// published under the same component.
    #[test]
    fn gradle_module_metadata_selects_variant_by_workspace_platform() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/multi/1.0/h1/multi-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"multi","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.gradle.jvm.environment":"android","org.gradle.usage":"java-api"},"files":[{"name":"multi-android-1.0.aar","url":"multi-android-1.0.aar"}]},
              {"name":"jvmApiElements-published","attributes":{"org.gradle.jvm.environment":"standard-jvm","org.gradle.usage":"java-api"},"files":[{"name":"multi-jvm-1.0.jar","url":"multi-jvm-1.0.jar"}]}
            ]}"#,
        );
        write_zip(
            &root.join("com.ex/multi/1.0/h2/multi-android-1.0.aar"),
            &[("classes.jar", b"PK")],
        );
        write_zip(
            &root.join("com.ex/multi/1.0/h3/multi-jvm-1.0.jar"),
            &[("com/ex/Multi.class", b"\xCA\xFE\xBA\xBE")],
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "multi".to_string()),
            (Some("1.0".to_string()), false),
        );
        let android = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        assert_eq!(
            android[0].coordinates.as_deref(),
            Some("com.ex:multi:1.0")
        );
        assert!(android[0].jar_path.to_string_lossy().ends_with("multi-android-1.0.aar"));
        let jvm = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            false,
        );
        assert!(jvm[0].jar_path.to_string_lossy().ends_with("multi-jvm-1.0.jar"));
    }

    /// #482: a `.module` whose selected variant names an artifact that is not cached locally must
    /// not hide the base JAR that suffix probing would have indexed. `Unusable` metadata is a soft
    /// miss, never a veto on the whole candidate list.
    #[test]
    fn module_variant_with_absent_artifact_falls_back_to_cached_base_jar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/foo/2.0/h1/foo-2.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"foo","version":"2.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"foo-2.0.jar","url":"foo-2.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/foo/1.0/h2/foo-1.0.jar"), "com/ex/Foo.class");

        let mut by_ga = FxHashMap::default();
        by_ga.insert(("com.ex".to_string(), "foo".to_string()), (None, false));
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            false,
        );
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.to_string_lossy().ends_with("foo-1.0.jar"));
    }

    /// #482: when `available-at` points at a module that is not in the cache, resolution must
    /// give up on the redirect and fall back to suffix probing instead of dropping the artifact.
    #[test]
    fn module_available_at_missing_target_falls_back_to_suffix_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/bar/1.0/h1/bar-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"bar","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"androidJvm","org.gradle.usage":"java-api"},"available-at":{"group":"com.ex","module":"bar-android","version":"1.0"}}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/bar/1.0/h2/bar-1.0.jar"), "com/ex/Bar.class");

        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "bar".to_string()),
            (Some("1.0".to_string()), false),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.to_string_lossy().ends_with("bar-1.0.jar"));
    }

    /// #482: a cached requested version is authoritative. A newer cached version's `.module`
    /// must never be borrowed when the requested version exists (even without its own metadata),
    /// otherwise the resolved artifact silently drifts to a different version.
    #[test]
    fn module_resolution_does_not_borrow_a_newer_cached_version_when_requested_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Requested 1.5.0 is cached but publishes no `.module`; 1.6.0 does.
        write_bytecode_jar(
            &root.join("com.ex/lib/1.5.0/h1/lib-1.5.0.jar"),
            "com/ex/Lib.class",
        );
        write_module(
            &root.join("com.ex/lib/1.6.0/h1/lib-1.6.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"lib","version":"1.6.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"lib-1.6.0.jar","url":"lib-1.6.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(
            &root.join("com.ex/lib/1.6.0/h2/lib-1.6.0.jar"),
            "com/ex/Lib.class",
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "lib".to_string()),
            (Some("1.5.0".to_string()), false),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            false,
        );
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(
            libs[0].jar_path.to_string_lossy().ends_with("lib-1.5.0.jar"),
            "newer cached version shadowed the requested one: {libs:?}"
        );
        assert_eq!(libs[0].coordinates.as_deref(), Some("com.ex:lib:1.5.0"));
    }

    /// #482: only an absent requested version may fall back to another cached version.
    #[test]
    fn module_resolution_uses_a_cached_version_when_requested_is_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/lib/1.6.0/h1/lib-1.6.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"lib","version":"1.6.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"lib-1.6.0.jar","url":"lib-1.6.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(
            &root.join("com.ex/lib/1.6.0/h2/lib-1.6.0.jar"),
            "com/ex/Lib.class",
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "lib".to_string()),
            (Some("9.9.9".to_string()), false),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            false,
        );
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.to_string_lossy().ends_with("lib-1.6.0.jar"));
        assert_eq!(libs[0].coordinates.as_deref(), Some("com.ex:lib:1.6.0"));
    }

    /// #482: an `available-at` redirect is additive. The base artifact's cached classes must
    /// stay indexed next to the redirected platform artifact.
    #[test]
    fn module_available_at_keeps_the_base_artifact_classes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/win/1.0/h1/win-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"win","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"androidJvm","org.gradle.usage":"java-api"},"available-at":{"group":"com.ex","module":"win-core","version":"1.0"}}
            ]}"#,
        );
        write_module(
            &root.join("com.ex/win-core/1.0/h2/win-core-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"win-core","version":"1.0"},"variants":[
              {"name":"androidApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"androidJvm","org.gradle.usage":"java-api"},"files":[{"name":"win-core-1.0.aar","url":"win-core-1.0.aar"}]}
            ]}"#,
        );
        write_zip(
            &root.join("com.ex/win/1.0/h3/win-1.0.aar"),
            &[("classes.jar", b"PK")],
        );
        write_zip(
            &root.join("com.ex/win-core/1.0/h4/win-core-1.0.aar"),
            &[("classes.jar", b"PK")],
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "win".to_string()),
            (Some("1.0".to_string()), false),
        );
        let names = resolved_jar_names(
            &resolve_cached_libraries_in(
                &by_ga,
                root,
                None,
                &mut FxHashSet::default(),
                &mut FxHashMap::default(),
                true,
            ),
            root,
        );
        assert!(
            names.iter().any(|n| n.ends_with("win-core-1.0.aar")),
            "redirected artifact missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("win-1.0.aar")),
            "available-at dropped the base artifact classes: {names:?}"
        );
    }

    /// #482: a variant's dependency list is additive with the POM transitives, never a
    /// replacement for them. Both edges must be expanded.
    #[test]
    fn module_variant_dependencies_are_unioned_with_pom_transitives() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/app/1.0/h1/app-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"app","version":"1.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"app-1.0.jar","url":"app-1.0.jar"}],"dependencies":[{"group":"com.ex","module":"dep-a","version":{"requires":"1.0"}}]}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/app/1.0/h2/app-1.0.jar"), "com/ex/App.class");
        write_pom(
            &root.join("com.ex/app/1.0/h3/app-1.0.pom"),
            r#"<project><groupId>com.ex</groupId><artifactId>app</artifactId><version>1.0</version>
  <dependencies><dependency><groupId>com.ex</groupId><artifactId>dep-b</artifactId><version>1.0</version></dependency></dependencies>
</project>"#,
        );
        write_bytecode_jar(
            &root.join("com.ex/dep-a/1.0/h1/dep-a-1.0.jar"),
            "com/ex/DepA.class",
        );
        write_bytecode_jar(
            &root.join("com.ex/dep-b/1.0/h1/dep-b-1.0.jar"),
            "com/ex/DepB.class",
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "app".to_string()),
            (Some("1.0".to_string()), true),
        );
        let names = resolved_jar_names(
            &resolve_cached_libraries_in(
                &by_ga,
                root,
                None,
                &mut FxHashSet::default(),
                &mut FxHashMap::default(),
                false,
            ),
            root,
        );
        assert!(
            names.iter().any(|n| n.ends_with("dep-a-1.0.jar")),
            "variant dependency missing: {names:?}"
        );
        assert!(
            names.iter().any(|n| n.ends_with("dep-b-1.0.jar")),
            "POM transitive was replaced by the variant dependency list: {names:?}"
        );
    }

    /// #482: `.module` selection is preferential. On a mixed fixture (usable metadata, unusable
    /// metadata, no metadata) the resolved artifact set must be a superset of the same fixture
    /// with every `.module` removed, i.e. the pre-`.module` suffix-probing result.
    #[test]
    fn module_aware_resolution_is_superset_of_suffix_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // Usable metadata: variant names the JAR that probing would also pick.
        write_module(
            &root.join("com.ex/a/1.0/h1/a-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"a","version":"1.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"a-jvm-1.0.jar","url":"a-jvm-1.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/a/1.0/h2/a-jvm-1.0.jar"), "com/ex/A.class");
        // Unusable metadata: `available-at` target is absent, base JAR is cached.
        write_module(
            &root.join("com.ex/b/1.0/h1/b-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"b","version":"1.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"available-at":{"group":"com.ex","module":"b-missing","version":"1.0"}}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/b/1.0/h2/b-1.0.jar"), "com/ex/B.class");
        // No metadata at all.
        write_bytecode_jar(&root.join("com.ex/c/1.0/h1/c-1.0.jar"), "com/ex/C.class");
        // Usable metadata that redirects to an existing platform module.
        write_module(
            &root.join("com.ex/d/1.0/h1/d-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"d","version":"1.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"d-jvm-1.0.jar","url":"d-jvm-1.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(&root.join("com.ex/d/1.0/h2/d-jvm-1.0.jar"), "com/ex/D.class");

        let mut by_ga = FxHashMap::default();
        for artifact in ["a", "b", "c", "d"] {
            by_ga.insert(
                ("com.ex".to_string(), artifact.to_string()),
                (Some("1.0".to_string()), false),
            );
        }
        let with_modules = resolved_jar_names(
            &resolve_cached_libraries_in(
                &by_ga,
                root,
                None,
                &mut FxHashSet::default(),
                &mut FxHashMap::default(),
                false,
            ),
            root,
        );
        remove_module_files(root);
        let without_modules = resolved_jar_names(
            &resolve_cached_libraries_in(
                &by_ga,
                root,
                None,
                &mut FxHashSet::default(),
                &mut FxHashMap::default(),
                false,
            ),
            root,
        );
        assert!(
            with_modules.is_superset(&without_modules),
            ".module selection dropped artifacts: with={with_modules:?} without={without_modules:?}"
        );
    }

    /// #482: without a `.module`, pure-JVM workspaces probe `-jvm` before `-android`; Android
    /// workspaces keep the historical `-android` first order.
    #[test]
    fn suffix_probing_orders_jvm_first_for_pure_jvm_workspaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join("com.ex/probe-android/1.0/h1/probe-android-1.0.aar"),
            &[("classes.jar", b"PK")],
        );
        write_zip(
            &root.join("com.ex/probe-jvm/1.0/h2/probe-jvm-1.0.jar"),
            &[("com/ex/Probe.class", b"\xCA\xFE\xBA\xBE")],
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "probe".to_string()),
            (Some("1.0".to_string()), false),
        );
        let jvm = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            false,
        );
        assert_eq!(
            jvm[0].coordinates.as_deref(),
            Some("com.ex:probe-jvm:1.0")
        );
        let android = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        assert_eq!(
            android[0].coordinates.as_deref(),
            Some("com.ex:probe-android:1.0")
        );
    }

    /// #482: `.module` `dependencyConstraints` pin versionless dependencies like a BOM.
    #[test]
    fn gradle_module_constraints_feed_managed_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/bom/1.0/h1/bom-1.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"bom","version":"1.0"},"variants":[
              {"name":"apiElements-published","attributes":{"org.gradle.usage":"java-api"},"dependencyConstraints":[{"group":"com.ex","module":"lib","version":{"requires":"1.2.0"}}]}
            ]}"#,
        );
        for version in ["1.2.0", "2.0.0"] {
            write_bytecode_jar(
                &root.join(format!("com.ex/lib/{version}/h/lib-{version}.jar")),
                "com/ex/Lib.class",
            );
        }
        let coords = vec![
            ("com.ex".to_string(), "bom".to_string(), Some("1.0".to_string())),
            ("com.ex".to_string(), "lib".to_string(), None),
        ];
        let libs = resolve_cached_libraries_with_root(&coords, root);
        let got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            got.iter().any(|c| c == "com.ex:lib:1.2.0"),
            ".module dependencyConstraints were not applied: {got:?}"
        );
        assert!(
            !got.iter().any(|c| c == "com.ex:lib:2.0.0"),
            "newest cached version beat the module constraint: {got:?}"
        );
    }

    #[test]
    fn metadata_named_jar_with_bytecode_is_not_auxiliary() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join(
                "org.tensorflow/tensorflow-lite-metadata/0.2.0/h1/tensorflow-lite-metadata-0.2.0.jar",
            ),
            &[(
                "org/tensorflow/lite/metadata/Metadata.class",
                b"\xCA\xFE\xBA\xBE",
            )],
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            (
                "org.tensorflow".to_string(),
                "tensorflow-lite-metadata".to_string(),
            ),
            (Some("0.2.0".to_string()), false),
        );
        let mut seen = FxHashSet::default();
        let libs =
            resolve_cached_libraries_in(
                &by_ga,
                root,
                None,
                &mut seen,
                &mut FxHashMap::default(),
                true,
            );
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0]
            .jar_path
            .to_string_lossy()
            .ends_with("tensorflow-lite-metadata-0.2.0.jar"));
    }

    #[test]
    fn compare_versions_orders_numeric_prerelease_runs() {
        use std::cmp::Ordering;
        assert_eq!(
            compare_versions("1.0.0-alpha10", "1.0.0-alpha2"),
            Ordering::Greater
        );
        assert_eq!(
            compare_versions("1.0.0-alpha2", "1.0.0-alpha10"),
            Ordering::Less
        );
        assert_eq!(compare_versions("1.0.0", "1.0.0-rc1"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0-rc1", "1.0.0"), Ordering::Less);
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
  <profiles><profile><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>profileonly</artifactId><version>1.0</version></dependency>
  </dependencies></profile></profiles>
  <build><plugins><plugin><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>pluginonly</artifactId><version>1.0</version></dependency>
  </dependencies></plugin></plugins></build>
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
        for artifact in ["profileonly", "pluginonly"] {
            write_zip(
                &root.join(format!("com.ex/{artifact}/1.0/h4/{artifact}-1.0.jar")),
                &[("com/ex/X.class", b"\xCA\xFE\xBA\xBE")],
            );
        }

        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "parent".to_string()),
            (Some("1.0".to_string()), true),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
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
            !coords.iter().any(|c| c.contains("profileonly") || c.contains("pluginonly")),
            "profile/plugin dependencies are not on the consumer classpath: {coords:?}"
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

    /// #559: a cached artifact with an unparseable POM still resolves, but the transitive graph
    /// it drops must be reported instead of silently disappearing.
    #[test]
    fn malformed_pom_is_reported_instead_of_silently_dropping_transitives() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join("com.ex/lib/1.0/h1/lib-1.0.jar"),
            &[("com/ex/Lib.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_pom(
            &root.join("com.ex/lib/1.0/h2/lib-1.0.pom"),
            "<project><dependencies><dependency><groupId>com.ex</groupId>",
        );
        write_zip(
            &root.join("com.ex/child/1.0/h3/child-1.0.jar"),
            &[("com/ex/Child.class", b"\xCA\xFE\xBA\xBE")],
        );
        let coords = vec![(
            "com.ex".to_string(),
            "lib".to_string(),
            Some("1.0".to_string()),
        )];
        let (_libs, report) = resolve_cached_libraries_with_roots_reporting(
            &coords,
            &FxHashSet::default(),
            root,
            None,
            true,
        );
        assert_eq!(report.resolved, 1, "the JAR itself still resolves: {report:?}");
        assert_eq!(report.malformed, vec!["com.ex:lib:1.0".to_string()]);
        assert_eq!(report.skipped_transitive, vec!["com.ex:lib:1.0".to_string()]);
    }

    /// #559: malformed Gradle Module Metadata is reported too, even though suffix probing keeps
    /// the artifact usable.
    #[test]
    fn malformed_module_metadata_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_module(
            &root.join("com.ex/lib/1.0/h1/lib-1.0.module"),
            "{\"formatVersion\":\"1.1\",",
        );
        write_zip(
            &root.join("com.ex/lib/1.0/h2/lib-1.0.jar"),
            &[("com/ex/Lib.class", b"\xCA\xFE\xBA\xBE")],
        );
        let coords = vec![(
            "com.ex".to_string(),
            "lib".to_string(),
            Some("1.0".to_string()),
        )];
        let (libs, report) = resolve_cached_libraries_with_roots_reporting(
            &coords,
            &FxHashSet::default(),
            root,
            None,
            true,
        );
        assert_eq!(report.resolved, 1, "suffix probing keeps the JAR: {report:?}");
        assert!(!libs.is_empty());
        assert_eq!(report.malformed, vec!["com.ex:lib:1.0".to_string()]);
        assert_eq!(report.skipped_transitive, vec!["com.ex:lib:1.0".to_string()]);
    }

    /// #427: a Maven range must bound the cached versions instead of silently picking newest.
    #[test]
    fn maven_version_ranges_bound_cached_versions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("com.ex/lib");
        for v in ["1.0.0", "1.12.1", "1.13.0"] {
            std::fs::create_dir_all(dir.join(v)).unwrap();
        }
        let versions = |spec: &str| -> Vec<String> {
            sorted_version_dirs(&dir, Some(spec))
                .into_iter()
                .map(|(v, _)| v)
                .collect()
        };
        assert_eq!(versions("[1.0.0]"), vec!["1.0.0"]);
        assert_eq!(versions("[1.0,2.0)"), vec!["1.13.0", "1.12.1", "1.0.0"]);
        assert_eq!(versions("1.12.+"), vec!["1.12.1"]);
        assert_eq!(versions("latest.release"), vec!["1.13.0", "1.12.1", "1.0.0"]);
        assert!(versions("[2.0,3.0)").is_empty());
    }

    /// #427: a POM pinning a transitive to `[1.0.0]` must resolve that exact cached version even
    /// though newer versions are cached.
    #[test]
    fn pom_version_range_pin_selects_the_bounded_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let pom_dir = root.join("com.ex/parent/1.0/h1");
        std::fs::create_dir_all(&pom_dir).unwrap();
        std::fs::write(
            pom_dir.join("parent-1.0.pom"),
            r#"<project><dependencies>
  <dependency><groupId>com.ex</groupId><artifactId>child</artifactId><version>[1.0.0]</version></dependency>
</dependencies></project>"#,
        )
        .unwrap();
        write_zip(
            &root.join("com.ex/parent/1.0/h2/parent-1.0.jar"),
            &[("com/ex/Parent.class", b"\xCA\xFE\xBA\xBE")],
        );
        for v in ["1.0.0", "1.13.0"] {
            write_zip(
                &root.join(format!("com.ex/child/{v}/h3/child-{v}.jar")),
                &[("com/ex/Child.class", b"\xCA\xFE\xBA\xBE")],
            );
        }
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "parent".to_string()),
            (Some("1.0".to_string()), true),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        let coords: Vec<_> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            coords.iter().any(|c| c == "com.ex:child:1.0.0"),
            "range pin ignored: {coords:?}"
        );
        assert!(!coords.iter().any(|c| c == "com.ex:child:1.13.0"));
    }

    /// #427: a BOM imported from a POM's `dependencyManagement` fills managed versions, and a
    /// versionless transitive stays queued instead of being dropped.
    #[test]
    fn imported_bom_fills_managed_versions_for_versionless_transitives() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let parent_dir = root.join("com.ex/parent/1.0/h1");
        std::fs::create_dir_all(&parent_dir).unwrap();
        std::fs::write(
            parent_dir.join("parent-1.0.pom"),
            r#"<project>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>bom</artifactId><version>1.0</version><type>pom</type><scope>import</scope></dependency>
  </dependencies></dependencyManagement>
  <dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>managed</artifactId></dependency>
    <dependency><groupId>com.ex</groupId><artifactId>loose</artifactId></dependency>
  </dependencies>
</project>"#,
        )
        .unwrap();
        write_zip(
            &root.join("com.ex/parent/1.0/h2/parent-1.0.jar"),
            &[("com/ex/Parent.class", b"\xCA\xFE\xBA\xBE")],
        );
        let bom_dir = root.join("com.ex/bom/1.0/h1");
        std::fs::create_dir_all(&bom_dir).unwrap();
        std::fs::write(
            bom_dir.join("bom-1.0.pom"),
            r#"<project>
  <properties><managed.version>3.3</managed.version></properties>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>managed</artifactId><version>${managed.version}</version></dependency>
  </dependencies></dependencyManagement>
</project>"#,
        )
        .unwrap();
        write_zip(
            &root.join("com.ex/managed/3.3/h3/managed-3.3.jar"),
            &[("com/ex/Managed.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("com.ex/loose/2.0/h4/loose-2.0.jar"),
            &[("com/ex/Loose.class", b"\xCA\xFE\xBA\xBE")],
        );
        let mut by_ga = FxHashMap::default();
        by_ga.insert(
            ("com.ex".to_string(), "parent".to_string()),
            (Some("1.0".to_string()), true),
        );
        let libs = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        let coords: Vec<_> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            coords.iter().any(|c| c == "com.ex:managed:3.3"),
            "imported BOM was not applied: {coords:?}"
        );
        assert!(
            coords.iter().any(|c| c == "com.ex:loose:2.0"),
            "versionless transitive was dropped: {coords:?}"
        );
    }


    fn write_pom(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn write_module(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, body).unwrap();
    }

    fn resolved_jar_names(entries: &[LibraryEntry], root: &Path) -> std::collections::BTreeSet<String> {
        entries
            .iter()
            .map(|e| {
                e.jar_path
                    .strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    fn remove_module_files(dir: &Path) {
        for entry in std::fs::read_dir(dir).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                remove_module_files(&path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("module") {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    fn write_bytecode_jar(path: &Path, class: &str) {
        write_zip(path, &[(class, b"\xCA\xFE\xBA\xBE")]);
    }

    /// #482: a `platform(...)` BOM pins a versionless dependency even when a newer version is
    /// cached, and the chosen version never depends on the coordinate input order.
    #[test]
    fn bom_pins_versionless_dependency_deterministically() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("androidx.compose/compose-bom/2024.09.00/h1/compose-bom-2024.09.00.pom"),
            r#"<project>
  <groupId>androidx.compose</groupId><artifactId>compose-bom</artifactId>
  <version>2024.09.00</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>androidx.compose.material3</groupId><artifactId>material3</artifactId><version>1.3.0</version></dependency>
    <dependency><groupId>androidx.compose.foundation</groupId><artifactId>foundation</artifactId><version>1.7.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#,
        );
        for (artifact, versions) in [
            ("material3", ["1.3.0", "1.4.0-alpha04"]),
            ("foundation", ["1.7.0", "1.9.0"]),
        ] {
            for (i, version) in versions.iter().enumerate() {
                write_bytecode_jar(
                    &root.join(format!(
                        "androidx.compose.{artifact}/{artifact}/{version}/h{i}/{artifact}-{version}.jar"
                    )),
                    &format!("androidx/compose/{artifact}/Type.class"),
                );
            }
        }

        let base = vec![
            (
                "androidx.compose".to_string(),
                "compose-bom".to_string(),
                Some("2024.09.00".to_string()),
            ),
            (
                "androidx.compose.material3".to_string(),
                "material3".to_string(),
                None,
            ),
            (
                "androidx.compose.foundation".to_string(),
                "foundation".to_string(),
                None,
            ),
        ];
        // Every rotation and its reverse: six distinct seed orders.
        let mut orders: Vec<Vec<_>> = Vec::new();
        for shift in 0..base.len() {
            let mut coords = base.clone();
            coords.rotate_left(shift);
            orders.push(coords.clone());
            coords.reverse();
            orders.push(coords);
        }
        let mut expected: Option<Vec<String>> = None;
        for (run, coords) in orders.iter().enumerate() {
            let libs = resolve_cached_libraries_with_root(coords, root);
            let mut got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
            got.sort();
            if let Some(prev) = &expected {
                assert_eq!(prev, &got, "nondeterministic result for seed order {run}");
            } else {
                expected = Some(got);
            }
        }
        let got = expected.unwrap();
        assert!(
            got.iter()
                .any(|c| c == "androidx.compose.material3:material3:1.3.0"),
            "BOM pin was not applied: {got:?}"
        );
        assert!(
            got.iter().any(|c| c == "androidx.compose.foundation:foundation:1.7.0"),
            "second BOM pin was not applied: {got:?}"
        );
        assert!(
            !got.iter()
                .any(|c| c.contains("1.4.0-alpha04") || c.contains("foundation:1.9.0")),
            "newest cached version beat the BOM pin: {got:?}"
        );
    }

    /// #557: an `enforcedPlatform(...)` BOM overrides a plain `platform(...)` BOM for the same
    /// managed coordinate, regardless of the coordinate sort order. `a:weaker-bom` sorts before
    /// `z:strong-bom`, so plain-first ordering alone would leave `x:y` at 1.0.
    #[test]
    fn enforced_platform_overrides_platform_bom() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let bom = |group: &str, artifact: &str, version: &str, managed: &str| {
            format!(
                r#"<project>
  <groupId>{group}</groupId><artifactId>{artifact}</artifactId>
  <version>{version}</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>x</groupId><artifactId>y</artifactId><version>{managed}</version></dependency>
  </dependencies></dependencyManagement>
</project>"#
            )
        };
        write_pom(
            &root.join("a/weaker-bom/1.0/h1/weaker-bom-1.0.pom"),
            &bom("a", "weaker-bom", "1.0", "1.0"),
        );
        write_pom(
            &root.join("z/strong-bom/1.0/h1/strong-bom-1.0.pom"),
            &bom("z", "strong-bom", "1.0", "2.0"),
        );
        for version in ["1.0", "2.0"] {
            write_bytecode_jar(
                &root.join(format!("x/y/{version}/h/y-{version}.jar")),
                "x/y/Y.class",
            );
        }
        let coords = vec![
            (
                "a".to_string(),
                "weaker-bom".to_string(),
                Some("1.0".to_string()),
            ),
            (
                "z".to_string(),
                "strong-bom".to_string(),
                Some("1.0".to_string()),
            ),
            ("x".to_string(), "y".to_string(), None),
        ];
        // Flip which BOM is enforced: the enforced one wins even when it sorts first.
        for (enforced, expected) in [("z", "2.0"), ("a", "1.0")] {
            let platforms: FxHashSet<PlatformCoordinate> = [
                (
                    "a".to_string(),
                    "weaker-bom".to_string(),
                    Some("1.0".to_string()),
                    enforced == "a",
                ),
                (
                    "z".to_string(),
                    "strong-bom".to_string(),
                    Some("1.0".to_string()),
                    enforced == "z",
                ),
            ]
            .into_iter()
            .collect();
            let (libs, _report) = resolve_cached_libraries_with_roots_reporting(
                &coords, &platforms, root, None, true,
            );
            let got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
            assert!(
                got.iter().any(|c| c == &format!("x:y:{expected}")),
                "enforced platform {enforced} did not win: {got:?}"
            );
            let other = if expected == "2.0" { "1.0" } else { "2.0" };
            assert!(
                !got.iter().any(|c| c == &format!("x:y:{other}")),
                "plain platform overrode the enforced one: {got:?}"
            );
        }
    }

    /// #554: a `platform(...)` BOM is a constraint platform, not a library. Its POM satisfies
    /// it, so it must not inflate the library declared/unresolved counts while a genuinely
    /// missing library is still reported.
    #[test]
    fn platform_bom_is_counted_separately_from_unresolved_libraries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("androidx.compose/compose-bom/2024.09.00/h1/compose-bom-2024.09.00.pom"),
            r#"<project>
  <groupId>androidx.compose</groupId><artifactId>compose-bom</artifactId>
  <version>2024.09.00</version><packaging>pom</packaging>
</project>"#,
        );
        let bom = (
            "androidx.compose".to_string(),
            "compose-bom".to_string(),
            Some("2024.09.00".to_string()),
        );
        let absent = (
            "org.example".to_string(),
            "absent".to_string(),
            Some("1.0".to_string()),
        );
        let coords = vec![bom.clone(), absent.clone()];
        let platforms: FxHashSet<PlatformCoordinate> =
            [(bom.0.clone(), bom.1.clone(), bom.2.clone(), false)]
                .into_iter()
                .collect();

        let (_libs, report) =
            resolve_cached_libraries_with_roots_reporting(&coords, &platforms, root, None, true);

        assert_eq!(report.declared, 1, "BOM must not be a declared library");
        assert_eq!(report.resolved, 0);
        assert_eq!(report.unresolved, vec!["org.example:absent:1.0".to_string()]);
        assert_eq!(report.platforms_declared, 1);
        assert_eq!(report.platforms_resolved, 1);
        assert_eq!(
            report.platform_coordinates,
            vec!["androidx.compose:compose-bom:2024.09.00".to_string()]
        );
        let gradle = report
            .roots
            .iter()
            .find(|r| r.name == "gradle_modules")
            .unwrap();
        assert_eq!(gradle.declared, 1);
        assert_eq!(gradle.unresolved, vec!["org.example:absent:1.0".to_string()]);

        // A platform whose POM is missing is unsatisfied, but still not a library miss.
        let missing_bom = (
            "androidx.compose".to_string(),
            "material-icons-bom".to_string(),
            Some("1.0.0".to_string()),
        );
        let platforms: FxHashSet<PlatformCoordinate> = [
            (bom.0.clone(), bom.1.clone(), bom.2.clone(), false),
            (
                missing_bom.0.clone(),
                missing_bom.1.clone(),
                missing_bom.2.clone(),
                true,
            ),
        ]
        .into_iter()
        .collect();
        let (_libs, report) = resolve_cached_libraries_with_roots_reporting(
            &[missing_bom],
            &platforms,
            root,
            None,
            true,
        );
        assert_eq!(report.declared, 0);
        assert!(report.unresolved.is_empty());
        assert_eq!(report.platforms_declared, 1);
        assert_eq!(report.platforms_resolved, 0);
        assert_eq!(
            report.platforms_unresolved,
            vec!["androidx.compose:material-icons-bom:1.0.0".to_string()]
        );
    }

    /// A versionless coordinate pinned by a `platform(...)` BOM resolves under the pinned
    /// version, so the report must count it as resolved instead of leaving it unresolved.
    #[test]
    fn maven_local_bom_pins_a_versionless_library() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let gradle = root.join("gradle-cache");
        std::fs::create_dir_all(&gradle).unwrap();
        let maven = root.join("m2/repository");
        write_pom(
            &maven.join("com/ex/example-bom/1.0/example-bom-1.0.pom"),
            r#"<project><groupId>com.ex</groupId><artifactId>example-bom</artifactId><version>1.0</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>lib</artifactId><version>1.5</version></dependency>
  </dependencies></dependencyManagement></project>"#,
        );
        for version in ["1.5", "2.0"] {
            write_zip(
                &maven.join(format!("com/ex/lib/{version}/lib-{version}.jar")),
                &[("com/ex/Lib.class", b"\xCA\xFE\xBA\xBE")],
            );
        }
        let bom = ("com.ex".to_string(), "example-bom".to_string(), Some("1.0".to_string()));
        let coords = vec![bom.clone(), ("com.ex".to_string(), "lib".to_string(), None)];
        let platforms: FxHashSet<PlatformCoordinate> =
            [(bom.0, bom.1, bom.2, false)].into_iter().collect();
        let (libs, report) = resolve_cached_libraries_with_roots_reporting(
            &coords,
            &platforms,
            &gradle,
            Some(&maven),
            true,
        );
        let got: Vec<&str> = libs.iter().filter_map(|l| l.coordinates.as_deref()).collect();
        assert!(got.contains(&"com.ex:lib:1.5"), "mavenLocal BOM pin lost: {got:?} {report:?}");
    }

    #[test]
    fn maven_version_range_satisfied_by_the_cached_version_is_not_substituted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_bytecode_jar(
            &root.join("com.ex/lib/1.5/h1/lib-1.5.jar"),
            "com/ex/Lib.class",
        );
        let coords = vec![(
            "com.ex".to_string(),
            "lib".to_string(),
            Some("[1.0,2.0)".to_string()),
        )];
        let (_libs, report) = resolve_cached_libraries_with_roots_reporting(
            &coords,
            &FxHashSet::default(),
            root,
            None,
            true,
        );
        assert_eq!(report.resolved, 1, "range satisfied by 1.5: {report:?}");
        assert!(report.version_substituted.is_empty(), "{report:?}");
    }

    #[test]
    fn platform_bom_raises_a_transitive_version() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("com.ex/example-bom/1.0/h1/example-bom-1.0.pom"),
            r#"<project><groupId>com.ex</groupId><artifactId>example-bom</artifactId><version>1.0</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>lib</artifactId><version>2.0</version></dependency>
  </dependencies></dependencyManagement></project>"#,
        );
        write_pom(
            &root.join("com.ex/a/1.0/h1/a-1.0.pom"),
            r#"<project><groupId>com.ex</groupId><artifactId>a</artifactId><version>1.0</version>
  <dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>lib</artifactId><version>1.0</version></dependency>
  </dependencies></project>"#,
        );
        for (artifact, version) in [("a", "1.0"), ("lib", "1.0"), ("lib", "2.0")] {
            write_bytecode_jar(
                &root.join(format!("com.ex/{artifact}/{version}/h2/{artifact}-{version}.jar")),
                &format!("com/ex/{artifact}/T.class"),
            );
        }
        let coords = vec![
            ("com.ex".to_string(), "example-bom".to_string(), Some("1.0".to_string())),
            ("com.ex".to_string(), "a".to_string(), Some("1.0".to_string())),
        ];
        let platforms: FxHashSet<PlatformCoordinate> = [(
            "com.ex".to_string(),
            "example-bom".to_string(),
            Some("1.0".to_string()),
            false,
        )]
        .into_iter()
        .collect();
        let (libs, _) =
            resolve_cached_libraries_with_roots_reporting(&coords, &platforms, root, None, true);
        let got: Vec<&str> = libs.iter().filter_map(|l| l.coordinates.as_deref()).collect();
        assert!(got.contains(&"com.ex:lib:2.0"), "BOM constraint lost: {got:?}");
        assert!(!got.contains(&"com.ex:lib:1.0"), "stale transitive version: {got:?}");
    }

    #[test]
    fn newest_enforced_platform_bom_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (bom_version, pin) in [("1.9.0", "10.0"), ("1.9.1", "11.0")] {
            write_pom(
                &root.join(format!(
                    "com.example/example-bom/{bom_version}/h1/example-bom-{bom_version}.pom"
                )),
                &format!(
                    "<project><groupId>com.example</groupId><artifactId>example-bom</artifactId><version>{bom_version}</version><packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>com.example</groupId><artifactId>lib</artifactId><version>{pin}</version></dependency></dependencies></dependencyManagement></project>"
                ),
            );
        }
        let coords = vec![
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.0".to_string())),
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.1".to_string())),
        ];
        let platforms: FxHashSet<PlatformCoordinate> = [
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.0".to_string()), true),
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.1".to_string()), true),
        ]
        .into_iter()
        .collect();
        let managed = bom_managed_versions(
            &coords,
            &platforms,
            root,
            None,
            &mut ArtifactDiagnostics::default(),
        );
        assert_eq!(
            managed.get(&("com.example".to_string(), "lib".to_string())),
            Some(&"11.0".to_string()),
            "the newest enforced BOM must win: {managed:?}"
        );
    }

    #[test]
    fn newer_platform_bom_wins_for_the_same_coordinate() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (bom_version, pin) in [("1.9.0", "10.0"), ("1.9.1", "11.0")] {
            write_pom(
                &root.join(format!(
                    "com.example/example-bom/{bom_version}/h1/example-bom-{bom_version}.pom"
                )),
                &format!(
                    "<project><groupId>com.example</groupId><artifactId>example-bom</artifactId><version>{bom_version}</version><packaging>pom</packaging><dependencyManagement><dependencies><dependency><groupId>com.example</groupId><artifactId>lib</artifactId><version>{pin}</version></dependency></dependencies></dependencyManagement></project>"
                ),
            );
        }
        let coords = vec![
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.0".to_string())),
            ("com.example".to_string(), "example-bom".to_string(), Some("1.9.1".to_string())),
        ];
        let managed = bom_managed_versions(
            &coords,
            &FxHashSet::default(),
            root,
            None,
            &mut ArtifactDiagnostics::default(),
        );
        assert_eq!(
            managed.get(&("com.example".to_string(), "lib".to_string())),
            Some(&"11.0".to_string()),
            "the newer BOM must win: {managed:?}"
        );
    }

    #[test]
    fn maven_qualifier_ordering_matches_release_semantics() {
        use std::cmp::Ordering;
        assert_eq!(compare_versions("1.0.0-alpha1", "1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0", "1.0.0-sp1"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-RC1", "1.0.0-rc2"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0-rc"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-rc", "1.0.0-snapshot"), Ordering::Less);
        assert_eq!(
            compare_versions("1.0.0-alpha10", "1.0.0-alpha2"),
            Ordering::Greater
        );
    }

    #[test]
    fn open_ended_version_range_keeps_its_lower_bound() {
        assert!(version_satisfies_range("2.0", "[1.0,)"));
        assert!(version_satisfies_range("1.0", "[1.0,)"));
        assert!(!version_satisfies_range("0.9", "[1.0,)"));
        assert!(version_satisfies_range("1.5", "(1.0,)"));
        assert!(!version_satisfies_range("1.0", "(1.0,)"));
        assert!(version_satisfies_range("1.0", "[1.0]"));
        assert!(!version_satisfies_range("1.1", "[1.0]"));
        assert!(version_satisfies_range("1.9", "(,2.0]"));
        assert!(!version_satisfies_range("2.1", "(,2.0]"));
    }

    #[test]
    fn bom_pinned_versionless_library_is_reported_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("androidx.compose/compose-bom/2024.09.00/h1/compose-bom-2024.09.00.pom"),
            r#"<project>
  <groupId>androidx.compose</groupId><artifactId>compose-bom</artifactId>
  <version>2024.09.00</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>androidx.compose.material3</groupId><artifactId>material3</artifactId><version>1.3.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#,
        );
        write_bytecode_jar(
            &root.join("androidx.compose.material3/material3/1.3.0/h1/material3-1.3.0.jar"),
            "androidx/compose/material3/Theme.class",
        );
        let bom = (
            "androidx.compose".to_string(),
            "compose-bom".to_string(),
            Some("2024.09.00".to_string()),
        );
        let coords = vec![
            bom.clone(),
            ("androidx.compose.material3".to_string(), "material3".to_string(), None),
        ];
        let platforms: FxHashSet<PlatformCoordinate> =
            [(bom.0, bom.1, bom.2, false)].into_iter().collect();
        let (_libs, report) =
            resolve_cached_libraries_with_roots_reporting(&coords, &platforms, root, None, true);
        assert_eq!(report.declared, 1);
        assert_eq!(report.resolved, 1, "BOM pin must count as resolved: {report:?}");
        assert!(report.unresolved.is_empty(), "unexpected misses: {:?}", report.unresolved);
    }

    /// #518: a BOM declared on a test configuration pins versionless test dependencies and an
    /// androidTest artifact resolves from the cache exactly like a main one.
    #[test]
    fn test_configuration_bom_managed_and_android_test_artifacts_resolve() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("androidx.test/junit-bom/1.1.5/h1/junit-bom-1.1.5.pom"),
            r#"<project>
  <groupId>androidx.test</groupId><artifactId>junit-bom</artifactId>
  <version>1.1.5</version><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>androidx.test.ext</groupId><artifactId>junit</artifactId><version>1.1.5</version></dependency>
    <dependency><groupId>androidx.test</groupId><artifactId>runner</artifactId><version>1.6.2</version></dependency>
  </dependencies></dependencyManagement>
</project>"#,
        );
        // A newer cached version must never beat the BOM pin.
        for (version, hash) in [("1.1.5", "h2"), ("1.2.0", "h3")] {
            write_bytecode_jar(
                &root.join(format!(
                    "androidx.test.ext/junit/{version}/{hash}/junit-{version}.jar"
                )),
                "androidx/test/ext/junit/AndroidJUnit4.class",
            );
        }
        write_bytecode_jar(
            &root.join("androidx.test/runner/1.6.2/h2/runner-1.6.2.jar"),
            "androidx/test/runner/AndroidJUnitRunner.class",
        );

        // Coordinates as discovered from `testImplementation(platform(libs.junit.bom))` plus
        // versionless test deps and `androidTestImplementation("androidx.test:runner")`.
        let coords = vec![
            (
                "androidx.test".to_string(),
                "junit-bom".to_string(),
                Some("1.1.5".to_string()),
            ),
            ("androidx.test.ext".to_string(), "junit".to_string(), None),
            ("androidx.test".to_string(), "runner".to_string(), None),
        ];
        let libs = resolve_cached_libraries_with_root(&coords, root);
        let got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            got.iter().any(|c| c == "androidx.test.ext:junit:1.1.5"),
            "test BOM pin was not applied: {got:?}"
        );
        assert!(
            got.iter().any(|c| c == "androidx.test:runner:1.6.2"),
            "androidTestImplementation artifact not resolved: {got:?}"
        );
        assert!(
            !got.iter().any(|c| c == "androidx.test.ext:junit:1.2.0"),
            "newest cached version beat the test BOM pin: {got:?}"
        );
    }

    /// #482: a BOM inheriting its constraints from a `<parent>` POM is still applied.
    #[test]
    fn bom_parent_pom_managed_versions_are_inherited() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_pom(
            &root.join("com.ex/company-bom/1.0/h1/company-bom-1.0.pom"),
            r#"<project><packaging>pom</packaging>
  <dependencyManagement><dependencies>
    <dependency><groupId>com.ex</groupId><artifactId>lib</artifactId><version>1.2.0</version></dependency>
  </dependencies></dependencyManagement>
</project>"#,
        );
        write_pom(
            &root.join("com.ex/app-bom/2.0/h1/app-bom-2.0.pom"),
            r#"<project>
  <parent><groupId>com.ex</groupId><artifactId>company-bom</artifactId><version>1.0</version></parent>
  <groupId>com.ex</groupId><artifactId>app-bom</artifactId><version>2.0</version><packaging>pom</packaging>
</project>"#,
        );
        for version in ["1.2.0", "2.5.0"] {
            write_bytecode_jar(
                &root.join(format!("com.ex/lib/{version}/h/lib-{version}.jar")),
                "com/ex/Lib.class",
            );
        }
        let coords = vec![
            ("com.ex".to_string(), "app-bom".to_string(), Some("2.0".to_string())),
            ("com.ex".to_string(), "lib".to_string(), None),
        ];
        let libs = resolve_cached_libraries_with_root(&coords, root);
        let got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            got.iter().any(|c| c == "com.ex:lib:1.2.0"),
            "parent dependencyManagement was not inherited: {got:?}"
        );
    }

    /// #482: a 3-hop `compile` (`api`) chain must resolve even when 64 `runtime` decoys are
    /// enqueued first and exhaust the historical POM-expansion budget.
    #[test]
    fn compile_scoped_chain_resolves_past_runtime_decoys() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_bytecode_jar(
            &root.join("com.ex/root/1.0/h/root-1.0.jar"),
            "com/ex/Root.class",
        );
        let mut root_pom = String::from("<project><dependencies>\n");
        for i in 0..64 {
            root_pom.push_str(&format!(
                "<dependency><groupId>com.ex</groupId><artifactId>decoy{i}</artifactId><version>1.0</version><scope>runtime</scope></dependency>\n"
            ));
            write_bytecode_jar(
                &root.join(format!("com.ex/decoy{i}/1.0/h/decoy{i}-1.0.jar")),
                "com/ex/Decoy.class",
            );
        }
        // Listed last and named to sort after the decoys: only an `api`-first budget saves it.
        root_pom.push_str("<dependency><groupId>com.ex</groupId><artifactId>zzchain0</artifactId><version>1.0</version></dependency>\n");
        root_pom.push_str("</dependencies></project>");
        write_pom(&root.join("com.ex/root/1.0/h/root-1.0.pom"), &root_pom);

        for i in 0..3 {
            write_pom(
                &root.join(format!("com.ex/zzchain{i}/1.0/h/zzchain{i}-1.0.pom")),
                &format!(
                    "<project><dependencies><dependency><groupId>com.ex</groupId><artifactId>zzchain{}</artifactId><version>1.0</version></dependency></dependencies></project>",
                    i + 1
                ),
            );
            write_bytecode_jar(
                &root.join(format!("com.ex/zzchain{i}/1.0/h/zzchain{i}-1.0.jar")),
                "com/ex/Chain.class",
            );
        }
        write_bytecode_jar(
            &root.join("com.ex/zzchain3/1.0/h/zzchain3-1.0.jar"),
            "com/ex/ChainEnd.class",
        );

        let coords = vec![("com.ex".to_string(), "root".to_string(), Some("1.0".to_string()))];
        let libs = resolve_cached_libraries_with_root(&coords, root);
        let got: Vec<String> = libs.iter().filter_map(|l| l.coordinates.clone()).collect();
        assert!(
            got.iter().any(|c| c == "com.ex:zzchain3:1.0"),
            "compile chain starved by runtime decoys: {got:?}"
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
            .find(|j| !j.to_string_lossy().contains("gradle-testkit"))
            .unwrap();
        let api_file = std::fs::File::open(api).unwrap();
        let mut api_zip = zip::ZipArchive::new(api_file).unwrap();
        assert!(api_zip.by_name("org/gradle/api/Project.class").is_ok());

        let testkit = jars
            .iter()
            .find(|j| j.to_string_lossy().contains("gradle-testkit"))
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
    fn discovers_gradle_kotlin_dsl_jar_from_wrapper_distribution() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("build-logic")).unwrap();
        std::fs::write(
            root.join("build-logic/build.gradle.kts"),
            "plugins { `kotlin-dsl` }",
        )
        .unwrap();

        let gh = root.join("gradle-home");
        let dist = gh.join("wrapper/dists/gradle-9.6.0-bin/hash/gradle-9.6.0");
        write_zip(
            &dist.join("lib/gradle-core-api-9.6.0.jar"),
            &[("org/gradle/api/Project.class", b"x")],
        );
        write_zip(
            &dist.join("lib/gradle-kotlin-dsl-9.6.0.jar"),
            &[
                ("org/gradle/kotlin/dsl/ProjectExtensionsKt.class", b"x"),
                ("org/gradle/kotlin/dsl/DependenciesKt.class", b"x"),
                // Internal support classes stay excluded from the subset.
                (
                    "org/gradle/kotlin/dsl/support/ProjectExtensionsKt.class",
                    b"x",
                ),
            ],
        );

        let jars = discover_gradle_api_jars(root, &gh);
        assert_eq!(jars.len(), 1, "one merged API subset expected: {jars:?}");
        let file = std::fs::File::open(&jars[0]).unwrap();
        let mut z = zip::ZipArchive::new(file).unwrap();
        assert!(z.by_name("org/gradle/api/Project.class").is_ok());
        assert!(
            z.by_name("org/gradle/kotlin/dsl/ProjectExtensionsKt.class")
                .is_ok(),
            "gradle-kotlin-dsl classes must be merged into the API subset"
        );
        assert!(
            z.by_name("org/gradle/kotlin/dsl/DependenciesKt.class")
                .is_ok()
        );
        assert!(
            z.by_name("org/gradle/kotlin/dsl/support/ProjectExtensionsKt.class")
                .is_err()
        );

        // Deterministic: a second discovery reuses exactly the same merged subset.
        assert_eq!(discover_gradle_api_jars(root, &gh), jars);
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
            &root.join("androidx.annotation/annotation-jvm/1.10.0/h3/annotation-jvm-1.10.0.jar"),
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
    fn artifact_report_is_drained_once_per_resolution() {
        record_artifact_resolution(ArtifactResolution {
            declared: 1,
            ..ArtifactResolution::default()
        });
        assert_eq!(take_last_artifact_resolution().unwrap().declared, 1);
        assert!(
            take_last_artifact_resolution().is_none(),
            "a report must never leak into the next discovery"
        );
    }

    #[test]
    fn artifact_report_lists_resolved_and_unresolved_declared_coordinates() {
        let tmp = tempfile::tempdir().unwrap();
        let gradle = tmp.path().join("gradle-cache");
        std::fs::create_dir_all(&gradle).unwrap();
        let maven = tmp.path().join("m2/repository");
        write_zip(
            &gradle.join("org.example/present/1.0/h1/present-1.0.jar"),
            &[("org/example/Present.class", b"\xCA\xFE\xBA\xBE")],
        );
        let coords = vec![
            (
                "org.example".to_string(),
                "present".to_string(),
                Some("1.0".to_string()),
            ),
            (
                "org.example".to_string(),
                "absent".to_string(),
                Some("2.0".to_string()),
            ),
        ];

        let (libs, report) =
            resolve_cached_libraries_with_roots_reporting(&coords, &FxHashSet::default(), &gradle, Some(&maven), true);

        // The diagnostic never changes library selection.
        let plain = resolve_cached_libraries_with_roots(&coords, &gradle, Some(&maven));
        let digest = |v: &[LibraryEntry]| {
            v.iter()
                .map(|l| (l.coordinates.clone(), l.jar_path.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(digest(&libs), digest(&plain));
        assert_eq!(libs.len(), 1, "{libs:?}");

        assert_eq!(report.declared, 2);
        assert_eq!(report.resolved, 1);
        assert_eq!(report.unresolved, vec!["org.example:absent:2.0".to_string()]);

        let gradle_root = report
            .roots
            .iter()
            .find(|r| r.name == "gradle_modules")
            .unwrap();
        assert_eq!(gradle_root.path, gradle);
        assert_eq!(gradle_root.declared, 2);
        assert_eq!(gradle_root.resolved, 1);
        assert_eq!(
            gradle_root.unresolved,
            vec!["org.example:absent:2.0".to_string()]
        );

        let maven_root = report
            .roots
            .iter()
            .find(|r| r.name == "maven_local")
            .unwrap();
        assert_eq!(maven_root.path, maven);
        assert_eq!(maven_root.declared, 1);
        assert_eq!(maven_root.resolved, 0);
        assert_eq!(
            maven_root.unresolved,
            vec!["org.example:absent:2.0".to_string()]
        );
    }

    /// #555: the cache may satisfy a coordinate from another cached version (better than
    /// indexing nothing), but the report must say the version was substituted instead of
    /// claiming the requested version resolved.
    #[test]
    fn artifact_report_lists_a_substituted_version_separately_from_resolved() {
        let tmp = tempfile::tempdir().unwrap();
        let gradle = tmp.path().join("gradle-cache");
        write_module(
            &gradle.join("com.ex/lib/1.6.0/h1/lib-1.6.0.module"),
            r#"{"formatVersion":"1.1","component":{"group":"com.ex","module":"lib","version":"1.6.0"},"variants":[
              {"name":"jvmApiElements-published","attributes":{"org.jetbrains.kotlin.platform.type":"jvm","org.gradle.usage":"java-api"},"files":[{"name":"lib-1.6.0.jar","url":"lib-1.6.0.jar"}]}
            ]}"#,
        );
        write_bytecode_jar(
            &gradle.join("com.ex/lib/1.6.0/h2/lib-1.6.0.jar"),
            "com/ex/Lib.class",
        );
        let coords = vec![(
            "com.ex".to_string(),
            "lib".to_string(),
            Some("9.9.9".to_string()),
        )];

        let (libs, report) =
            resolve_cached_libraries_with_roots_reporting(&coords, &FxHashSet::default(), &gradle, None, true);

        // The fallback still supplies a useful artifact...
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.to_string_lossy().ends_with("lib-1.6.0.jar"));
        // ...but it is never reported as the requested version resolving.
        assert_eq!(report.declared, 1);
        assert_eq!(report.resolved, 0);
        assert!(report.unresolved.is_empty(), "{report:?}");
        assert_eq!(
            report.version_substituted,
            vec!["com.ex:lib:9.9.9 -> 1.6.0".to_string()]
        );
        let gradle_root = report
            .roots
            .iter()
            .find(|r| r.name == "gradle_modules")
            .unwrap();
        assert_eq!(gradle_root.resolved, 0);
        assert_eq!(
            gradle_root.version_substituted,
            vec!["com.ex:lib:9.9.9 -> 1.6.0".to_string()]
        );
    }

    /// #556: two declared versions of the same `group:artifact` must both be attempted. Before
    /// the fix the merge kept only 1.0, so the cached 2.0 was reported unresolved even though it
    /// was the indexed artifact. The JAR itself is still indexed exactly once.
    #[test]
    fn every_declared_version_of_a_duplicated_coordinate_is_attempted() {
        let tmp = tempfile::tempdir().unwrap();
        let gradle = tmp.path().join("gradle-cache");
        write_zip(
            &gradle.join("com.ex/lib/2.0/h2/lib-2.0.jar"),
            &[("com/ex/Lib.class", b"\xCA\xFE\xBA\xBE")],
        );
        let coords = vec![
            (
                "com.ex".to_string(),
                "lib".to_string(),
                Some("1.0".to_string()),
            ),
            (
                "com.ex".to_string(),
                "lib".to_string(),
                Some("2.0".to_string()),
            ),
        ];

        let (libs, report) = resolve_cached_libraries_with_roots_reporting(
            &coords,
            &FxHashSet::default(),
            &gradle,
            None,
            true,
        );

        // The cached 2.0 is the indexed artifact and must be reported as resolved...
        assert_eq!(libs.len(), 1, "the same JAR must not be indexed twice: {libs:?}");
        assert!(libs[0].jar_path.to_string_lossy().ends_with("lib-2.0.jar"));
        assert_eq!(report.declared, 2);
        assert_eq!(report.resolved, 1, "{report:?}");
        assert!(
            !report.unresolved.iter().any(|u| u == "com.ex:lib:2.0"),
            "the cached 2.0 must not be reported unresolved: {report:?}"
        );
        // ...and 1.0 is the only declared version the cache cannot supply exactly.
        assert_eq!(
            report.version_substituted,
            vec!["com.ex:lib:1.0 -> 2.0".to_string()]
        );
        assert!(report.unresolved.is_empty(), "{report:?}");
    }

    #[test]
    fn artifact_report_attributes_maven_local_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let gradle = tmp.path().join("gradle-cache");
        std::fs::create_dir_all(&gradle).unwrap();
        let maven = tmp.path().join("m2/repository");
        write_zip(
            &maven.join("org/example/frommaven/1.0/frommaven-1.0.jar"),
            &[("org/example/FromMaven.class", b"\xCA\xFE\xBA\xBE")],
        );
        let coords = vec![(
            "org.example".to_string(),
            "frommaven".to_string(),
            Some("1.0".to_string()),
        )];
        let (libs, report) =
            resolve_cached_libraries_with_roots_reporting(&coords, &FxHashSet::default(), &gradle, Some(&maven), true);
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert_eq!(report.resolved, 1);
        let gradle_root = report
            .roots
            .iter()
            .find(|r| r.name == "gradle_modules")
            .unwrap();
        assert_eq!(gradle_root.resolved, 0);
        assert_eq!(
            gradle_root.unresolved,
            vec!["org.example:frommaven:1.0".to_string()]
        );
        let maven_root = report
            .roots
            .iter()
            .find(|r| r.name == "maven_local")
            .unwrap();
        assert_eq!(maven_root.resolved, 1);
        assert!(maven_root.unresolved.is_empty());
    }

    #[test]
    fn maven_local_repository_supplies_artifacts_missing_from_gradle_cache() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let gradle = root.join("gradle-cache");
        std::fs::create_dir_all(&gradle).unwrap();
        let maven = root.join("m2/repository");
        let version_dir = maven.join("org/example/foo/1.0");
        write_zip(
            &version_dir.join("foo-1.0.jar"),
            &[("org/example/Foo.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &version_dir.join("foo-1.0-sources.jar"),
            &[("org/example/Foo.kt", b"class Foo")],
        );

        let coords = vec![(
            "org.example".to_string(),
            "foo".to_string(),
            Some("1.0".to_string()),
        )];
        let libs = resolve_cached_libraries_with_roots(&coords, &gradle, Some(&maven));
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert_eq!(libs[0].coordinates.as_deref(), Some("org.example:foo:1.0"));
        assert!(libs[0].jar_path.ends_with("foo-1.0.jar"));
        assert!(libs[0]
            .sources_jar
            .as_ref()
            .is_some_and(|s| s.ends_with("foo-1.0-sources.jar")));

        // The Gradle cache stays authoritative when it already has the artifact.
        write_zip(
            &gradle.join("org.example/foo/1.0/h1/foo-1.0.jar"),
            &[("org/example/Foo.class", b"\xCA\xFE\xBA\xBE")],
        );
        let libs = resolve_cached_libraries_with_roots(&coords, &gradle, Some(&maven));
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.starts_with(&gradle), "{libs:?}");
    }

    #[test]
    fn sources_jar_matches_binary_version_and_is_never_newer() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join("org.example/foo/1.0/h1/foo-1.0.jar"),
            &[("org/example/Foo.class", b"\xCA\xFE\xBA\xBE")],
        );
        // A newer cached version has only sources: it must not be paired with 1.0.
        write_zip(
            &root.join("org.example/foo/2.0/h2/foo-2.0-sources.jar"),
            &[("org/example/Foo.kt", b"class Foo")],
        );
        let coords = vec![(
            "org.example".to_string(),
            "foo".to_string(),
            Some("1.0".to_string()),
        )];
        let libs = resolve_cached_libraries_with_root(&coords, root);
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(libs[0].jar_path.ends_with("foo-1.0.jar"));
        assert_eq!(libs[0].sources_jar, None, "newer sources attached to 1.0");

        // Exact version sources win when present.
        write_zip(
            &root.join("org.example/foo/1.0/h1/foo-1.0-sources.jar"),
            &[("org/example/Foo.kt", b"class Foo")],
        );
        let libs = resolve_cached_libraries_with_root(&coords, root);
        assert!(libs[0]
            .sources_jar
            .as_ref()
            .is_some_and(|s| s.ends_with("foo-1.0-sources.jar")));

        // Without exact sources, the nearest older version is used (never a newer one).
        write_zip(
            &root.join("org.example/foo/3.0/h4/foo-3.0.jar"),
            &[("org/example/Foo.class", b"\xCA\xFE\xBA\xBE")],
        );
        write_zip(
            &root.join("org.example/foo/1.5/h3/foo-1.5-sources.jar"),
            &[("org/example/Foo.kt", b"class Foo")],
        );
        let coords_2 = vec![(
            "org.example".to_string(),
            "foo".to_string(),
            Some("3.0".to_string()),
        )];
        let libs = resolve_cached_libraries_with_root(&coords_2, root);
        assert!(libs[0].jar_path.ends_with("foo-3.0.jar"));
        assert!(libs[0]
            .sources_jar
            .as_ref()
            .is_some_and(|s| s.ends_with("foo-2.0-sources.jar")),
            "nearest older sources expected: {libs:?}");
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
        let libs_none = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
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
        let libs_exact = resolve_cached_libraries_in(
            &by_ga,
            root,
            None,
            &mut FxHashSet::default(),
            &mut FxHashMap::default(),
            true,
        );
        assert_eq!(libs_exact.len(), 1);
        assert_eq!(
            libs_exact[0].coordinates.as_deref(),
            Some("com.ex:lib:1.9.0")
        );
    }

    /// #195: without `JAVA_HOME`, standard install locations must still be found, and the
    /// newest JDK must win deterministically.
    #[test]
    fn discovers_jdk_home_from_standard_locations_without_java_home() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let old = home.join("Library/Java/JavaVirtualMachines/openjdk-17.jdk/Contents/Home");
        let new = home.join("Library/Java/JavaVirtualMachines/openjdk-21.jdk/Contents/Home");
        for h in [&old, &new] {
            std::fs::create_dir_all(h.join("jmods")).unwrap();
        }
        std::fs::write(old.join("release"), "JAVA_VERSION=\"17.0.2\"\n").unwrap();
        // A version no real installation can beat, so the assertion stays machine-independent.
        std::fs::write(new.join("release"), "JAVA_VERSION=\"999.0.1\"\n").unwrap();

        let none = |_: &str| None;
        let found = discover_jdk_home_with(&none, Some(home)).unwrap();
        assert_eq!(found, new, "newest JDK must be preferred");

        // An explicit JAVA_HOME always wins over discovery, even when older.
        let env = |k: &str| (k == "JAVA_HOME").then(|| old.to_string_lossy().to_string());
        assert_eq!(discover_jdk_home_with(&env, Some(home)).unwrap(), old);

        // Directories that are not JDK homes are ignored.
        let bogus = home.join("not-a-jdk");
        std::fs::create_dir_all(bogus.join("bin")).unwrap();
        std::fs::write(bogus.join("bin/java"), b"").unwrap();
        assert!(!is_jdk_home(&bogus));
    }

    /// #425: a newer jimage-only JDK cannot be indexed without a JVM, so it must not shadow
    /// an older JDK whose `jmods/` we can read.
    #[test]
    fn jimage_only_jdk_does_not_shadow_an_indexable_one() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let usable = home.join("Library/Java/JavaVirtualMachines/openjdk-17.jdk/Contents/Home");
        let jimage = home.join("Library/Java/JavaVirtualMachines/openjdk-99.jdk/Contents/Home");
        std::fs::create_dir_all(usable.join("jmods")).unwrap();
        std::fs::write(usable.join("release"), "JAVA_VERSION=\"999.0.0\"\n").unwrap();
        std::fs::create_dir_all(jimage.join("lib")).unwrap();
        std::fs::create_dir_all(jimage.join("bin")).unwrap();
        std::fs::write(jimage.join("lib/modules"), b"jimage").unwrap();
        std::fs::write(jimage.join("bin/java"), b"").unwrap();
        std::fs::write(jimage.join("release"), "JAVA_VERSION=\"999.0.1\"\n").unwrap();

        let none = |_: &str| None;
        assert_eq!(discover_jdk_home_with(&none, Some(home)), Some(usable));
    }

    /// #195: jmods are ZIP archives with a 4-byte JMOD header and a `classes/` entry prefix;
    /// only the standard API surface must be materialized into the cached subset JAR, and the
    /// result must be stable across calls.
    #[test]
    fn materializes_jdk_core_subset_from_jmods() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jdk = root.join("jdk");
        let jmod = jdk.join("jmods/java.base.jmod");
        write_zip(
            &jmod,
            &[
                ("classes/java/lang/Object.class", b"one"),
                ("classes/java/util/List.class", b"two"),
                ("classes/javax/crypto/Cipher.class", b"three"),
                ("classes/sun/misc/Unsafe.class", b"four"),
                ("classes/jdk/internal/Foo.class", b"five"),
                ("classes/module-info.class", b"six"),
                ("conf/security/policy/README.txt", b"seven"),
            ],
        );
        // Real jmods start with a 4-byte JMOD header before the ZIP payload.
        let mut raw = std::fs::read(&jmod).unwrap();
        raw.splice(0..0, *b"JM\x01\x00");
        std::fs::write(&jmod, raw).unwrap();

        let libs = jdk_library_entries(root, &jdk);
        assert_eq!(libs.len(), 1, "{libs:?}");
        assert!(
            libs[0]
                .coordinates
                .as_deref()
                .is_some_and(|c| c.starts_with("jdk:core:")),
            "{libs:?}"
        );
        let mut z = zip::ZipArchive::new(std::fs::File::open(&libs[0].jar_path).unwrap()).unwrap();
        assert!(z.by_name("java/lang/Object.class").is_ok());
        assert!(z.by_name("java/util/List.class").is_ok());
        assert!(z.by_name("javax/crypto/Cipher.class").is_ok());
        assert!(z.by_name("sun/misc/Unsafe.class").is_err());
        assert!(z.by_name("jdk/internal/Foo.class").is_err());
        assert!(z.by_name("module-info.class").is_err());
        drop(z);

        // Deterministic: a second call reuses exactly the same subset.
        assert_eq!(
            jdk_library_entries(root, &jdk)[0].jar_path,
            libs[0].jar_path
        );
    }

    /// JDK 8 layout: a single `rt.jar` is filtered the same way (no `classes/` prefix).
    #[test]
    fn materializes_jdk_core_subset_from_legacy_rt_jar() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jdk = root.join("jdk8");
        write_zip(
            &jdk.join("jre/lib/rt.jar"),
            &[
                ("java/lang/String.class", b"a"),
                ("javax/swing/JFrame.class", b"b"),
                ("sun/misc/Unsafe.class", b"c"),
            ],
        );
        let libs = jdk_library_entries(root, &jdk);
        assert_eq!(libs.len(), 1, "{libs:?}");
        let mut z = zip::ZipArchive::new(std::fs::File::open(&libs[0].jar_path).unwrap()).unwrap();
        assert!(z.by_name("java/lang/String.class").is_ok());
        assert!(z.by_name("javax/swing/JFrame.class").is_ok());
        assert!(z.by_name("sun/misc/Unsafe.class").is_err());
    }

    /// Cached tooling JARs are seeded per project, and only the imported package roots are
    /// indexed: a project importing `com.intellij.psi.*` gets the `psi` subset of
    /// `intellij-core`, while a project importing none of the scoped packages gets nothing.
    #[test]
    fn scoped_imports_seed_only_referenced_cached_jar_packages() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();

        write_zip(
            &root.join(
                "com.android.tools.external.com-intellij/intellij-core/32.5.0/h1/intellij-core-32.5.0.jar",
            ),
            &[
                ("com/intellij/psi/PsiMethod.class", b"\xCA\xFE\xBA\xBE"),
                ("com/intellij/psi/PsiElement.class", b"\xCA\xFE\xBA\xBE"),
                ("com/intellij/openapi/project/Project.class", b"\xCA\xFE\xBA\xBE"),
                ("com/intellij/util/Unrelated.class", b"\xCA\xFE\xBA\xBE"),
            ],
        );

        let src = root.join("app/src/main/kotlin");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("Detector.kt"),
            "import com.intellij.psi.PsiMethod\n\nclass Detector\n",
        )
        .unwrap();

        let scopes = detect_scoped_imports(&root, [src.as_path()]);
        assert_eq!(scopes.intellij, vec!["com/intellij/psi".to_string()]);
        assert_eq!(
            scopes.intellij_types,
            vec!["com/intellij/psi/PsiMethod".to_string()]
        );

        let libs = resolve_cached_libraries_scoped_with_root(root, &[], root, &scopes);
        let intellij = libs
            .iter()
            .find(|l| {
                l.coordinates.as_deref().is_some_and(|c| {
                    c.starts_with("com.android.tools.external.com-intellij:intellij-core")
                })
            })
            .unwrap_or_else(|| panic!("intellij-core subset seeded: {libs:?}"));
        let names: Vec<String> =
            zip::ZipArchive::new(std::fs::File::open(&intellij.jar_path).unwrap())
                .unwrap()
                .file_names()
                .map(str::to_string)
                .collect();
        assert!(
            names
                .iter()
                .any(|n| n == "com/intellij/psi/PsiMethod.class"),
            "{names:?}"
        );
        assert!(
            names
                .iter()
                .any(|n| n == "com/intellij/psi/PsiElement.class"),
            "{names:?}"
        );
        assert!(!names.iter().any(|n| n.contains("openapi")), "{names:?}");
        assert!(!names.iter().any(|n| n.contains("util")), "{names:?}");

        // No scoped imports: the JARs stay out of the binary index entirely.
        let no_scopes = detect_scoped_imports(&root, [root.join("missing-src").as_path()]);
        assert!(no_scopes.is_empty(), "{no_scopes:?}");
        let libs_none = resolve_cached_libraries_scoped_with_root(root, &[], root, &no_scopes);
        assert!(
            !libs_none
                .iter()
                .any(|l| l.coordinates.as_deref().is_some_and(|c| {
                    c.contains("intellij-core")
                        || c.contains("hamcrest")
                        || c.contains("kotlin-compiler")
                })),
            "{libs_none:?}"
        );
    }

    /// The per-JAR class budget bounds startup/RSS cost, and imported types win over the
    /// alphabetical remainder so their definition/members always resolve.
    #[test]
    fn scoped_subset_is_bounded_and_prioritizes_imported_types() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let jar = root.join(
            "com.android.tools.external.com-intellij/intellij-core/32.5.0/h1/intellij-core-32.5.0.jar",
        );
        std::fs::create_dir_all(jar.parent().unwrap()).unwrap();
        let file = std::fs::File::create(&jar).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for i in 0..(MAX_SCOPED_CLASSES_PER_JAR + 100) {
            zip.start_file(format!("com/intellij/psi/Type{i:04}.class"), opts)
                .unwrap();
            zip.write_all(b"\xCA\xFE\xBA\xBE").unwrap();
        }
        zip.start_file("com/intellij/psi/PsiMethod.class", opts)
            .unwrap();
        zip.write_all(b"\xCA\xFE\xBA\xBE").unwrap();
        zip.finish().unwrap();

        let src = root.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("A.kt"), "import com.intellij.psi.PsiMethod\n").unwrap();
        let scopes = detect_scoped_imports(&root, [src.as_path()]);
        let libs = resolve_cached_libraries_scoped_with_root(root, &[], root, &scopes);
        let intellij = libs
            .iter()
            .find(|l| {
                l.coordinates.as_deref().is_some_and(|c| {
                    c.starts_with("com.android.tools.external.com-intellij:intellij-core")
                })
            })
            .unwrap_or_else(|| panic!("intellij-core subset seeded: {libs:?}"));
        let z = zip::ZipArchive::new(std::fs::File::open(&intellij.jar_path).unwrap()).unwrap();
        assert_eq!(z.len(), MAX_SCOPED_CLASSES_PER_JAR);
        assert!(
            z.file_names()
                .any(|n| n == "com/intellij/psi/PsiMethod.class")
        );
    }

    /// Lexer, descriptor and type imports must seed the cached `kotlin-compiler-embeddable`
    /// subset just like the original `psi`/`ir` roots (#243).
    #[test]
    fn scoped_imports_seed_compiler_lexer_descriptors_and_types() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_zip(
            &root.join(
                "org.jetbrains.kotlin/kotlin-compiler-embeddable/2.4.21/h1/kotlin-compiler-embeddable-2.4.21.jar",
            ),
            &[
                ("org/jetbrains/kotlin/fir/FirSession.class", b"\xCA\xFE\xBA\xBE"),
                ("org/jetbrains/kotlin/fir/types/ConeKotlinType.class", b"\xCA\xFE\xBA\xBE"),
                ("org/jetbrains/kotlin/lexer/KtTokens.class", b"\xCA\xFE\xBA\xBE"),
                (
                    "org/jetbrains/kotlin/descriptors/ClassDescriptor.class",
                    b"\xCA\xFE\xBA\xBE",
                ),
                ("org/jetbrains/kotlin/types/KotlinType.class", b"\xCA\xFE\xBA\xBE"),
                ("org/jetbrains/kotlin/ir/IrClass.class", b"\xCA\xFE\xBA\xBE"),
                (
                    "org/jetbrains/kotlin/analysis/api/AnalysisApi.class",
                    b"\xCA\xFE\xBA\xBE",
                ),
            ],
        );

        let src = root.join("app/src/main/kotlin");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            src.join("Plugin.kt"),
            "import org.jetbrains.kotlin.fir.FirSession\n\
             import org.jetbrains.kotlin.lexer.KtTokens\n\
             import org.jetbrains.kotlin.descriptors.ClassDescriptor\n\
             import org.jetbrains.kotlin.types.KotlinType\n\
             import org.jetbrains.kotlin.analysis.api.AnalysisApi\n\n\
             class Plugin\n",
        )
        .unwrap();

        let scopes = detect_scoped_imports(&root, [src.as_path()]);
        for pkg in ["lexer", "descriptors", "types"] {
            let expected = format!("org/jetbrains/kotlin/{pkg}");
            assert!(
                scopes.kotlin_compiler.contains(&expected),
                "missing {expected}: {scopes:?}"
            );
        }
        // `fir` is recognized as a compiler package but intentionally not seeded: a partial FIR
        // hierarchy changes extension dispatch and the ratchet's correctness sample (see
        // `KOTLIN_COMPILER_IMPORT_ROOTS`).
        assert!(
            !scopes
                .kotlin_compiler
                .contains(&"org/jetbrains/kotlin/fir".to_string()),
            "{scopes:?}"
        );
        // `analysis` is a separate artifact (`kotlin-analysis-api`), not part of the compiler JAR.
        assert!(
            !scopes
                .kotlin_compiler
                .contains(&"org/jetbrains/kotlin/analysis".to_string()),
            "{scopes:?}"
        );

        let libs = resolve_cached_libraries_scoped_with_root(root, &[], root, &scopes);
        let compiler = libs
            .iter()
            .find(|l| {
                l.coordinates.as_deref().is_some_and(|c| {
                    c.starts_with("org.jetbrains.kotlin:kotlin-compiler-embeddable")
                })
            })
            .unwrap_or_else(|| panic!("kotlin-compiler-embeddable subset seeded: {libs:?}"));
        let names: Vec<String> =
            zip::ZipArchive::new(std::fs::File::open(&compiler.jar_path).unwrap())
                .unwrap()
                .file_names()
                .map(str::to_string)
                .collect();
        for class in [
            "org/jetbrains/kotlin/lexer/KtTokens.class",
            "org/jetbrains/kotlin/descriptors/ClassDescriptor.class",
            "org/jetbrains/kotlin/types/KotlinType.class",
        ] {
            assert!(
                names.iter().any(|n| n == class),
                "missing {class}: {names:?}"
            );
        }
        for class in [
            "org/jetbrains/kotlin/fir/FirSession.class",
            "org/jetbrains/kotlin/fir/types/ConeKotlinType.class",
        ] {
            assert!(
                !names.iter().any(|n| n == class),
                "FIR class must not be seeded ({class}): {names:?}"
            );
        }
        assert!(
            !names
                .iter()
                .any(|n| n == "org/jetbrains/kotlin/analysis/api/AnalysisApi.class"),
            "{names:?}"
        );
    }
}

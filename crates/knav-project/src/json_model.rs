use crate::{
    BuildConfigField, LibraryEntry, ModelTier, ModuleDep, ModuleId, ModuleInfo, SourceSet,
    SourceSetKind, WorkspaceModel, gradle_static::gradle_path_to_accessor,
};
use anyhow::{Context, Result};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonWorkspace {
    /// Exported model schema version. Required: a missing or newer version must fall back to
    /// static discovery instead of being silently read with v1 field names (#464).
    version: u32,
    #[serde(default)]
    jdk: Option<JsonJdk>,
    #[serde(default)]
    modules: Vec<JsonModule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonJdk {
    home: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JsonModule {
    path: String,
    directory: String,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    is_android: Option<bool>,
    #[serde(default)]
    source_sets: Vec<JsonSourceSet>,
    #[serde(default)]
    res_values: Vec<JsonResValue>,
    #[serde(default)]
    build_config_fields: Vec<String>,
    #[serde(default)]
    view_binding: Option<bool>,
    /// Active Android build variant recorded by the exporter or overridden by hand.
    #[serde(default)]
    active_variant: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct JsonResValue {
    kind: String,
    name: String,
    #[serde(default)]
    line: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JsonSourceSet {
    name: String,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    source_directories: Vec<String>,
    #[serde(default)]
    generated_directories: Vec<String>,
    #[serde(default)]
    resource_directories: Vec<String>,
    #[serde(default)]
    manifest: Option<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    module_dependencies: Vec<JsonModuleDep>,
    #[serde(default)]
    libraries: Vec<JsonLibrary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JsonModuleDep {
    module: String,
    #[serde(default)]
    is_api: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct JsonLibrary {
    #[serde(default)]
    coordinates: Option<String>,
    jar: String,
    #[serde(default)]
    sources_jar: Option<String>,
}

pub fn find_model_json(root: &Path) -> Option<PathBuf> {
    for rel in [".knav/project.json", ".kotlin-analyzer/project.json"] {
        let p = root.join(rel);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Record one project dependency edge, merging api flags for repeated targets. Returns false
/// when the target module is absent from the exported model so the caller can warn instead of
/// silently dropping the edge (#465).
fn add_module_dependency(
    deps: &mut FxHashMap<(ModuleId, bool), bool>,
    path_to_id: &FxHashMap<String, ModuleId>,
    module_id: ModuleId,
    module: &str,
    is_api: bool,
    is_test: bool,
) -> bool {
    let Some(&target) = path_to_id.get(module) else {
        return false;
    };
    if target != module_id {
        let e = deps.entry((target, is_test)).or_insert(false);
        *e = *e || is_api;
    }
    true
}

/// Closest `AndroidManifest.xml` at or above `source_dir`, never escaping `module_dir`.
fn manifest_near_source_dir(source_dir: &Path, module_dir: &Path) -> Option<PathBuf> {
    let mut current = Some(source_dir);
    while let Some(dir) = current {
        let candidate = dir.join("AndroidManifest.xml");
        if candidate.is_file() {
            return Some(candidate);
        }
        if dir == module_dir {
            break;
        }
        current = dir.parent().filter(|p| p.starts_with(module_dir));
    }
    None
}

/// Gradle source-set name owning `path` (`src/<name>/...`), when the path is inside the module.
fn source_set_name_for_path(module_dir: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(module_dir).ok()?;
    let mut components = rel.components().map(|c| c.as_os_str().to_string_lossy());
    while let Some(component) = components.next() {
        if component == "src" {
            return components.next().map(|c| c.to_string());
        }
    }
    None
}

fn retain_active_variant_paths(
    selection: &crate::gradle_static::AndroidVariantSelection,
    module_dir: &Path,
    source_set: &mut SourceSet,
) {
    let active = |path: &Path| {
        source_set_name_for_path(module_dir, path)
            .map(|name| selection.is_active_source_set_name(&name))
            .unwrap_or(true)
    };
    source_set.source_dirs.retain(|p| active(p));
    source_set.resource_dirs.retain(|p| active(p));
    if source_set.manifest.as_deref().is_some_and(|m| !active(m)) {
        source_set.manifest = None;
    }
    let gen_root = module_dir.join("build/generated");
    source_set
        .generated_dirs
        .retain(|p| selection.is_active_generated_path(&gen_root, p));
}

pub fn load_model_json(root: &Path, json_path: &Path) -> Result<WorkspaceModel> {
    let raw = std::fs::read_to_string(json_path)
        .with_context(|| format!("reading {}", json_path.display()))?;
    let parsed: JsonWorkspace = serde_json::from_str(&raw)?;
    if parsed.version != 1 {
        anyhow::bail!(
            "unsupported workspace model version {} in {} (expected 1)",
            parsed.version,
            json_path.display()
        );
    }
    if parsed.modules.is_empty() {
        // A truncated/atomic-write torn export is valid JSON but models nothing. Falling back
        // to static discovery is strictly better than an empty workspace (#464).
        anyhow::bail!(
            "workspace model {} declares no modules",
            json_path.display()
        );
    }

    let mut path_to_id: FxHashMap<String, ModuleId> = FxHashMap::default();
    for (i, m) in parsed.modules.iter().enumerate() {
        path_to_id.insert(m.path.clone(), ModuleId(i as u32));
    }

    let resolve_path = |s: &str| -> PathBuf {
        let p = PathBuf::from(s);
        if p.is_absolute() { p } else { root.join(p) }
    };

    let mut seen_jars = FxHashSet::default();
    let mut global_libraries = Vec::new();
    let mut modules = Vec::with_capacity(parsed.modules.len());

    for (i, jm) in parsed.modules.into_iter().enumerate() {
        let id = ModuleId(i as u32);
        let dir = resolve_path(&jm.directory);
        let mut deps_map: FxHashMap<(ModuleId, bool), bool> = FxHashMap::default();
        let mut mod_libs = Vec::new();
        let mut source_sets = Vec::new();
        let mut is_android = jm.is_android.unwrap_or(false);
        // `KNAV_ANDROID_VARIANT` is a runtime override; the exported per-module value is the
        // recorded default when the environment says nothing.
        let variant_override =
            crate::gradle_static::android_variant_override().or_else(|| jm.active_variant.clone());

        for jss in jm.source_sets {
            let kind = match jss.kind.as_deref().unwrap_or(&jss.name) {
                "test" => SourceSetKind::Test,
                "androidTest" => SourceSetKind::AndroidTest,
                "testFixtures" => SourceSetKind::TestFixtures,
                _ => SourceSetKind::Main,
            };
            // Any non-main source set (test, androidTest, testFixtures, KMP test variants) is
            // test-only: its project dependencies must never leak into main-source visibility.
            // Derive from the kind rather than an explicit list so new source-set kinds cannot
            // silently regress this (#206).
            let is_test = kind != SourceSetKind::Main;

            for d in jss.module_dependencies {
                if !add_module_dependency(
                    &mut deps_map,
                    &path_to_id,
                    id,
                    &d.module,
                    d.is_api,
                    is_test,
                ) {
                    eprintln!(
                        "warning: dropping dependency on unknown module {} (declared by {})",
                        d.module, jm.path
                    );
                }
            }

            for lib in jss.libraries {
                let jar_path = resolve_path(&lib.jar);
                if jar_path.is_file() {
                    let entry = LibraryEntry {
                        coordinates: lib.coordinates,
                        jar_path: jar_path.clone(),
                        sources_jar: lib.sources_jar.map(|s| resolve_path(&s)),
                    };
                    if seen_jars.insert(jar_path) {
                        global_libraries.push(entry.clone());
                    }
                    mod_libs.push(entry);
                }
            }

            let res_dirs: Vec<PathBuf> = if jss.resource_directories.is_empty() {
                let default_res = dir.join("src").join(&jss.name).join("res");
                if default_res.is_dir() {
                    is_android = true;
                    vec![default_res]
                } else {
                    Vec::new()
                }
            } else {
                is_android = true;
                jss.resource_directories
                    .iter()
                    .map(|s| resolve_path(s))
                    .collect()
            };

            let manifest = jss
                .manifest
                .as_deref()
                .map(|m| resolve_path(m))
                .filter(|p| p.is_file())
                .or_else(|| {
                    res_dirs
                        .iter()
                        .filter_map(|r| r.parent().map(|p| p.join("AndroidManifest.xml")))
                        .find(|p| p.is_file())
                })
                .or_else(|| {
                    // Exported source sets are named after their KIND ("main"), not their
                    // Gradle name ("androidMain"), so `src/<name>/AndroidManifest.xml` misses
                    // KMP/variant manifests. Probe each real source directory and its ancestors
                    // up to the module root instead (#465, regression of #432).
                    jss.source_directories
                        .iter()
                        .map(|s| resolve_path(s))
                        .find_map(|sd| manifest_near_source_dir(&sd, &dir))
                })
                .or_else(|| {
                    let p = dir.join("src").join(&jss.name).join("AndroidManifest.xml");
                    p.is_file().then_some(p)
                });

            source_sets.push(SourceSet {
                name: jss.name,
                kind,
                source_dirs: jss
                    .source_directories
                    .iter()
                    .map(|s| resolve_path(s))
                    .filter(|p| p.is_dir())
                    .collect(),
                generated_dirs: jss
                    .generated_directories
                    .iter()
                    .map(|s| resolve_path(s))
                    .filter(|p| p.is_dir())
                    .collect(),
                resource_dirs: res_dirs,
                manifest,
                depends_on: jss.depends_on,
            });
        }

        if is_android {
            if let Some(selection) = crate::gradle_static::android_variant_selection_for_module(
                &dir,
                variant_override.as_deref(),
            ) {
                for source_set in &mut source_sets {
                    if source_set.kind == SourceSetKind::Main {
                        retain_active_variant_paths(&selection, &dir, source_set);
                    }
                }
            }
        }

        let deps = deps_map
            .into_iter()
            .map(|((target, is_test), is_api)| ModuleDep {
                target,
                is_api,
                is_test,
            })
            .collect();
        // The exporter only knows namespaces for Android extensions; manifests are the
        // authoritative source for KMP/JVM modules too (#465).
        let namespace = jm
            .namespace
            .or_else(|| crate::gradle_static::namespace_from_source_sets(&source_sets));

        // Fields not exported by older Tier-1 JSON are re-derived statically so behavior matches
        // the zero-Gradle path (`resValue`, `buildConfigField`, `viewBinding`), independently per
        // field. `buildConfigFields` in the JSON only carries names, so the static parse is also
        // required whenever names were exported: it is the only source of the declared types
        // (`Int`, `Boolean`, ...). Without it every exported field became `untyped`/`String` (#382).
        let needs_static = !jm.build_config_fields.is_empty()
            || jm.res_values.is_empty()
            || jm.view_binding.is_none();
        let parsed = if needs_static {
            crate::gradle_static::parse_generated_artifacts_in_with_variant(
                root,
                &dir,
                variant_override.as_deref(),
            )
        } else {
            crate::gradle_static::GeneratedArtifacts::default()
        };
        let res_values = if jm.res_values.is_empty() {
            parsed.res_values
        } else {
            jm.res_values
                .into_iter()
                .map(|r| crate::ResValue {
                    kind: r.kind,
                    name: r.name,
                    line: r.line,
                })
                .collect()
        };
        let build_config_fields = if jm.build_config_fields.is_empty() {
            parsed.build_config_fields
        } else {
            // Tier-1 JSON only exports names; recover the declared type from the static parse
            // of the same module when available.
            jm.build_config_fields
                .into_iter()
                .map(|name| {
                    parsed
                        .build_config_fields
                        .iter()
                        .find(|f| f.name == name)
                        .cloned()
                        .unwrap_or_else(|| BuildConfigField::untyped(name))
                })
                .collect()
        };
        let view_binding = jm.view_binding.unwrap_or(parsed.view_binding);
        let (compose_resources_package, compose_resources_dirs) =
            crate::gradle_static::discover_compose_resources(
                &dir,
                &jm.path,
                crate::gradle_static::discover_root_group(root).as_deref(),
            );
        if !is_android
            && (dir.join("AndroidManifest.xml").is_file() || dir.join("src/main/res").is_dir())
        {
            is_android = true;
        }
        modules.push(ModuleInfo {
            id,
            accessor_key: gradle_path_to_accessor(&jm.path),
            gradle_path: jm.path,
            dir,
            namespace,
            is_android,
            source_sets,
            deps,
            libraries: mod_libs,
            res_values,
            build_config_fields,
            view_binding,
            compose_resources_package,
            compose_resources_dirs,
        });
    }

    let has_android_module = modules.iter().any(|m| m.is_android);
    let (android_jar, android_sources_dir) =
        crate::sdk::discover_android_sdk_for(root, None, has_android_module);
    if let Some(ref ajar) = android_jar {
        if seen_jars.insert(ajar.clone()) {
            global_libraries.insert(
                0,
                LibraryEntry {
                    coordinates: Some("com.android:android-sdk".to_string()),
                    jar_path: ajar.clone(),
                    sources_jar: None,
                },
            );
        }
    }
    let jdk_home = parsed
        .jdk
        .and_then(|j| j.home.map(|h| resolve_path(&h)))
        // A relative path must resolve against the workspace root, and an existing-but-invalid
        // directory must not suppress discovery of a usable JDK (#465).
        .filter(|p| crate::sdk::is_jdk_home(p))
        .or_else(crate::sdk::discover_jdk_home);
    // jdk_home used to be dead data. Feed the JDK's core API into the binary index whenever
    // `android.jar` is absent - including Android workspaces whose SDK was not found, where it is
    // the only source of `java.*`/`javax.*` (#222). With `android.jar` present the same API
    // surface is already indexed and the subset would only duplicate thousands of classes.
    for entry in crate::sdk::jdk_fallback_entries(root, jdk_home.as_deref(), android_jar.as_deref())
    {
        global_libraries.insert(0, entry);
    }

    // Tier-1 JSON does not carry build scripts or catalog accessor trees, but the index only
    // admits `.gradle.kts` through `build_scripts` and `libs.*` through `version_catalogs`.
    // Re-run the same static discovery the zero-Gradle path uses (#464).
    let root_module = modules.iter().find(|m| m.gradle_path == ":").map(|m| m.id);
    let build_scripts = crate::gradle_static::discover_build_scripts(root, &modules, root_module);
    let version_catalogs = crate::gradle_static::discover_version_catalog_models(root);

    Ok(WorkspaceModel {
        root: root.to_path_buf(),
        tier: ModelTier::GradleJson,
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
        version_catalogs,
        artifact_resolution: Default::default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SourceSetKind;
    use std::fs;

    fn write(root: &Path, rel: &str, body: &str) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, body).unwrap();
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        use std::io::Write;
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        for &(name, data) in entries {
            zip.start_file(name, opts).unwrap();
            zip.write_all(data).unwrap();
        }
        zip.finish().unwrap();
    }

    /// Pin the Android SDK lookup to a fake SDK so the JDK-fallback assertions never depend on
    /// the machine's `ANDROID_HOME`/installed SDK.
    fn write_fake_android_sdk(root: &Path, with_android_jar: bool) {
        let sdk = root.join("fake-sdk");
        let platform = sdk.join("platforms/android-34");
        fs::create_dir_all(&platform).unwrap();
        if with_android_jar {
            fs::write(platform.join("android.jar"), b"x").unwrap();
        }
        write(
            root,
            "local.properties",
            &format!("sdk.dir={}\n", sdk.display()),
        );
    }

    /// #195: a `jdk.home` in the exported model must become indexed `java.*` libraries.
    /// Before the fix `jdk_home` was stored but never read, so a JVM-only project had no
    /// JDK classpath at all.
    #[test]
    fn jdk_home_becomes_indexed_libraries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write_fake_android_sdk(root, false);
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.base.jmod"),
            &[
                ("classes/java/lang/Object.class", b"\xCA\xFE\xBA\xBE"),
                ("classes/java/util/List.class", b"\xCA\xFE\xBA\xBE"),
                ("classes/sun/misc/Unsafe.class", b"\xCA\xFE\xBA\xBE"),
            ],
        );
        write(
            root,
            ".knav/project.json",
            &format!(
                r#"{{
                  "version": 1,
                  "jdk": {{ "home": "{}" }},
                  "modules": [{{
                    "path": ":app",
                    "directory": "app",
                    "isAndroid": false,
                    "sourceSets": [{{
                      "name": "main",
                      "sourceDirectories": ["app/src/main/kotlin"]
                    }}]
                  }}]
                }}"#,
                jdk.display()
            ),
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_eq!(model.jdk_home.as_deref(), Some(jdk.as_path()));
        let jdk_lib = model
            .global_libraries
            .iter()
            .find(|l| {
                l.coordinates
                    .as_deref()
                    .is_some_and(|c| c.starts_with("jdk:"))
            })
            .expect("jdk.home must produce an indexed JDK library");
        assert!(jdk_lib.jar_path.is_file(), "{:?}", jdk_lib.jar_path);
        let mut z = zip::ZipArchive::new(fs::File::open(&jdk_lib.jar_path).unwrap()).unwrap();
        assert!(z.by_name("java/lang/Object.class").is_ok());
        assert!(z.by_name("java/util/List.class").is_ok());
        assert!(
            z.by_name("sun/misc/Unsafe.class").is_err(),
            "non-API JDK internals must not be indexed"
        );
    }

    /// Android workspaces with a located `android.jar` already get the `java.*` surface from it;
    /// the JDK subset must be skipped there so it cannot duplicate thousands of classes.
    #[test]
    fn android_workspace_with_android_jar_does_not_index_the_jdk_subset() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write_fake_android_sdk(root, true);
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.base.jmod"),
            &[("classes/java/lang/Object.class", b"\xCA\xFE\xBA\xBE")],
        );
        write(
            root,
            ".knav/project.json",
            &format!(
                r#"{{
                  "version": 1,
                  "jdk": {{ "home": "{}" }},
                  "modules": [{{
                    "path": ":app",
                    "directory": "app",
                    "isAndroid": true,
                    "sourceSets": [{{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }}]
                  }}]
                }}"#,
                jdk.display()
            ),
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_eq!(model.jdk_home.as_deref(), Some(jdk.as_path()));
        assert!(
            !model.global_libraries.iter().any(|l| l
                .coordinates
                .as_deref()
                .is_some_and(|c| c.starts_with("jdk:"))),
            "Android workspaces must not duplicate android.jar's java.* classes with the JDK"
        );
    }

    /// #222: an Android workspace whose SDK (android.jar) was not found still needs the JDK core
    /// API, otherwise `java.*`/`javax.*` stays unresolved there.
    #[test]
    fn android_workspace_without_android_jar_indexes_the_jdk_subset() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write_fake_android_sdk(root, false);
        let jdk = root.join("fake-jdk");
        write_zip(
            &jdk.join("jmods/java.base.jmod"),
            &[("classes/java/lang/Object.class", b"\xCA\xFE\xBA\xBE")],
        );
        write(
            root,
            ".knav/project.json",
            &format!(
                r#"{{
                  "version": 1,
                  "jdk": {{ "home": "{}" }},
                  "modules": [{{
                    "path": ":app",
                    "directory": "app",
                    "isAndroid": true,
                    "sourceSets": [{{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }}]
                  }}]
                }}"#,
                jdk.display()
            ),
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert!(model.android_jar.is_none());
        assert!(
            model.global_libraries.iter().any(|l| l
                .coordinates
                .as_deref()
                .is_some_and(|c| c.starts_with("jdk:"))),
            "an Android workspace without android.jar must still index the JDK core API"
        );
    }

    /// Round-trip regression for #8: a Tier-1 export containing main + test + KMP source sets
    /// and `api` project dependencies must load with every source set and `isApi: true` intact.
    #[test]
    fn loads_multi_source_set_and_api_visibility() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for d in [
            "app/src/main/kotlin",
            "app/src/test/kotlin",
            "app/src/commonMain/kotlin",
            "core/src/main/kotlin",
            "shared/src/commonMain/kotlin",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        write(
            root,
            ".knav/project.json",
            &r#"{
              "version": 1,
              "jdk": { "home": "__JDK__" },
              "modules": [

                {
                  "path": ":app",
                  "directory": "app",
                  "namespace": "com.example.app",
                  "isAndroid": false,
                  "sourceSets": [
                    {
                      "name": "main", "kind": "main",
                      "sourceDirectories": ["app/src/main/kotlin"],
                      "generatedDirectories": [], "resourceDirectories": [],
                      "moduleDependencies": [{ "module": ":core", "isApi": true }],
                      "libraries": []
                    },
                    {
                      "name": "test", "kind": "test",
                      "sourceDirectories": ["app/src/test/kotlin"],
                      "moduleDependencies": [{ "module": ":core", "isApi": false }],
                      "libraries": []
                    },
                    {
                      "name": "commonMain", "kind": "main",
                      "sourceDirectories": ["app/src/commonMain/kotlin"],
                      "moduleDependencies": [{ "module": ":shared", "isApi": true }],
                      "libraries": []
                    }
                  ]
                },
                {
                  "path": ":core", "directory": "core",
                  "sourceSets": [{ "name": "main", "sourceDirectories": ["core/src/main/kotlin"] }]
                },
                {
                  "path": ":shared", "directory": "shared",
                  "sourceSets": [{ "name": "commonMain", "sourceDirectories": ["shared/src/commonMain/kotlin"] }]
                }
              ]
            }"#
            .replace("__JDK__", &root.join("empty-jdk").to_string_lossy()),
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_eq!(model.tier, ModelTier::GradleJson);
        assert_eq!(model.modules.len(), 3);

        let app = model
            .modules
            .iter()
            .find(|m| m.gradle_path == ":app")
            .unwrap();
        assert_eq!(app.source_sets.len(), 3);
        assert!(
            app.source_sets
                .iter()
                .any(|s| s.name == "test" && s.kind == SourceSetKind::Test)
        );
        assert!(app.source_sets.iter().any(|s| s.name == "commonMain"));

        let core_main = app
            .deps
            .iter()
            .find(|d| d.target == ModuleId(1) && !d.is_test)
            .expect("main dependency on :core");
        assert!(
            core_main.is_api,
            "api(project(\":core\")) must stay isApi: true"
        );
        let core_test = app
            .deps
            .iter()
            .find(|d| d.target == ModuleId(1) && d.is_test)
            .expect("test dependency on :core");
        assert!(!core_test.is_api);
        let shared = app
            .deps
            .iter()
            .find(|d| d.target == ModuleId(2) && !d.is_test)
            .expect("KMP dependency on :shared");
        assert!(shared.is_api);
    }

    /// #206: a project dependency declared only by a `testFixtures` source set is test-only and
    /// must never leak into main-source visibility, matching Tier-0 static discovery. Test
    /// sources still see it because the dependency entry is kept with `is_test: true`.
    #[test]
    fn test_fixtures_dependency_is_not_visible_to_main_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for d in [
            "app/src/main/kotlin",
            "app/src/testFixtures/kotlin",
            "fixtures-util/src/main/kotlin",
            "shared-util/src/main/kotlin",
        ] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        write(
            root,
            ".knav/project.json",
            &r#"{
              "version": 1,
              "jdk": { "home": "__JDK__" },
              "modules": [
                {
                  "path": ":app",
                  "directory": "app",
                  "sourceSets": [
                    { "name": "main", "kind": "main",
                      "sourceDirectories": ["app/src/main/kotlin"],
                      "moduleDependencies": [{ "module": ":shared-util", "isApi": false }] },
                    { "name": "testFixtures", "kind": "testFixtures",
                      "sourceDirectories": ["app/src/testFixtures/kotlin"],
                      "moduleDependencies": [{ "module": ":fixtures-util", "isApi": false }] }
                  ]
                },
                {
                  "path": ":fixtures-util",
                  "directory": "fixtures-util",
                  "sourceSets": [
                    { "name": "main", "kind": "main",
                      "sourceDirectories": ["fixtures-util/src/main/kotlin"] }
                  ]
                },
                {
                  "path": ":shared-util",
                  "directory": "shared-util",
                  "sourceSets": [
                    { "name": "main", "kind": "main",
                      "sourceDirectories": ["shared-util/src/main/kotlin"] }
                  ]
                }
              ]
            }"#
            .replace("__JDK__", &root.join("empty-jdk").to_string_lossy()),
        );

        let mut model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        model.finalize_graphs();
        let app = model.path_to_id[":app"];
        let util = model.path_to_id[":fixtures-util"];

        let dep = model
            .module(app)
            .unwrap()
            .deps
            .iter()
            .find(|d| d.target == util)
            .expect("testFixtures dependency on :fixtures-util");
        assert!(
            dep.is_test,
            "testFixturesImplementation deps must be is_test, got {dep:?}"
        );
        assert!(
            !model.is_visible(app, util),
            "testFixtures-only dep leaked into main visibility"
        );
        assert_eq!(model.module_rank(app, util), u32::MAX);

        // A dependency declared by `main` as well stays visible (no over-correction).
        let shared = model.path_to_id[":shared-util"];
        assert!(
            model.is_visible(app, shared),
            "main-source dependency must remain visible"
        );
        assert_eq!(model.module_rank(app, shared), 1);
        assert!(
            model
                .module(app)
                .unwrap()
                .deps
                .iter()
                .any(|d| d.target == shared && !d.is_test)
        );
    }

    /// #382: when the exporter sends `resValues`, `buildConfigFields` AND `viewBinding`, the
    /// static parse used to be skipped entirely - so every `buildConfigField` lost its declared
    /// type and was normalized to `String`. The types must be recovered from the Gradle script.
    #[test]
    fn exported_build_config_fields_recover_declared_types() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write_fake_android_sdk(root, false);
        write(
            root,
            "app/build.gradle.kts",
            r#"
            android {
                buildConfigField("Int", "VERSION_CODE", "1")
                buildConfigField("Boolean", "DEBUG_FLAG", "true")
                resValue("string", "app_name", "My App")
                viewBinding = true
            }
            "#,
        );
        write(
            root,
            ".knav/project.json",
            &r#"{
              "version": 1,
              "jdk": { "home": "__JDK__" },
              "modules": [{
                "path": ":app",
                "directory": "app",
                "isAndroid": true,
                "sourceSets": [{
                  "name": "main",
                  "sourceDirectories": ["app/src/main/kotlin"]
                }],
                "resValues": [{ "kind": "string", "name": "app_name", "line": 1 }],
                "buildConfigFields": ["VERSION_CODE", "DEBUG_FLAG"],
                "viewBinding": true
              }]
            }"#
            .replace("__JDK__", &root.join("empty-jdk").to_string_lossy()),
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        let app = &model.modules[0];
        let ty = |name: &str| {
            app.build_config_fields
                .iter()
                .find(|f| f.name == name)
                .and_then(|f| f.ty.as_deref())
        };
        assert_eq!(ty("VERSION_CODE"), Some("Int"));
        assert_eq!(ty("DEBUG_FLAG"), Some("Boolean"));
    }

    /// Existing `.knav/project.json` files (and `.kotlin-analyzer/project.json`) omit newer
    /// fields; loading must keep working with serde defaults.
    #[test]
    fn loads_legacy_json_with_missing_optional_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("legacy/src/main/kotlin")).unwrap();
        write(
            root,
            ".kotlin-analyzer/project.json",
            &r#"{
              "version": 1,
              "jdk": { "home": "__JDK__" },
              "modules": [{
                "path": ":legacy",
                "directory": "legacy",
                "sourceSets": [{
                  "name": "main",
                  "sourceDirectories": ["legacy/src/main/kotlin"]
                }]
              }]
            }"#
            .replace("__JDK__", &root.join("empty-jdk").to_string_lossy()),
        );

        let model = load_model_json(root, &root.join(".kotlin-analyzer/project.json")).unwrap();
        assert_eq!(model.modules.len(), 1);
        let legacy = &model.modules[0];
        assert!(legacy.namespace.is_none());
        assert!(!legacy.is_android);
        assert_eq!(legacy.source_sets.len(), 1);
        assert_eq!(legacy.source_sets[0].kind, SourceSetKind::Main);
        assert!(legacy.deps.is_empty());
        assert_eq!(
            find_model_json(root),
            Some(root.join(".kotlin-analyzer/project.json"))
        );
    }

    /// #464: Tier-1 models used to drop build scripts and catalog accessor trees, so
    /// `.gradle.kts` was never indexed and `libs.*` never resolved.
    #[test]
    fn json_model_loads_build_scripts_and_version_catalogs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write(root, "app/build.gradle.kts", "plugins {}\n");
        write(
            root,
            "gradle/libs.versions.toml",
            "[libraries]\ncompose-ui = { module = \"androidx.compose.ui:ui\", version = \"1.0.0\" }\n",
        );
        write(
            root,
            ".knav/project.json",
            r#"{
              "version": 1,
              "modules": [{
                "path": ":app",
                "directory": "app",
                "sourceSets": [{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }]
              }]
            }"#,
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert!(
            model
                .build_scripts
                .iter()
                .any(|b| b.path.ends_with("app/build.gradle.kts")),
            "build scripts must be discovered on the JSON path: {:?}",
            model.build_scripts
        );
        assert_eq!(model.version_catalogs.len(), 1);
        let catalog = &model.version_catalogs[0];
        assert_eq!(catalog.name, "libs");
        assert!(
            catalog
                .entries
                .iter()
                .any(|e| e.kind == crate::CatalogEntryKind::Library),
            "catalog accessors must be parsed: {:?}",
            catalog.entries
        );
    }

    /// #464: every module field is serde-defaulted, so a renamed key or a future schema version
    /// used to be read as v1 silently. Both must now be rejected (and fall back in `discover`).
    #[test]
    fn rejects_unsupported_version_and_unknown_fields() {
        let cases = [
            // Missing version.
            r#"{"modules":[{"path":":app","directory":"app"}]}"#,
            // Future version.
            r#"{"version":2,"modules":[{"path":":app","directory":"app"}]}"#,
            // Renamed module key (isAndroid -> isAndoid) must not silently default.
            r#"{"version":1,"modules":[{"path":":app","directory":"app","isAndoid":true}]}"#,
            // Unknown workspace key.
            r#"{"version":1,"modules":[{"path":":app","directory":"app"}],"moduless":[]}"#,
        ];
        for body in cases {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path();
            write(root, ".knav/project.json", body);
            assert!(
                load_model_json(root, &root.join(".knav/project.json")).is_err(),
                "must reject {body}"
            );
        }
    }

    /// #464: a valid but module-less export is a torn write, not an empty workspace.
    #[test]
    fn module_less_json_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, ".knav/project.json", r#"{"version":1,"modules":[]}"#);
        assert!(load_model_json(root, &root.join(".knav/project.json")).is_err());
    }

    /// #465: the exporter only knows Android namespaces; manifests must fill the gap.
    #[test]
    fn namespace_falls_back_to_manifest_when_json_omits_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write(
            root,
            "app/src/main/AndroidManifest.xml",
            r#"<manifest package="com.example.app" />"#,
        );
        write(
            root,
            ".knav/project.json",
            r#"{
              "version": 1,
              "modules": [{
                "path": ":app",
                "directory": "app",
                "sourceSets": [{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }]
              }]
            }"#,
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_eq!(
            model.modules[0].namespace.as_deref(),
            Some("com.example.app")
        );
    }

    /// #465 (regression of #432): source sets are exported by KIND, so a KMP `androidMain`
    /// manifest without an adjacent `res/` used to be lost.
    #[test]
    fn manifest_is_found_for_kmp_variant_source_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/androidMain/kotlin")).unwrap();
        write(
            root,
            "app/src/androidMain/AndroidManifest.xml",
            r#"<manifest package="com.example.kmp" />"#,
        );
        write(
            root,
            ".knav/project.json",
            r#"{
              "version": 1,
              "modules": [{
                "path": ":app",
                "directory": "app",
                "sourceSets": [{ "name": "main", "kind": "main", "sourceDirectories": ["app/src/androidMain/kotlin"] }]
              }]
            }"#,
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        let manifest = model.modules[0].source_sets[0]
            .manifest
            .as_deref()
            .expect("KMP variant manifest");
        assert!(manifest.ends_with("app/src/androidMain/AndroidManifest.xml"));
        assert_eq!(
            model.modules[0].namespace.as_deref(),
            Some("com.example.kmp")
        );
    }

    /// #465: dependency edges to modules absent from the JSON must be reported, not silently
    /// discarded.
    #[test]
    fn unresolvable_module_dependency_is_reported() {
        let mut path_to_id = FxHashMap::default();
        path_to_id.insert(":core".to_string(), ModuleId(0));
        let mut deps = FxHashMap::default();

        assert!(add_module_dependency(
            &mut deps,
            &path_to_id,
            ModuleId(1),
            ":core",
            true,
            false
        ));
        assert!(!add_module_dependency(
            &mut deps,
            &path_to_id,
            ModuleId(1),
            ":missing",
            true,
            false
        ));
        assert_eq!(deps.get(&(ModuleId(0), false)), Some(&true));
        assert_eq!(deps.len(), 1, "the missing edge must not be invented");
    }

    /// #465: `jdk.home` is workspace-relative, not process-CWD-relative.
    #[test]
    fn relative_jdk_home_resolves_against_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        write_fake_android_sdk(root, false);
        write_zip(
            &root.join("fake-jdk/jmods/java.base.jmod"),
            &[("classes/java/lang/Object.class", b"\xCA\xFE\xBA\xBE")],
        );
        write(
            root,
            ".knav/project.json",
            r#"{
              "version": 1,
              "jdk": { "home": "fake-jdk" },
              "modules": [{
                "path": ":app",
                "directory": "app",
                "sourceSets": [{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }]
              }]
            }"#,
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_eq!(
            model.jdk_home.as_deref(),
            Some(root.join("fake-jdk").as_path())
        );
    }

    /// #465: an existing-but-invalid `jdk.home` must not suppress JDK discovery.
    #[test]
    fn invalid_jdk_home_falls_back_to_discovery() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("app/src/main/kotlin")).unwrap();
        fs::create_dir_all(root.join("not-a-jdk/bin")).unwrap();
        write_fake_android_sdk(root, false);
        write(
            root,
            ".knav/project.json",
            r#"{
              "version": 1,
              "jdk": { "home": "not-a-jdk" },
              "modules": [{
                "path": ":app",
                "directory": "app",
                "sourceSets": [{ "name": "main", "sourceDirectories": ["app/src/main/kotlin"] }]
              }]
            }"#,
        );

        let model = load_model_json(root, &root.join(".knav/project.json")).unwrap();
        assert_ne!(
            model.jdk_home.as_deref(),
            Some(root.join("not-a-jdk").as_path())
        );
    }
}

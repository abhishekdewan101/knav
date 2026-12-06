pub mod classfile;
pub mod kotlin_meta;

use classfile::{
    jvm_descriptor_to_kotlin, map_jvm_internal_to_kotlin, parse_class_file,
    parse_method_descriptor, ACC_ANNOTATION, ACC_ENUM, ACC_FINAL, ACC_INTERFACE, ACC_PUBLIC,
    ACC_STATIC,
};
use rayon::prelude::*;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use zip::ZipArchive;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryClassKind {
    Class,
    Interface,
    Enum,
    Annotation,
    Object,
    FileFacade,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryParam {
    pub name: String,
    pub ty: String,
    #[serde(default)]
    pub has_default: bool,
    #[serde(default)]
    pub is_vararg: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryMember {
    pub name: String,
    pub is_method: bool,
    pub is_static: bool,
    pub is_suspend: bool,
    pub is_composable: bool,
    pub is_mutable: bool,
    pub is_enum_entry: bool,
    pub receiver_type: Option<String>,
    pub param_types: Vec<String>,
    #[serde(default)]
    pub param_names: Vec<String>,
    #[serde(default)]
    pub param_defaults: Vec<bool>,
    pub return_type: String,
}

impl BinaryMember {
    /// Format method parameters for hover, completion detail, and signature help:
    /// uses decoded Kotlin `@Metadata` parameter names, short type names, and `= ...` default markers
    /// when available, falling back to erased JVM parameter types.
    pub fn format_params(&self) -> String {
        self.param_types
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                let short_ty = format_binary_type_display(ty);
                let def = if self.param_defaults.get(i).copied().unwrap_or(false) {
                    " = ..."
                } else {
                    ""
                };
                match self.param_names.get(i).filter(|n| !n.is_empty()) {
                    Some(name) => format!("{name}: {short_ty}{def}"),
                    None => format!("{short_ty}{def}"),
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Format a single parameter at index `i` (used by signature help & named-arg details).
    pub fn format_param(&self, i: usize) -> Option<String> {
        let ty = self.param_types.get(i)?;
        let short_ty = format_binary_type_display(ty);
        let def = if self.param_defaults.get(i).copied().unwrap_or(false) {
            " = ..."
        } else {
            ""
        };
        Some(match self.param_names.get(i).filter(|n| !n.is_empty()) {
            Some(name) => format!("{name}: {short_ty}{def}"),
            None => format!("{short_ty}{def}"),
        })
    }
}

/// Format a binary FQN/generic/FunctionN type cleanly for UI display (hover, completion, signature help).
pub fn format_binary_type_display(ty: &str) -> String {
    let trimmed = ty.trim();
    let (core, nullable) = match trimmed.strip_suffix('?') {
        Some(c) => (c, true),
        None => (trimmed, false),
    };
    let formatted = if let Some(lt) = core.find('<') {
        let base = &core[..lt];
        let args_str = core[lt + 1..].strip_suffix('>').unwrap_or(&core[lt + 1..]);
        let args = split_top_level_type_args(args_str);
        let base_simple = base.rsplit('.').next().unwrap_or(base);
        // Pretty-print Kotlin `FunctionN<A, B, R>` and `SuspendFunctionN<A, R>` as `(A, B) -> R`
        let is_suspend_fn = base_simple.starts_with("SuspendFunction")
            && base_simple["SuspendFunction".len()..].chars().all(|c| c.is_ascii_digit());
        let is_plain_fn = base_simple.starts_with("Function")
            && base_simple["Function".len()..].chars().all(|c| c.is_ascii_digit());
        if (is_suspend_fn || is_plain_fn) && !args.is_empty() {
            let ret = format_binary_type_display(args.last().unwrap());
            let ps: Vec<String> = args[..args.len() - 1]
                .iter()
                .map(|a| format_binary_type_display(a))
                .collect();
            let susp = if is_suspend_fn { "suspend " } else { "" };
            let fn_str = format!("{susp}({}) -> {ret}", ps.join(", "));
            if nullable {
                return format!("({fn_str})?");
            }
            return fn_str;
        }
        let formatted_args: Vec<String> = args
            .iter()
            .map(|a| format_binary_type_display(a))
            .collect();
        format!("{base_simple}<{}>", formatted_args.join(", "))
    } else {
        core.rsplit('.').next().unwrap_or(core).to_string()
    };
    if nullable {
        format!("{formatted}?")
    } else {
        formatted
    }
}

fn split_top_level_type_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth -= 1,
            b',' if depth == 0 => {
                let seg = s[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryClass {
    pub fqn: String,
    pub simple_name: String,
    pub package: String,
    pub kind: BinaryClassKind,
    pub super_fqn: Option<String>,
    pub interfaces: Vec<String>,
    pub members: Vec<BinaryMember>,
    #[serde(default)]
    pub ctor_params: Vec<Vec<BinaryParam>>,
    pub jar_path: PathBuf,
    pub sources_jar: Option<PathBuf>,
}

/// Serialized per-JAR summary cached on disk under `.knav/cache/jars/`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedJarData {
    format_version: u32,
    size: u64,
    mtime_secs: u64,
    sources_jar: Option<PathBuf>,
    classes: Vec<BinaryClass>,
}

const CACHE_FORMAT_VERSION: u32 = 12;

#[derive(Debug, Default)]
pub struct BinaryIndex {
    pub classes: Vec<BinaryClass>,
    pub by_fqn: FxHashMap<String, usize>,
    pub by_simple_name: FxHashMap<String, Vec<usize>>,
    /// Package-level Kotlin facade functions/properties: (package, member_name) -> (class_idx, member_idx)
    pub facade_members: FxHashMap<(String, String), Vec<(usize, usize)>>,
    /// Top-level facade members by simple name (for wildcard/extension resolution)
    pub facade_by_name: FxHashMap<String, Vec<(usize, usize)>>,
    /// Subtypes map for go-to-implementation across library interfaces
    pub subtypes: FxHashMap<String, Vec<String>>,
    /// Sorted `(simple_name_lower, class_idx)` for O(log N) autocomplete prefix lookup
    pub sorted_classes: Vec<(String, usize)>,
    /// Sorted `(member_name_lower, class_idx, member_idx)` for O(log N) FileFacade autocomplete
    pub sorted_facade_members: Vec<(String, usize, usize)>,
    pub android_sources_dir: Option<PathBuf>,
}

impl BinaryIndex {
    /// Index a list of `(jar_or_aar_path, optional_sources_jar)` in parallel, using a persistent on-disk cache.
    pub fn build(
        jars: &[(PathBuf, Option<PathBuf>)],
        cache_dir: Option<&Path>,
        android_sources_dir: Option<PathBuf>,
    ) -> Self {
        let jar_cache_dir = cache_dir.map(|d| d.join("jars"));
        if let Some(ref d) = jar_cache_dir {
            let _ = std::fs::create_dir_all(d);
        }

        let mut all_classes: Vec<BinaryClass> = jars
            .par_iter()
            .flat_map(|(jar_path, sources_jar)| {
                load_or_index_jar(jar_path, sources_jar.as_ref(), jar_cache_dir.as_deref())
            })
            .collect();
        all_classes.extend(builtin_kotlin_classes());

        let mut idx = Self {
            classes: all_classes,
            by_fqn: FxHashMap::default(),
            by_simple_name: FxHashMap::default(),
            facade_members: FxHashMap::default(),
            facade_by_name: FxHashMap::default(),
            subtypes: FxHashMap::default(),
            sorted_classes: Vec::new(),
            sorted_facade_members: Vec::new(),
            android_sources_dir,
        };
        idx.rebuild_maps();
        idx
    }

    pub fn rebuild_maps(&mut self) {
        self.by_fqn.clear();
        self.by_simple_name.clear();
        self.facade_members.clear();
        self.facade_by_name.clear();
        self.subtypes.clear();
        self.sorted_classes.clear();
        self.sorted_facade_members.clear();

        for (ci, cls) in self.classes.iter().enumerate() {
            // Keep first occurrence if duplicate FQN across jars
            if self.by_fqn.contains_key(&cls.fqn) {
                continue;
            }
            self.by_fqn.insert(cls.fqn.clone(), ci);
            self.by_simple_name
                .entry(cls.simple_name.clone())
                .or_default()
                .push(ci);

            if let Some(ref sup) = cls.super_fqn {
                self.subtypes
                    .entry(sup.clone())
                    .or_default()
                    .push(cls.fqn.clone());
            }
            for iface in &cls.interfaces {
                self.subtypes
                    .entry(iface.clone())
                    .or_default()
                    .push(cls.fqn.clone());
            }

            if cls.kind != BinaryClassKind::FileFacade {
                self.sorted_classes.push((cls.simple_name.to_lowercase(), ci));
            }
            if cls.kind == BinaryClassKind::FileFacade {
                for (mi, mem) in cls.members.iter().enumerate() {
                    self.facade_members
                        .entry((cls.package.clone(), mem.name.clone()))
                        .or_default()
                        .push((ci, mi));
                    self.facade_by_name
                        .entry(mem.name.clone())
                        .or_default()
                        .push((ci, mi));
                    self.sorted_facade_members
                        .push((mem.name.to_lowercase(), ci, mi));
                }
            }
        }
        self.sorted_classes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.sorted_facade_members
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
    }

    pub fn lookup_fqn(&self, fqn: &str) -> Option<&BinaryClass> {
        self.by_fqn.get(fqn).map(|&i| &self.classes[i])
    }

    pub fn lookup_simple(&self, name: &str) -> Vec<&BinaryClass> {
        self.by_simple_name
            .get(name)
            .map(|v| v.iter().map(|&i| &self.classes[i]).collect())
            .unwrap_or_default()
    }

    pub fn lookup_facade_member(&self, pkg: &str, name: &str) -> Vec<(&BinaryClass, &BinaryMember)> {
        self.facade_members
            .get(&(pkg.to_string(), name.to_string()))
            .map(|v| {
                v.iter()
                    .map(|&(ci, mi)| (&self.classes[ci], &self.classes[ci].members[mi]))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn lookup_facade_by_name(&self, name: &str) -> Vec<(&BinaryClass, &BinaryMember)> {
        self.facade_by_name
            .get(name)
            .map(|v| {
                v.iter()
                    .map(|&(ci, mi)| (&self.classes[ci], &self.classes[ci].members[mi]))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Look up non-static member extensions (`receiver_type.is_some()`, e.g. `RowScope.weight`,
    /// `BoxScope.align`, `LazyItemScope.animateItem`) declared on `owner_fqn` or any of its
    /// binary supertypes/interfaces.
    pub fn lookup_member_extensions_on(
        &self,
        owner_fqn: &str,
        name: &str,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let mut out = Vec::new();
        let mut visited = rustc_hash::FxHashSet::default();
        let mut queue = vec![owner_fqn.to_string()];
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            let Some(cls) = self.lookup_fqn(&fqn) else {
                continue;
            };
            for mem in &cls.members {
                if mem.name == name && mem.receiver_type.is_some() {
                    out.push((cls, mem));
                }
            }
            if let Some(ref sup) = cls.super_fqn {
                queue.push(sup.clone());
            }
            for iface in &cls.interfaces {
                queue.push(iface.clone());
            }
        }
        out
    }

    /// Collect ALL non-static member extensions (`receiver_type.is_some()`) on `owner_fqn`
    /// and its binary supertypes/interfaces (used by autocomplete inside Compose scopes like `RowScope`).
    pub fn lookup_all_member_extensions_on(&self, owner_fqn: &str) -> Vec<(&BinaryClass, &BinaryMember)> {
        let mut out = Vec::new();
        let mut visited = rustc_hash::FxHashSet::default();
        let mut queue = vec![owner_fqn.to_string()];
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            let Some(cls) = self.lookup_fqn(&fqn) else {
                continue;
            };
            for mem in &cls.members {
                if mem.receiver_type.is_some() {
                    out.push((cls, mem));
                }
            }
            if let Some(ref sup) = cls.super_fqn {
                queue.push(sup.clone());
            }
            for iface in &cls.interfaces {
                queue.push(iface.clone());
            }
        }
        out
    }

    /// O(log N + K) prefix lookup over indexed binary classes (excluding synthetic `FileFacade`s).
    pub fn lookup_classes_by_prefix(&self, prefix_lower: &str, limit: usize) -> Vec<&BinaryClass> {
        let start = self
            .sorted_classes
            .partition_point(|(k, _)| k.as_str() < prefix_lower);
        let mut out = Vec::new();
        for (k, ci) in &self.sorted_classes[start..] {
            if !k.starts_with(prefix_lower) {
                break;
            }
            out.push(&self.classes[*ci]);
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// O(log N + K) prefix lookup over indexed Kotlin `FileFacade` top-level/extension functions & properties.
    pub fn lookup_facade_by_prefix(
        &self,
        prefix_lower: &str,
        limit: usize,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let start = self
            .sorted_facade_members
            .partition_point(|(k, _, _)| k.as_str() < prefix_lower);
        let mut out = Vec::new();
        for (k, ci, mi) in &self.sorted_facade_members[start..] {
            if !k.starts_with(prefix_lower) {
                break;
            }
            out.push((&self.classes[*ci], &self.classes[*ci].members[*mi]));
            if out.len() >= limit {
                break;
            }
        }
        out
    }

    /// Resolve a binary class (and optional member) to a real extracted source file from `sources.jar`
    /// or Android SDK sources, falling back to a generated readable Kotlin stub file on disk.
    pub fn materialize_definition(
        &self,
        cls: &BinaryClass,
        member_name: Option<&str>,
        cache_dir: &Path,
    ) -> Option<(PathBuf, u32)> {
        // 1. Try real sources JAR
        if let Some(ref sjar) = cls.sources_jar {
            if let Some(res) = extract_from_sources_jar(sjar, cls, member_name, cache_dir) {
                return Some(res);
            }
        }

        // 2. Try Android SDK sources directory (resolve outer class file for nested classes like `AlertDialog.Builder`)
        if let Some(ref sdk_src) = self.android_sources_dir {
            let pkg_path = cls.package.replace('.', "/");
            let outer = outer_class_name(cls);
            let rel_java = if pkg_path.is_empty() {
                format!("{outer}.java")
            } else {
                format!("{pkg_path}/{outer}.java")
            };
            let p = sdk_src.join(&rel_java);
            if p.is_file() {
                let line = find_decl_line_in_file(&p, member_name.unwrap_or(&cls.simple_name));
                return Some((p, line));
            }
        }

        // 3. Fallback: generate clean Kotlin signature stub in `.knav/cache/stubs/`
        generate_kotlin_stub(cls, member_name, cache_dir)
    }
}

fn load_or_index_jar(
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    jar_cache_dir: Option<&Path>,
) -> Vec<BinaryClass> {
    let Ok(meta) = std::fs::metadata(jar_path) else {
        return Vec::new();
    };
    let size = meta.len();
    let mtime_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let cache_file = jar_cache_dir.map(|d| {
        let mut h = Sha256::new();
        h.update(jar_path.to_string_lossy().as_bytes());
        let hex = format!("{:x}", h.finalize());
        d.join(format!("{}.bin", &hex[..16]))
    });

    if let Some(ref cf) = cache_file {
        if let Ok(raw) = std::fs::read(cf) {
            if let Ok(cached) = postcard::from_bytes::<CachedJarData>(&raw) {
                if cached.format_version == CACHE_FORMAT_VERSION
                    && cached.size == size
                    && cached.mtime_secs == mtime_secs
                    && cached.sources_jar.as_ref() == sources_jar
                {
                    return cached.classes;
                }
            }
        }
    }

    let classes = index_jar_or_aar(jar_path, sources_jar);

    if let Some(ref cf) = cache_file {
        let data = CachedJarData {
            format_version: CACHE_FORMAT_VERSION,
            size,
            mtime_secs,
            sources_jar: sources_jar.cloned(),
            classes: classes.clone(),
        };
        if let Ok(encoded) = postcard::to_allocvec(&data) {
            let tmp = cf.with_extension("bin.tmp");
            if std::fs::write(&tmp, encoded).is_ok() {
                let _ = std::fs::rename(&tmp, cf);
            }
        }
    }

    classes
}

fn index_jar_or_aar(path: &Path, sources_jar: Option<&PathBuf>) -> Vec<BinaryClass> {
    let Ok(file) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let Ok(mut archive) = ZipArchive::new(file) else {
        return Vec::new();
    };

    if path.extension().and_then(|e| e.to_str()) == Some("aar") {
        // AAR wraps `classes.jar` (and occasionally bundled `libs/*.jar`) inside the zip archive
        let mut all = Vec::new();
        let jar_names: Vec<String> = (0..archive.len())
            .filter_map(|i| {
                let n = archive.by_index(i).ok()?.name().to_string();
                if n == "classes.jar" || (n.starts_with("libs/") && n.ends_with(".jar")) {
                    Some(n)
                } else {
                    None
                }
            })
            .collect();
        for jname in jar_names {
            let mut inner_bytes = Vec::new();
            if let Ok(mut entry) = archive.by_name(&jname) {
                if entry.read_to_end(&mut inner_bytes).is_ok() {
                    if let Ok(mut inner) = ZipArchive::new(Cursor::new(inner_bytes)) {
                        all.extend(read_classes_from_zip(&mut inner, path, sources_jar));
                    }
                }
            }
        }
        return all;
    }

    read_classes_from_zip(&mut archive, path, sources_jar)
}

fn read_classes_from_zip<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
) -> Vec<BinaryClass> {
    let mut out = Vec::new();
    let mut buf = Vec::with_capacity(4096);

    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        let name = entry.name().to_string();
        if !name.ends_with(".class") || name.ends_with("module-info.class") || name.contains("$$") {
            continue;
        }
        // Skip anonymous / lambda synthetic classes like Foo$1.class
        if is_anonymous_class_name(&name) {
            continue;
        }

        buf.clear();
        if entry.read_to_end(&mut buf).is_err() {
            continue;
        }

        let Some(parsed) = parse_class_file(&buf) else {
            continue;
        };
        // Keep public types AND Kotlin multi-file class parts (k=2, 4, 5) which are often package-private
        let is_kotlin_facade_part = parsed
            .kotlin_metadata
            .as_ref()
            .map_or(false, |m| matches!(m.kind, 2 | 4 | 5));
        if (parsed.access_flags & ACC_PUBLIC) == 0 && !is_kotlin_facade_part {
            continue;
        }

        // Split package BEFORE converting `$` nested-class separators into `.`
        // so `androidx/compose/ui/Modifier$Companion` keeps package `androidx.compose.ui`!
        let (package, class_part) = match parsed.internal_name.rsplit_once('/') {
            Some((p, c)) => (p.replace('/', "."), c),
            None => (String::new(), parsed.internal_name.as_str()),
        };
        let simple_name = class_part
            .rsplit('$')
            .next()
            .unwrap_or(class_part)
            .to_string();
        let fqn = if package.is_empty() {
            class_part.replace('$', ".")
        } else {
            format!("{package}.{}", class_part.replace('$', "."))
        };

        let kt_meta = parsed
            .kotlin_metadata
            .as_ref()
            .map(kotlin_meta::decode_metadata);

        // Multi-file facade classes (k=4, e.g. `FlowKt`) only contain synthetic JVM forwarders without
        // Kotlin protobuf metadata; keep them as regular `Class` (for explicit Java `FlowKt.foo` calls)
        // while `k=2` (FileFacade) and `k=5` (MultifileClassPart, e.g. `FlowKt__ShareKt`) populate
        // `FileFacade` indices with full receiver types, generics, and suspend/composable metadata!
        let kind = if kt_meta.as_ref().map_or(false, |m| m.is_file_facade) {
            BinaryClassKind::FileFacade
        } else if kt_meta.as_ref().map_or(false, |m| m.is_object || m.is_companion) {
            BinaryClassKind::Object
        } else if (parsed.access_flags & ACC_ANNOTATION) != 0 {
            BinaryClassKind::Annotation
        } else if (parsed.access_flags & ACC_INTERFACE) != 0 {
            BinaryClassKind::Interface
        } else if (parsed.access_flags & ACC_ENUM) != 0 {
            BinaryClassKind::Enum
        } else {
            BinaryClassKind::Class
        };

        let super_fqn = parsed
            .super_name
            .as_deref()
            .filter(|&s| s != "java/lang/Object")
            .map(map_jvm_internal_to_kotlin);
        let interfaces: Vec<String> = parsed
            .interfaces
            .iter()
            .map(|s| map_jvm_internal_to_kotlin(s))
            .collect();

        let mut members = Vec::new();

        // Build overload-preserving lookup from Kotlin metadata to enrich receiver types, return types & suspend flags
        let mut kt_func_map: FxHashMap<String, Vec<&kotlin_meta::DecodedKotlinFunction>> =
            FxHashMap::default();
        let mut kt_prop_map: FxHashMap<String, Vec<&kotlin_meta::DecodedKotlinProperty>> =
            FxHashMap::default();
        if let Some(ref km) = kt_meta {
            for f in &km.functions {
                kt_func_map.entry(f.name.clone()).or_default().push(f);
            }
            for p in &km.properties {
                kt_prop_map.entry(p.name.clone()).or_default().push(p);
            }
        }

        // Methods
        for m in &parsed.methods {
            if (m.access_flags & ACC_PUBLIC) == 0 {
                continue;
            }
            if m.name == "<init>" || m.name.contains('$') {
                continue;
            }
            let clean_name = strip_kotlin_mangle(&m.name);
            let (mut params, ret) = parse_method_descriptor(&m.descriptor);
            let is_static = (m.access_flags & ACC_STATIC) != 0;

            let has_continuation = params
                .last()
                .map_or(false, |p| p.ends_with("kotlin.coroutines.Continuation"));
            if has_continuation {
                params.pop();
            }

            // Score Kotlin metadata overloads by arity + erased receiver match so a non-extension
            // `fun foo(x: Bar)` never hijacks `fun Bar.foo()`, and primitive array / bounded generic
            // receivers (`IntArray` <-> `Array<Int>`, `<T : Comparable<T>> T.foo`) match cleanly!
            let is_composable = m.descriptor.contains("Landroidx/compose/runtime/Composer;");
            // Count user-visible JVM params (excluding synthetic Compose `(Composer, int...)` tail)
            let user_jvm_params = if is_composable {
                params
                    .iter()
                    .position(|p| p == "androidx.compose.runtime.Composer")
                    .unwrap_or(params.len())
            } else {
                params.len()
            };
            let kt_info = kt_func_map.get(clean_name).and_then(|overloads| {
                let first_raw = params.first().map(|p| p.as_str());
                overloads
                    .iter()
                    .copied()
                    .min_by_key(|f| {
                        // In JVM bytecode, BOTH static (`FileFacade`) AND non-static member extensions
                        // (e.g. `RowScope.weight(Modifier, Float)`) pass the extension receiver as `params[0]`.
                        let expected_jvm =
                            f.param_count + usize::from(f.receiver_type.is_some());
                        let arity_diff = expected_jvm.abs_diff(user_jvm_params);
                        let recv_rank: u8 = match (&f.receiver_type, first_raw) {
                            (Some(rt), Some(fp)) => {
                                if kotlin_recv_matches_jvm_param(rt, fp) {
                                    0
                                } else if is_single_type_param(erased_simple_name(rt)) {
                                    // Bounded generic receiver (`<T : Comparable<T>> T.foo`)
                                    1
                                } else {
                                    3
                                }
                            }
                            (None, _) => 2,
                            _ => 4,
                        };
                        (arity_diff, recv_rank)
                    })
            });

            let is_suspend = kt_info.map_or(false, |k| k.is_suspend) || has_continuation;
            let receiver_type = kt_info.and_then(|k| k.receiver_type.clone());
            // Strip trailing synthetic Compose `(Composer, Int...)` bytecode params
            if is_composable {
                if let Some(comp_idx) = params
                    .iter()
                    .position(|p| p == "androidx.compose.runtime.Composer")
                {
                    params.truncate(comp_idx);
                }
            }
            // When Kotlin metadata marks an extension function (static OR member), params[0] in JVM bytecode IS the receiver
            let jvm_first_param = params.first().cloned();
            if receiver_type.is_some() && !params.is_empty() {
                params.remove(0);
            }

            // Prefer decoded Kotlin `@Metadata` ValueParameters (preserves parameter names,
            // default-arg flags, and inline/value-class types like `Dp`, `Color`, `TextUnit`!)
            let mut param_names = Vec::new();
            let mut param_defaults = Vec::new();
            if let Some(kf) = kt_info {
                if kf.params.len() == kf.param_count && (!kf.params.is_empty() || params.is_empty()) {
                    let mut kt_types = Vec::with_capacity(kf.params.len());
                    for (i, kp) in kf.params.iter().enumerate() {
                        param_names.push(kp.name.clone());
                        param_defaults.push(kp.has_default);
                        let ty = kp
                            .ty
                            .clone()
                            .or_else(|| params.get(i).cloned())
                            .unwrap_or_else(|| "Any".to_string());
                        kt_types.push(ty);
                    }
                    params = kt_types;
                }
            }

            let return_type = kt_info
                .and_then(|k| k.return_type.clone())
                .unwrap_or_else(|| ret.clone());

            members.push(BinaryMember {
                name: clean_name.to_string(),
                is_method: true,
                is_static,
                is_suspend,
                is_composable,
                is_mutable: false,
                is_enum_entry: false,
                receiver_type: receiver_type.clone(),
                param_types: params,
                param_names,
                param_defaults,
                return_type: return_type.clone(),
            });

            // For Kotlin FileFacades (*Kt), extension/top-level properties like `Int.dp`, `Double.dp`,
            // `Float.dp`, `WindowInsets.safeDrawing`, or `ViewModel.viewModelScope` compile to static
            // getters `getDp(int)` / `getSafeDrawing(WindowInsets$Companion, Composer, int)` / etc.
            // When Kotlin metadata is present, ONLY synthesize properties declared in `kt_prop_map`
            // and NEVER fabricate a `Composer` receiver on top-level `@Composable val` properties!
            if kind == BinaryClassKind::FileFacade && is_static {
                if let Some(prop_name) = jvm_getter_to_kotlin_prop(clean_name) {
                    let first_simple = jvm_first_param.as_deref().map(erased_simple_name);
                    let kt_prop = kt_prop_map.get(&prop_name).and_then(|overloads| {
                        overloads
                            .iter()
                            .copied()
                            .find(|p| match (&p.receiver_type, first_simple) {
                                (Some(rt), Some(fs)) => {
                                    let rs = erased_simple_name(rt);
                                    rs == fs
                                        || (rs.len() == 1
                                            && rs.chars().all(|c| c.is_ascii_uppercase())
                                            && matches!(fs, "Object" | "Any"))
                                }
                                (None, None) => true,
                                (None, Some("Composer")) => true,
                                _ => false,
                            })
                            .or_else(|| overloads.first().copied())
                    });
                    let allow_synth = kt_prop.is_some() || kt_meta.is_none();
                    if allow_synth {
                        let prop_recv = if let Some(kp) = kt_prop {
                            kp.receiver_type.clone()
                        } else {
                            receiver_type.or_else(|| {
                                jvm_first_param
                                    .filter(|p| p != "androidx.compose.runtime.Composer")
                            })
                        };
                        let prop_ret = kt_prop
                            .and_then(|p| p.return_type.clone())
                            .unwrap_or(return_type);
                        let already = members.iter().any(|existing| {
                            existing.name == prop_name
                                && !existing.is_method
                                && existing.receiver_type == prop_recv
                        });
                        if !already {
                            members.push(BinaryMember {
                                name: prop_name,
                                is_method: false,
                                is_static: true,
                                is_suspend: false,
                                is_composable,
                                is_mutable: kt_prop.map_or(false, |p| p.is_var),
                                is_enum_entry: false,
                                receiver_type: prop_recv,
                                param_types: Vec::new(),
                                param_names: Vec::new(),
                                param_defaults: Vec::new(),
                                return_type: prop_ret,
                            });
                        }
                    }
                }
            }
        }

        // Fields
        for f in &parsed.fields {
            if (f.access_flags & ACC_PUBLIC) == 0 || f.name.contains('$') {
                continue;
            }
            members.push(BinaryMember {
                name: f.name.clone(),
                is_method: false,
                is_static: (f.access_flags & ACC_STATIC) != 0,
                is_suspend: false,
                is_composable: false,
                is_mutable: (f.access_flags & ACC_FINAL) == 0,
                is_enum_entry: (f.access_flags & ACC_ENUM) != 0,
                receiver_type: None,
                param_types: Vec::new(),
                param_names: Vec::new(),
                param_defaults: Vec::new(),
                return_type: jvm_descriptor_to_kotlin(&f.descriptor),
            });
        }

        // Also include Kotlin metadata properties from FileFacade / Class / Object that only have getters in bytecode
        // (propagating `@Composable` from `getXxx(Composer, int)` and mutability from `IS_VAR` or `setXxx`!)
        if let Some(ref km) = kt_meta {
            for p in &km.properties {
                if !members
                    .iter()
                    .any(|m| m.name == p.name && !m.is_method && m.receiver_type == p.receiver_type)
                {
                    let cap = capitalize_first(&p.name);
                    let getter = format!("get{cap}");
                    let setter = format!("set{cap}");
                    let is_composable_prop = members
                        .iter()
                        .any(|m| m.is_method && m.is_composable && (m.name == getter || m.name == p.name));
                    let has_setter = members.iter().any(|m| m.is_method && m.name == setter);
                    members.push(BinaryMember {
                        name: p.name.clone(),
                        is_method: false,
                        is_static: kind == BinaryClassKind::FileFacade,
                        is_suspend: false,
                        is_composable: is_composable_prop,
                        is_mutable: p.is_var || has_setter,
                        is_enum_entry: false,
                        receiver_type: p.receiver_type.clone(),
                        param_types: Vec::new(),
                        param_names: Vec::new(),
                        param_defaults: Vec::new(),
                        return_type: p.return_type.clone().unwrap_or_else(|| "Any".to_string()),
                    });
                }
            }
        }

        let ctor_params: Vec<Vec<BinaryParam>> = kt_meta
            .as_ref()
            .map(|km| {
                km.constructors
                    .iter()
                    .map(|cparams| {
                        cparams
                            .iter()
                            .map(|p| BinaryParam {
                                name: p.name.clone(),
                                ty: p.ty.clone().unwrap_or_else(|| "Any".to_string()),
                                has_default: p.has_default,
                                is_vararg: p.is_vararg,
                            })
                            .collect()
                    })
                    .collect()
            })
            .unwrap_or_default();

        out.push(BinaryClass {
            fqn,
            simple_name,
            package,
            kind,
            super_fqn,
            interfaces,
            members,
            ctor_params,
            jar_path: jar_path.to_path_buf(),
            sources_jar: sources_jar.cloned(),
        });
    }

    out
}

fn erased_simple_name(ty: &str) -> &str {
    let no_generic = ty.split('<').next().unwrap_or(ty);
    let clean = no_generic.trim().trim_end_matches('?');
    clean.rsplit('.').next().unwrap_or(clean)
}

fn is_single_type_param(s: &str) -> bool {
    s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase())
}

fn kotlin_recv_matches_jvm_param(kt_recv: &str, jvm_param: &str) -> bool {
    let rs = erased_simple_name(kt_recv);
    let fs = erased_simple_name(jvm_param);
    if rs == fs {
        return true;
    }
    if is_single_type_param(rs) && matches!(fs, "Object" | "Any") {
        return true;
    }
    matches!(
        (rs, jvm_param),
        ("IntArray", "Array<Int>")
            | ("LongArray", "Array<Long>")
            | ("ShortArray", "Array<Short>")
            | ("ByteArray", "Array<Byte>")
            | ("FloatArray", "Array<Float>")
            | ("DoubleArray", "Array<Double>")
            | ("BooleanArray", "Array<Boolean>")
            | ("CharArray", "Array<Char>")
    )
}

fn is_anonymous_class_name(name: &str) -> bool {
    for part in name.trim_end_matches(".class").split('$').skip(1) {
        if part.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn strip_kotlin_mangle(name: &str) -> &str {
    // Kotlin mangles value-class params with `-<7-char-base64url>` suffix, where the 7-char hash
    // itself may contain `-` (e.g. `verticalGradient-8A-3gB4`).
    let bytes = name.as_bytes();
    if bytes.len() > 8 && bytes[bytes.len() - 8] == b'-' {
        let suffix = &bytes[bytes.len() - 7..];
        if suffix
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return &name[..bytes.len() - 8];
        }
    }
    name
}

fn rel_class_name(cls: &BinaryClass) -> &str {
    if cls.package.is_empty() {
        &cls.fqn
    } else {
        cls.fqn
            .strip_prefix(&cls.package)
            .and_then(|s| s.strip_prefix('.'))
            .unwrap_or(&cls.simple_name)
    }
}

fn outer_class_name(cls: &BinaryClass) -> &str {
    rel_class_name(cls)
        .split('.')
        .next()
        .unwrap_or(&cls.simple_name)
}

fn jvm_getter_to_kotlin_prop(method_name: &str) -> Option<String> {
    let rest = method_name.strip_prefix("get")?;
    let mut chars = rest.chars();
    let first = chars.next()?;
    if !first.is_ascii_uppercase() {
        return None;
    }
    Some(format!("{}{}", first.to_ascii_lowercase(), chars.as_str()))
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn extract_from_sources_jar(
    sjar: &Path,
    cls: &BinaryClass,
    member_name: Option<&str>,
    cache_dir: &Path,
) -> Option<(PathBuf, u32)> {
    let file = std::fs::File::open(sjar).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;

    let pkg_path = cls.package.replace('.', "/");
    let outer = outer_class_name(cls);
    let stem = outer.strip_suffix("Kt").unwrap_or(outer);

    // Candidate entry paths inside sources JAR (preferring outer class file for nested/Companion classes!)
    let candidates = [
        format!("{pkg_path}/{outer}.kt"),
        format!("{pkg_path}/{stem}.kt"),
        format!("{pkg_path}/{outer}.java"),
        format!("{pkg_path}/{}.kt", cls.simple_name),
        format!("{pkg_path}/{}.java", cls.simple_name),
    ];

    let mut matched_entry: Option<String> = None;
    for c in &candidates {
        if archive.by_name(c).is_ok() {
            matched_entry = Some(c.clone());
            break;
        }
    }

    // Fallback scan for multi-platform prefixes like `commonMain/kotlin/pkg/Foo.kt`
    if matched_entry.is_none() {
        let kt_suffix = format!("/{stem}.kt");
        let outer_kt_suffix = format!("/{outer}.kt");
        let java_suffix = format!("/{outer}.java");
        for i in 0..archive.len() {
            if let Ok(e) = archive.by_index(i) {
                let n = e.name();
                if n.ends_with(&kt_suffix) || n.ends_with(&outer_kt_suffix) || n.ends_with(&java_suffix) {
                    matched_entry = Some(n.to_string());
                    break;
                }
            }
        }
    }

    let entry_name = matched_entry?;
    // Guard against Zip Slip (`..` or absolute paths inside untrusted JARs)
    let safe_rel = sanitize_zip_rel_path(&entry_name)?;
    let mut content = String::new();
    archive.by_name(&entry_name).ok()?.read_to_string(&mut content).ok()?;

    // Namespace extracted source files by a hash of `sjar` so dependency upgrades never collide
    let mut h = Sha256::new();
    h.update(sjar.to_string_lossy().as_bytes());
    let jar_hash = format!("{:x}", h.finalize());
    let out_dir = cache_dir.join("sources").join(&jar_hash[..12]);
    let out_path = out_dir.join(&safe_rel);
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if !out_path.exists() {
        let _ = std::fs::write(&out_path, &content);
    }

    let target = member_name.unwrap_or(&cls.simple_name);
    let line = find_decl_line_in_str(&content, target);
    Some((out_path, line))
}

fn sanitize_zip_rel_path(entry: &str) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(entry).components() {
        match comp {
            std::path::Component::Normal(p) => clean.push(p),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn generate_kotlin_stub(
    cls: &BinaryClass,
    member_name: Option<&str>,
    cache_dir: &Path,
) -> Option<(PathBuf, u32)> {
    let stub_dir = cache_dir.join("stubs").join(cls.package.replace('.', "/"));
    let _ = std::fs::create_dir_all(&stub_dir);
    let stub_file_stem = rel_class_name(cls).replace('.', "$");
    let stub_path = stub_dir.join(format!("{stub_file_stem}.kt"));

    let mut sb = String::new();
    sb.push_str("// Generated decompiled signature stub by knav\n");
    sb.push_str(&format!("// Source JAR: {}\n", cls.jar_path.display()));
    if !cls.package.is_empty() {
        sb.push_str(&format!("package {}\n\n", cls.package));
    }

    let kw = match cls.kind {
        BinaryClassKind::Interface => "interface",
        BinaryClassKind::Enum => "enum class",
        BinaryClassKind::Annotation => "annotation class",
        BinaryClassKind::Object => "object",
        BinaryClassKind::FileFacade | BinaryClassKind::Class => "class",
    };

    if cls.kind != BinaryClassKind::FileFacade {
        sb.push_str(&format!("{kw} {}", cls.simple_name));
        let mut supers = Vec::new();
        if let Some(ref s) = cls.super_fqn {
            supers.push(s.as_str());
        }
        for i in &cls.interfaces {
            supers.push(i.as_str());
        }
        if !supers.is_empty() {
            sb.push_str(" : ");
            sb.push_str(&supers.join(", "));
        }
        sb.push_str(" {\n");
    }

    let indent = if cls.kind == BinaryClassKind::FileFacade {
        ""
    } else {
        "    "
    };

    let mut target_line = 0u32;
    let mut cur_line = sb.lines().count() as u32;

    for m in &cls.members {
        if member_name == Some(m.name.as_str()) && target_line == 0 {
            target_line = cur_line;
        }
        if m.is_method {
            let susp = if m.is_suspend { "suspend " } else { "" };
            let recv = m
                .receiver_type
                .as_deref()
                .map(|r| format!("{r}."))
                .unwrap_or_default();
            let params = m
                .param_types
                .iter()
                .enumerate()
                .map(|(i, t)| format!("p{i}: {t}"))
                .collect::<Vec<_>>()
                .join(", ");
            sb.push_str(&format!(
                "{indent}{susp}fun {recv}{}({params}): {}\n",
                m.name, m.return_type
            ));
        } else {
            sb.push_str(&format!("{indent}val {}: {}\n", m.name, m.return_type));
        }
        cur_line += 1;
    }

    if cls.kind != BinaryClassKind::FileFacade {
        sb.push_str("}\n");
    }

    let _ = std::fs::write(&stub_path, &sb);
    let line = if target_line > 0 {
        target_line
    } else {
        find_decl_line_in_str(&sb, member_name.unwrap_or(&cls.simple_name))
    };
    Some((stub_path, line))
}

fn find_decl_line_in_file(path: &Path, symbol: &str) -> u32 {
    std::fs::read_to_string(path)
        .map(|s| find_decl_line_in_str(&s, symbol))
        .unwrap_or(0)
}

fn find_decl_line_in_str(content: &str, symbol: &str) -> u32 {
    let patterns = [
        format!("fun {symbol}"),
        format!(".{symbol}("),
        format!(".{symbol}:"),
        format!(".{symbol} "),
        format!("class {symbol}"),
        format!("interface {symbol}"),
        format!("object {symbol}"),
        format!("val {symbol}"),
        format!("var {symbol}"),
        format!(" {symbol}("),
    ];
    for (idx, line) in content.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
            continue;
        }
        for pat in &patterns {
            if line.contains(pat) {
                return idx as u32;
            }
        }
    }
    0
}

/// Seed Kotlin compiler built-in types & core stdlib extension/top-level functions
/// (which live in `.kotlin_builtins` rather than regular `.class` files).
fn builtin_kotlin_classes() -> Vec<BinaryClass> {
    let mk_mem = |name: &str, is_method: bool, ret: &str| BinaryMember {
        name: name.to_string(),
        is_method,
        is_static: false,
        is_suspend: false,
        is_composable: false,
        is_mutable: false,
        is_enum_entry: false,
        receiver_type: None,
        param_types: Vec::new(),
        param_names: Vec::new(),
        param_defaults: Vec::new(),
        return_type: ret.to_string(),
    };
    let mk_class = |pkg: &str, simple: &str, kind: BinaryClassKind, members: Vec<BinaryMember>| {
        BinaryClass {
            fqn: format!("{pkg}.{simple}"),
            simple_name: simple.to_string(),
            package: pkg.to_string(),
            kind,
            super_fqn: if simple == "Any" {
                None
            } else {
                Some("kotlin.Any".to_string())
            },
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            jar_path: PathBuf::from("<kotlin-builtins>"),
            sources_jar: None,
        }
    };

    let any_members = vec![
        mk_mem("equals", true, "Boolean"),
        mk_mem("hashCode", true, "Int"),
        mk_mem("toString", true, "String"),
        mk_mem("let", true, "Any"),
        mk_mem("apply", true, "Any"),
        mk_mem("also", true, "Any"),
        mk_mem("run", true, "Any"),
        mk_mem("takeIf", true, "Any?"),
        mk_mem("takeUnless", true, "Any?"),
    ];

    let collection_members = vec![
        mk_mem("size", false, "Int"),
        mk_mem("isEmpty", true, "Boolean"),
        mk_mem("isNotEmpty", true, "Boolean"),
        mk_mem("contains", true, "Boolean"),
        mk_mem("first", true, "Any"),
        mk_mem("firstOrNull", true, "Any?"),
        mk_mem("last", true, "Any"),
        mk_mem("lastOrNull", true, "Any?"),
        mk_mem("map", true, "List"),
        mk_mem("mapNotNull", true, "List"),
        mk_mem("flatMap", true, "List"),
        mk_mem("filter", true, "List"),
        mk_mem("filterNot", true, "List"),
        mk_mem("forEach", true, "Unit"),
        mk_mem("forEachIndexed", true, "Unit"),
        mk_mem("any", true, "Boolean"),
        mk_mem("all", true, "Boolean"),
        mk_mem("none", true, "Boolean"),
        mk_mem("find", true, "Any?"),
        mk_mem("count", true, "Int"),
        mk_mem("sortedBy", true, "List"),
        mk_mem("distinct", true, "List"),
        mk_mem("toList", true, "List"),
        mk_mem("toSet", true, "Set"),
        mk_mem("joinToString", true, "String"),
        mk_mem("associateBy", true, "Map"),
        mk_mem("groupBy", true, "Map"),
    ];

    let string_members = vec![
        mk_mem("length", false, "Int"),
        mk_mem("isEmpty", true, "Boolean"),
        mk_mem("isNotEmpty", true, "Boolean"),
        mk_mem("isBlank", true, "Boolean"),
        mk_mem("isNotBlank", true, "Boolean"),
        mk_mem("trim", true, "String"),
        mk_mem("lowercase", true, "String"),
        mk_mem("uppercase", true, "String"),
        mk_mem("split", true, "List<String>"),
        mk_mem("contains", true, "Boolean"),
        mk_mem("startsWith", true, "Boolean"),
        mk_mem("endsWith", true, "Boolean"),
        mk_mem("replace", true, "String"),
        mk_mem("substring", true, "String"),
        BinaryMember {
            name: "format".to_string(),
            is_method: true,
            is_static: true,
            is_suspend: false,
            is_composable: false,
            is_mutable: false,
            is_enum_entry: false,
            receiver_type: None,
            param_types: Vec::new(),
            param_names: Vec::new(),
            param_defaults: Vec::new(),
            return_type: "String".to_string(),
        },
    ];

    let mk_static_mem = |name: &str, is_method: bool, ret: &str| BinaryMember {
        name: name.to_string(),
        is_method,
        is_static: true,
        is_suspend: false,
        is_composable: false,
        is_mutable: false,
        is_enum_entry: false,
        receiver_type: None,
        param_types: Vec::new(),
        param_names: Vec::new(),
        param_defaults: Vec::new(),
        return_type: ret.to_string(),
    };

    let numeric_consts = |ty: &str| {
        vec![
            mk_static_mem("MAX_VALUE", false, ty),
            mk_static_mem("MIN_VALUE", false, ty),
            mk_static_mem("SIZE_BITS", false, "Int"),
            mk_static_mem("SIZE_BYTES", false, "Int"),
            mk_mem("toByte", true, "Byte"),
            mk_mem("toShort", true, "Short"),
            mk_mem("toInt", true, "Int"),
            mk_mem("toLong", true, "Long"),
            mk_mem("toFloat", true, "Float"),
            mk_mem("toDouble", true, "Double"),
            mk_mem("toString", true, "String"),
        ]
    };

    let mut out = vec![
        mk_class("kotlin", "Any", BinaryClassKind::Class, any_members),
        mk_class("kotlin", "Unit", BinaryClassKind::Object, vec![]),
        mk_class("kotlin", "Nothing", BinaryClassKind::Class, vec![]),
        mk_class("kotlin", "Number", BinaryClassKind::Class, numeric_consts("Number")),
        mk_class("kotlin", "Comparable", BinaryClassKind::Interface, vec![mk_mem("compareTo", true, "Int")]),
        mk_class("kotlin", "Annotation", BinaryClassKind::Interface, vec![]),
        mk_class("kotlin", "Enum", BinaryClassKind::Class, vec![mk_mem("name", false, "String"), mk_mem("ordinal", false, "Int")]),
        mk_class("kotlin", "Boolean", BinaryClassKind::Class, vec![]),
        mk_class("kotlin", "Byte", BinaryClassKind::Class, numeric_consts("Byte")),
        mk_class("kotlin", "Short", BinaryClassKind::Class, numeric_consts("Short")),
        mk_class("kotlin", "Int", BinaryClassKind::Class, numeric_consts("Int")),
        mk_class("kotlin", "Long", BinaryClassKind::Class, numeric_consts("Long")),
        mk_class("kotlin", "Float", BinaryClassKind::Class, numeric_consts("Float")),
        mk_class("kotlin", "Double", BinaryClassKind::Class, numeric_consts("Double")),
        mk_class("kotlin", "UByte", BinaryClassKind::Class, numeric_consts("UByte")),
        mk_class("kotlin", "UShort", BinaryClassKind::Class, numeric_consts("UShort")),
        mk_class("kotlin", "UInt", BinaryClassKind::Class, numeric_consts("UInt")),
        mk_class("kotlin", "ULong", BinaryClassKind::Class, numeric_consts("ULong")),
        mk_class("kotlin", "Char", BinaryClassKind::Class, numeric_consts("Char")),
        mk_class("kotlin", "CharSequence", BinaryClassKind::Interface, string_members.clone()),
        mk_class("kotlin", "String", BinaryClassKind::Class, string_members),
        mk_class("kotlin", "Throwable", BinaryClassKind::Class, vec![mk_mem("message", false, "String?"), mk_mem("cause", false, "Throwable?")]),
        mk_class("kotlin", "Exception", BinaryClassKind::Class, vec![]),
        mk_class("kotlin", "Array", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "ByteArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "ShortArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "IntArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "LongArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "FloatArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "DoubleArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "CharArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "BooleanArray", BinaryClassKind::Class, collection_members.clone()),
        mk_class("kotlin", "Pair", BinaryClassKind::Class, vec![mk_mem("first", false, "Any"), mk_mem("second", false, "Any")]),
        mk_class("kotlin", "Triple", BinaryClassKind::Class, vec![mk_mem("first", false, "Any"), mk_mem("second", false, "Any"), mk_mem("third", false, "Any")]),
        mk_class("kotlin", "Result", BinaryClassKind::Class, vec![mk_mem("isSuccess", false, "Boolean"), mk_mem("isFailure", false, "Boolean"), mk_mem("getOrNull", true, "Any?")]),
        mk_class("kotlin", "Lazy", BinaryClassKind::Interface, vec![mk_mem("value", false, "Any")]),
        mk_class("kotlin.collections", "Iterable", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "Collection", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "List", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "MutableList", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "Set", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "MutableSet", BinaryClassKind::Interface, collection_members.clone()),
        mk_class("kotlin.collections", "Map", BinaryClassKind::Interface, vec![mk_mem("size", false, "Int"), mk_mem("keys", false, "Set"), mk_mem("values", false, "Collection"), mk_mem("entries", false, "Set"), mk_mem("get", true, "Any?"), mk_mem("isEmpty", true, "Boolean")]),
        mk_class("kotlin.collections", "MutableMap", BinaryClassKind::Interface, vec![mk_mem("put", true, "Any?"), mk_mem("remove", true, "Any?"), mk_mem("clear", true, "Unit")]),
        mk_class("kotlin.sequences", "Sequence", BinaryClassKind::Interface, collection_members),
    ];

    // Core kotlin.* & kotlin.collections.* top-level facade functions + universal scope extensions
    let stdlib_fns: &[(&str, &str, Option<&str>, &str)] = &[
        ("kotlin", "println", None, "Unit"),
        ("kotlin", "print", None, "Unit"),
        ("kotlin", "require", None, "Unit"),
        ("kotlin", "requireNotNull", None, "Any"),
        ("kotlin", "check", None, "Unit"),
        ("kotlin", "checkNotNull", None, "Any"),
        ("kotlin", "error", None, "Nothing"),
        ("kotlin", "TODO", None, "Nothing"),
        ("kotlin", "lazy", None, "Lazy"),
        ("kotlin", "with", None, "Any"),
        ("kotlin", "run", None, "Any"),
        ("kotlin", "runCatching", None, "Result"),
        ("kotlin", "repeat", None, "Unit"),
        ("kotlin", "arrayOf", None, "Array"),
        ("kotlin", "emptyArray", None, "Array"),
        ("kotlin", "arrayOfNulls", None, "Array"),
        ("kotlin", "byteArrayOf", None, "ByteArray"),
        ("kotlin", "shortArrayOf", None, "ShortArray"),
        ("kotlin", "intArrayOf", None, "IntArray"),
        ("kotlin", "longArrayOf", None, "LongArray"),
        ("kotlin", "floatArrayOf", None, "FloatArray"),
        ("kotlin", "doubleArrayOf", None, "DoubleArray"),
        ("kotlin", "charArrayOf", None, "CharArray"),
        ("kotlin", "booleanArrayOf", None, "BooleanArray"),
        // Universal scope & infix extensions (`T.let`, `T.apply`, `T.also`, `T.run`, `T.takeIf`, `T.to`)
        ("kotlin", "let", Some("T"), "Any"),
        ("kotlin", "apply", Some("T"), "T"),
        ("kotlin", "also", Some("T"), "T"),
        ("kotlin", "run", Some("T"), "Any"),
        ("kotlin", "runCatching", Some("T"), "Result"),
        ("kotlin", "takeIf", Some("T"), "T?"),
        ("kotlin", "takeUnless", Some("T"), "T?"),
        ("kotlin", "to", Some("T"), "Pair"),
        // Text builtins
        ("kotlin.text", "buildString", None, "String"),
        ("kotlin.text", "orEmpty", Some("String"), "String"),
        ("kotlin.text", "trimIndent", Some("String"), "String"),
        ("kotlin.text", "trimMargin", Some("String"), "String"),
        // Collections builtins
        ("kotlin.collections", "listOf", None, "List"),
        ("kotlin.collections", "listOfNotNull", None, "List"),
        ("kotlin.collections", "mutableListOf", None, "MutableList"),
        ("kotlin.collections", "arrayListOf", None, "MutableList"),
        ("kotlin.collections", "emptyList", None, "List"),
        ("kotlin.collections", "setOf", None, "Set"),
        ("kotlin.collections", "mutableSetOf", None, "MutableSet"),
        ("kotlin.collections", "hashSetOf", None, "MutableSet"),
        ("kotlin.collections", "linkedSetOf", None, "MutableSet"),
        ("kotlin.collections", "emptySet", None, "Set"),
        ("kotlin.collections", "mapOf", None, "Map"),
        ("kotlin.collections", "mutableMapOf", None, "MutableMap"),
        ("kotlin.collections", "hashMapOf", None, "MutableMap"),
        ("kotlin.collections", "linkedMapOf", None, "MutableMap"),
        ("kotlin.collections", "emptyMap", None, "Map"),
        ("kotlin.collections", "buildList", None, "List"),
        ("kotlin.collections", "buildSet", None, "Set"),
        ("kotlin.collections", "buildMap", None, "Map"),
        ("kotlin.collections", "orEmpty", Some("Collection"), "List"),
        ("kotlin.collections", "orEmpty", Some("List"), "List"),
        ("kotlin.collections", "orEmpty", Some("Set"), "Set"),
        ("kotlin.collections", "orEmpty", Some("Map"), "Map"),
        ("kotlin.sequences", "sequenceOf", None, "Sequence"),
        ("kotlin.sequences", "emptySequence", None, "Sequence"),
        ("kotlin.sequences", "sequence", None, "Sequence"),
    ];
    let mut by_pkg: FxHashMap<&str, Vec<BinaryMember>> = FxHashMap::default();
    for &(pkg, name, recv, ret) in stdlib_fns {
        by_pkg.entry(pkg).or_default().push(BinaryMember {
            name: name.to_string(),
            is_method: true,
            is_static: true,
            is_suspend: false,
            is_composable: false,
            is_mutable: false,
            is_enum_entry: false,
            receiver_type: recv.map(|r| r.to_string()),
            param_types: Vec::new(),
            param_names: Vec::new(),
            param_defaults: Vec::new(),
            return_type: ret.to_string(),
        });
    }
    for (pkg, mems) in by_pkg {
        out.push(mk_class(pkg, "BuiltinsKt", BinaryClassKind::FileFacade, mems));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_method_descriptors() {
        let (params, ret) =
            parse_method_descriptor("(Ljava/lang/String;I[Ljava/util/List;)Z");
        assert_eq!(params, vec!["String", "Int", "Array<List>"]);
        assert_eq!(ret, "Boolean");
    }

    #[test]
    fn strips_kotlin_value_class_mangling() {
        assert_eq!(strip_kotlin_mangle("padding-3ABfNKs"), "padding");
        assert_eq!(strip_kotlin_mangle("verticalGradient-8A-3gB4"), "verticalGradient");
        assert_eq!(strip_kotlin_mangle("radialGradient-P_Vx-Ks"), "radialGradient");
        assert_eq!(strip_kotlin_mangle("normalMethod"), "normalMethod");
    }

    #[test]
    fn indexes_real_android_jar_if_present() {
        let home = std::env::var("HOME").unwrap_or_default();
        let platforms = PathBuf::from(home).join("Library/Android/sdk/platforms");
        if let Ok(entries) = std::fs::read_dir(&platforms) {
            if let Some(jar) = entries
                .flatten()
                .map(|e| e.path().join("android.jar"))
                .find(|p| p.is_file())
            {
                let idx = BinaryIndex::build(&[(jar, None)], None, None);
                assert!(idx.classes.len() > 1000);
                let act = idx.lookup_fqn("android.app.Activity").expect("Activity");
                assert!(act.members.iter().any(|m| m.name == "onCreate"));
            }
        }
    }

    #[test]
    fn indexes_real_kotlin_stdlib_if_present() {
        let home = std::env::var("HOME").unwrap_or_default();
        let stdlib_root =
            PathBuf::from(home).join(".gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin/kotlin-stdlib");
        let Ok(vers) = std::fs::read_dir(&stdlib_root) else {
            return;
        };
        let jar = vers
            .flatten()
            .filter_map(|v| std::fs::read_dir(v.path()).ok())
            .flatten()
            .flatten()
            .filter_map(|h| std::fs::read_dir(h.path()).ok())
            .flatten()
            .flatten()
            .map(|f| f.path())
            .find(|p| {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-all.jar")
            });
        let Some(jar) = jar else {
            return;
        };
        let idx = BinaryIndex::build(&[(jar, None)], None, None);
        let chunked = idx.lookup_facade_member("kotlin.collections", "chunked");
        assert!(
            chunked
                .iter()
                .any(|(_, m)| m.receiver_type.as_deref().map_or(false, |r| r.contains("Iterable"))),
            "expected Iterable.chunked in kotlin-stdlib FileFacade"
        );
        assert!(
            chunked
                .iter()
                .any(|(_, m)| m.param_names.iter().any(|p| p == "size")),
            "expected Kotlin @Metadata parameter name `size` on Iterable.chunked"
        );
        let join = idx.lookup_facade_member("kotlin.collections", "joinToString");
        assert!(
            join.iter().any(|(_, m)| {
                m.param_names.iter().any(|p| p == "separator")
                    && m.param_defaults.iter().any(|&d| d)
            }),
            "expected Kotlin @Metadata parameter `separator` with default flag on joinToString"
        );
        let for_each = idx.lookup_facade_member("kotlin.collections", "forEach");
        assert!(
            for_each
                .iter()
                .any(|(_, m)| m.receiver_type.as_deref().map_or(false, |r| r.contains("Iterable"))),
            "expected Iterable.forEach in kotlin-stdlib FileFacade"
        );
    }
}

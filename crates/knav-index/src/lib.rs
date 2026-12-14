use anyhow::Result;
use knav_android::AndroidResourceIndex;
use knav_binary::{BinaryIndex, JarScope, JarSet};
use knav_project::{ModuleId, SourceSetKind, WorkspaceModel};
use knav_syntax::{
    DeclKind, DeclModifiers, DeclSummary, InternGuard, ParsedFileSummary, SourceLanguage, Symbol,
    TextSpan, Visibility, parse_file, release_summary_symbols, retain_summary_symbols,
};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use walkdir::WalkDir;

/// `jar_id` marker for binary classes synthesized by this crate (`BuildConfig`, ViewBinding
/// `*Binding`, Compose `Res`). Kept distinct from `knav_binary::BUILTIN_JAR_ID` (Kotlin stdlib
/// builtins) so an incremental refresh can drop exactly the synthesized surface (#285).
const SYNTHESIZED_JAR_ID: u32 = u32::MAX - 1;

thread_local! {
    /// Depth of active [`WorkspaceIndex::with_binary_scope`] guards on this thread.
    ///
    /// While a guard is active the accessors ([`WorkspaceIndex::file`],
    /// [`WorkspaceIndex::decl`], ...) must not switch the installed classpath: a scan of file F
    /// is resolved against F's module even when it inspects a declaration from module G (#533).
    static BINARY_SCOPE_PIN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Pins the installed JAR scope for the lifetime of a [`WorkspaceIndex::with_binary_scope`].
struct BinaryScopePin;

impl BinaryScopePin {
    fn enter() -> Self {
        BINARY_SCOPE_PIN.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for BinaryScopePin {
    fn drop(&mut self) {
        BINARY_SCOPE_PIN.with(|depth| depth.set(depth.get().saturating_sub(1)));
    }
}

/// RAII guard returned by [`WorkspaceIndex::binary_scope_guard`].
///
/// Holds the pin that keeps accessors from switching the scope and, when the scope actually
/// changed, the [`knav_binary::JarScopeGuard`] that restores the previous one on drop.
#[must_use = "the scope is only pinned while the guard is alive"]
pub struct BinaryScopeGuard {
    // Restore the previous scope before unpinning, so no accessor can slip in between.
    _scope: Option<knav_binary::JarScopeGuard>,
    _pin: BinaryScopePin,
}

#[cfg(test)]
std::thread_local! {
    /// Number of `update_file` calls whose table postings were reused instead of rebuilt.
    static INCREMENTAL_TABLE_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of layout files actually parsed by synthesis (cache misses, #384).
    static LAYOUT_BINDING_PARSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of refreshes that had to rebuild every binary map (#384).
    static SYNTHESIS_MAP_REBUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of Compose resource directories actually walked/read by synthesis (#462).
    static COMPOSE_RESOURCE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of Compose resource directory trees actually walked (#476).
    static COMPOSE_DIR_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of path canonicalizations performed (#476).
    static CANONICALIZE_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of navigation destination source-set rankings performed (#551 follow-up).
    /// One synthesis refresh must rank each distinct destination file once, not once per
    /// module that synthesizes SafeArgs.
    static SOURCE_SET_RANK_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// Number of per-declaration `CompletionIndex` posting updates (one remove or insert
    /// of a `DeclId`). Used to prove the batch-diff edit path touches only changed slots
    /// instead of every declaration in the file (#488).
    static COMPLETION_DECL_UPDATES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct FileId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DeclId {
    pub file: FileId,
    pub idx: u32,
}

#[derive(Debug, Clone)]
pub struct IndexedFile {
    pub id: FileId,
    pub path: PathBuf,
    pub module_id: ModuleId,
    pub source_set: SourceSetKind,
    pub is_generated: bool,
    /// True for read-only extracted library sources/stubs outside workspace source roots.
    /// External files are never indexed into workspace symbol/reference tables or renameable.
    pub is_external: bool,
    /// True once removed via `remove_file`; skipped by `rebuild_tables` and `search_symbols`.
    pub is_deleted: bool,
    pub summary: ParsedFileSummary,
}

#[derive(Debug, Clone, Deserialize)]
struct CachedFileEntry {
    path: PathBuf,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    ctime_secs: u64,
    ctime_nanos: u32,
    inode: u64,
    /// SHA-256 of the file bytes the summary was parsed from. Kept as a fallback change
    /// detector on platforms without ctime/inode; on Unix the stat stamp is authoritative.
    hash: [u8; 32],
    summary: ParsedFileSummary,
}

impl CachedFileEntry {
    fn stamp(&self) -> FileStamp {
        FileStamp {
            size: self.size,
            mtime_secs: self.mtime_secs,
            mtime_nanos: self.mtime_nanos,
            ctime_secs: self.ctime_secs,
            ctime_nanos: self.ctime_nanos,
            inode: self.inode,
        }
    }
}

/// Zero-copy borrowing serializer matching `CachedFileEntry`'s exact postcard wire layout.
#[derive(Serialize)]
struct CachedFileEntryRef<'a> {
    path: &'a Path,
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    ctime_secs: u64,
    ctime_nanos: u32,
    inode: u64,
    hash: [u8; 32],
    summary: &'a ParsedFileSummary,
}

#[derive(Serialize)]
struct WorkspaceFileCacheRef<'a> {
    format_version: u32,
    entries: Vec<CachedFileEntryRef<'a>>,
}

// v14: `CachedFileEntry` gained `mtime_nanos` and a content `hash`.
// v19: `ParsedFileSummary::jvm_name_annotations` changed from `Vec<(TextSpan, String)>`
//      to `Vec<(TextSpan, String, Option<u32>)>`; postcard is not self-describing, so the
//      version gate (plus the trailing-byte check in `load_file_cache`) is the only
//      reliable layout guard (#217).
// v21: labeled `this@Label` occurrences now span only the label (#165), and
//      `InitExprHint::LambdaParam` gained `arg_index` / `arg_name` plus the new
//      `LambdaReceiver` variant (#172, #175).
// v22: cache validation stores ctime + inode so warm startup can trust the stat stamp
//      instead of re-reading and SHA-256-hashing every source file (#142), and the
//      Android resource index is persisted alongside it.
// v23: `ParsedFileSummary::call_arg_type_hints` records argument-expression hints for
//      same-arity overload selection (#149).
// v24: literal receivers (`"x".length`, `1.toString()`) contribute a synthetic `(lit:T)`
//      root segment to qualifier chains (#115).
// v27: `ArgTypeHint::Named` records named-argument labels, and
//      `ParsedFileSummary::where_bound_spans` separates `where` bounds from supertype args
//      (#149 follow-up).
// v28: `ArgTypeHint::Chain` carries navigation/call argument chains for index-aware
//      argument-type hints (#232).
// v30: KDoc keeps paragraph/code-block structure and supports `///` line KDoc (#247).
// v31: `ArgTypeHint::Lambda` records lambda literals (and their explicit arity) so a
//      function-typed overload outranks a value overload (#254).
// v34: `ParsedFileSummary::smart_casts` also records null-check narrowing (`if (x != null)`,
//      `if (x == null) return`, `x?.let { it }`) with the non-null marker (#297).
// v35: anonymous object literals keep their own type and `if`/`when`/`try` initializers infer
//      the agreed branch type (#312, #313, #314).
// v37: Gradle `.kts` build scripts are admitted as workspace files (#135).
// v43: `ArgTypeHint::Lambda` also records whether the lambda is the call's syntactically
//      trailing lambda, so overload scoring never re-reads the caller source (#381).
// v44: `super@Label` occurrences, implicit accessor `field` bindings, typealias modifiers,
//      init-block scopes, anonymous-function receivers, member-call type arguments and
//      parenthesized type extraction (#452, #453, #454).
// v45: Java record-accessor dedupe, array/class receivers, constructor-reference anchors and
//      generic/array method references changed the Java summary contents (#468, #469).
// v53: `{ -> ... }` lambdas no longer bind implicit `it` and instead register a scope-only
//      `$lambda_receiver` marker, changing `ParsedFileSummary::locals` (#547).
const WORKSPACE_CACHE_VERSION: u32 = 53;

/// On-disk Android resource index layout. Bump whenever `ResourceEntry` /
/// `ResourceReference`, the manifest stamp layout, or the set of indexed resources changes.
/// v2: `ResourceEntry::name_span` records the declaration's `name` attribute range (#148).
/// v3: values `<fraction>` entries are indexed as `ResourceKind::Fraction` (#201), so a
///     cached index from v2 would silently lack them.
/// v4: the manifest stores a content hash for files whose stat stamp cannot be trusted
///     (coarse timestamps / no ctime), so a same-size rewrite inside one tick is detected
///     (#221).
/// v5: bare and implicit style parents are indexed (#308).
/// v6: every non-framework `<attr>` child of a `<declare-styleable>` is indexed as an
///     `R.attr` entry (#309), so a v5 cache would silently lack those entries (#379).
/// v7: `tools:` URI references are indexed (#379) and the reference set is rebuilt from the
///     merged resource table (#380), so a v6 cache would silently lack those references.
/// v8: `AndroidManifest.xml` files are indexed as first-class project inputs (not only as a
///     side effect of an adjacent `res/` directory), and the stamp manifest records them
///     explicitly, so a v7 cache can silently lack manifest-only references (#431).
/// v9: only whole-value references are indexed, values-XML `@+id/...` text declares ids, and
///     a loaded cache refreshes its workspace namespace allow-list from the current modules
///     (so an AAR-only module keeps namespace strictness). A v8 cache would silently lack the
///     new ids and keep a stale allow-list (#460).
/// v10: `AndroidResourceIndex::navigation` records `res/navigation/**` SafeArgs destinations,
///     actions and arguments, so a v9 cache would silently lack the synthesized
///     `*Directions` / `*Args` surface (#483).
/// v11: `NavigationDestination::is_dialog` was removed: SafeArgs generates the same
///     `*Args` / `*Directions` for `<dialog>` and `<fragment>` destinations, so the field was
///     serialized but never consumed (#553).
const ANDROID_RES_CACHE_VERSION: u32 = 11;

#[derive(Debug, Clone)]
pub struct IndexStats {
    pub module_count: usize,
    pub file_count: usize,
    pub decl_count: usize,
    pub occurrence_count: usize,
    pub binary_class_count: usize,
    pub android_resource_count: usize,
    pub cache_hits: usize,
    pub parsed_fresh: usize,
}

/// Fully-qualified JVM facade class name Java sees for a Kotlin file: the file-level
/// `@file:JvmName("...")` when present, otherwise `<file stem>Kt` (#163).
pub fn file_facade_fqn(f: &IndexedFile) -> Option<String> {
    summary_facade_fqn(&f.path, &f.summary)
}

fn summary_facade_fqn(path: &Path, summary: &ParsedFileSummary) -> Option<String> {
    if summary.language != SourceLanguage::Kotlin {
        return None;
    }
    let name = summary
        .jvm_name_annotations
        .iter()
        .find(|(_, _, owner)| owner.is_none())
        .map(|(_, name, _)| name.clone())
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(file_facade_class_name)
        })?;
    if summary.package.is_empty() {
        Some(name)
    } else {
        Some(format!("{}.{name}", summary.package))
    }
}

/// Kotlin's generated file-facade class name: the stem sanitized to a Java identifier
/// (invalid characters become `_`), its first character ASCII-capitalized, then `Kt`.
/// `foo.kt` -> `FooKt`, `createMapForCache.kt` -> `CreateMapForCacheKt`.
fn file_facade_class_name(stem: &str) -> String {
    let mut out = String::with_capacity(stem.len() + 2);
    for (i, ch) in stem.chars().enumerate() {
        let ch = if ch.is_ascii_alphanumeric() || ch == '_' {
            ch
        } else {
            '_'
        };
        out.push(if i == 0 { ch.to_ascii_uppercase() } else { ch });
    }
    out.push_str("Kt");
    out
}

/// The import-alias detail the lookup tables depend on: `(alias_name, target_simple)`.
///
/// Both halves matter: `alias_to_files` is keyed by the target simple name, while
/// `subtypes_by_super` is also keyed by the alias name a supertype is written with
/// (`import q.Base as B; class Impl : B` posts under both `B` and `Base`). Renaming only
/// the alias must therefore invalidate the reuse fast path (#385).
fn table_alias_targets(summary: &ParsedFileSummary) -> Vec<(&str, &str)> {
    let mut targets: Vec<(&str, &str)> = summary
        .imports
        .iter()
        .filter_map(|imp| {
            let alias = imp.alias.as_deref()?;
            Some((alias, imp.path.rsplit('.').next().unwrap_or(&imp.path)))
        })
        .collect();
    targets.sort_unstable();
    targets
}

/// Whether every per-declaration posting of `new` is identical to `old`'s at the same index.
/// Spans, docs, parameters and bodies are deliberately excluded: no lookup table stores them.
fn decl_table_shape_eq(a: &DeclSummary, b: &DeclSummary) -> bool {
    a.name == b.name
        && a.fqn == b.fqn
        && a.kind == b.kind
        && a.parent_idx == b.parent_idx
        && a.modifiers.is_extension == b.modifiers.is_extension
        && a.supertypes == b.supertypes
        && (a.kind != DeclKind::TypeAlias || a.return_type == b.return_type)
}

/// True when the declaration-derived postings of `old` and `new` are provably identical, so an
/// edit only has to refresh the file-level occurrence postings. Anything ambiguous falls back
/// to the full remove/insert path.
fn can_reuse_table_postings(old: &ParsedFileSummary, new: &ParsedFileSummary) -> bool {
    old.language == new.language
        && old.package == new.package
        && table_alias_targets(old) == table_alias_targets(new)
        && old.decls.len() == new.decls.len()
        && old
            .decls
            .iter()
            .zip(&new.decls)
            .all(|(a, b)| decl_table_shape_eq(a, b))
}

/// Distinct lowercased ASCII bytes of a declaration name.
///
/// Almost every identifier has fewer than a dozen distinct bytes, so the common case is
/// stored inline: one heap allocation per declaration slot was a measurable part of the
/// workspace index footprint (#126). Longer names fall back to a boxed slice.
#[derive(Clone)]
enum SlotChars {
    Inline { len: u8, bytes: [u8; 12] },
    Heap(Box<[u8]>),
}

impl SlotChars {
    fn new(chars: Vec<u8>) -> Self {
        if chars.len() <= 12 {
            let mut bytes = [0u8; 12];
            bytes[..chars.len()].copy_from_slice(&chars);
            Self::Inline {
                len: chars.len() as u8,
                bytes,
            }
        } else {
            Self::Heap(chars.into_boxed_slice())
        }
    }

    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Inline { len, bytes } => &bytes[..*len as usize],
            Self::Heap(chars) => chars,
        }
    }
}

/// Index backing `workspace/symbol`.
///
/// Declarations get a dense slot id and every distinct ASCII byte in their lowercased
/// name sets that slot's bit in a per-byte bitset. A fuzzy query is a subsequence match,
/// so every query byte must be present in a matching name: intersecting the query bytes'
/// bitsets yields a superset of all matches without scanning unrelated declarations.
#[derive(Default)]
struct SymbolSearchIndex {
    /// Lowercased declaration name -> declarations. The value order is not significant:
    /// prefix queries only iterate the `BTreeMap` key range and score every posting.
    by_name: std::collections::BTreeMap<Box<str>, Vec<DeclId>>,
    slots: Vec<DeclId>,
    slot_of: FxHashMap<DeclId, u32>,
    /// Distinct lowercased ASCII bytes for each slot (parallel to `slots`).
    slot_chars: Vec<SlotChars>,
    char_bits: FxHashMap<u8, Vec<u64>>,
}

impl SymbolSearchIndex {
    fn clear(&mut self) {
        self.by_name.clear();
        self.slots.clear();
        self.slot_of.clear();
        self.slot_chars.clear();
        self.char_bits.clear();
    }

    fn insert(&mut self, did: DeclId, name: &str) {
        if self.slot_of.contains_key(&did) {
            return;
        }
        self.by_name
            .entry(name.to_ascii_lowercase().into_boxed_str())
            .or_default()
            .push(did);
        let slot = self.slots.len() as u32;
        let mut chars: Vec<u8> = name
            .bytes()
            .map(|b| b.to_ascii_lowercase())
            .filter(|b| b.is_ascii())
            .collect();
        chars.sort_unstable();
        chars.dedup();
        let word = slot as usize / 64;
        let bit = 1u64 << (slot % 64);
        for &b in &chars {
            let bits = self.char_bits.entry(b).or_default();
            if bits.len() <= word {
                bits.resize(word + 1, 0);
            }
            bits[word] |= bit;
        }
        self.slots.push(did);
        self.slot_chars.push(SlotChars::new(chars));
        self.slot_of.insert(did, slot);
    }

    fn remove(&mut self, did: DeclId) {
        let Some(slot) = self.slot_of.remove(&did) else {
            return;
        };
        let slot = slot as usize;
        let last = self.slots.len() - 1;
        self.slots.swap_remove(slot);
        let removed_chars = self.slot_chars.swap_remove(slot);
        let word = slot / 64;
        let bit = 1u64 << (slot % 64);
        for &b in removed_chars.as_slice() {
            if let Some(bits) = self.char_bits.get_mut(&b) {
                bits[word] &= !bit;
            }
        }
        if slot != last {
            let moved = self.slots[slot];
            self.slot_of.insert(moved, slot as u32);
            let moved_word = last / 64;
            let moved_bit = 1u64 << (last % 64);
            for &b in self.slot_chars[slot].as_slice() {
                if let Some(bits) = self.char_bits.get_mut(&b) {
                    bits[moved_word] &= !moved_bit;
                    bits[word] |= bit;
                }
            }
        }
    }

    fn remove_name(&mut self, did: DeclId, name: &str) {
        let key = name.to_ascii_lowercase();
        if let Some(v) = self.by_name.get_mut(key.as_str()) {
            v.retain(|d| *d != did);
            if v.is_empty() {
                self.by_name.remove(key.as_str());
            }
        }
    }

    /// Returns the intersected candidate bitset for every distinct ASCII byte in `query`,
    /// or `None` when the query has no ASCII bytes to prune on (caller scans everything).
    /// An empty returned bitset means no declaration can match.
    fn candidates(&self, query: &[u8]) -> Option<Vec<u64>> {
        let mut distinct: Vec<u8> = query
            .iter()
            .copied()
            .map(|b| b.to_ascii_lowercase())
            .filter(|b| b.is_ascii())
            .collect();
        distinct.sort_unstable();
        distinct.dedup();
        let Some(first) = distinct.first() else {
            return None;
        };
        let Some(mut acc) = self.char_bits.get(first).cloned() else {
            return Some(Vec::new());
        };
        for b in &distinct[1..] {
            let Some(bits) = self.char_bits.get(b) else {
                return Some(Vec::new());
            };
            for (i, w) in acc.iter_mut().enumerate() {
                *w &= bits.get(i).copied().unwrap_or(0);
            }
        }
        Some(acc)
    }
}

/// One layout's parsed ViewBinding shape, keyed by canonical path (#384).
struct CachedLayoutBinding {
    key: LayoutSourceKey,
    info: knav_android::LayoutBindingInfo,
}

/// What a cached layout shape is valid for: the on-disk stat stamp, the content hash when
/// that stamp cannot prove the file unchanged, or the hash of the unsaved buffer text when an
/// overlay is authoritative (#344, #477).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayoutSourceKey {
    Disk(FileStamp),
    DiskHash([u8; 32]),
    Overlay([u8; 32]),
}

/// Key for one layout input. A stamp is only trusted when it carries ctime + inode and
/// sub-second timestamps; otherwise the content hash decides, exactly like the workspace and
/// Android resource caches (#221, #477).
fn layout_source_key(
    overlay: Option<&str>,
    stamp: Option<FileStamp>,
    hash: impl FnOnce() -> Option<[u8; 32]>,
) -> Option<LayoutSourceKey> {
    match overlay {
        Some(text) => Some(LayoutSourceKey::Overlay(hash_bytes(text.as_bytes()))),
        None => match stamp {
            Some(stamp) if stamp.is_trusted() => Some(LayoutSourceKey::Disk(stamp)),
            Some(_) => hash().map(LayoutSourceKey::DiskHash),
            None => None,
        },
    }
}

/// Key for one Compose resource file, with the same trusted-stamp/content-hash contract.
fn compose_file_key(
    overlay: Option<&str>,
    stamp: Option<FileStamp>,
    hash: impl FnOnce() -> Option<[u8; 32]>,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match overlay {
        Some(text) => {
            1u8.hash(&mut hasher);
            hash_bytes(text.as_bytes()).hash(&mut hasher);
        }
        None => match stamp {
            Some(stamp) if stamp.is_trusted() => {
                2u8.hash(&mut hasher);
                stamp.hash(&mut hasher);
            }
            Some(_) => match hash() {
                Some(hash) => {
                    3u8.hash(&mut hasher);
                    hash.hash(&mut hasher);
                }
                None => 0u8.hash(&mut hasher),
            },
            None => 0u8.hash(&mut hasher),
        },
    }
    hasher.finish()
}

/// The classes one module synthesized last time, reused while its inputs are unchanged.
struct CachedModuleSynthesis {
    input_signature: u64,
    classes: Vec<knav_binary::BinaryClass>,
}

/// One module's scanned Compose resources, keyed by the dirs + per-file stat/overlay stamp.
struct CachedComposeScan {
    input_signature: u64,
    entries: Vec<knav_android::ComposeResourceEntry>,
}

/// One walked Compose resource tree: every directory stamp observed by the walk plus the
/// file list. Any directory change (a new/removed file or subdirectory) invalidates it,
/// so the walk is skipped only when the tree shape is provably unchanged (#476).
struct CachedComposeListing {
    dirs: Vec<(PathBuf, FileStamp)>,
    files: Vec<PathBuf>,
}

impl CachedComposeListing {
    fn is_current(&self) -> bool {
        self.is_current_with(file_stamp)
    }

    /// A directory stamp only proves the tree unchanged while it is trusted: on a
    /// coarse-timestamp filesystem a file added inside one tick leaves every stamp field
    /// identical, so the walk must be repeated instead of serving the stale file list (#552).
    fn is_current_with(&self, mut stamp_of: impl FnMut(&Path) -> Option<FileStamp>) -> bool {
        !self.dirs.is_empty()
            && self
                .dirs
                .iter()
                .all(|(path, stamp)| stamp.is_trusted() && stamp_of(path).as_ref() == Some(stamp))
    }
}

/// In-memory synthesis state carried across Android/Compose refreshes (#384).
#[derive(Default)]
struct SynthesisCache {
    layouts: FxHashMap<PathBuf, CachedLayoutBinding>,
    modules: FxHashMap<ModuleId, CachedModuleSynthesis>,
    compose: FxHashMap<ModuleId, CachedComposeScan>,
    /// Canonical Compose resource dir -> the last walk of that tree (#476).
    compose_listings: FxHashMap<PathBuf, CachedComposeListing>,
    /// Signature of the last synthesized class set; binary maps are only rebuilt on change.
    classes_signature: Option<u64>,
}

pub struct WorkspaceIndex {
    pub project: WorkspaceModel,
    pub android_res: AndroidResourceIndex,
    pub binary: BinaryIndex,
    pub cache_dir: PathBuf,

    /// Per-module binary classpath (`ModuleId` -> `JarId` set). Empty sets mean "unknown":
    /// binary lookups then keep the historical global behavior (#490).
    ///
    /// Mutate only through [`Self::set_jar_classpath`] so the fast-path generation below
    /// stays in sync.
    module_jars: Vec<Arc<JarSet>>,
    /// JARs that only build-logic / buildSrc modules can see. A regular module never
    /// resolves a class from one, even when its own static classpath is incomplete.
    build_script_jars: Arc<JarSet>,
    /// Monotonic generation of [`Self::module_jars`] / [`Self::build_script_jars`].
    ///
    /// [`Self::enter_binary_scope`] folds it into the thread-local fast-path key. Without it
    /// the key only holds `Arc` addresses: after a rebuild frees the old sets the allocator
    /// may hand the same address to the new ones (ABA), and a stale scope would compare
    /// equal and silently keep deciding binary lookups (#534).
    jar_scope_generation: u64,

    pub files: Vec<IndexedFile>,
    pub path_to_file: FxHashMap<PathBuf, FileId>,

    // Fast semantic lookup maps (workspace files only; never polluted by external library sources!)
    pub fqn_to_decls: FxHashMap<String, Vec<DeclId>>,
    pub name_to_decls: FxHashMap<String, Vec<DeclId>>,
    pub pkg_to_decls: FxHashMap<(String, String), Vec<DeclId>>,
    pub extension_by_name: FxHashMap<String, Vec<DeclId>>,
    pub members_by_parent: FxHashMap<DeclId, Vec<DeclId>>,
    /// Supertype simple name -> direct subtypes (verified semantically against resolved DeclId by callers)
    pub subtypes_by_super: FxHashMap<String, Vec<DeclId>>,
    /// Inverted index: identifier name -> files containing that identifier (O(1) insert/remove)
    pub ident_to_files: FxHashMap<Symbol, FxHashSet<FileId>>,
    /// Import target simple name -> files that import it under an alias (deduplicated)
    pub alias_to_files: FxHashMap<String, FxHashSet<FileId>>,
    /// Fully-qualified JVM facade class name (`pkg.FooKt`, or `pkg.Utils` for
    /// `@file:JvmName("Utils")`) -> Kotlin files generating it. Java sees top-level Kotlin
    /// declarations through these synthetic classes (#163).
    pub facade_to_files: FxHashMap<String, Vec<FileId>>,
    /// Latest buffer text for open/edited documents. Resolvers must read source through
    /// [`WorkspaceIndex::file_text`] so an unsaved edit is never mistaken for on-disk text.
    pub text_overlays: FxHashMap<FileId, String>,
    /// Latest buffer text for open non-source documents (Android XML resources, manifest).
    /// Keyed by canonical path because these files are not part of the Kotlin/Java file index.
    pub path_text_overlays: FxHashMap<PathBuf, String>,
    symbol_index: SymbolSearchIndex,
    /// Sorted/auxiliary indexes used by completion to avoid linear scans over the maps above.
    pub completion_index: CompletionIndex,

    /// Per-layout / per-module synthesis cache so an XML keystroke only re-parses what changed.
    synthesis: SynthesisCache,

    /// The `BuildOptions` the index was built with, so a live workspace-model reload can
    /// rediscover the project the same way startup did and keep the same binary policy.
    index_binaries: bool,
    use_disk_cache: bool,
    static_project_only: bool,

    pub last_stats: IndexStats,
}

/// Insert `item` into an already-sorted posting list, preserving order and uniqueness.
fn push_sorted<T: Ord>(v: &mut Vec<T>, item: T) {
    if let Err(pos) = v.binary_search(&item) {
        v.insert(pos, item);
    }
}

/// Remove `item` from an already-sorted posting list, preserving order.
fn remove_sorted<T: Ord>(v: &mut Vec<T>, item: T) {
    if let Ok(pos) = v.binary_search(&item) {
        v.remove(pos);
    }
}

/// Whether two declarations contribute identical postings to [`CompletionIndex`].
/// Only the fields `insert_decl`/`remove_decl` read are compared; spans, docs, params
/// and bodies never reach this index, so a body or signature edit is a no-op here.
fn completion_shape_eq(a: &DeclSummary, b: &DeclSummary) -> bool {
    a.name == b.name
        && a.fqn == b.fqn
        && a.kind == b.kind
        && a.parent_idx == b.parent_idx
        && a.modifiers.is_extension == b.modifiers.is_extension
        && a.receiver_type == b.receiver_type
        && a.type_params == b.type_params
}

/// Receiver buckets for one workspace extension declaration.
///
/// Every identifier segment of the receiver type is a key (lowercased, the same
/// normalization the other completion postings use), so an extension on
/// `RowScope`, `Foo.Companion` or `com.example.Bar` is reachable from each simple
/// receiver name that `collect_receiver_simple_names` can produce for an actual
/// receiver. The second element marks receivers that can match any type (`T`,
/// `Any`, function types): those cannot be bucketed by name and live in the
/// always-queried generic list instead.
fn extension_receiver_keys(decl: &DeclSummary) -> (Vec<Box<str>>, bool) {
    let Some(raw) = decl.receiver_type.as_deref() else {
        return (Vec::new(), true);
    };
    // Function types are normalized to `FunctionN` by the resolver, so the raw
    // spelling is not a usable bucket key.
    if raw.contains("->") {
        return (Vec::new(), true);
    }
    let simple = raw
        .trim_end_matches(|c: char| matches!(c, '?' | '[' | ']' | '.'))
        .split('<')
        .next()
        .unwrap_or(raw)
        .rsplit('.')
        .next()
        .unwrap_or(raw)
        .trim_end_matches("...");
    let is_wildcard = simple == "Any"
        || (simple.len() == 1 && simple.chars().all(|c| c.is_ascii_uppercase()))
        || decl.type_params.iter().any(|tp| tp == simple);
    if is_wildcard {
        return (Vec::new(), true);
    }
    let mut keys: Vec<Box<str>> = Vec::new();
    for seg in raw.split(|c: char| !c.is_alphanumeric() && c != '_') {
        if seg.is_empty() {
            continue;
        }
        let key = seg.to_lowercase();
        if !keys.iter().any(|k| k.as_ref() == key.as_str()) {
            keys.push(key.into_boxed_str());
        }
    }
    // A receiver with no identifier segment cannot be reached by name.
    let generic = keys.is_empty();
    (keys, generic)
}

/// Completion-oriented secondary indexes over workspace declarations.
///
/// `names` is sorted by lowercased simple name so callers can do an O(log N + K)
/// prefix range lookup instead of walking every declaration. `name_bigrams`
/// holds sorted posting lists for the adjacent byte pairs of each lowercased
/// name so substring/camel-word candidates can be intersected without a full
/// scan. The remaining maps mirror `pkg_to_decls`, `extension_by_name`, and
/// `fqn_to_decls` with keys ordered for range queries.
#[derive(Default)]
pub struct CompletionIndex {
    pub names: BTreeMap<Box<str>, Vec<DeclId>>,
    pub name_bigrams: FxHashMap<[u8; 2], Vec<DeclId>>,
    pub name_chars: FxHashMap<u8, Vec<DeclId>>,
    pub pkg_names: FxHashMap<Box<str>, BTreeMap<Box<str>, Vec<DeclId>>>,
    pub extensions: BTreeMap<Box<str>, Vec<DeclId>>,
    /// Lowercased simple receiver name -> extension declarations whose receiver
    /// mentions that name (see [`extension_receiver_keys`]).
    pub extensions_by_receiver: BTreeMap<Box<str>, Vec<DeclId>>,
    /// Extensions whose receiver is generic (`T`, `Any`) or a function type: they
    /// may apply to any receiver and are queried on every empty-prefix completion.
    pub generic_extensions: Vec<DeclId>,
    pub fqns: BTreeMap<Box<str>, Vec<DeclId>>,
    pub annotations: Vec<DeclId>,
    pub types: Vec<DeclId>,
}

impl CompletionIndex {
    fn unique_bigrams(lower: &str) -> FxHashSet<[u8; 2]> {
        let bytes = lower.as_bytes();
        if bytes.len() < 2 {
            return FxHashSet::default();
        }
        bytes.windows(2).map(|w| [w[0], w[1]]).collect()
    }

    fn unique_chars(lower: &str) -> FxHashSet<u8> {
        lower.as_bytes().iter().copied().collect()
    }

    fn add_name(&mut self, name: &str, did: DeclId) {
        let lower = name.to_lowercase();
        // Every posting removed via binary search must stay sorted on insert.
        push_sorted(self.names.entry(lower.as_str().into()).or_default(), did);
        for bg in Self::unique_bigrams(&lower) {
            push_sorted(self.name_bigrams.entry(bg).or_default(), did);
        }
        for ch in Self::unique_chars(&lower) {
            push_sorted(self.name_chars.entry(ch).or_default(), did);
        }
    }

    fn remove_name(&mut self, name: &str, did: DeclId) {
        let lower = name.to_lowercase();
        // Postings are kept sorted, so locate then remove instead of scanning the whole
        // (possibly six-figure) posting on every edit.
        if let Some(v) = self.names.get_mut(lower.as_str()) {
            remove_sorted(v, did);
            if v.is_empty() {
                self.names.remove(lower.as_str());
            }
        }
        for bg in Self::unique_bigrams(&lower) {
            if let Some(v) = self.name_bigrams.get_mut(&bg) {
                remove_sorted(v, did);
                if v.is_empty() {
                    self.name_bigrams.remove(&bg);
                }
            }
        }
        for ch in Self::unique_chars(&lower) {
            if let Some(v) = self.name_chars.get_mut(&ch) {
                remove_sorted(v, did);
                if v.is_empty() {
                    self.name_chars.remove(&ch);
                }
            }
        }
    }

    /// Rebuild all auxiliary indexes from the canonical lookup maps.
    pub fn rebuild_from(
        &mut self,
        name_to_decls: &FxHashMap<String, Vec<DeclId>>,
        pkg_to_decls: &FxHashMap<(String, String), Vec<DeclId>>,
        extension_by_name: &FxHashMap<String, Vec<DeclId>>,
        fqn_to_decls: &FxHashMap<String, Vec<DeclId>>,
        files: &[IndexedFile],
    ) {
        self.names.clear();
        self.name_bigrams.clear();
        self.name_chars.clear();
        self.pkg_names.clear();
        self.extensions.clear();
        self.extensions_by_receiver.clear();
        self.generic_extensions.clear();
        self.fqns.clear();
        self.annotations.clear();
        self.types.clear();

        // Names, bigrams and chars are independent posting lists: build partial maps in
        // parallel chunks, merge, then sort/dedup the merged postings in parallel. The final
        // contents are identical to a sequential append-then-sort because the merge order
        // does not survive sorting.
        let entries: Vec<(&String, &Vec<DeclId>)> = name_to_decls.iter().collect();
        let threads = rayon::current_num_threads().max(1);
        let chunk = entries.len().div_ceil(threads).max(64);
        type NamePartials = (
            FxHashMap<Box<str>, Vec<DeclId>>,
            FxHashMap<[u8; 2], Vec<DeclId>>,
            FxHashMap<u8, Vec<DeclId>>,
        );
        let partials: Vec<NamePartials> = entries
            .par_chunks(chunk)
            .map(|chunk| {
                let mut names: FxHashMap<Box<str>, Vec<DeclId>> = FxHashMap::default();
                let mut bigrams: FxHashMap<[u8; 2], Vec<DeclId>> = FxHashMap::default();
                let mut chars: FxHashMap<u8, Vec<DeclId>> = FxHashMap::default();
                for (name, decls) in chunk {
                    let lower = name.to_lowercase();
                    names
                        .entry(lower.as_str().into())
                        .or_default()
                        .extend_from_slice(decls);
                    for bg in Self::unique_bigrams(&lower) {
                        bigrams.entry(bg).or_default().extend_from_slice(decls);
                    }
                    for ch in Self::unique_chars(&lower) {
                        chars.entry(ch).or_default().extend_from_slice(decls);
                    }
                }
                (names, bigrams, chars)
            })
            .collect();
        for (names, bigrams, chars) in partials {
            for (name, decls) in names {
                self.names.entry(name).or_default().extend(decls);
            }
            for (bg, decls) in bigrams {
                self.name_bigrams.entry(bg).or_default().extend(decls);
            }
            for (ch, decls) in chars {
                self.name_chars.entry(ch).or_default().extend(decls);
            }
        }
        for ((pkg, name), decls) in pkg_to_decls {
            self.pkg_names
                .entry(pkg.as_str().into())
                .or_default()
                .entry(name.to_lowercase().into_boxed_str())
                .or_default()
                .extend_from_slice(decls);
        }
        for (name, decls) in extension_by_name {
            self.extensions
                .entry(name.to_lowercase().into_boxed_str())
                .or_default()
                .extend_from_slice(decls);
        }
        // Sort every posting list in parallel: the biggest bigram/char postings hold most
        // of a large workspace's declarations.
        fn sort_posting(posting: &mut Vec<DeclId>) {
            posting.sort_unstable();
            posting.dedup();
        }
        self.name_bigrams
            .values_mut()
            .par_bridge()
            .for_each(sort_posting);
        self.name_chars
            .values_mut()
            .par_bridge()
            .for_each(sort_posting);
        // `remove_name` binary-searches the plain-name postings too, so they must obey the
        // same sorted+deduplicated invariant after a bulk rebuild (the partial maps append
        // in hash-map iteration order, which is not sorted by DeclId).
        self.names.values_mut().par_bridge().for_each(sort_posting);
        // These postings are read through `.first()` / BTreeMap ranges, so they must be
        // sorted+deduplicated exactly like the name postings after every rebuild (#409).
        self.pkg_names.values_mut().par_bridge().for_each(|inner| {
            inner.values_mut().for_each(sort_posting);
        });
        self.extensions
            .values_mut()
            .par_bridge()
            .for_each(sort_posting);
        self.extensions_by_receiver
            .values_mut()
            .par_bridge()
            .for_each(sort_posting);
        let mut fqn_entries: Vec<(Box<str>, Vec<DeclId>)> = fqn_to_decls
            .par_iter()
            .map(|(fqn, decls)| (fqn.as_str().into(), decls.clone()))
            .collect();
        fqn_entries
            .par_iter_mut()
            .for_each(|(_, decls)| sort_posting(decls));
        fqn_entries.par_sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.fqns = fqn_entries.into_iter().collect();

        // Annotation/type lists live here too, so a caller that rebuilds this index can never
        // leave them empty (they used to be filled by a second loop in `rebuild_tables`).
        for f in files {
            if f.is_deleted || f.is_external {
                continue;
            }
            for (idx, decl) in f.summary.decls.iter().enumerate() {
                let did = DeclId {
                    file: f.id,
                    idx: idx as u32,
                };
                if decl.kind == DeclKind::AnnotationClass {
                    push_sorted(&mut self.annotations, did);
                }
                if decl.kind.is_type() {
                    push_sorted(&mut self.types, did);
                }
                if decl.modifiers.is_extension {
                    let (keys, generic) = extension_receiver_keys(decl);
                    if generic {
                        push_sorted(&mut self.generic_extensions, did);
                    }
                    for key in keys {
                        push_sorted(self.extensions_by_receiver.entry(key).or_default(), did);
                    }
                }
            }
        }
        self.generic_extensions.sort_unstable();
        self.generic_extensions.dedup();
    }

    /// Incrementally add one declaration after a file edit.
    pub fn insert_decl(&mut self, pkg: &str, decl: &DeclSummary, did: DeclId) {
        #[cfg(test)]
        COMPLETION_DECL_UPDATES.with(|count| count.set(count.get() + 1));
        self.add_name(&decl.name, did);
        if decl.parent_idx.is_none() {
            push_sorted(
                self.pkg_names
                    .entry(pkg.into())
                    .or_default()
                    .entry(decl.name.to_lowercase().into_boxed_str())
                    .or_default(),
                did,
            );
        }
        if decl.modifiers.is_extension {
            push_sorted(
                self.extensions
                    .entry(decl.name.to_lowercase().into_boxed_str())
                    .or_default(),
                did,
            );
            let (keys, generic) = extension_receiver_keys(decl);
            if generic {
                push_sorted(&mut self.generic_extensions, did);
            }
            for key in keys {
                push_sorted(self.extensions_by_receiver.entry(key).or_default(), did);
            }
        }
        push_sorted(
            self.fqns.entry(decl.fqn.as_str().into()).or_default(),
            did,
        );
        // Consumers stable-sort then truncate these lists, so insertion order must not
        // depend on edit history: keep them sorted exactly like a bulk rebuild (#385).
        if decl.kind == DeclKind::AnnotationClass {
            push_sorted(&mut self.annotations, did);
        }
        if decl.kind.is_type() {
            push_sorted(&mut self.types, did);
        }
    }

    /// Incrementally remove one declaration before a file edit/delete.
    pub fn remove_decl(&mut self, pkg: &str, decl: &DeclSummary, did: DeclId) {
        #[cfg(test)]
        COMPLETION_DECL_UPDATES.with(|count| count.set(count.get() + 1));
        self.remove_name(&decl.name, did);
        if decl.parent_idx.is_none() {
            let lower = decl.name.to_lowercase();
            if let Some(inner) = self.pkg_names.get_mut(pkg) {
                if let Some(v) = inner.get_mut(lower.as_str()) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        inner.remove(lower.as_str());
                    }
                }
                if inner.is_empty() {
                    self.pkg_names.remove(pkg);
                }
            }
        }
        if decl.modifiers.is_extension {
            let lower = decl.name.to_lowercase();
            if let Some(v) = self.extensions.get_mut(lower.as_str()) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.extensions.remove(lower.as_str());
                }
            }
            let (keys, generic) = extension_receiver_keys(decl);
            if generic {
                remove_sorted(&mut self.generic_extensions, did);
            }
            for key in keys {
                if let Some(v) = self.extensions_by_receiver.get_mut(key.as_ref()) {
                    remove_sorted(v, did);
                    if v.is_empty() {
                        self.extensions_by_receiver.remove(key.as_ref());
                    }
                }
            }
        }
        if let Some(v) = self.fqns.get_mut(decl.fqn.as_str()) {
            v.retain(|d| *d != did);
            if v.is_empty() {
                self.fqns.remove(decl.fqn.as_str());
            }
        }
        if decl.kind == DeclKind::AnnotationClass {
            remove_sorted(&mut self.annotations, did);
        }
        if decl.kind.is_type() {
            remove_sorted(&mut self.types, did);
        }
    }

    /// Index every declaration of a file (new file, or one that was previously external).
    pub fn insert_file_decls(&mut self, fid: FileId, pkg: &str, decls: &[DeclSummary]) {
        for (idx, decl) in decls.iter().enumerate() {
            self.insert_decl(
                pkg,
                decl,
                DeclId {
                    file: fid,
                    idx: idx as u32,
                },
            );
        }
    }

    /// Unindex every declaration of a file (delete, or transition to external).
    pub fn remove_file_decls(&mut self, fid: FileId, pkg: &str, decls: &[DeclSummary]) {
        for (idx, decl) in decls.iter().enumerate() {
            self.remove_decl(
                pkg,
                decl,
                DeclId {
                    file: fid,
                    idx: idx as u32,
                },
            );
        }
    }

    /// Batch-diff one file's declarations after an edit.
    ///
    /// Design choice for #488 Part B: diff the old and new declaration lists by `DeclId`
    /// slot rather than adding a dirty-file overlay. Lookups stay single-source (there is
    /// no overlay to filter on every query and no staleness window before compaction), and
    /// only the slots whose completion-relevant shape actually changed are removed and
    /// reinserted. Editing one declaration in a 60-declaration file therefore performs one
    /// remove + one insert instead of 60 of each, and a body/signature-only edit performs
    /// none at all.
    pub fn replace_file_decls(
        &mut self,
        fid: FileId,
        old_pkg: &str,
        old_decls: &[DeclSummary],
        new_pkg: &str,
        new_decls: &[DeclSummary],
    ) {
        // A package move changes the `pkg_names` key of every declaration, so slot diffing
        // would still touch all of them; take the straightforward full replace instead.
        if old_pkg != new_pkg {
            self.remove_file_decls(fid, old_pkg, old_decls);
            self.insert_file_decls(fid, new_pkg, new_decls);
            return;
        }
        let common = old_decls.len().min(new_decls.len());
        for idx in 0..common {
            if completion_shape_eq(&old_decls[idx], &new_decls[idx]) {
                continue;
            }
            let did = DeclId {
                file: fid,
                idx: idx as u32,
            };
            self.remove_decl(old_pkg, &old_decls[idx], did);
            self.insert_decl(new_pkg, &new_decls[idx], did);
        }
        for idx in common..old_decls.len() {
            self.remove_decl(
                old_pkg,
                &old_decls[idx],
                DeclId {
                    file: fid,
                    idx: idx as u32,
                },
            );
        }
        for idx in common..new_decls.len() {
            self.insert_decl(
                new_pkg,
                &new_decls[idx],
                DeclId {
                    file: fid,
                    idx: idx as u32,
                },
            );
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct BuildOptions {
    pub use_disk_cache: bool,
    pub index_binaries: bool,
    pub static_project_only: bool,
}

impl Default for BuildOptions {
    fn default() -> Self {
        Self {
            use_disk_cache: true,
            index_binaries: true,
            static_project_only: false,
        }
    }
}

/// Work performed by an incremental [`WorkspaceIndex::reload_project_model`].
///
/// A reload never re-parses a file that is still part of the project unchanged: the
/// counters make that property observable in tests (and in diagnostics).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReloadStats {
    /// Newly discovered source/build-script files that were parsed and indexed.
    pub added_files: usize,
    /// Files that left the project (removed modules, deleted sources) and were dropped.
    pub removed_files: usize,
    /// Files that were re-parsed. Only new files count: retained files keep their summaries.
    pub reparsed_files: usize,
    /// Retained files whose module/source-set classification changed (no re-parse).
    pub remapped_files: usize,
    /// Regenerated virtual files (`libs.*` catalog + Gradle DSL accessors).
    pub virtual_files: usize,
    /// Whether the binary index had to be rebuilt because the JAR set changed.
    pub binary_rebuilt: bool,
    /// Android resource files indexed for newly added/changed resource roots.
    pub android_resource_files_added: usize,
    /// Android resource files dropped with removed/changed resource roots.
    pub android_resource_files_removed: usize,
}

/// Parse or reuse one layout's ViewBinding shape (#384).
///
/// `canon` is the layout's canonical path (the caller canonicalizes once per refresh, #476).
/// The cache key is that path plus either the on-disk stat stamp or the hash of the
/// unsaved buffer text, so an unrelated XML keystroke never re-parses every layout and an
/// overlay edit still wins over stale disk text (#344).
fn cached_layout_binding(
    cache: &mut FxHashMap<PathBuf, CachedLayoutBinding>,
    canon: &Path,
    overlay: Option<&str>,
) -> knav_android::LayoutBindingInfo {
    let key = layout_source_key(overlay, file_stamp(canon), || hash_file(canon));
    if let Some(key) = key {
        if let Some(cached) = cache.get(canon) {
            if cached.key == key {
                return cached.info.clone();
            }
        }
    }
    #[cfg(test)]
    LAYOUT_BINDING_PARSES.with(|count| count.set(count.get() + 1));
    let info = match overlay {
        Some(text) => knav_android::parse_layout_binding_text(text).unwrap_or_default(),
        None => knav_android::parse_layout_binding(canon).unwrap_or_default(),
    };
    if let Some(key) = key {
        cache.insert(
            canon.to_path_buf(),
            CachedLayoutBinding {
                key,
                info: info.clone(),
            },
        );
    }
    info
}

/// Hash every layout-binding field that can change the synthesized binding surface.
fn hash_layout_binding(info: &knav_android::LayoutBindingInfo, h: &mut impl Hasher) {
    info.root_type.hash(h);
    info.ignored.hash(h);
    info.fields.len().hash(h);
    for field in &info.fields {
        field.id.hash(h);
        field.view_type.hash(h);
    }
    info.variables.len().hash(h);
    for variable in &info.variables {
        variable.name.hash(h);
        variable.ty.hash(h);
    }
}

/// Hash every `BinaryClass` field `BinaryIndex::rebuild_maps` derives a map from, so an
/// unchanged signature proves the existing maps still describe the class set (#384).
fn hash_binary_class(class: &knav_binary::BinaryClass, h: &mut impl Hasher) {
    class.fqn.hash(h);
    class.simple_name.hash(h);
    class.package.hash(h);
    (class.kind as u8).hash(h);
    class.super_fqn.hash(h);
    class.interfaces.hash(h);
    class.members.len().hash(h);
    for member in &class.members {
        member.name.hash(h);
        member.return_type.hash(h);
        member.receiver_type.hash(h);
        match &member.params {
            Some(params) => {
                true.hash(h);
                params.types.hash(h);
                params.names.hash(h);
            }
            None => false.hash(h),
        }
        member.param_defaults_mask.hash(h);
        member.vararg_mask.hash(h);
        member.type_params.hash(h);
        member.flags.hash(h);
    }
    class.ctor_params.len().hash(h);
    for params in &class.ctor_params {
        for param in params {
            param.name.hash(h);
            param.ty.hash(h);
            param.has_default.hash(h);
            param.is_vararg.hash(h);
        }
    }
    class.type_params.hash(h);
    class.typealiases.len().hash(h);
    for alias in &class.typealiases {
        alias.name.hash(h);
        alias.target.hash(h);
        alias.type_params.hash(h);
    }
    class.value_class_underlying.as_deref().hash(h);
}

/// Cheap identity of a module's Compose resource inputs: the dirs plus every file's stat
/// stamp (or unsaved-overlay hash). Walking/stamping is far cheaper than reading and parsing
/// every values XML on each resource keystroke (#462).
///
/// The directory walk itself is cached per canonical root dir and only repeated when one of
/// the directories observed by the last walk changed (#476).
fn compose_resources_key(
    listings: &mut FxHashMap<PathBuf, CachedComposeListing>,
    dirs: &[PathBuf],
    overlays: &FxHashMap<PathBuf, String>,
) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    dirs.hash(&mut hasher);
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        // Canonicalize the root once: every walked child inherits the canonical prefix, so
        // the per-file overlay lookups no longer pay a realpath call each (#476).
        let canon = canonicalize_best_effort(dir);
        let current = listings.get(&canon).is_some_and(|c| c.is_current());
        if !current {
            #[cfg(test)]
            COMPOSE_DIR_WALKS.with(|count| count.set(count.get() + 1));
            let mut listing = CachedComposeListing {
                dirs: Vec::new(),
                files: Vec::new(),
            };
            for entry in WalkDir::new(&canon)
                .follow_links(true)
                .max_depth(8)
                .into_iter()
                .flatten()
            {
                if entry.file_type().is_dir() {
                    if let Some(stamp) = file_stamp(entry.path()) {
                        listing.dirs.push((entry.path().to_path_buf(), stamp));
                    }
                } else if entry.file_type().is_file() {
                    listing.files.push(entry.path().to_path_buf());
                }
            }
            listings.insert(canon.clone(), listing);
        }
        if let Some(listing) = listings.get(&canon) {
            files.extend(listing.files.iter().cloned());
        }
    }
    files.sort();
    files.dedup();
    for path in files {
        path.hash(&mut hasher);
        compose_file_key(
            overlays.get(&path).map(String::as_str),
            file_stamp(&path),
            || hash_file(&path),
        )
        .hash(&mut hasher);
    }
    hasher.finish()
}

/// Reuse a module's synthesized classes when its inputs are unchanged, otherwise cache the
/// freshly built ones. Returns whether the cached output was reused (#384).
fn reuse_or_store_module(
    synthesis: &mut SynthesisCache,
    binary: &mut BinaryIndex,
    module_id: ModuleId,
    input_signature: u64,
    classes: Vec<knav_binary::BinaryClass>,
) -> bool {
    if let Some(cached) = synthesis.modules.get(&module_id) {
        if cached.input_signature == input_signature {
            binary.classes.extend(cached.classes.iter().cloned());
            return true;
        }
    }
    synthesis.modules.insert(
        module_id,
        CachedModuleSynthesis {
            input_signature,
            classes: classes.clone(),
        },
    );
    binary.classes.extend(classes);
    false
}

/// Map the project model's per-module libraries onto `BinaryIndex` `JarId`s (#490).
///
/// Returns `(module_jars, build_script_jars)`. `module_jars[m]` is the union of the JARs of
/// every module on `m`'s compile classpath; `build_script_jars` holds JARs that only
/// build-logic / buildSrc / root build-script modules can see.
fn build_module_jar_sets(
    project: &WorkspaceModel,
    binary: &BinaryIndex,
) -> (Vec<Arc<JarSet>>, Arc<JarSet>) {
    let mut path_to_jar: FxHashMap<PathBuf, u32> = FxHashMap::default();
    for (jid, (path, _)) in binary.jars.iter().enumerate() {
        path_to_jar.insert(canonicalize_best_effort(path), jid as u32);
    }

    let n = project.modules.len();
    // Bazel (and any non-Gradle workspace) keeps the historical global lookup: its module
    // libraries are not a Gradle classpath and must not start filtering binary symbols.
    let gradle_like = project.tier == knav_project::ModelTier::GradleJson
        || project.root.join("settings.gradle.kts").is_file()
        || project.root.join("settings.gradle").is_file();
    if !gradle_like {
        return (
            vec![Arc::new(JarSet::default()); n],
            Arc::new(JarSet::default()),
        );
    }

    let mut own: Vec<JarSet> = vec![JarSet::default(); n];
    for module in &project.modules {
        let Some(slot) = own.get_mut(module.id.0 as usize) else {
            continue;
        };
        for library in &module.libraries {
            if let Some(&jid) = path_to_jar.get(&canonicalize_best_effort(&library.jar_path)) {
                slot.insert(jid);
            }
        }
    }

    let root_module = project
        .modules
        .iter()
        .find(|module| module.gradle_path == ":")
        .map(|module| module.id);
    let mut build_logic: FxHashSet<ModuleId> = FxHashSet::default();
    for module in &project.modules {
        if knav_project::gradle_static::module_is_build_logic(module)
            || Some(module.id) == root_module
        {
            build_logic.insert(module.id);
        }
    }

    // JARs owned only by build-logic modules are invisible to everyone else.
    let mut non_build_logic: JarSet = JarSet::default();
    for module in &project.modules {
        if !build_logic.contains(&module.id) {
            non_build_logic.extend(&own[module.id.0 as usize]);
        }
    }
    let mut build_script_jars = JarSet::default();
    for &module in &build_logic {
        for jid in own[module.0 as usize].iter() {
            if !non_build_logic.contains(jid) {
                build_script_jars.insert(jid);
            }
        }
    }

    let mut module_jars: Vec<Arc<JarSet>> = Vec::with_capacity(n);
    for module in &project.modules {
        let mut set = JarSet::default();
        match project.visible_modules.get(module.id.0 as usize) {
            Some(visible) => {
                for &other in visible {
                    if let Some(other_set) = own.get(other.0 as usize) {
                        set.extend(other_set);
                    }
                }
            }
            None => set.extend(&own[module.id.0 as usize]),
        }
        module_jars.push(Arc::new(set));
    }
    (module_jars, Arc::new(build_script_jars))
}

impl WorkspaceIndex {
    pub fn build(root: &Path, opts: BuildOptions) -> Result<Self> {
        let project = if opts.static_project_only {
            WorkspaceModel::discover_static_only(root)?
        } else {
            WorkspaceModel::discover(root)?
        };
        Self::build_from_model(project, opts)
    }

    pub fn build_from_model(project: WorkspaceModel, opts: BuildOptions) -> Result<Self> {
        // Summaries intern their identifiers before they are registered below; keep slots
        // alive until every parsed/deserialized summary has been retained (#212).
        let intern_guard = InternGuard::begin();
        let cache_dir = project.root.join(".knav/cache");
        if opts.use_disk_cache {
            let _ = std::fs::create_dir_all(&cache_dir);
        }

        // The source-tree walk and the (large) file-cache read are independent: overlap
        // their filesystem latency instead of paying both in sequence.
        let (raw_files, cached_map): (Vec<RawSourceFile>, FxHashMap<PathBuf, CachedFileEntry>) =
            rayon::join(
                || collect_workspace_files(&project),
                || {
                    if opts.use_disk_cache {
                        load_file_cache(&cache_dir)
                            .into_iter()
                            .map(|e| (e.path.clone(), e))
                            .collect()
                    } else {
                        FxHashMap::default()
                    }
                },
            );

        let res_inputs: Vec<(u32, Option<String>, Vec<PathBuf>)> = project
            .modules
            .iter()
            .map(|m| {
                let rdirs: Vec<PathBuf> = m
                    .source_sets
                    .iter()
                    .flat_map(|ss| ss.resource_dirs.iter().cloned())
                    .collect();
                (m.id.0, m.namespace.clone(), rdirs)
            })
            .collect();

        // Manifests are independent of `res/`: every source set that owns one is an input,
        // including variants with no resource directory of their own (#431).
        let manifest_inputs: Vec<(u32, Option<String>, PathBuf)> = project
            .modules
            .iter()
            .flat_map(|m| {
                m.source_sets.iter().filter_map(|ss| {
                    ss.manifest
                        .as_ref()
                        .map(|p| (m.id.0, m.namespace.clone(), p.clone()))
                })
            })
            .collect();

        let jar_inputs: Vec<(PathBuf, Option<PathBuf>)> = if opts.index_binaries {
            project
                .global_libraries
                .iter()
                .map(|l| (l.jar_path.clone(), l.sources_jar.clone()))
                .collect()
        } else {
            Vec::new()
        };

        let ((parsed_files, mut android_res), binary) = rayon::join(
            || {
                rayon::join(
                    || parse_all_files(&raw_files, cached_map),
                    || {
                        android_resource_index(
                            if opts.use_disk_cache {
                                Some(cache_dir.as_path())
                            } else {
                                None
                            },
                            &res_inputs,
                            &manifest_inputs,
                        )
                    },
                )
            },
            || {
                BinaryIndex::build_deferred(
                    &jar_inputs,
                    if opts.use_disk_cache {
                        Some(cache_dir.as_path())
                    } else {
                        None
                    },
                    project.android_sources_dir.clone(),
                )
            },
        );

        let mut cache_hits = 0usize;
        let mut parsed_fresh = 0usize;
        let mut files = Vec::with_capacity(parsed_files.len());
        let mut file_meta: Vec<FileMeta> = if opts.use_disk_cache {
            Vec::with_capacity(parsed_files.len())
        } else {
            Vec::new()
        };

        for (i, item) in parsed_files.into_iter().enumerate() {
            let id = FileId(i as u32);
            if item.from_cache {
                cache_hits += 1;
            } else {
                parsed_fresh += 1;
            }
            if opts.use_disk_cache {
                file_meta.push(item.meta);
            }
            files.push(IndexedFile {
                id,
                path: item.path,
                module_id: item.module_id,
                source_set: item.source_set,
                is_generated: item.is_generated,
                is_external: false,
                is_deleted: false,
                summary: item.summary,
            });
        }

        if opts.use_disk_cache && parsed_fresh > 0 {
            save_file_cache(&cache_dir, &files, &file_meta);
        }

        // Synthesize the version-catalog accessor tree (`libs.*`) as a virtual Kotlin file whose
        // declarations point into `gradle/libs.versions.toml` (#137). Appended after the disk
        // cache write so the TOML path never enters the parsed-file cache.
        append_version_catalog_files(&mut files, &project);
        append_gradle_dsl_files(&mut files, &project);
        append_proto_files(&mut files, &project);

        // Every summary now owns its interned names/chains; they are released when the
        // file is re-parsed or removed, or when the index is dropped.
        for f in &files {
            retain_summary_symbols(&f.summary);
        }
        drop(intern_guard);

        // Index `resValue(...)` declarations as synthetic Android resources (no Gradle build needed).
        for m in &project.modules {
            let Some(ns) = m.namespace.as_deref() else {
                continue;
            };
            for rv in &m.res_values {
                let Some(kind) = knav_android::ResourceKind::from_r_class_name(&rv.kind) else {
                    continue;
                };
                let build_file = ["build.gradle.kts", "build.gradle"]
                    .iter()
                    .map(|f| m.dir.join(f))
                    .find(|p| p.is_file())
                    .unwrap_or_else(|| m.dir.join("build.gradle.kts"));
                android_res.entries.push(knav_android::ResourceEntry {
                    module_id: m.id.0,
                    namespace: Some(ns.to_string()),
                    kind,
                    name: rv.name.clone(),
                    file: build_file,
                    line: rv.line,
                    col: 0,
                    value_preview: None,
                    name_span: None,
                });
            }
        }
        android_res.rebuild_maps();

        let (module_jars, build_script_jars) = build_module_jar_sets(&project, &binary);
        let mut index = Self {
            project,
            android_res,
            binary,
            cache_dir,
            module_jars,
            build_script_jars,
            jar_scope_generation: 0,
            files,
            path_to_file: FxHashMap::default(),
            fqn_to_decls: FxHashMap::default(),
            name_to_decls: FxHashMap::default(),
            pkg_to_decls: FxHashMap::default(),
            extension_by_name: FxHashMap::default(),
            members_by_parent: FxHashMap::default(),
            subtypes_by_super: FxHashMap::default(),
            ident_to_files: FxHashMap::default(),
            alias_to_files: FxHashMap::default(),
            facade_to_files: FxHashMap::default(),
            text_overlays: FxHashMap::default(),
            path_text_overlays: FxHashMap::default(),
            symbol_index: SymbolSearchIndex::default(),
            completion_index: CompletionIndex::default(),
            synthesis: SynthesisCache::default(),
            index_binaries: opts.index_binaries,
            use_disk_cache: opts.use_disk_cache,
            static_project_only: opts.static_project_only,
            last_stats: IndexStats {
                module_count: 0,
                file_count: 0,
                decl_count: 0,
                occurrence_count: 0,
                binary_class_count: 0,
                android_resource_count: 0,
                cache_hits,
                parsed_fresh,
            },
        };
        // The binary maps are only needed after synthesis has added its classes, so the
        // deferred build skips the first (always invalidated) map rebuild.
        index.synthesize_android_binaries();
        index.binary.rebuild_maps();
        index.synthesis.classes_signature = Some(index.synthesized_classes_signature());
        index.rebuild_tables();
        index.last_stats.cache_hits = cache_hits;
        index.last_stats.parsed_fresh = parsed_fresh;
        Ok(index)
    }

    /// Re-discover the workspace model from disk and apply it incrementally.
    ///
    /// This is the live-reload entry point for watched build scripts, version catalogs and
    /// `.knav/project.json`. Discovery mirrors startup (static-only vs full, per
    /// [`BuildOptions`]); applying the model keeps every unchanged source summary and every
    /// unchanged binary JAR in place (see [`Self::reload_from_model`]).
    pub fn reload_project_model(&mut self) -> Result<ReloadStats> {
        let project = if self.static_project_only {
            WorkspaceModel::discover_static_only(&self.project.root)?
        } else {
            WorkspaceModel::discover(&self.project.root)?
        };
        Ok(self.reload_from_model(project))
    }

    /// Apply an already-discovered [`WorkspaceModel`] without re-indexing unchanged work.
    ///
    /// What is preserved:
    /// - summaries (and therefore interned symbols) of every file still in the project,
    /// - open-buffer overlays (`text_overlays` / `path_text_overlays`),
    /// - the binary index when the resolved JAR set is unchanged,
    /// - external library stubs (they are never part of the project model).
    ///
    /// What is recomputed: module/source-set classification, virtual `libs.*` / Gradle DSL
    /// files, `module_jars` / `build_script_jars`, the resource index for added/removed
    /// resource roots, synthesized Android classes, and the lookup tables.
    pub fn reload_from_model(&mut self, project: WorkspaceModel) -> ReloadStats {
        let old_project = std::mem::replace(&mut self.project, project);
        let mut stats = ReloadStats::default();

        // ---- Source tree ---------------------------------------------------------------
        // The walk is cheap relative to parsing and gives the authoritative desired set,
        // including newly added modules. Paths are canonicalized so symlinked roots and
        // macOS `/var` -> `/private/var` spellings match the existing index entries.
        let raw_files = collect_workspace_files(&self.project);
        let mut desired: FxHashMap<PathBuf, RawSourceFile> =
            FxHashMap::with_capacity_and_hasher(raw_files.len(), Default::default());
        for rf in raw_files {
            desired.insert(canonicalize_best_effort(&rf.path), rf);
        }

        // Virtual files are synthesized from the model, so they are regenerated rather
        // than treated as removed project files (see the virtual-file section below).
        let mut old_virtual: Vec<PathBuf> = old_project
            .version_catalogs
            .iter()
            .map(|c| c.toml_path.clone())
            .collect();
        old_virtual.push(old_project.root.join("gradle/knav-gradle-dsl.kt"));
        let old_virtual_set: FxHashSet<PathBuf> = old_virtual
            .iter()
            .map(|p| canonicalize_best_effort(p))
            .collect();

        // Drop files that left the project. Open buffers and external stubs stay: the
        // client still owns the document, and library sources are not project files.
        let mut to_remove: Vec<FileId> = self
            .files
            .iter()
            .filter(|f| {
                let canon = canonicalize_best_effort(&f.path);
                !f.is_deleted
                    && !f.is_external
                    && !self.text_overlays.contains_key(&f.id)
                    && !old_virtual_set.contains(&canon)
                    && !desired.contains_key(&canon)
            })
            .map(|f| f.id)
            .collect();
        to_remove.sort_unstable_by_key(|f| f.0);
        for fid in to_remove {
            let path = self.files[fid.0 as usize].path.clone();
            self.remove_file(&path);
            stats.removed_files += 1;
        }

        // Retained files keep their summaries; only their project classification is
        // refreshed. New files are the only ones parsed here.
        let mut existing: FxHashMap<PathBuf, FileId> = FxHashMap::default();
        for f in &self.files {
            if f.is_deleted {
                continue;
            }
            existing
                .entry(canonicalize_best_effort(&f.path))
                .or_insert(f.id);
        }
        let mut desired_sorted: Vec<(PathBuf, RawSourceFile)> = desired.into_iter().collect();
        desired_sorted.sort_by(|a, b| a.0.cmp(&b.0));
        for (canon, rf) in desired_sorted {
            if let Some(&fid) = existing.get(&canon) {
                let f = &mut self.files[fid.0 as usize];
                if f.module_id != rf.module_id
                    || f.source_set != rf.source_set
                    || f.is_generated != rf.is_generated
                    || f.is_external
                {
                    f.module_id = rf.module_id;
                    f.source_set = rf.source_set;
                    f.is_generated = rf.is_generated;
                    // A file that is part of the project is never external. Tables are
                    // rebuilt at the end, so flipping this cannot leave stale postings.
                    f.is_external = false;
                    stats.remapped_files += 1;
                }
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&rf.path) else {
                continue;
            };
            if let Some(fid) = self.update_file(&rf.path, &text) {
                {
                    let f = &mut self.files[fid.0 as usize];
                    f.module_id = rf.module_id;
                    f.source_set = rf.source_set;
                    f.is_generated = rf.is_generated;
                }
                // `update_file` installs the text as an overlay (it is the newest known
                // content). This file is not an open document, so drop it again and let
                // disk state stay authoritative for later watched events.
                self.clear_text_overlay(fid);
                stats.added_files += 1;
                stats.reparsed_files += 1;
            }
        }

        // ---- Virtual files (version catalog + Gradle DSL accessors) -------------------
        // They are synthesized from the model, so the old ones are dropped before the new
        // model's are appended. The catalog pseudo-file is keyed by the TOML path.
        for path in old_virtual {
            if self.file_id_for_path(&path).is_some() {
                self.remove_file(&path);
            }
        }
        let virtual_start = self.files.len();
        append_version_catalog_files(&mut self.files, &self.project);
        append_gradle_dsl_files(&mut self.files, &self.project);
        for i in virtual_start..self.files.len() {
            let summary = &self.files[i].summary;
            retain_summary_symbols(summary);
            stats.virtual_files += 1;
        }

        // ---- Binary classpath ---------------------------------------------------------
        let jar_inputs: Vec<(PathBuf, Option<PathBuf>)> = if self.index_binaries {
            self.project
                .global_libraries
                .iter()
                .map(|l| (l.jar_path.clone(), l.sources_jar.clone()))
                .collect()
        } else {
            Vec::new()
        };
        if jar_inputs != self.binary.jars {
            let cache_dir = self.use_disk_cache.then(|| self.cache_dir.clone());
            self.binary = BinaryIndex::build(
                &jar_inputs,
                cache_dir.as_deref(),
                self.project.android_sources_dir.clone(),
            );
            stats.binary_rebuilt = true;
        }
        let (module_jars, build_script_jars) = build_module_jar_sets(&self.project, &self.binary);
        self.set_jar_classpath(module_jars, build_script_jars);

        // ---- Android resources (incremental, per resource root) -----------------------
        let mut old_res: FxHashMap<PathBuf, (ModuleId, Option<String>)> = FxHashMap::default();
        let mut new_res: FxHashMap<PathBuf, (ModuleId, Option<String>)> = FxHashMap::default();
        let mut old_manifests: FxHashMap<PathBuf, (ModuleId, Option<String>)> =
            FxHashMap::default();
        let mut new_manifests: FxHashMap<PathBuf, (ModuleId, Option<String>)> =
            FxHashMap::default();
        for (model, res, manifests) in [
            (&old_project, &mut old_res, &mut old_manifests),
            (&self.project, &mut new_res, &mut new_manifests),
        ] {
            for m in &model.modules {
                for ss in &m.source_sets {
                    for d in &ss.resource_dirs {
                        res.insert(canonicalize_best_effort(d), (m.id, m.namespace.clone()));
                    }
                    if let Some(p) = &ss.manifest {
                        manifests.insert(canonicalize_best_effort(p), (m.id, m.namespace.clone()));
                    }
                }
            }
        }

        let mut removed_res_files: Vec<PathBuf> = Vec::new();
        let mut added_res_dirs: Vec<(PathBuf, ModuleId, Option<String>)> = Vec::new();
        for (dir, (mid, ns)) in &old_res {
            if new_res.get(dir) != Some(&(*mid, ns.clone())) {
                for e in &self.android_res.entries {
                    if e.file.starts_with(dir) {
                        removed_res_files.push(e.file.clone());
                    }
                }
                for r in &self.android_res.references {
                    if r.file.starts_with(dir) {
                        removed_res_files.push(r.file.clone());
                    }
                }
                for n in &self.android_res.navigation {
                    if n.file.starts_with(dir) {
                        removed_res_files.push(n.file.clone());
                    }
                }
            }
        }
        for (dir, (mid, ns)) in &new_res {
            if old_res.get(dir) != Some(&(*mid, ns.clone())) {
                added_res_dirs.push((dir.clone(), *mid, ns.clone()));
            }
        }
        added_res_dirs.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, (mid, ns)) in &old_manifests {
            if new_manifests.get(path) != Some(&(*mid, ns.clone())) {
                removed_res_files.push(path.clone());
            }
        }
        removed_res_files.sort();
        removed_res_files.dedup();
        stats.android_resource_files_removed = removed_res_files.len();
        self.android_res.remove_files(&removed_res_files);

        // The allow-list is the union of every workspace namespace: an incremental update
        // must filter references exactly like a full build does.
        self.android_res.set_workspace_namespaces(
            new_res
                .values()
                .filter_map(|(_, ns)| ns.clone())
                .chain(new_manifests.values().filter_map(|(_, ns)| ns.clone())),
        );
        for (dir, mid, ns) in added_res_dirs {
            for entry in WalkDir::new(&dir).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = canonicalize_best_effort(entry.path());
                let overlay = self.path_text_overlays.get(&path).cloned();
                self.android_res.update_file_with_text(
                    mid.0,
                    ns.as_deref(),
                    &path,
                    overlay.as_deref(),
                );
                stats.android_resource_files_added += 1;
            }
        }
        let mut added_manifests: Vec<(PathBuf, ModuleId, Option<String>)> = new_manifests
            .iter()
            .filter(|(path, (mid, ns))| old_manifests.get(*path) != Some(&(*mid, ns.clone())))
            .map(|(path, (mid, ns))| (path.clone(), *mid, ns.clone()))
            .collect();
        added_manifests.sort_by(|a, b| a.0.cmp(&b.0));
        for (path, mid, ns) in added_manifests {
            let overlay = self.path_text_overlays.get(&path).cloned();
            self.android_res.update_file_with_text(
                mid.0,
                ns.as_deref(),
                &path,
                overlay.as_deref(),
            );
            stats.android_resource_files_added += 1;
        }

        // `resValue(...)` declarations are synthetic resources anchored at build scripts:
        // drop the old anchors and re-add from the new model.
        let mut old_res_value_files: Vec<PathBuf> = self
            .android_res
            .entries
            .iter()
            .filter(|e| {
                e.file.file_name().is_some_and(|n| {
                    n == "build.gradle" || n == "build.gradle.kts"
                })
            })
            .map(|e| e.file.clone())
            .collect();
        old_res_value_files.sort();
        old_res_value_files.dedup();
        self.android_res.remove_files(&old_res_value_files);
        let mut res_values_added = false;
        for m in &self.project.modules {
            let Some(ns) = m.namespace.as_deref() else {
                continue;
            };
            for rv in &m.res_values {
                let Some(kind) = knav_android::ResourceKind::from_r_class_name(&rv.kind) else {
                    continue;
                };
                let build_file = ["build.gradle.kts", "build.gradle"]
                    .iter()
                    .map(|f| m.dir.join(f))
                    .find(|p| p.is_file())
                    .unwrap_or_else(|| m.dir.join("build.gradle.kts"));
                self.android_res.entries.push(knav_android::ResourceEntry {
                    module_id: m.id.0,
                    namespace: Some(ns.to_string()),
                    kind,
                    name: rv.name.clone(),
                    file: build_file,
                    line: rv.line,
                    col: 0,
                    value_preview: None,
                    name_span: None,
                });
                res_values_added = true;
            }
        }
        if res_values_added {
            self.android_res.rebuild_maps();
        }

        // ---- Synthesis + lookup tables -----------------------------------------------
        // Module synthesis is keyed by ModuleId, which may have shifted when modules were
        // added/removed: drop those entries but keep the per-layout/per-compose caches.
        self.synthesis.modules.clear();
        self.synthesis.classes_signature = None;
        self.refresh_synthesis_inner();
        // One table rebuild keeps every posting consistent with the final file set
        // (including files whose external/workspace classification changed).
        self.rebuild_tables();
        self.last_stats.parsed_fresh =
            self.last_stats.parsed_fresh.saturating_add(stats.reparsed_files);
        stats
    }

    /// Classify `path` exactly like startup discovery (`collect_workspace_files`).
    ///
    /// `.kt`/`.kts`/`.java` files below a declared source or generated source directory are
    /// workspace sources; a `.kts` Gradle script outside one is a `BuildScript` source.
    /// Arbitrary files under `build/` are not sources.
    pub fn classify_source_path(&self, path: &Path) -> Option<(ModuleId, SourceSetKind, bool)> {
        self.classify_canonical_source_path(&canonicalize_best_effort(path))
    }

    fn classify_canonical_source_path(
        &self,
        canon: &Path,
    ) -> Option<(ModuleId, SourceSetKind, bool)> {
        let ext = canon.extension().and_then(|e| e.to_str());
        if !matches!(ext, Some("kt" | "kts" | "java")) {
            return None;
        }
        // Gradle scripts are only workspace files outside build output / tool caches.
        if ext == Some("kts")
            && !knav_project::gradle_static::is_gradle_script_path(&self.project.root, canon)
        {
            return None;
        }
        // Deepest containing root wins when roots nest (a generated dir inside a source dir).
        let mut best: Option<(usize, ModuleId, SourceSetKind, bool)> = None;
        for (mod_id, ss_kind, dir, is_generated) in self.project.all_source_dirs() {
            let dir_canon = canonicalize_best_effort(&dir);
            if !canon.starts_with(&dir_canon) {
                continue;
            }
            let depth = dir_canon.as_os_str().len();
            if best.map_or(true, |(best_depth, ..)| depth > best_depth) {
                best = Some((depth, mod_id, ss_kind, is_generated));
            }
        }
        if let Some((_, module_id, source_set, is_generated)) = best {
            return Some((module_id, source_set, is_generated));
        }
        // Build scripts outside a source root keep their owning module classification.
        if ext == Some("kts") {
            if let Some(bs) = self
                .project
                .build_scripts
                .iter()
                .find(|bs| canonicalize_best_effort(&bs.path) == canon)
            {
                return Some((bs.module_id, SourceSetKind::BuildScript, false));
            }
            return Some((
                self.project.module_for_path(canon).unwrap_or(ModuleId(0)),
                SourceSetKind::BuildScript,
                false,
            ));
        }
        None
    }

    /// True for Gradle Kotlin build scripts (`.kts`) and the synthetic Gradle DSL surface.
    ///
    /// Build scripts are indexed for navigation, but their occurrences are excluded from the
    /// scored benchmark buckets and from every sampler (#135, #136): they cannot resolve
    /// without the Gradle daemon and would dilute the `.kt` measurement.
    pub fn is_build_script(&self, id: FileId) -> bool {
        let Some(f) = self.get_file(id) else {
            return false;
        };
        f.source_set == SourceSetKind::BuildScript
            || f.path.extension().and_then(|e| e.to_str()) == Some("kts")
    }

    pub fn is_external_path(&self, path: &Path) -> bool {
        let canon = canonicalize_best_effort(path);
        let cache_canon = canonicalize_best_effort(&self.cache_dir);
        if canon.starts_with(&cache_canon) {
            return true;
        }
        if let Some(ref sdk_src) = self.project.android_sources_dir {
            let sdk_canon = canonicalize_best_effort(sdk_src);
            if canon.starts_with(&sdk_canon) {
                return true;
            }
        }
        let root_canon = canonicalize_best_effort(&self.project.root);
        if !canon.starts_with(&root_canon) {
            return true;
        }
        false
    }

    /// Synthesize the Android/Compose binary surface (`BuildConfig`, ViewBinding
    /// `*Binding`, Compose `Res`) from the static project model and resource indexes.
    ///
    /// Returns whether any class was added, so the caller can decide to rebuild maps.
    fn synthesize_android_binaries(&mut self) -> bool {
        // Take the cache out of `self` so the loop can borrow the other fields immutably
        // while recording per-layout / per-module results (#384).
        let mut synthesis = std::mem::take(&mut self.synthesis);
        let files = &self.files;
        let android_res = &self.android_res;
        let project = &self.project;
        let path_text_overlays = &self.path_text_overlays;
        let binary = &mut self.binary;

        // Rank the navigation graph ONCE for every module's SafeArgs synthesis (#551
        // follow-up): ranking canonicalizes paths and scans all modules' source sets.
        let nav_plan = NavigationSafeArgsPlan::build(project, android_res);

        // Synthesize `BuildConfig` and ViewBinding `*Binding` classes from static build-script info
        // when `build/generated/` does not exist yet.
        let mut synthesized = false;
        for m in &project.modules {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            let mut module_classes: Vec<knav_binary::BinaryClass> = Vec::new();
            // Compose Multiplatform resources (#152): synthesize the generated `Res` object tree
            // and its top-level extension accessors from `composeResources/**`. KMP modules have
            // no Android namespace, so this must run before the namespace-gated Android synthesis.
            if let (Some(pkg), false) = (
                m.compose_resources_package.as_deref(),
                m.compose_resources_dirs.is_empty(),
            ) {
                let real_res = files.iter().any(|f| {
                    f.module_id == m.id
                        && f.is_generated
                        && !f.is_deleted
                        && !f.is_external
                        && f.path.file_name().map_or(false, |n| n == "Res.kt")
                });
                let res_fqn = format!("{pkg}.Res");
                let already_present = binary.classes.iter().any(|c| c.fqn == res_fqn);
                pkg.hash(&mut hasher);
                real_res.hash(&mut hasher);
                already_present.hash(&mut hasher);
                if !real_res && !already_present {
                    // Re-walking + re-reading + re-parsing every values XML on every
                    // resource keystroke is the hot path: reuse the last scan while the
                    // dirs and per-file stat/overlay stamps are unchanged (#462).
                    let key = compose_resources_key(
                        &mut synthesis.compose_listings,
                        &m.compose_resources_dirs,
                        path_text_overlays,
                    );
                    let cached = synthesis
                        .compose
                        .get(&m.id)
                        .filter(|c| c.input_signature == key)
                        .map(|c| c.entries.clone());
                    let entries = match cached {
                        Some(entries) => entries,
                        None => {
                            #[cfg(test)]
                            COMPOSE_RESOURCE_SCANS.with(|count| count.set(count.get() + 1));
                            let integer_arrays = std::cell::RefCell::new(FxHashSet::default());
                            let mut entries = knav_android::scan_compose_resources_with(
                                &m.compose_resources_dirs,
                                &|path: &Path| {
                                    let canon = canonicalize_best_effort(path);
                                    let text = path_text_overlays
                                        .get(&canon)
                                        .cloned()
                                        .or_else(|| std::fs::read_to_string(&canon).ok());
                                    if let Some(t) = &text {
                                        collect_integer_array_names(
                                            t,
                                            &mut integer_arrays.borrow_mut(),
                                        );
                                    }
                                    text
                                },
                            );
                            // The scanner collapses integer arrays into `array`; keep them
                            // out of the synthesized string-array surface (#433).
                            let integer_arrays = integer_arrays.into_inner();
                            entries.retain(|e| {
                                !(e.kind == "array" && integer_arrays.contains(&e.name))
                            });
                            synthesis.compose.insert(
                                m.id,
                                CachedComposeScan {
                                    input_signature: key,
                                    entries: entries.clone(),
                                },
                            );
                            entries
                        }
                    };
                    for entry in &entries {
                        entry.kind.hash(&mut hasher);
                        entry.name.hash(&mut hasher);
                    }
                    if !entries.is_empty() {
                        synthesize_compose_res(&mut module_classes, pkg, &entries);
                    }
                }
            }
            let Some(ns) = m.namespace.as_deref() else {
                // KMP modules have no Android namespace but still synthesize Compose resources.
                if !reuse_or_store_module(
                    &mut synthesis,
                    binary,
                    m.id,
                    hasher.finish(),
                    module_classes,
                ) {
                    synthesized = true;
                }
                continue;
            };
            // AGP always generates `BuildConfig` for Android modules, with built-in fields in
            // addition to any custom `buildConfigField(...)` entries.
            let config_members = m.build_config_members();
            ns.hash(&mut hasher);
            m.view_binding.hash(&mut hasher);
            for (field, ty) in &config_members {
                field.hash(&mut hasher);
                ty.hash(&mut hasher);
            }
            if !config_members.is_empty() {
                let members = config_members
                    .into_iter()
                    .map(|(f, ty)| {
                        knav_binary::BinaryMember::new(
                            f,
                            false,
                            true,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            ty,
                        )
                    })
                    .collect();
                module_classes.push(knav_binary::BinaryClass {
                    fqn: format!("{ns}.BuildConfig"),
                    simple_name: "BuildConfig".to_string(),
                    package: ns.to_string(),
                    kind: knav_binary::BinaryClassKind::Object,
                    super_fqn: None,
                    interfaces: Vec::new(),
                    members,
                    ctor_params: Vec::new(),
                    type_params: Vec::new(),
                    type_param_decls: Vec::new(),
                    typealiases: Vec::new(),
                    value_class_underlying: None,
                    jar_id: SYNTHESIZED_JAR_ID,
                    is_deprecated: false,
                });
            }
            if m.view_binding {
                // Generated binding stems for THIS module (partial AGP output must only suppress itself).
                let generated_stems: FxHashSet<String> = files
                    .iter()
                    .filter(|f| {
                        f.module_id == m.id && f.is_generated && !f.is_deleted && !f.is_external
                    })
                    .filter_map(|f| {
                        f.path
                            .file_stem()
                            .map(|st| st.to_string_lossy().to_string())
                    })
                    .collect();
                // Merge ids/root types across qualifier variants of the same layout
                // (`layout/`, `layout-land/`). BTreeMap keeps synthesis deterministic, and
                // the variants are merged in AGP's preference order (default configuration
                // first, then sorted by path) so the result never depends on walk order.
                let mut layout_entries: Vec<_> = android_res
                    .entries
                    .iter()
                    .filter(|e| {
                        e.module_id == m.id.0 && e.kind == knav_android::ResourceKind::Layout
                    })
                    .collect();
                layout_entries.sort_by(|a, b| {
                    layout_variant_rank(&a.file)
                        .cmp(&layout_variant_rank(&b.file))
                        .then_with(|| a.file.cmp(&b.file))
                });
                let mut stems: Vec<&String> = generated_stems.iter().collect();
                stems.sort_unstable();
                for stem in stems {
                    stem.hash(&mut hasher);
                }
                let mut bindings: BTreeMap<String, LayoutBindingDraft> = BTreeMap::new();
                for layout_entry in layout_entries {
                    let binding = format!("{}Binding", pascal_case(&layout_entry.name));
                    if generated_stems.contains(&binding) {
                        continue;
                    }
                    layout_entry.name.hash(&mut hasher);
                    layout_entry.file.hash(&mut hasher);
                    // Unsaved buffer edits are authoritative: read the layout through the
                    // path overlay so the binding surface matches the `R` index built from the
                    // same text (#344). The parsed shape is cached by path + stamp/overlay so
                    // an unrelated XML keystroke never re-parses every layout (#384).
                    let canon = canonicalize_best_effort(&layout_entry.file);
                    let info = cached_layout_binding(
                        &mut synthesis.layouts,
                        &canon,
                        path_text_overlays.get(&canon).map(String::as_str),
                    );
                    hash_layout_binding(&info, &mut hasher);
                    let slot = bindings.entry(binding).or_default();
                    slot.variants += 1;
                    // A variant that opts out contributes neither ids nor a root type, but
                    // the binding survives as long as one qualifier variant is active (#311).
                    if info.ignored {
                        slot.ignored_variants += 1;
                        continue;
                    }
                    if slot.root_type.is_none() && !info.root_type.is_empty() {
                        slot.root_type = Some(info.root_type);
                    }
                    for field in info.fields {
                        slot.fields.entry(field.id).or_insert(field.view_type);
                    }
                    for variable in info.variables {
                        slot.variables.entry(variable.name).or_insert(variable.ty);
                    }
                }
                for (binding, draft) in bindings {
                    if draft.variants > 0 && draft.ignored_variants == draft.variants {
                        continue;
                    }
                    let binding_fqn = format!("{ns}.databinding.{binding}");
                    let root_type = draft
                        .root_type
                        .map(|t| binding_field_type(ns, &t, android_res, m.id.0))
                        .unwrap_or_else(|| "android.view.View".to_string());
                    let mut members = vec![
                        knav_binary::BinaryMember::new(
                            "root",
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            root_type,
                        ),
                        knav_binary::BinaryMember::new(
                            "rootView",
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            "android.view.View",
                        ),
                    ];
                    for (idn, view_type) in draft.fields {
                        if idn == "root" || idn == "rootView" {
                            continue;
                        }
                        members.push(knav_binary::BinaryMember::new(
                            camel_case(&idn),
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            binding_field_type(ns, &view_type, android_res, m.id.0),
                        ));
                    }
                    // DataBinding variables: the generated binding exposes the value as a
                    // property and a `set<Name>` method (#461).
                    for (var_name, var_type) in draft.variables {
                        let setter = format!("set{}", pascal_case(&var_name));
                        members.push(knav_binary::BinaryMember::new(
                            var_name.as_str(),
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            Vec::new(),
                            Vec::new(),
                            &[],
                            var_type.clone(),
                        ));
                        members.push(knav_binary::BinaryMember::new(
                            setter.as_str(),
                            false,
                            false,
                            false,
                            false,
                            false,
                            false,
                            None,
                            vec![var_type],
                            vec!["value".to_string()],
                            &[],
                            "Unit",
                        ));
                    }
                    // Real AGP bindings expose static `inflate(...)`/`bind(...)` factories.
                    // Without them `val b = XBinding.inflate(...)` has no type and every later
                    // `b.<id>` is unresolved (#153).
                    let inflater = "android.view.LayoutInflater";
                    let parent = "android.view.ViewGroup";
                    for (params, names) in [
                        (vec![inflater], vec!["inflater"]),
                        (vec![inflater, parent], vec!["inflater", "parent"]),
                        (
                            vec![inflater, parent, "Boolean"],
                            vec!["inflater", "parent", "attachToRoot"],
                        ),
                    ] {
                        members.push(knav_binary::BinaryMember::new(
                            "inflate",
                            true,
                            true,
                            false,
                            false,
                            false,
                            false,
                            None,
                            params.into_iter().map(str::to_string).collect(),
                            names.into_iter().map(str::to_string).collect(),
                            &[],
                            binding_fqn.clone(),
                        ));
                    }
                    members.push(knav_binary::BinaryMember::new(
                        "bind",
                        true,
                        true,
                        false,
                        false,
                        false,
                        false,
                        None,
                        vec!["android.view.View".to_string()],
                        vec!["root".to_string()],
                        &[],
                        binding_fqn.clone(),
                    ));
                    // #550: an `<include>` field type depends on the namespace of the module
                    // that OWNS the included layout. That owner is resolved from `android_res`
                    // here, AFTER the per-layout inputs above were hashed, so hash the resolved
                    // member surface too: a watched delete/move of the included layout must
                    // invalidate this module's synthesis even when its own layouts are untouched.
                    for member in &members {
                        member.name.hash(&mut hasher);
                        member.return_type.hash(&mut hasher);
                    }
                    module_classes.push(knav_binary::BinaryClass {
                        fqn: binding_fqn,
                        simple_name: binding,
                        package: format!("{ns}.databinding"),
                        kind: knav_binary::BinaryClassKind::Class,
                        super_fqn: None,
                        interfaces: Vec::new(),
                        members,
                        ctor_params: Vec::new(),
                        type_params: Vec::new(),
                        type_param_decls: Vec::new(),
                        typealiases: Vec::new(),
                        value_class_underlying: None,
                        jar_id: SYNTHESIZED_JAR_ID,
                        is_deprecated: false,
                    });
                }
            }
            // Navigation SafeArgs (`*Directions` / `*Args`) for graphs that have not been
            // code-generated yet. Runs for every module with navigation resources.
            synthesize_navigation_safeargs(
                m,
                files,
                &nav_plan,
                &mut module_classes,
                &mut hasher,
            );
            if !reuse_or_store_module(
                &mut synthesis,
                binary,
                m.id,
                hasher.finish(),
                module_classes,
            ) {
                synthesized = true;
            }
        }
        // Drop cache entries for modules that no longer exist.
        synthesis
            .modules
            .retain(|id, _| project.modules.iter().any(|m| m.id == *id));
        synthesis
            .compose
            .retain(|id, _| project.modules.iter().any(|m| m.id == *id));
        self.synthesis = synthesis;
        synthesized
    }

    pub fn rebuild_tables(&mut self) {
        self.path_to_file.clear();
        self.fqn_to_decls.clear();
        self.name_to_decls.clear();
        self.pkg_to_decls.clear();
        self.extension_by_name.clear();
        self.members_by_parent.clear();
        self.subtypes_by_super.clear();
        self.ident_to_files.clear();
        self.alias_to_files.clear();
        self.facade_to_files.clear();
        self.symbol_index.clear();

        let mut decl_count = 0usize;
        let mut occ_count = 0usize;
        let mut ws_file_count = 0usize;

        // Keep both spellings resolvable: startup walks symlinked source dirs, while
        // edits/deletes arrive canonicalized (and vice versa) (#410). Canonicalizing every
        // file is a syscall per file, so resolve the distinct parent directories once and
        // only canonicalize a file whose directory actually differs (a symlinked prefix).
        let parents: FxHashMap<&Path, PathBuf> = {
            let mut dirs: Vec<&Path> = self
                .files
                .iter()
                .filter(|f| !f.is_deleted)
                .filter_map(|f| f.path.parent())
                .collect();
            dirs.sort_unstable();
            dirs.dedup();
            dirs.par_iter()
                .map(|d| (*d, canonicalize_best_effort(d)))
                .collect()
        };
        for f in &self.files {
            if f.is_deleted {
                continue;
            }
            self.path_to_file.insert(f.path.clone(), f.id);
            let Some(parent) = f.path.parent() else {
                continue;
            };
            let Some(canon_parent) = parents.get(parent) else {
                continue;
            };
            if canon_parent != parent {
                let canon = canonicalize_best_effort(&f.path);
                if canon != f.path {
                    self.path_to_file.insert(canon, f.id);
                }
            }
            if f.is_external {
                continue;
            }
            ws_file_count += 1;
            decl_count += f.summary.decls.len();
            occ_count += f.summary.occurrences.len();

            for (idx, decl) in f.summary.decls.iter().enumerate() {
                let did = DeclId {
                    file: f.id,
                    idx: idx as u32,
                };
                self.fqn_to_decls
                    .entry(decl.fqn.clone())
                    .or_default()
                    .push(did);
                self.name_to_decls
                    .entry(decl.name.clone())
                    .or_default()
                    .push(did);

                if decl.parent_idx.is_none() {
                    self.pkg_to_decls
                        .entry((f.summary.package.clone(), decl.name.clone()))
                        .or_default()
                        .push(did);
                } else if let Some(pidx) = decl.parent_idx {
                    let parent_id = DeclId {
                        file: f.id,
                        idx: pidx,
                    };
                    self.members_by_parent
                        .entry(parent_id)
                        .or_default()
                        .push(did);
                }

                if decl.modifiers.is_extension {
                    self.extension_by_name
                        .entry(decl.name.clone())
                        .or_default()
                        .push(did);
                }

                if decl.kind.is_type() {
                    if decl.kind == DeclKind::TypeAlias {
                        if let Some(ref rhs) = decl.return_type {
                            let rhs_base = rhs
                                .split('<')
                                .next()
                                .unwrap_or(rhs)
                                .trim()
                                .trim_end_matches('?');
                            let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                            if !rhs_simple.is_empty() {
                                push_sorted(
                                    self.subtypes_by_super
                                        .entry(rhs_simple.to_string())
                                        .or_default(),
                                    did,
                                );
                                for imp in &f.summary.imports {
                                    if imp.alias.as_deref() == Some(rhs_simple) {
                                        let target_simple =
                                            imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                        if target_simple != rhs_simple {
                                            push_sorted(
                                                self.subtypes_by_super
                                                    .entry(target_simple.to_string())
                                                    .or_default(),
                                                did,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                    for sup in &decl.supertypes {
                        let simple = sup.rsplit('.').next().unwrap_or(sup);
                        push_sorted(
                            self.subtypes_by_super
                                .entry(simple.to_string())
                                .or_default(),
                            did,
                        );
                        // Also index under the real imported simple name when inheriting via an import alias
                        // (`import com.a.BaseRepo as BR; class Impl : BR`)!
                        for imp in &f.summary.imports {
                            if imp.alias.as_deref() == Some(simple) {
                                let target_simple =
                                    imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                if target_simple != simple {
                                    push_sorted(
                                        self.subtypes_by_super
                                            .entry(target_simple.to_string())
                                            .or_default(),
                                        did,
                                    );
                                }
                            }
                        }
                    }
                }
            }

            for occ in &f.summary.occurrences {
                self.ident_to_files
                    .entry(occ.name)
                    .or_default()
                    .insert(f.id);
            }

            for imp in &f.summary.imports {
                if imp.alias.is_some() {
                    let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                    self.alias_to_files
                        .entry(target.to_string())
                        .or_default()
                        .insert(f.id);
                }
            }
            if let Some(fqn) = file_facade_fqn(f) {
                self.facade_to_files.entry(fqn).or_default().push(f.id);
            }
        }

        for f in &self.files {
            if !indexes_workspace_symbols(f) {
                continue;
            }
            for (idx, d) in f.summary.decls.iter().enumerate() {
                if !is_symbol_search_decl(d) {
                    continue;
                }
                self.symbol_index.insert(
                    DeclId {
                        file: f.id,
                        idx: idx as u32,
                    },
                    &d.name,
                );
            }
        }

        self.completion_index.rebuild_from(
            &self.name_to_decls,
            &self.pkg_to_decls,
            &self.extension_by_name,
            &self.fqn_to_decls,
            &self.files,
        );

        self.last_stats = IndexStats {
            module_count: self.project.modules.len(),
            file_count: ws_file_count,
            decl_count,
            occurrence_count: occ_count,
            binary_class_count: self.binary.classes.len(),
            android_resource_count: self.android_res.len(),
            cache_hits: self.last_stats.cache_hits,
            parsed_fresh: self.last_stats.parsed_fresh,
        };
    }

    /// Rebuild the synthesized binary surface (`BuildConfig`, ViewBinding `*Binding`, Compose
    /// `Res`) from the current Android/Compose resource indexes.
    ///
    /// Startup synthesis runs once; without this an incremental XML edit leaves the binary index
    /// frozen at its startup state while `android_res` moves on, so a long-lived session diverges
    /// from a restart (#285). Idempotent: dropping the previous synthesized classes and re-running
    /// the exact startup synthesis yields the same index as a fresh build.
    pub fn refresh_android_synthesis(&mut self) {
        self.refresh_synthesis_inner();
    }

    /// Refresh synthesis while treating `text` as the buffer text for `path` (and, when
    /// `text` is `None`, ignoring any open-buffer overlay for it). This is the same overlay the
    /// Android resource index is updated from, so `R` and the synthesized bindings can never
    /// disagree after an unsaved edit (#344).
    pub fn refresh_android_synthesis_with_overlay(&mut self, path: &Path, text: Option<&str>) {
        let canon = canonicalize_best_effort(path);
        let previous = self.path_text_overlays.remove(&canon);
        if let Some(text) = text {
            self.path_text_overlays
                .insert(canon.clone(), text.to_string());
        }
        self.refresh_synthesis_inner();
        match previous {
            Some(prev) => {
                self.path_text_overlays.insert(canon, prev);
            }
            None => {
                self.path_text_overlays.remove(&canon);
            }
        }
    }

    /// Cheap content signature of the synthesized class set. Rebuilding every binary map
    /// (dedup, JVM member merge, sort of 46k classes) is far more expensive than synthesis
    /// itself, so it only runs when this actually changes (#384).
    fn synthesized_classes_signature(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut count = 0usize;
        for class in self
            .binary
            .classes
            .iter()
            .filter(|c| c.jar_id == SYNTHESIZED_JAR_ID)
        {
            hash_binary_class(class, &mut hasher);
            count += 1;
        }
        count.hash(&mut hasher);
        hasher.finish()
    }

    fn refresh_synthesis_inner(&mut self) {
        self.binary
            .classes
            .retain(|c| c.jar_id != SYNTHESIZED_JAR_ID);
        self.synthesize_android_binaries();
        let signature = self.synthesized_classes_signature();
        if self.synthesis.classes_signature != Some(signature) {
            #[cfg(test)]
            SYNTHESIS_MAP_REBUILDS.with(|count| count.set(count.get() + 1));
            self.binary.rebuild_maps();
            // `rebuild_maps` dedupes FQNs and merges JVM members, so the pre-rebuild
            // signature only describes the maps it built when the rebuild was a no-op.
            // Otherwise keep no signature: the next identical refresh must rebuild again
            // instead of trusting a signature for a class list that no longer exists (#477).
            let rebuilt = self.synthesized_classes_signature();
            self.synthesis.classes_signature = if rebuilt == signature {
                Some(signature)
            } else {
                None
            };
        }
    }

    /// Incrementally update a single open/edited file in the index without re-indexing the workspace.
    /// External/cached library files are kept isolated (`is_external = true`) and never pollute workspace tables.
    pub fn update_file(&mut self, path: &Path, content: &str) -> Option<FileId> {
        // Register the new summary's names before releasing the old ones so a name shared
        // by both contents is never recycled in between.
        let intern_guard = InternGuard::begin();
        let canon = canonicalize_best_effort(path);
        let new_summary = parse_file(&canon, content)?;
        retain_summary_symbols(&new_summary);
        let is_external = self.is_external_path(&canon);

        // Startup discovery inserts the walked (possibly symlinked) path while edits arrive
        // canonicalized: accept the raw key too so one file never gets two FileIds.
        let mut completion_updated = false;
        let (file_id, tables_already_current) = if let Some(&fid) = self
            .path_to_file
            .get(&canon)
            .or_else(|| self.path_to_file.get(path))
        {
            let old = &self.files[fid.0 as usize];
            let was_workspace = !old.is_external && !old.is_deleted;
            let reusable = !old.is_external
                && !is_external
                && !old.is_deleted
                && can_reuse_table_postings(&old.summary, &new_summary)
                && summary_facade_fqn(&old.path, &old.summary)
                    == summary_facade_fqn(&canon, &new_summary);
            if reusable {
                self.reuse_file_table_postings(fid, &new_summary);
            } else if was_workspace {
                // Batch-diff the completion postings by DeclId slot: a one-declaration
                // edit touches one slot instead of removing and reinserting every
                // declaration in the file (#488). A transition to external only removes.
                if is_external {
                    self.completion_index.remove_file_decls(
                        fid,
                        &self.files[fid.0 as usize].summary.package,
                        &self.files[fid.0 as usize].summary.decls,
                    );
                } else {
                    self.completion_index.replace_file_decls(
                        fid,
                        &self.files[fid.0 as usize].summary.package,
                        &self.files[fid.0 as usize].summary.decls,
                        &new_summary.package,
                        &new_summary.decls,
                    );
                }
                completion_updated = true;
                self.remove_file_from_tables(fid);
            }
            release_summary_symbols(&self.files[fid.0 as usize].summary);
            self.files[fid.0 as usize].is_deleted = false;
            self.files[fid.0 as usize].is_external = is_external;
            self.files[fid.0 as usize].summary = new_summary;
            (fid, reusable)
        } else {
            let fid = FileId(self.files.len() as u32);
            // Keep the startup classification for known sources; files outside the
            // declared source roots (open scratch files, external stubs) fall back to
            // the previous path-based inference.
            let (module_id, source_set, is_generated) = self
                .classify_canonical_source_path(&canon)
                .unwrap_or_else(|| {
                    (
                        self.project.module_for_path(&canon).unwrap_or(ModuleId(0)),
                        infer_source_set_kind(&canon),
                        false,
                    )
                });
            self.files.push(IndexedFile {
                id: fid,
                path: canon.clone(),
                module_id,
                source_set,
                is_generated,
                is_external,
                is_deleted: false,
                summary: new_summary,
            });
            self.path_to_file.insert(canon.clone(), fid);
            self.path_to_file.insert(path.to_path_buf(), fid);
            (fid, false)
        };

        if !tables_already_current && !self.files[file_id.0 as usize].is_external {
            self.insert_file_into_tables(file_id);
            if !completion_updated {
                // New file, or one that was external/deleted before this edit: nothing of
                // it was in the completion index, so index all of its declarations.
                self.completion_index.insert_file_decls(
                    file_id,
                    &self.files[file_id.0 as usize].summary.package,
                    &self.files[file_id.0 as usize].summary.decls,
                );
            }
        }
        // The caller just told us this is the current content: keep it as the text overlay so
        // resolvers never pair the new summary's spans with stale on-disk text (#138/#139).
        self.text_overlays.insert(file_id, content.to_string());
        drop(intern_guard);
        Some(file_id)
    }

    /// Refresh only the file-level occurrence postings for an edit whose declaration-derived
    /// postings are unchanged (`can_reuse_table_postings`). The result is identical to a full
    /// remove/insert, without touching every per-declaration posting on each keystroke.
    fn reuse_file_table_postings(&mut self, fid: FileId, new_summary: &ParsedFileSummary) {
        let old_names: FxHashSet<Symbol> = self.files[fid.0 as usize]
            .summary
            .occurrences
            .iter()
            .map(|occ| occ.name)
            .collect();
        let new_names: FxHashSet<Symbol> = new_summary.occurrences.iter().map(|occ| occ.name).collect();
        for name in old_names.difference(&new_names) {
            if let Some(files) = self.ident_to_files.get_mut(name) {
                files.remove(&fid);
                if files.is_empty() {
                    self.ident_to_files.remove(name);
                }
            }
        }
        for name in new_names.difference(&old_names) {
            self.ident_to_files.entry(*name).or_default().insert(fid);
        }
        #[cfg(test)]
        INCREMENTAL_TABLE_UPDATES.with(|count| count.set(count.get() + 1));
    }

    /// Remove a deleted file's declarations and occurrences from all lookup tables.
    pub fn remove_file(&mut self, path: &Path) {
        let canon = canonicalize_best_effort(path);
        let Some(&fid) = self
            .path_to_file
            .get(&canon)
            .or_else(|| self.path_to_file.get(path))
        else {
            return;
        };
        if !self.files[fid.0 as usize].is_external && !self.files[fid.0 as usize].is_deleted {
            self.completion_index.remove_file_decls(
                fid,
                &self.files[fid.0 as usize].summary.package,
                &self.files[fid.0 as usize].summary.decls,
            );
            self.remove_file_from_tables(fid);
        }
        release_summary_symbols(&self.files[fid.0 as usize].summary);
        self.files[fid.0 as usize].is_deleted = true;
        self.text_overlays.remove(&fid);
        self.files[fid.0 as usize].summary = ParsedFileSummary {
            language: SourceLanguage::Kotlin,
            package: String::new(),
            imports: Vec::new(),
            decls: Vec::new(),
            occurrences: Vec::new(),
            locals: Vec::new(),
            smart_casts: Vec::new(),
            has_non_ascii: false,
            jvm_name_annotations: Vec::new(),
            labels: Vec::new(),
            call_arg_type_hints: Vec::new(),
            where_bound_spans: Vec::new(),
        };
        // A file can be indexed under several spellings (canonical path plus the caller's
        // raw path, e.g. a symlinked root or a `..` segment). Drop every key that still
        // points at the tombstone, otherwise `file_id_for_path(alias)` hands out a dead id
        // and every query on it silently returns None (#422).
        self.path_to_file.retain(|_, v| *v != fid);
    }

    /// Remove every indexed file under `prefix` (inclusive when `prefix` is a file).
    ///
    /// Watched-file notifications name a directory when a whole tree is deleted, but
    /// `remove_file` only matches the exact path, so a subtree would stay resolvable until
    /// restart (#422). Open buffers are deliberately kept: the client still owns the
    /// document and `didClose` removes it once it is gone from disk.
    pub fn remove_tree(&mut self, prefix: &Path) {
        let canon = canonicalize_best_effort(prefix);
        let mut victims: Vec<FileId> = self
            .path_to_file
            .iter()
            .filter(|(p, _)| p.starts_with(&canon) || p.starts_with(prefix))
            .map(|(_, fid)| *fid)
            .collect();
        victims.sort_unstable_by_key(|f| f.0);
        victims.dedup();
        for fid in victims {
            if self.text_overlays.contains_key(&fid) {
                continue;
            }
            let path = self.files[fid.0 as usize].path.clone();
            self.remove_file(&path);
        }
    }

    fn remove_file_from_tables(&mut self, fid: FileId) {
        let old = &self.files[fid.0 as usize];
        if let Some(fqn) = file_facade_fqn(old) {
            if let Some(v) = self.facade_to_files.get_mut(&fqn) {
                v.retain(|f| *f != fid);
                if v.is_empty() {
                    self.facade_to_files.remove(&fqn);
                }
            }
        }
        for (idx, decl) in old.summary.decls.iter().enumerate() {
            let did = DeclId {
                file: fid,
                idx: idx as u32,
            };
            if let Some(v) = self.fqn_to_decls.get_mut(&decl.fqn) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.fqn_to_decls.remove(&decl.fqn);
                }
            }
            if let Some(v) = self.name_to_decls.get_mut(&decl.name) {
                v.retain(|d| *d != did);
                if v.is_empty() {
                    self.name_to_decls.remove(&decl.name);
                }
            }
            if decl.parent_idx.is_none() {
                let key = (old.summary.package.clone(), decl.name.clone());
                if let Some(v) = self.pkg_to_decls.get_mut(&key) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        self.pkg_to_decls.remove(&key);
                    }
                }
            } else if let Some(pidx) = decl.parent_idx {
                self.members_by_parent.remove(&DeclId {
                    file: fid,
                    idx: pidx,
                });
            }
            if decl.modifiers.is_extension {
                if let Some(v) = self.extension_by_name.get_mut(&decl.name) {
                    v.retain(|d| *d != did);
                    if v.is_empty() {
                        self.extension_by_name.remove(&decl.name);
                    }
                }
            }
            if decl.kind.is_type() {
                let mut keys_to_remove: Vec<String> = Vec::new();
                if decl.kind == DeclKind::TypeAlias {
                    if let Some(ref rhs) = decl.return_type {
                        let rhs_base = rhs
                            .split('<')
                            .next()
                            .unwrap_or(rhs)
                            .trim()
                            .trim_end_matches('?');
                        let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                        if !rhs_simple.is_empty() {
                            keys_to_remove.push(rhs_simple.to_string());
                            for imp in &old.summary.imports {
                                if imp.alias.as_deref() == Some(rhs_simple) {
                                    let target_simple =
                                        imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                    keys_to_remove.push(target_simple.to_string());
                                }
                            }
                        }
                    }
                }
                for sup in &decl.supertypes {
                    let simple = sup.rsplit('.').next().unwrap_or(sup);
                    keys_to_remove.push(simple.to_string());
                    for imp in &old.summary.imports {
                        if imp.alias.as_deref() == Some(simple) {
                            let target_simple = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                            keys_to_remove.push(target_simple.to_string());
                        }
                    }
                }
                for key in keys_to_remove {
                    if let Some(v) = self.subtypes_by_super.get_mut(&key) {
                        v.retain(|d| *d != did);
                        if v.is_empty() {
                            self.subtypes_by_super.remove(&key);
                        }
                    }
                }
            }
        }
        if indexes_workspace_symbols(old) {
            for (idx, d) in old.summary.decls.iter().enumerate() {
                if is_symbol_search_decl(d) {
                    let did = DeclId {
                        file: fid,
                        idx: idx as u32,
                    };
                    self.symbol_index.remove(did);
                    self.symbol_index.remove_name(did, &d.name);
                }
            }
        }
        for occ in &old.summary.occurrences {
            if let Some(set) = self.ident_to_files.get_mut(&occ.name) {
                set.remove(&fid);
                if set.is_empty() {
                    self.ident_to_files.remove(&occ.name);
                }
            }
        }
        for imp in &old.summary.imports {
            if imp.alias.is_some() {
                let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                if let Some(set) = self.alias_to_files.get_mut(target) {
                    set.remove(&fid);
                    if set.is_empty() {
                        self.alias_to_files.remove(target);
                    }
                }
            }
        }
    }

    fn insert_file_into_tables(&mut self, fid: FileId) {
        let f = &self.files[fid.0 as usize];
        for (idx, decl) in f.summary.decls.iter().enumerate() {
            let did = DeclId {
                file: fid,
                idx: idx as u32,
            };
            push_sorted(self.fqn_to_decls.entry(decl.fqn.clone()).or_default(), did);
            push_sorted(self.name_to_decls.entry(decl.name.clone()).or_default(), did);
            if decl.parent_idx.is_none() {
                push_sorted(
                    self.pkg_to_decls
                        .entry((f.summary.package.clone(), decl.name.clone()))
                        .or_default(),
                    did,
                );
            } else if let Some(pidx) = decl.parent_idx {
                push_sorted(
                    self.members_by_parent
                        .entry(DeclId {
                            file: fid,
                            idx: pidx,
                        })
                        .or_default(),
                    did,
                );
            }
            if decl.modifiers.is_extension {
                push_sorted(
                    self.extension_by_name
                        .entry(decl.name.clone())
                        .or_default(),
                    did,
                );
            }
            if decl.kind.is_type() {
                if decl.kind == DeclKind::TypeAlias {
                    if let Some(ref rhs) = decl.return_type {
                        let rhs_base = rhs
                            .split('<')
                            .next()
                            .unwrap_or(rhs)
                            .trim()
                            .trim_end_matches('?');
                        let rhs_simple = rhs_base.rsplit('.').next().unwrap_or(rhs_base);
                        if !rhs_simple.is_empty() {
                            push_sorted(
                                self.subtypes_by_super
                                    .entry(rhs_simple.to_string())
                                    .or_default(),
                                did,
                            );
                            for imp in &f.summary.imports {
                                if imp.alias.as_deref() == Some(rhs_simple) {
                                    let target_simple =
                                        imp.path.rsplit('.').next().unwrap_or(&imp.path);
                                    if target_simple != rhs_simple {
                                        push_sorted(
                                            self.subtypes_by_super
                                                .entry(target_simple.to_string())
                                                .or_default(),
                                            did,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                for sup in &decl.supertypes {
                    let simple = sup.rsplit('.').next().unwrap_or(sup);
                    push_sorted(
                        self.subtypes_by_super
                            .entry(simple.to_string())
                            .or_default(),
                        did,
                    );
                    for imp in &f.summary.imports {
                        if imp.alias.as_deref() == Some(simple) {
                            let target_simple = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                            if target_simple != simple {
                                push_sorted(
                                    self.subtypes_by_super
                                        .entry(target_simple.to_string())
                                        .or_default(),
                                    did,
                                );
                            }
                        }
                    }
                }
            }
        }

        if indexes_workspace_symbols(f) {
            for (idx, d) in f.summary.decls.iter().enumerate() {
                if is_symbol_search_decl(d) {
                    self.symbol_index.insert(
                        DeclId {
                            file: fid,
                            idx: idx as u32,
                        },
                        &d.name,
                    );
                }
            }
        }
        for occ in &f.summary.occurrences {
            self.ident_to_files.entry(occ.name).or_default().insert(fid);
        }
        for imp in &f.summary.imports {
            if imp.alias.is_some() {
                let target = imp.path.rsplit('.').next().unwrap_or(&imp.path);
                self.alias_to_files
                    .entry(target.to_string())
                    .or_default()
                    .insert(fid);
            }
        }
        if let Some(fqn) = file_facade_fqn(f) {
            push_sorted(self.facade_to_files.entry(fqn).or_default(), fid);
        }
    }

    /// Replace the binary classpath tables and invalidate every cached fast-path key.
    ///
    /// The key installed in `knav-binary` identifies a scope by allocation address, and a
    /// rebuild frees the old `Arc`s. Bumping the generation makes every key derived from the
    /// new tables differ from the old one even if the allocator reuses an address (#534).
    fn set_jar_classpath(
        &mut self,
        module_jars: Vec<Arc<JarSet>>,
        build_script_jars: Arc<JarSet>,
    ) {
        self.module_jars = module_jars;
        self.build_script_jars = build_script_jars;
        self.jar_scope_generation = self.jar_scope_generation.wrapping_add(1);
    }

    /// The classpath scope for `id`'s module (#490).
    ///
    /// An empty module set means "unknown" (single-module or Bazel workspace): `None` keeps the
    /// historical global binary lookup, so no class becomes unresolvable.
    pub fn jar_scope_for(&self, id: FileId) -> Option<JarScope> {
        let file = self.files.get(id.0 as usize)?;
        let jars = self.module_jars.get(file.module_id.0 as usize)?;
        if jars.is_empty() {
            return None;
        }
        Some(JarScope {
            preferred: jars.clone(),
            build_script_only: self.build_script_jars.clone(),
        })
    }

    /// Install `id`'s module classpath for the binary lookups that follow (#490).
    ///
    /// Accessors run millions of times per reference query, so the common case (the module's
    /// scope is already installed) must not build a [`JarScope`] or touch an `Arc` refcount.
    /// The key is the module's `Arc` address plus the classpath generation: identical while
    /// the module classpath is unchanged, different after any rebuild - even when the
    /// allocator hands the new sets the old addresses (#534).
    #[inline]
    fn enter_binary_scope(&self, id: FileId) {
        // Inside an explicit scope guard the scanned file owns the classpath. A lookup reached
        // through a declaration from another module must not silently re-rank it (#533).
        if BINARY_SCOPE_PIN.with(|depth| depth.get() > 0) {
            return;
        }
        let Some(file) = self.files.get(id.0 as usize) else {
            return;
        };
        let Some(jars) = self.module_jars.get(file.module_id.0 as usize) else {
            knav_binary::set_jar_scope(None);
            return;
        };
        let key = (
            Arc::as_ptr(jars) as usize,
            self.jar_scope_generation as usize,
        );
        knav_binary::set_jar_scope_if(key, || self.jar_scope_for(id));
    }

    /// Run `f` with `id`'s module classpath installed, restoring the previous scope afterwards.
    ///
    /// This is the RAII form of [`Self::enter_binary_scope`]: the thread-local scope never leaks
    /// into the next operation (#503).
    pub fn with_binary_scope<R>(&self, id: FileId, f: impl FnOnce() -> R) -> R {
        let _guard = self.binary_scope_guard(id);
        f()
    }

    /// RAII guard installing `id`'s module classpath for the current thread.
    ///
    /// While the guard is alive the accessors keep that scope even when they inspect a
    /// declaration from another module. Re-installing an unchanged scope is free, so a guard
    /// can wrap every file scan and every nested occurrence chunk (#503, #533).
    pub fn binary_scope_guard(&self, id: FileId) -> BinaryScopeGuard {
        let pin = BinaryScopePin::enter();
        let scope = self.jar_scope_for(id);
        let unchanged = {
            let current = knav_binary::current_jar_scope();
            match (current.as_ref(), scope.as_ref()) {
                (None, None) => true,
                (Some(current), Some(scope)) => {
                    Arc::ptr_eq(&current.preferred, &scope.preferred)
                        && Arc::ptr_eq(&current.build_script_only, &scope.build_script_only)
                }
                _ => false,
            }
        };
        let scope = if unchanged {
            None
        } else {
            Some(knav_binary::scoped_jar_scope(scope))
        };
        BinaryScopeGuard { _scope: scope, _pin: pin }
    }

    /// RAII form of [`Self::enter_binary_scope`] for a declaration's file.
    pub fn with_binary_scope_of_decl<R>(&self, id: DeclId, f: impl FnOnce() -> R) -> R {
        self.with_binary_scope(id.file, f)
    }

    pub fn file(&self, id: FileId) -> &IndexedFile {
        self.enter_binary_scope(id);
        &self.files[id.0 as usize]
    }

    /// Store the current buffer text for an open document (unsaved edits included).
    pub fn set_text_overlay(&mut self, id: FileId, text: String) {
        self.text_overlays.insert(id, text);
    }

    /// Drop the overlay so subsequent reads see on-disk text again.
    pub fn clear_text_overlay(&mut self, id: FileId) {
        self.text_overlays.remove(&id);
    }

    /// Store the current buffer text for an open non-source document (Android XML).
    pub fn set_path_text_overlay(&mut self, path: &Path, text: String) {
        self.path_text_overlays
            .insert(canonicalize_best_effort(path), text);
    }

    /// Drop a non-source document overlay so subsequent reads see on-disk text again.
    pub fn clear_path_text_overlay(&mut self, path: &Path) {
        self.path_text_overlays
            .remove(&canonicalize_best_effort(path));
    }

    pub fn has_path_text_overlay(&self, path: &Path) -> bool {
        self.path_text_overlays
            .contains_key(&canonicalize_best_effort(path))
    }

    pub fn path_text_overlay(&self, path: &Path) -> Option<&str> {
        self.path_text_overlays
            .get(&canonicalize_best_effort(path))
            .map(String::as_str)
    }

    /// Source text for a non-source path (Android XML): the unsaved buffer overlay when
    /// present, otherwise the file on disk. Never returns stale disk text for an overlay.
    pub fn path_text(&self, path: &Path) -> Option<Cow<'_, str>> {
        let canon = canonicalize_best_effort(path);
        if let Some(text) = self.path_text_overlays.get(&canon) {
            return Some(Cow::Borrowed(text.as_str()));
        }
        std::fs::read_to_string(&canon).ok().map(Cow::Owned)
    }

    /// Source text for `id`: the unsaved buffer overlay when present, otherwise the file on disk.
    /// Never returns stale disk text for a document with an overlay.
    pub fn file_text(&self, id: FileId) -> Option<Cow<'_, str>> {
        if let Some(text) = self.text_overlays.get(&id) {
            return Some(Cow::Borrowed(text.as_str()));
        }
        let file = self.get_file(id)?;
        std::fs::read_to_string(&file.path).ok().map(Cow::Owned)
    }

    pub fn get_file(&self, id: FileId) -> Option<&IndexedFile> {
        self.enter_binary_scope(id);
        self.files.get(id.0 as usize)
    }

    pub fn decl(&self, id: DeclId) -> &DeclSummary {
        // A binary lookup reached through this declaration must be ranked against *its* module
        // classpath, not whichever file happened to be read last (#503).
        self.enter_binary_scope(id.file);
        &self.files[id.file.0 as usize].summary.decls[id.idx as usize]
    }

    pub fn get_decl(&self, id: DeclId) -> Option<&DeclSummary> {
        self.enter_binary_scope(id.file);
        self.files
            .get(id.file.0 as usize)?
            .summary
            .decls
            .get(id.idx as usize)
    }

    pub fn file_id_for_path(&self, path: &Path) -> Option<FileId> {
        if let Some(&fid) = self.path_to_file.get(path) {
            return Some(fid);
        }
        let canon = canonicalize_best_effort(path);
        self.path_to_file.get(&canon).copied()
    }

    pub fn members_of(&self, parent: DeclId) -> &[DeclId] {
        self.members_by_parent
            .get(&parent)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn direct_subtypes_of(&self, type_name: &str) -> &[DeclId] {
        self.subtypes_by_super
            .get(type_name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// Fuzzy search across all workspace declarations for `workspace/symbol` (never returns external files).
    ///
    /// Candidate declarations are narrowed with the per-byte bitset index and only the best
    /// `limit` matches are kept in a bounded heap, so a query that cannot match returns without
    /// visiting every declaration and no full match vector is ever sorted.
    pub fn search_symbols(&self, query: &str, limit: usize) -> Vec<(DeclId, i32)> {
        if limit == 0 {
            return Vec::new();
        }
        let raw = query.trim();
        if let Some((owner, member)) = raw.rsplit_once('.') {
            if !owner.is_empty() && !member.is_empty() {
                return self.search_symbols_qualified(raw, owner, member, limit);
            }
        }
        let q = raw.to_ascii_lowercase();
        let q_bytes = q.as_bytes();

        // Prefix fast path: every prefix match scores at least `800 - name_len` while a
        // subsequence-only match can score at most `200 + 5 * query_len`. When the prefix
        // range alone fills the limit and its worst score still beats that bound, the
        // answer is exactly the prefix range and the rest of the workspace can be skipped.
        if !q_bytes.is_empty() {
            // A substring match at offset 1 scores `500 - 2 - candidate_len`, i.e. at most
            // `497 - query_len` (offset 1 forces at least one extra candidate byte). The
            // subsequence-only bound is `200 + 5 * query_len`; the fast path may only skip
            // the full scan when the prefix range's worst score beats both.
            let max_fuzzy = (497 - q_bytes.len() as i32).max(200 + 5 * q_bytes.len() as i32);
            let mut prefix_heap = SymbolHeap::new();
            let mut prefix_count = 0usize;
            let mut prefix_min = i32::MAX;
            let range = self.symbol_index.by_name.range::<str, _>((
                std::ops::Bound::Included(q.as_str()),
                std::ops::Bound::Unbounded,
            ));
            for (name, dids) in range {
                if !name.starts_with(q.as_str()) {
                    break;
                }
                let Some(score) = fuzzy_score_ascii(name, q_bytes) else {
                    continue;
                };
                prefix_min = prefix_min.min(score);
                for &did in dids {
                    prefix_count += 1;
                    push_bounded_symbol(&mut prefix_heap, did, score, limit);
                }
            }
            if prefix_count >= limit && prefix_min > max_fuzzy {
                return drain_symbol_heap(prefix_heap);
            }
        }

        if q_bytes.is_empty() {
            let mut heap = SymbolHeap::new();
            for &did in &self.symbol_index.slots {
                let d = self.decl(did);
                push_bounded_symbol(
                    &mut heap,
                    did,
                    if d.parent_idx.is_none() { 10 } else { 1 },
                    limit,
                );
            }
            return drain_symbol_heap(heap);
        }

        match self.symbol_index.candidates(q_bytes) {
            Some(bits) => {
                let candidate_count: u32 = bits.iter().map(|w| w.count_ones()).sum();
                let heap = if candidate_count as usize > 4096 {
                    bits.par_iter()
                        .enumerate()
                        .fold(SymbolHeap::new, |mut heap, (wi, &word)| {
                            let mut word = word;
                            while word != 0 {
                                let bit = word.trailing_zeros() as usize;
                                word &= word - 1;
                                let slot = wi * 64 + bit;
                                let Some(&did) = self.symbol_index.slots.get(slot) else {
                                    continue;
                                };
                                let d = self.decl(did);
                                if let Some(score) = fuzzy_score_ascii(&d.name, q_bytes) {
                                    push_bounded_symbol(&mut heap, did, score, limit);
                                }
                            }
                            heap
                        })
                        .reduce(SymbolHeap::new, |mut a, b| {
                            for Reverse((score, _, _, did)) in b {
                                push_bounded_symbol(&mut a, did, score, limit);
                            }
                            a
                        })
                } else {
                    let mut heap = SymbolHeap::new();
                    for (wi, mut word) in bits.into_iter().enumerate() {
                        while word != 0 {
                            let bit = word.trailing_zeros() as usize;
                            word &= word - 1;
                            let slot = wi * 64 + bit;
                            let Some(&did) = self.symbol_index.slots.get(slot) else {
                                continue;
                            };
                            let d = self.decl(did);
                            if let Some(score) = fuzzy_score_ascii(&d.name, q_bytes) {
                                push_bounded_symbol(&mut heap, did, score, limit);
                            }
                        }
                    }
                    heap
                };
                drain_symbol_heap(heap)
            }
            None => {
                // Query made only of non-ASCII bytes: no usable posting lists, fall back to a scan.
                let mut heap = SymbolHeap::new();
                for &did in &self.symbol_index.slots {
                    let d = self.decl(did);
                    if let Some(score) = fuzzy_score_ascii(&d.name, q_bytes) {
                        push_bounded_symbol(&mut heap, did, score, limit);
                    }
                }
                drain_symbol_heap(heap)
            }
        }
    }

    /// Qualified `workspace/symbol` queries (#248): `Class.member` and fully-qualified
    /// names pasted from Copy Reference (`a.b.C.member`).
    ///
    /// The owner part selects candidate type declarations (exact FQN, simple name, or
    /// case-insensitive FQN suffix) and only their members are scored, so a member name
    /// shared by unrelated types cannot leak across owners. Companion members are reachable
    /// through the enclosing type name. When the owner is not a declaration (a package, for
    /// example) the query falls back to an FQN-suffix match so package-qualified top-level
    /// declarations still resolve.
    fn search_symbols_qualified(
        &self,
        query: &str,
        owner: &str,
        member: &str,
        limit: usize,
    ) -> Vec<(DeclId, i32)> {
        let query_lower = query.to_ascii_lowercase();
        let member_lower = member.to_ascii_lowercase();
        let member_bytes = member_lower.as_bytes();
        // `(declaration, exact FQN match)` candidates gathered before scoring so the
        // FQN-suffix fallback can observe whether the owner produced any members.
        let mut candidates: Vec<(DeclId, bool)> = Vec::new();
        for owner_did in self.qualified_owner_decls(owner) {
            for &member_did in self.members_of(owner_did) {
                if self.is_workspace_symbol(member_did) {
                    candidates.push((member_did, false));
                }
                if self.decl(member_did).kind == DeclKind::CompanionObject {
                    for &companion_member in self.members_of(member_did) {
                        if self.is_workspace_symbol(companion_member) {
                            candidates.push((companion_member, false));
                        }
                    }
                }
            }
        }

        if candidates.is_empty() {
            let boundary = format!(".{query_lower}");
            for (fqn, dids) in &self.fqn_to_decls {
                let fqn_lower = fqn.to_ascii_lowercase();
                let exact = fqn_lower == query_lower;
                if !exact && !fqn_lower.ends_with(&boundary) {
                    continue;
                }
                for &did in dids {
                    if self.is_workspace_symbol(did) {
                        candidates.push((did, exact));
                    }
                }
            }
        }

        let mut best: FxHashMap<DeclId, i32> = FxHashMap::default();
        for (did, exact_fqn) in candidates {
            let d = self.decl(did);
            let Some(score) = fuzzy_score_ascii(&d.name, member_bytes) else {
                continue;
            };
            let score = score + if exact_fqn { 500 } else { 300 };
            best.entry(did)
                .and_modify(|s| *s = (*s).max(score))
                .or_insert(score);
        }

        let mut heap = SymbolHeap::new();
        for (did, score) in best {
            push_bounded_symbol(&mut heap, did, score, limit);
        }
        drain_symbol_heap(heap)
    }

    /// Whether `did` is surfaced by `workspace/symbol`: workspace (not generated/external/
    /// tombstoned) files only, and never companion or anonymous objects (#475).
    fn is_workspace_symbol(&self, did: DeclId) -> bool {
        indexes_workspace_symbols(self.file(did.file)) && is_symbol_search_decl(self.decl(did))
    }

    /// Owner declarations for a qualified query, deduplicated and sorted for determinism.
    fn qualified_owner_decls(&self, owner: &str) -> Vec<DeclId> {
        let owner_lower = owner.to_ascii_lowercase();
        let mut owners: Vec<DeclId> = Vec::new();
        if let Some(ds) = self.fqn_to_decls.get(owner) {
            owners.extend_from_slice(ds);
        }
        if !owner.contains('.') {
            // `completion_index.names` is keyed by the lowercased simple name, so it unions
            // every `Foo`/`FOO` bucket deterministically instead of returning whichever
            // `FxHashMap` entry happens to iterate first (#475).
            for &did in self
                .completion_index
                .names
                .get(owner_lower.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[])
            {
                if self.decl(did).kind.is_type() {
                    owners.push(did);
                }
            }
        }
        if owners.is_empty() && owner.contains('.') {
            let suffix = format!(".{owner_lower}");
            for (fqn, ds) in &self.fqn_to_decls {
                let fqn_lower = fqn.to_ascii_lowercase();
                if fqn_lower == owner_lower || fqn_lower.ends_with(&suffix) {
                    owners.extend_from_slice(ds);
                }
            }
        }
        owners.sort_unstable();
        owners.dedup();
        owners
    }
}

impl Drop for WorkspaceIndex {
    fn drop(&mut self) {
        // Release this index's ownership of the process-global interner so a long-lived
        // process can reclaim names after a workspace is closed or rebuilt (#212).
        for f in &self.files {
            release_summary_symbols(&f.summary);
        }
    }
}

type SymbolHeap = BinaryHeap<Reverse<(i32, Reverse<u32>, Reverse<u32>, DeclId)>>;

fn push_bounded_symbol(heap: &mut SymbolHeap, did: DeclId, score: i32, limit: usize) {
    let key = (score, Reverse(did.file.0), Reverse(did.idx), did);
    if heap.len() < limit {
        heap.push(Reverse(key));
    } else if let Some(Reverse(worst)) = heap.peek() {
        if key > *worst {
            heap.pop();
            heap.push(Reverse(key));
        }
    }
}

fn drain_symbol_heap(heap: SymbolHeap) -> Vec<(DeclId, i32)> {
    let mut matches: Vec<(DeclId, i32)> = heap
        .into_iter()
        .map(|Reverse((score, _, _, did))| (did, score))
        .collect();
    matches.sort_by(|a, b| {
        b.1.cmp(&a.1)
            .then_with(|| a.0.file.0.cmp(&b.0.file.0))
            .then_with(|| a.0.idx.cmp(&b.0.idx))
    });
    matches
}

/// Zero-allocation ASCII case-insensitive fuzzy scorer.
fn fuzzy_score_ascii(candidate: &str, query_lower: &[u8]) -> Option<i32> {
    let cb = candidate.as_bytes();
    if cb.len() == query_lower.len()
        && cb
            .iter()
            .zip(query_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return Some(1000);
    }
    if cb.len() >= query_lower.len()
        && cb[..query_lower.len()]
            .iter()
            .zip(query_lower)
            .all(|(a, b)| a.to_ascii_lowercase() == *b)
    {
        return Some(800 - cb.len() as i32);
    }
    if query_lower.len() <= cb.len() {
        for start in 0..=cb.len() - query_lower.len() {
            if cb[start..start + query_lower.len()]
                .iter()
                .zip(query_lower)
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
            {
                return Some(500 - start as i32 * 2 - cb.len() as i32);
            }
        }
    }
    let mut qi = 0usize;
    let mut score = 200;
    for &b in cb {
        if qi < query_lower.len() && b.to_ascii_lowercase() == query_lower[qi] {
            qi += 1;
            score += 5;
        }
    }
    if qi == query_lower.len() {
        Some(score - cb.len() as i32)
    } else {
        None
    }
}

struct RawSourceFile {
    path: PathBuf,
    module_id: ModuleId,
    source_set: SourceSetKind,
    is_generated: bool,
}

fn collect_workspace_files(project: &WorkspaceModel) -> Vec<RawSourceFile> {
    let source_dirs = project.all_source_dirs();
    let per_dir: Vec<Vec<RawSourceFile>> = source_dirs
        .par_iter()
        .map(|(mod_id, ss_kind, dir, is_gen)| {
            let mut local = Vec::new();
            for entry in WalkDir::new(dir).into_iter().flatten() {
                if !entry.file_type().is_file() {
                    continue;
                }
                let p = entry.path();
                if matches!(
                    p.extension().and_then(|e| e.to_str()),
                    Some("kt" | "kts" | "java")
                ) {
                    local.push(RawSourceFile {
                        path: p.to_path_buf(),
                        module_id: *mod_id,
                        source_set: *ss_kind,
                        is_generated: *is_gen,
                    });
                }
            }
            local
        })
        .collect();

    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for batch in per_dir {
        for f in batch {
            if seen.insert(f.path.clone()) {
                out.push(f);
            }
        }
    }
    // Gradle build scripts (`.gradle.kts`, `settings.gradle.kts`, precompiled script plugins)
    // outside regular source roots are workspace files too (#135).
    for bs in &project.build_scripts {
        let path = canonicalize_best_effort(&bs.path);
        if seen.insert(path.clone()) {
            out.push(RawSourceFile {
                path,
                module_id: bs.module_id,
                source_set: SourceSetKind::BuildScript,
                is_generated: false,
            });
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// One declaration recovered from a `.proto` source (message, enum, or field).
#[derive(Debug)]
struct ProtoItem {
    name: String,
    kind: DeclKind,
    parent: Option<usize>,
    /// `(property name, proto type)` for message fields.
    fields: Vec<(String, String)>,
    /// Enum entry names.
    entries: Vec<String>,
}

/// Strip `//` and `/* ... */` comments so braces inside them never confuse the scope scanner.
fn strip_proto_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    out
}

fn proto_quoted(text: &str, key: &str) -> Option<String> {
    let start = text.find(key)? + key.len();
    let rest = &text[start..];
    let open = rest.find('"')? + 1;
    let close = rest[open..].find('"')? + open;
    Some(rest[open..close].to_string())
}

/// `snake_case` proto field -> the `lowerCamel` Kotlin synthetic property.
fn proto_property_name(name: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for ch in name.chars() {
        if ch == '_' {
            upper = true;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn proto_scalar_type(name: &str) -> Option<&'static str> {
    Some(match name {
        "string" => "kotlin.String",
        "bool" => "kotlin.Boolean",
        "int32" | "uint32" | "sint32" | "fixed32" | "sfixed32" => "kotlin.Int",
        "int64" | "uint64" | "sint64" | "fixed64" | "sfixed64" => "kotlin.Long",
        "float" => "kotlin.Float",
        "double" => "kotlin.Double",
        "bytes" => "kotlin.ByteArray",
        _ => return None,
    })
}

fn proto_kotlin_type(raw: &str, known: &FxHashMap<String, String>) -> String {
    let mut ty = raw.trim();
    let mut repeated = false;
    for modifier in ["optional ", "repeated ", "required "] {
        if let Some(rest) = ty.strip_prefix(modifier) {
            repeated = modifier == "repeated ";
            ty = rest.trim();
            break;
        }
    }
    let base = if let Some(inner) = ty.strip_prefix("map<").and_then(|r| r.strip_suffix('>')) {
        let parts: Vec<&str> = inner.splitn(2, ',').map(str::trim).collect();
        let value = parts
            .get(1)
            .map(|v| proto_kotlin_type(v, known))
            .unwrap_or_else(|| "kotlin.Any".to_string());
        format!("kotlin.collections.Map<kotlin.String, {value}>")
    } else if let Some(scalar) = proto_scalar_type(ty) {
        scalar.to_string()
    } else {
        let simple = ty.rsplit('.').next().unwrap_or(ty);
        known.get(simple).cloned().unwrap_or_else(|| ty.to_string())
    };
    if repeated {
        format!("kotlin.collections.List<{base}>")
    } else {
        base
    }
}

/// Scan one brace scope. `parent` is the enclosing item, `in_enum` marks enum-entry parsing.
fn parse_proto_scope(body: &str, parent: Option<usize>, items: &mut Vec<ProtoItem>) {
    let mut stack: Vec<Option<usize>> = vec![parent];
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with('}') {
            stack.pop();
            continue;
        }
        if let Some(rest) = t.strip_prefix("message ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                items.push(ProtoItem {
                    name,
                    kind: DeclKind::Class,
                    parent: *stack.last().unwrap_or(&None),
                    fields: Vec::new(),
                    entries: Vec::new(),
                });
                stack.push(Some(items.len() - 1));
                continue;
            }
        }
        if let Some(rest) = t.strip_prefix("enum ") {
            let name: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !name.is_empty() {
                items.push(ProtoItem {
                    name,
                    kind: DeclKind::EnumClass,
                    parent: *stack.last().unwrap_or(&None),
                    fields: Vec::new(),
                    entries: Vec::new(),
                });
                stack.push(Some(items.len() - 1));
                continue;
            }
        }
        if t.starts_with("oneof ") || t.starts_with("service ") {
            stack.push(*stack.last().unwrap_or(&None));
            continue;
        }
        if t.starts_with("option ") || t.starts_with("reserved ") || t.starts_with("extensions ")
        {
            continue;
        }
        let Some(eq) = t.find('=') else { continue };
        let rhs = t[eq + 1..].trim_start();
        if !rhs.starts_with(|c: char| c.is_ascii_digit()) {
            continue;
        }
        let lhs = t[..eq].trim();
        let Some(current) = *stack.last().unwrap_or(&None) else {
            continue;
        };
        if items[current].kind == DeclKind::EnumClass {
            let entry: String = lhs
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            if !entry.is_empty() {
                items[current].entries.push(entry);
            }
            continue;
        }
        let tokens: Vec<&str> = lhs.split_whitespace().collect();
        if tokens.len() < 2 {
            continue;
        }
        let field = tokens[tokens.len() - 1];
        let raw_type = tokens[..tokens.len() - 1].join(" ");
        items[current]
            .fields
            .push((proto_property_name(field), raw_type));
    }
}

/// Synthesize declarations generated from `.proto` sources (Protobuf/KSP output does not exist
/// in a checkout). Messages become classes with their fields as properties, enums become enum
/// classes with entries, all under `option java_package`. Virtual files are appended after the
/// disk-cache write and marked generated, so they never enter `workspace/symbol`.
fn append_proto_files(files: &mut Vec<IndexedFile>, project: &WorkspaceModel) {
    const MAX_PROTO_FILES: usize = 512;
    let mut proto_paths: Vec<(PathBuf, ModuleId)> = Vec::new();
    for m in &project.modules {
        for entry in walkdir::WalkDir::new(&m.dir)
            .max_depth(12)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                !(e.file_type().is_dir()
                    && matches!(
                        name.as_ref(),
                        "build" | ".gradle" | ".git" | ".knav" | "node_modules"
                    ))
            })
            .flatten()
        {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("proto") {
                proto_paths.push((path.to_path_buf(), m.id));
                if proto_paths.len() >= MAX_PROTO_FILES {
                    break;
                }
            }
        }
        if proto_paths.len() >= MAX_PROTO_FILES {
            break;
        }
    }
    proto_paths.sort_by(|a, b| a.0.cmp(&b.0));
    proto_paths.dedup_by(|a, b| a.0 == b.0);
    if proto_paths.is_empty() {
        return;
    }

    struct ProtoFile {
        path: PathBuf,
        module_id: ModuleId,
        java_package: String,
        items: Vec<ProtoItem>,
    }

    let mut parsed: Vec<ProtoFile> = Vec::new();
    let mut known: FxHashMap<String, String> = FxHashMap::default();
    for (path, module_id) in &proto_paths {
        let Ok(text) = std::fs::read_to_string(path) else {
            continue;
        };
        let text = strip_proto_comments(&text);
        let java_package = proto_quoted(&text, "java_package")
            .or_else(|| {
                text.find("package ")
                    .map(|i| text[i + "package ".len()..].split(';').next().unwrap_or("").trim().to_string())
            })
            .unwrap_or_default();
        let mut items = Vec::new();
        parse_proto_scope(&text, None, &mut items);
        for item in &items {
            known.insert(item.name.clone(), format!("{java_package}.{}", item.name));
        }
        parsed.push(ProtoFile {
            path: path.clone(),
            module_id: *module_id,
            java_package,
            items,
        });
    }
    for file in parsed {
        if file.items.is_empty() {
            continue;
        }
        let fid = FileId(files.len() as u32);
        let zero = TextSpan::default();
        let mut decls: Vec<DeclSummary> = Vec::new();
        let mut decl_of_item: Vec<u32> = Vec::new();
        for item in &file.items {
            let parent_idx = item.parent.map(|p| decl_of_item[p]);
            let fqn = match item.parent {
                Some(p) => format!("{}.{}", decls[decl_of_item[p] as usize].fqn, item.name),
                None => format!("{}.{}", file.java_package, item.name),
            };
            let idx = decls.len() as u32;
            decl_of_item.push(idx);
            decls.push(catalog_decl(
                item.name.clone(),
                fqn.clone(),
                item.kind,
                parent_idx,
                zero,
                None,
            ));
            for entry in &item.entries {
                decls.push(catalog_decl(
                    entry.clone(),
                    format!("{fqn}.{entry}"),
                    DeclKind::EnumEntry,
                    Some(idx),
                    zero,
                    None,
                ));
            }
            for (field, raw_type) in &item.fields {
                decls.push(catalog_decl(
                    field.clone(),
                    format!("{fqn}.{field}"),
                    DeclKind::Property,
                    Some(idx),
                    zero,
                    Some(proto_kotlin_type(raw_type, &known)),
                ));
            }
        }
        files.push(IndexedFile {
            id: fid,
            path: file.path,
            module_id: file.module_id,
            source_set: SourceSetKind::Main,
            is_generated: true,
            is_external: false,
            is_deleted: false,
            summary: ParsedFileSummary {
                language: SourceLanguage::Kotlin,
                package: file.java_package,
                imports: Vec::new(),
                decls,
                occurrences: Vec::new(),
                locals: Vec::new(),
                smart_casts: Vec::new(),
                has_non_ascii: true,
                jvm_name_annotations: Vec::new(),
                labels: Vec::new(),
                call_arg_type_hints: Vec::new(),
                where_bound_spans: Vec::new(),
            },
        });
    }
}

/// Build the virtual `libs` accessor file(s) from the persisted version catalog. Each
/// declaration's span points at the alias key in the TOML file, so go-to-definition opens the
/// catalog directly, while `members_of` powers `libs.` completion and hover.
fn append_version_catalog_files(files: &mut Vec<IndexedFile>, project: &WorkspaceModel) {
    for cat in &project.version_catalogs {
        let fid = FileId(files.len() as u32);
        let module_id = project
            .module_for_path(&cat.toml_path)
            .unwrap_or(ModuleId(0));
        let zero = TextSpan {
            start_byte: 0,
            end_byte: 0,
            start_line: 0,
            start_col: 0,
            end_line: 0,
            end_col: 0,
        };
        let mut decls: Vec<DeclSummary> = Vec::new();
        let mut nodes: FxHashMap<Vec<String>, u32> = FxHashMap::default();

        decls.push(catalog_decl(
            cat.name.clone(),
            cat.name.clone(),
            DeclKind::Object,
            None,
            zero,
            None,
        ));
        nodes.insert(Vec::new(), 0);

        for entry in &cat.entries {
            let mut prefix: Vec<String> = Vec::new();
            for (i, seg) in entry.path.iter().enumerate() {
                prefix.push(seg.clone());
                let last = i + 1 == entry.path.len();
                if let Some(&existing) = nodes.get(&prefix) {
                    if last && decls[existing as usize].kind == DeclKind::Object {
                        break;
                    }
                    continue;
                }
                let parent = nodes.get(&prefix[..prefix.len() - 1]).copied();
                let fqn = format!("{}.{}", cat.name, prefix.join("."));
                let (kind, value) = if last {
                    (DeclKind::Property, entry.value.clone())
                } else {
                    (DeclKind::Object, None)
                };
                let idx = decls.len() as u32;
                decls.push(catalog_decl(
                    seg.clone(),
                    fqn,
                    kind,
                    parent,
                    if last { to_text_span(entry.span) } else { zero },
                    value,
                ));
                nodes.insert(prefix.clone(), idx);
            }
        }

        // Containers are created before their children with an empty span. Propagate each
        // child's span upward so every container encloses its descendants: documentSymbol
        // otherwise gets `0:0` (or non-enclosing) ranges for the synthetic tree (#418).
        fn union_span(a: TextSpan, b: TextSpan) -> TextSpan {
            let (start_byte, start_line, start_col) = if a.start_byte <= b.start_byte {
                (a.start_byte, a.start_line, a.start_col)
            } else {
                (b.start_byte, b.start_line, b.start_col)
            };
            let (end_byte, end_line, end_col) = if a.end_byte >= b.end_byte {
                (a.end_byte, a.end_line, a.end_col)
            } else {
                (b.end_byte, b.end_line, b.end_col)
            };
            TextSpan {
                start_byte,
                end_byte,
                start_line,
                start_col,
                end_line,
                end_col,
            }
        }
        let mut spans: Vec<Option<TextSpan>> = decls
            .iter()
            .map(|d| (d.full_span.end_byte > d.full_span.start_byte).then_some(d.full_span))
            .collect();
        for i in (1..decls.len()).rev() {
            let Some(parent) = decls[i].parent_idx else {
                continue;
            };
            let Some(child) = spans[i] else {
                continue;
            };
            spans[parent as usize] = Some(match spans[parent as usize] {
                Some(existing) => union_span(existing, child),
                None => child,
            });
        }
        for (decl, span) in decls.iter_mut().zip(spans) {
            if let Some(span) = span {
                decl.name_span = span;
                decl.full_span = span;
            }
        }

        files.push(IndexedFile {
            id: fid,
            path: cat.toml_path.clone(),
            module_id,
            source_set: SourceSetKind::Main,
            // The catalog is not user source: keep it out of `workspace/symbol`. Lookup maps
            // (`fqn_to_decls` / `name_to_decls`) still index it for `libs.*` navigation.
            is_generated: true,
            is_external: false,
            is_deleted: false,
            summary: ParsedFileSummary {
                language: SourceLanguage::Kotlin,
                package: String::new(),
                imports: Vec::new(),
                decls,
                occurrences: Vec::new(),
                locals: Vec::new(),
                smart_casts: Vec::new(),
                // Force the UTF-16 (line index) path: spans refer to TOML text, not to the
                // synthetic Kotlin summary itself.
                has_non_ascii: true,
                jvm_name_annotations: Vec::new(),
                labels: Vec::new(),
                call_arg_type_hints: Vec::new(),
                where_bound_spans: Vec::new(),
            },
        });
    }
}

/// Dependency-configuration functions Gradle's Kotlin DSL generates from the project's
/// configurations. They are not present in any Gradle JAR (they are code-generated per build),
/// so a static model is the only way to resolve `implementation(libs.x)` without a daemon.
const GRADLE_DEPENDENCY_CONFIGS: &[&str] = &[
    "implementation",
    "testImplementation",
    "androidTestImplementation",
    "testFixturesImplementation",
    "debugImplementation",
    "releaseImplementation",
    "api",
    "compileOnly",
    "runtimeOnly",
    "testRuntimeOnly",
    "annotationProcessor",
    "kapt",
    "ksp",
];

/// Synthesize the generated Gradle Kotlin DSL dependency accessors (`implementation`, `api`,
/// `ksp`, ...) as `DependencyHandlerScope` extension functions (#136). Scoped to workspaces that
/// actually contain Gradle scripts, and never persisted (appended after the disk-cache write).
fn append_gradle_dsl_files(files: &mut Vec<IndexedFile>, project: &WorkspaceModel) {
    if project.build_scripts.is_empty() {
        return;
    }
    let fid = FileId(files.len() as u32);
    let zero = TextSpan::default();
    let mut decls = Vec::new();
    for name in GRADLE_DEPENDENCY_CONFIGS {
        decls.push(DeclSummary {
            name: (*name).to_string(),
            fqn: format!("org.gradle.kotlin.dsl.{name}"),
            kind: DeclKind::Function,
            visibility: Visibility::Public,
            modifiers: DeclModifiers {
                is_extension: true,
                ..DeclModifiers::default()
            },
            parent_idx: None,
            receiver_type: Some("org.gradle.kotlin.dsl.DependencyHandlerScope".to_string()),
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: vec![knav_syntax::ParamSummary {
                name: "dependencyNotation".to_string(),
                type_ref: Some("kotlin.Any".to_string()),
                has_default: false,
                is_vararg: false,
                span: zero,
            }],
            return_type: Some("kotlin.Unit".to_string()),
            init_hint: None,
            supertypes: Vec::new(),
            doc: Some(format!(
                "Gradle Kotlin DSL dependency configuration `{name}` (generated accessor)."
            )),
            name_span: zero,
            full_span: zero,
            context_receivers: Vec::new(),
        });
    }
    // AGP's `android { }` extension (and the members build scripts set on it) is not in any
    // Gradle JAR either: it is applied by the Android plugin. Model the common surface.
    decls.push(DeclSummary {
        name: "android".to_string(),
        fqn: "org.gradle.kotlin.dsl.android".to_string(),
        kind: DeclKind::Property,
        visibility: Visibility::Public,
        modifiers: DeclModifiers {
            is_extension: true,
            ..DeclModifiers::default()
        },
        parent_idx: None,
        receiver_type: Some("org.gradle.api.Project".to_string()),
        type_params: Vec::new(),
        type_param_spans: Vec::new(),
        params: Vec::new(),
        return_type: Some("org.gradle.kotlin.dsl.GradleAndroidExtension".to_string()),
        init_hint: None,
        supertypes: Vec::new(),
        doc: Some("Android Gradle Plugin extension.".to_string()),
        name_span: zero,
        full_span: zero,
        context_receivers: Vec::new(),
    });
    let android_type_idx = decls.len() as u32;
    decls.push(DeclSummary {
        name: "GradleAndroidExtension".to_string(),
        fqn: "org.gradle.kotlin.dsl.GradleAndroidExtension".to_string(),
        kind: DeclKind::Class,
        visibility: Visibility::Public,
        modifiers: DeclModifiers::default(),
        parent_idx: None,
        receiver_type: None,
        type_params: Vec::new(),
        type_param_spans: Vec::new(),
        params: Vec::new(),
        return_type: None,
        init_hint: None,
        supertypes: Vec::new(),
        doc: Some("Android Gradle Plugin `android` extension.".to_string()),
        name_span: zero,
        full_span: zero,
        context_receivers: Vec::new(),
    });
    for (name, ty) in [
        ("namespace", "kotlin.String"),
        ("applicationId", "kotlin.String"),
        ("compileSdk", "kotlin.Int"),
        ("compileSdkVersion", "kotlin.Int"),
        ("minSdk", "kotlin.Int"),
        ("targetSdk", "kotlin.Int"),
        ("buildToolsVersion", "kotlin.String"),
        (
            "defaultConfig",
            "org.gradle.kotlin.dsl.GradleAndroidExtension",
        ),
        ("buildTypes", "org.gradle.kotlin.dsl.GradleAndroidExtension"),
        (
            "signingConfigs",
            "org.gradle.kotlin.dsl.GradleAndroidExtension",
        ),
        ("packaging", "org.gradle.kotlin.dsl.GradleAndroidExtension"),
        ("lint", "org.gradle.kotlin.dsl.GradleAndroidExtension"),
        (
            "testOptions",
            "org.gradle.kotlin.dsl.GradleAndroidExtension",
        ),
        ("sourceSets", "org.gradle.kotlin.dsl.GradleAndroidExtension"),
        ("flavorDimensions", "kotlin.collections.List<kotlin.String>"),
    ] {
        decls.push(DeclSummary {
            name: name.to_string(),
            fqn: format!("org.gradle.kotlin.dsl.GradleAndroidExtension.{name}"),
            kind: DeclKind::Property,
            visibility: Visibility::Public,
            modifiers: DeclModifiers::default(),
            parent_idx: Some(android_type_idx),
            receiver_type: None,
            type_params: Vec::new(),
            type_param_spans: Vec::new(),
            params: Vec::new(),
            return_type: Some(ty.to_string()),
            init_hint: None,
            supertypes: Vec::new(),
            doc: None,
            name_span: zero,
            full_span: zero,
            context_receivers: Vec::new(),
        });
    }
    files.push(IndexedFile {
        id: fid,
        path: project.root.join("gradle/knav-gradle-dsl.kt"),
        module_id: ModuleId(0),
        source_set: SourceSetKind::BuildScript,
        is_generated: true,
        is_external: false,
        is_deleted: false,
        summary: ParsedFileSummary {
            language: SourceLanguage::Kotlin,
            // Gradle scripts have no package declaration, so the synthetic DSL surface lives in
            // the default package: `dependencies { implementation(...) }` resolves as an
            // unqualified same-package accessor without needing a Gradle daemon (#136).
            package: String::new(),
            imports: Vec::new(),
            decls,
            occurrences: Vec::new(),
            locals: Vec::new(),
            smart_casts: Vec::new(),
            has_non_ascii: false,
            jvm_name_annotations: Vec::new(),
            labels: Vec::new(),
            call_arg_type_hints: Vec::new(),
            where_bound_spans: Vec::new(),
        },
    });
}

fn to_text_span(s: knav_project::TextSpan) -> TextSpan {
    TextSpan {
        start_byte: s.start_byte,
        end_byte: s.end_byte,
        start_line: s.start_line,
        start_col: s.start_col,
        end_line: s.end_line,
        end_col: s.end_col,
    }
}

fn catalog_decl(
    name: String,
    fqn: String,
    kind: DeclKind,
    parent_idx: Option<u32>,
    span: TextSpan,
    return_type: Option<String>,
) -> DeclSummary {
    DeclSummary {
        name,
        fqn,
        kind,
        visibility: Visibility::Public,
        modifiers: DeclModifiers::default(),
        parent_idx,
        receiver_type: None,
        type_params: Vec::new(),
        type_param_spans: Vec::new(),
        params: Vec::new(),
        return_type,
        init_hint: None,
        supertypes: Vec::new(),
        doc: None,
        name_span: span,
        full_span: span,
        context_receivers: Vec::new(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct FileStamp {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    /// Change time: unlike mtime it cannot be set back by userspace, so a same-size
    /// rewrite inside one mtime tick is still visible without re-reading the file.
    ctime_secs: u64,
    ctime_nanos: u32,
    inode: u64,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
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
    Some(FileStamp {
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        ctime_secs,
        ctime_nanos,
        inode,
    })
}

impl FileStamp {
    /// Whether this stamp alone can prove a file unchanged.
    ///
    /// The stamp is only as good as the platform and the filesystem's timestamp
    /// resolution: without ctime/inode (non-Unix) or on a coarse-timestamp filesystem
    /// (whole seconds or worse) a same-size rewrite inside one tick leaves every field
    /// identical. Only trust a stamp that carries ctime + inode *and* sub-second
    /// timestamps; otherwise callers fall back to the content hash, which is always
    /// correct (#221).
    fn is_trusted(&self) -> bool {
        self.ctime_secs != 0
            && self.inode != 0
            && self.mtime_nanos != 0
            && self.ctime_nanos != 0
    }
}

#[derive(Debug, Clone, Copy)]
struct FileMeta {
    stamp: FileStamp,
    hash: [u8; 32],
}

struct ParsedWorkItem {
    path: PathBuf,
    module_id: ModuleId,
    source_set: SourceSetKind,
    is_generated: bool,
    meta: FileMeta,
    summary: ParsedFileSummary,
    from_cache: bool,
}

fn hash_bytes(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

#[cfg(test)]
static HASH_FILE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Stream a file through SHA-256 without loading it fully into memory.
fn hash_file(path: &Path) -> Option<[u8; 32]> {
    #[cfg(test)]
    HASH_FILE_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

/// Decide whether a cached summary may be reused for `path` with the current stat stamp.
///
/// A matching, trusted stamp is enough. Otherwise (coarse timestamps or no ctime/inode)
/// the content hash is the only safe change detector, so a same-size rewrite inside one
/// timestamp tick is still caught (#221).
fn cached_entry_is_fresh(cached: &CachedFileEntry, path: &Path, stamp: FileStamp) -> bool {
    cached_entry_is_fresh_with(cached, stamp, || hash_file(path))
}

fn cached_entry_is_fresh_with(
    cached: &CachedFileEntry,
    stamp: FileStamp,
    hash: impl FnOnce() -> Option<[u8; 32]>,
) -> bool {
    if cached.stamp() != stamp {
        return false;
    }
    if stamp.is_trusted() {
        return true;
    }
    hash() == Some(cached.hash)
}

fn parse_all_files(
    raw: &[RawSourceFile],
    mut cached: FxHashMap<PathBuf, CachedFileEntry>,
) -> Vec<ParsedWorkItem> {
    // 1. Stat files in parallel (sub-second mtime + ctime: seconds + nanos).
    let stats: Vec<Option<FileStamp>> = raw.par_iter().map(|rf| file_stamp(&rf.path)).collect();

    // 2. Move cache hits out of `cached` without cloning `ParsedFileSummary`, then release
    // whatever is left. A matching stamp (size, mtime, ctime, inode) is the change detector
    // only when the filesystem timestamps are trustworthy; on coarse timestamps or without
    // ctime/inode the content hash decides (#221).
    let mut results: Vec<Option<ParsedWorkItem>> = (0..raw.len()).map(|_| None).collect();
    let mut misses: Vec<(usize, FileStamp)> = Vec::new();
    for (idx, (rf, st)) in raw.iter().zip(stats.into_iter()).enumerate() {
        let Some(stamp) = st else {
            continue;
        };
        let fresh = cached
            .get(&rf.path)
            .map_or(false, |h| cached_entry_is_fresh(h, &rf.path, stamp));
        if fresh {
            if let Some(hit) = cached.remove(&rf.path) {
                results[idx] = Some(ParsedWorkItem {
                    path: hit.path,
                    module_id: rf.module_id,
                    source_set: rf.source_set,
                    is_generated: rf.is_generated,
                    meta: FileMeta {
                        stamp,
                        hash: hit.hash,
                    },
                    summary: hit.summary,
                    from_cache: true,
                });
            }
            continue;
        }
        misses.push((idx, stamp));
    }
    // Entries that were never reused (changed or deleted files) were deserialized but never
    // retained in an index. Deserialization interns their names at reference count 0, so a
    // plain drop would leak every unique name for the process lifetime. Retain then release
    // each discarded summary: names shared with live summaries net to zero, unique ones are
    // reclaimed (#532, #223). The caller's `InternGuard` keeps the slots alive across this
    // pair and defers reclamation until every in-flight summary has been retained.
    for entry in cached.into_values() {
        retain_summary_symbols(&entry.summary);
        release_summary_symbols(&entry.summary);
    }

    // 3. Parse only cache misses in parallel.
    let parsed_misses: Vec<(usize, Option<ParsedWorkItem>)> = misses
        .into_par_iter()
        .map(|(idx, stamp)| {
            let rf = &raw[idx];
            let item = std::fs::read_to_string(&rf.path).ok().and_then(|content| {
                parse_file(&rf.path, &content).map(|summary| ParsedWorkItem {
                    path: rf.path.clone(),
                    module_id: rf.module_id,
                    source_set: rf.source_set,
                    is_generated: rf.is_generated,
                    meta: FileMeta {
                        stamp,
                        hash: hash_bytes(content.as_bytes()),
                    },
                    summary,
                    from_cache: false,
                })
            });
            (idx, item)
        })
        .collect();

    for (idx, item) in parsed_misses {
        results[idx] = item;
    }

    results.into_iter().flatten().collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ResFileStamp {
    path: PathBuf,
    module_id: u32,
    namespace: Option<String>,
    stamp: FileStamp,
    /// SHA-256 of the file bytes when `stamp` cannot be trusted (coarse timestamps or no
    /// ctime/inode); zero when the stamp alone is authoritative (#221).
    hash: [u8; 32],
}

/// Compare one cached manifest entry with the current one. A matching trusted stamp is
/// enough; otherwise the content hash must match too, so a same-size rewrite inside one
/// timestamp tick still invalidates the cached resource index (#221).
fn res_stamp_matches(cached: &ResFileStamp, current: &ResFileStamp) -> bool {
    cached.path == current.path
        && cached.module_id == current.module_id
        && cached.namespace == current.namespace
        && cached.stamp == current.stamp
        && (current.stamp.is_trusted() || cached.hash == current.hash)
}

fn res_file_stamp(
    path: &Path,
    module_id: u32,
    namespace: Option<String>,
    stamp: FileStamp,
) -> ResFileStamp {
    let hash = if stamp.is_trusted() {
        [0u8; 32]
    } else {
        hash_file(path).unwrap_or([0u8; 32])
    };
    ResFileStamp {
        path: path.to_path_buf(),
        module_id,
        namespace,
        stamp,
        hash,
    }
}

#[derive(Serialize, Deserialize)]
struct AndroidResCache {
    format_version: u32,
    files: Vec<ResFileStamp>,
    index: AndroidResourceIndex,
}

/// The exact set of files (and owning module/namespace) `AndroidResourceIndex::build`
/// would read for these resource inputs. Any difference invalidates the cached index.
fn collect_res_manifest(
    inputs: &[(u32, Option<String>, Vec<PathBuf>)],
    manifests: &[(u32, Option<String>, PathBuf)],
) -> Vec<ResFileStamp> {
    // Every resource directory is an independent tree: stat them in parallel, then merge
    // into one deterministically sorted manifest.
    let per_module: Vec<Vec<ResFileStamp>> = inputs
        .par_iter()
        .map(|(module_id, namespace, res_dirs)| {
            let mut out = Vec::new();
            for res_dir in res_dirs {
                if !res_dir.is_dir() {
                    continue;
                }
                for entry in WalkDir::new(res_dir)
                    .follow_links(true)
                    .min_depth(2)
                    .max_depth(2)
                    .into_iter()
                    .flatten()
                {
                    if !entry.file_type().is_file() {
                        continue;
                    }
                    if let Some(stamp) = file_stamp(entry.path()) {
                        out.push(res_file_stamp(
                            entry.path(),
                            *module_id,
                            namespace.clone(),
                            stamp,
                        ));
                    }
                }
                // The manifest sits next to `res/` and is indexed by the same pass.
                if let Some(manifest) = res_dir.parent().map(|p| p.join("AndroidManifest.xml")) {
                    if manifest.is_file() {
                        if let Some(stamp) = file_stamp(&manifest) {
                            out.push(res_file_stamp(
                                &manifest,
                                *module_id,
                                namespace.clone(),
                                stamp,
                            ));
                        }
                    }
                }
            }
            out
        })
        .collect();
    let mut out: Vec<ResFileStamp> = per_module.into_iter().flatten().collect();
    // Explicit project manifests, including those of source sets without a `res/` dir.
    for (module_id, namespace, manifest) in manifests {
        if manifest.is_file() {
            if let Some(stamp) = file_stamp(manifest) {
                out.push(res_file_stamp(
                    manifest,
                    *module_id,
                    namespace.clone(),
                    stamp,
                ));
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.module_id.cmp(&b.module_id)));
    out.dedup();
    out
}

fn load_android_res_cache(
    cache_dir: &Path,
    manifest: &[ResFileStamp],
) -> Option<AndroidResourceIndex> {
    let bytes = std::fs::read(cache_dir.join("android_res.bin")).ok()?;
    // The format version is the first field: check it before decoding the index.
    let (version, rest) = postcard::take_from_bytes::<u32>(&bytes).ok()?;
    if version != ANDROID_RES_CACHE_VERSION {
        return None;
    }
    let ((files, mut index), rest) =
        postcard::take_from_bytes::<(Vec<ResFileStamp>, AndroidResourceIndex)>(rest).ok()?;
    if !rest.is_empty()
        || files.len() != manifest.len()
        || !files.iter().zip(manifest).all(|(c, m)| res_stamp_matches(c, m))
    {
        return None;
    }
    index.rebuild_maps();
    Some(index)
}

fn save_android_res_cache(
    cache_dir: &Path,
    manifest: &[ResFileStamp],
    index: &AndroidResourceIndex,
) {
    let cache = AndroidResCache {
        format_version: ANDROID_RES_CACHE_VERSION,
        files: manifest.to_vec(),
        index: index.clone(),
    };
    if let Ok(bytes) = postcard::to_allocvec(&cache) {
        let tmp = cache_dir.join("android_res.bin.tmp");
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, cache_dir.join("android_res.bin"));
        }
    }
}

/// Load the Android resource index from disk when every input file is unchanged,
/// otherwise re-index and persist the result. Avoids re-walking, re-reading and
/// roxmltree-parsing every XML resource on warm startup (#142).
fn android_resource_index(
    cache_dir: Option<&Path>,
    inputs: &[(u32, Option<String>, Vec<PathBuf>)],
    manifests: &[(u32, Option<String>, PathBuf)],
) -> AndroidResourceIndex {
    let Some(cache_dir) = cache_dir else {
        return AndroidResourceIndex::build_with_manifests(inputs, manifests);
    };
    let manifest = collect_res_manifest(inputs, manifests);
    if let Some(mut index) = load_android_res_cache(cache_dir, &manifest) {
        // The cache manifest stamps files only, so an AAR-only module (namespace but no
        // res file) added since the cache was written would keep a stale allow-list and
        // lose namespace strictness (#460).
        index.set_workspace_namespaces(
            inputs
                .iter()
                .filter_map(|(_, ns, _)| ns.clone())
                .chain(manifests.iter().filter_map(|(_, ns, _)| ns.clone())),
        );
        return index;
    }
    let index = AndroidResourceIndex::build_with_manifests(inputs, manifests);
    save_android_res_cache(cache_dir, &manifest, &index);
    index
}

fn load_file_cache(cache_dir: &Path) -> Vec<CachedFileEntry> {
    let p = cache_dir.join("workspace_files.bin");
    let Ok(bytes) = std::fs::read(&p) else {
        return Vec::new();
    };
    // The format version is the first field. Check it before decoding the entries:
    // deserializing a summary interns every symbol it contains, and a cache written for a
    // different layout must never pay that cost (or leak those symbols) (#223).
    let Ok((version, rest)) = postcard::take_from_bytes::<u32>(&bytes) else {
        return Vec::new();
    };
    if version != WORKSPACE_CACHE_VERSION {
        return Vec::new();
    }
    // `from_bytes` ignores trailing bytes (postcard is not self-describing), so a cache
    // written with a different `ParsedFileSummary` layout could otherwise decode into a
    // corrupted summary while still passing the version check. Require the payload to be
    // consumed exactly.
    let Ok((entries, rest)) = postcard::take_from_bytes::<Vec<CachedFileEntry>>(rest) else {
        return Vec::new();
    };
    if !rest.is_empty() {
        // Decoded but unusable. Retain then release each summary so names shared with live
        // summaries net to zero while unique ones are reclaimed instead of leaking (#532).
        for entry in entries {
            retain_summary_symbols(&entry.summary);
            release_summary_symbols(&entry.summary);
        }
        return Vec::new();
    }
    entries
}

fn save_file_cache(cache_dir: &Path, files: &[IndexedFile], file_meta: &[FileMeta]) {
    let p = cache_dir.join("workspace_files.bin");
    let tmp = cache_dir.join("workspace_files.bin.tmp");
    let entries: Vec<CachedFileEntryRef<'_>> = files
        .iter()
        .zip(file_meta.iter())
        .map(|(f, meta)| CachedFileEntryRef {
            path: f.path.as_path(),
            size: meta.stamp.size,
            mtime_secs: meta.stamp.mtime_secs,
            mtime_nanos: meta.stamp.mtime_nanos,
            ctime_secs: meta.stamp.ctime_secs,
            ctime_nanos: meta.stamp.ctime_nanos,
            inode: meta.stamp.inode,
            hash: meta.hash,
            summary: &f.summary,
        })
        .collect();
    let cache = WorkspaceFileCacheRef {
        format_version: WORKSPACE_CACHE_VERSION,
        entries,
    };
    if let Ok(bytes) = postcard::to_allocvec(&cache) {
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}

/// Canonicalize `path` even when the leaf (or intermediate directories) do not exist yet
/// or were already deleted — critical on macOS where `/var` is a symlink to `/private/var`.
pub fn canonicalize_best_effort(path: &Path) -> PathBuf {
    #[cfg(test)]
    CANONICALIZE_CALLS.with(|count| count.set(count.get() + 1));
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = path;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.exists() {
            if let Ok(mut canon) = std::fs::canonicalize(parent) {
                for comp in tail.into_iter().rev() {
                    canon.push(comp);
                }
                return canon;
            }
            break;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn infer_source_set_kind(path: &Path) -> SourceSetKind {
    let s = path.to_string_lossy();
    if s.contains("/src/androidTest/") || s.contains("\\src\\androidTest\\") {
        SourceSetKind::AndroidTest
    } else if s.contains("/src/test/") || s.contains("\\src\\test\\") {
        SourceSetKind::Test
    } else {
        SourceSetKind::Main
    }
}

/// Whether `f` contributes declarations to `workspace/symbol`.
///
/// Generated sources (Hilt/Room/BuildConfig output), external library files and removed files
/// are deliberately excluded. Incremental insert/remove must use this exact predicate so an
/// edit during a session can never resurrect a file that a fresh startup hides (#286).
fn indexes_workspace_symbols(f: &IndexedFile) -> bool {
    !f.is_generated && !f.is_external && !f.is_deleted
}

/// Whether `d` is surfaced by `workspace/symbol` (companion and anonymous objects are not).
fn is_symbol_search_decl(d: &DeclSummary) -> bool {
    !matches!(d.kind, DeclKind::CompanionObject) && d.name != "AnonymousObject"
}

fn pascal_case(name: &str) -> String {
    name.split(|c: char| c == '_' || c == '-' || c == '.')
        .filter(|s| !s.is_empty())
        .map(|s| {
            let mut ch = s.chars();
            match ch.next() {
                Some(f) => f.to_uppercase().collect::<String>() + ch.as_str(),
                None => String::new(),
            }
        })
        .collect()
}

fn camel_case(name: &str) -> String {
    let p = pascal_case(name);
    let mut ch = p.chars();
    match ch.next() {
        Some(f) => f.to_lowercase().collect::<String>() + ch.as_str(),
        None => String::new(),
    }
}

/// AGP prefers the default (unqualified) resource configuration, so `layout/` must be
/// merged before `layout-land/`, `layout-v21/`, ... regardless of directory walk order.
fn layout_variant_rank(path: &Path) -> u8 {
    let dir = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    u8::from(dir.contains('-'))
}

/// Android build-type tokens. A source set whose only token is one of these is a build type;
/// one that combines a flavor with a build type (`freeDebug`) is a variant.
const ANDROID_BUILD_TYPES: &[&str] = &[
    "debug",
    "release",
    "staging",
    "benchmark",
    "qa",
    "profile",
    "canary",
    "beta",
    "alpha",
    "dev",
    "internal",
    "prod",
    "production",
    "dogfood",
    "foss",
    "play",
    "enterprise",
];

/// Split a source-set name on separators and camel-case boundaries (`freeDebug` ->
/// `[free, Debug]`).
fn variant_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut prev_lower = false;
    for ch in name.chars() {
        if !ch.is_alphanumeric() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower && !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
        prev_lower = ch.is_lowercase() || ch.is_numeric();
        current.push(ch);
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Variant precedence for duplicate FQNs. `0` is test-only output (never wins over
/// production), then `main` < build type < flavor < flavor+build-type variant.
///
/// The project model carries source-set names but no active-variant graph (that is WP-1.3),
/// so this ranking is deliberately local and heuristic; ties fall back to the lexicographically
/// smaller file path at every call site, which makes the result independent of walk order.
fn source_set_variant_rank_name(name: &str) -> u8 {
    let lower = name.to_ascii_lowercase();
    if lower.contains("test") || lower.contains("fixture") {
        return 0;
    }
    if lower == "main" {
        return 1;
    }
    let tokens: Vec<String> = variant_tokens(name)
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();
    let build_types = tokens
        .iter()
        .filter(|t| ANDROID_BUILD_TYPES.contains(&t.as_str()))
        .count();
    match build_types {
        0 => 3, // flavor-only
        _ if tokens.len() == 1 => 2,
        _ => 4, // flavor + build type (the active-variant shape)
    }
}

/// Canonicalized `(source dir, variant rank)` pairs for every module source set.
///
/// Ranking canonicalizes every directory it compares, so a whole navigation graph must pay
/// that filesystem walk once, not once per destination (#551 follow-up).
fn source_set_rank_dirs(project: &WorkspaceModel) -> Vec<(PathBuf, u8)> {
    let mut dirs = Vec::new();
    for module in &project.modules {
        for ss in &module.source_sets {
            let rank = source_set_variant_rank_name(&ss.name);
            for dir in ss
                .source_dirs
                .iter()
                .chain(ss.generated_dirs.iter())
                .chain(ss.resource_dirs.iter())
            {
                dirs.push((canonicalize_best_effort(dir), rank));
            }
        }
    }
    dirs
}

/// Rank a path against pre-canonicalized source-set roots (see [`source_set_rank_dirs`]).
fn source_set_variant_rank_in(path: &Path, dirs: &[(PathBuf, u8)]) -> u8 {
    #[cfg(test)]
    SOURCE_SET_RANK_CALLS.with(|count| count.set(count.get() + 1));
    let canon = canonicalize_best_effort(path);
    let mut best: Option<(usize, u8)> = None;
    for (dir, rank) in dirs {
        if !canon.starts_with(dir) {
            continue;
        }
        let depth = dir.as_os_str().len();
        let rank = *rank;
        if best.is_none_or(|(best_depth, best_rank)| {
            depth > best_depth || (depth == best_depth && rank > best_rank)
        }) {
            best = Some((depth, rank));
        }
    }
    if let Some((_, rank)) = best {
        return rank;
    }
    // Fallback: the nearest path component that names a known source set.
    let comps: Vec<String> = canon
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_string()))
        .collect();
    for comp in comps.iter().rev().skip(1) {
        let lower = comp.to_ascii_lowercase();
        if lower == "main"
            || variant_tokens(comp)
                .iter()
                .any(|t| ANDROID_BUILD_TYPES.contains(&t.to_ascii_lowercase().as_str()))
        {
            return source_set_variant_rank_name(comp);
        }
    }
    0
}

/// Rank a file by the source set that owns it. Project source/generated/resource roots are
/// matched first (they know the real source-set name even for `build/generated/...`), then a
/// path-component fallback keeps unstamped generated trees deterministic.
#[cfg(test)]
fn source_set_variant_rank(project: &WorkspaceModel, path: &Path) -> u8 {
    source_set_variant_rank_in(path, &source_set_rank_dirs(project))
}

/// Kotlin type of a SafeArgs `<argument>`.
fn safe_args_type(arg: &knav_android::NavigationArgument) -> String {
    let raw = arg.arg_type.as_deref().unwrap_or("string");
    let base = match raw {
        "string" => "String",
        "string[]" => "Array<String>",
        "integer" => "Int",
        "integer[]" => "IntArray",
        "long" => "Long",
        "long[]" => "LongArray",
        "float" => "Float",
        "float[]" => "FloatArray",
        "boolean" => "Boolean",
        "boolean[]" => "BooleanArray",
        "reference" => "android.os.Parcelable",
        // A fully-qualified enum/parcelable type is written verbatim by SafeArgs.
        other if other.contains('.') => other,
        _ => "String",
    };
    if arg.nullable && !base.ends_with('?') {
        format!("{base}?")
    } else {
        base.to_string()
    }
}

fn safe_args_param(arg: &knav_android::NavigationArgument) -> knav_binary::BinaryParam {
    knav_binary::BinaryParam {
        name: arg.name.clone(),
        ty: safe_args_type(arg),
        has_default: arg.default_value.is_some(),
        is_vararg: false,
    }
}

/// `action_home_to_detail` / `homeToDetail` -> `actionHomeToDetail`, matching SafeArgs'
/// action method naming.
fn safe_args_action_method_name(action_id: &str) -> String {
    let pascal = pascal_case(action_id);
    let mut ch = pascal.chars();
    let camel = match ch.next() {
        Some(first) => first.to_lowercase().collect::<String>() + ch.as_str(),
        None => String::new(),
    };
    if camel.starts_with("action") {
        camel
    } else {
        format!("action{pascal}")
    }
}

/// `actionHomeToDetail` -> `ACTION_HOME_TO_DETAIL`.
fn action_constant_name(method: &str) -> String {
    let stem = method.strip_prefix("action").unwrap_or(method);
    let mut out = String::from("ACTION_");
    let mut prev_lower = false;
    for ch in stem.chars() {
        if !ch.is_alphanumeric() {
            if !out.ends_with('_') {
                out.push('_');
            }
            prev_lower = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower {
            out.push('_');
        }
        out.push(ch.to_ascii_uppercase());
        prev_lower = ch.is_lowercase() || ch.is_numeric();
    }
    out
}

/// Destination package + simple name. SafeArgs emits `<Dest>Directions` / `<Dest>Args` in the
/// destination class's package, falling back to the module namespace for id-only graphs.
fn safe_args_destination_name(
    dest: &knav_android::NavigationDestination,
) -> Option<(String, String)> {
    match dest.class_name.as_deref() {
        Some(class) => match class.rsplit_once('.') {
            Some((pkg, simple)) if !pkg.is_empty() && !simple.is_empty() => {
                Some((pkg.to_string(), simple.to_string()))
            }
            _ => dest
                .namespace
                .clone()
                .filter(|ns| !ns.is_empty())
                .map(|ns| (ns, class.to_string())),
        },
        None => {
            let id = dest.id.as_deref()?;
            Some((dest.namespace.clone()?, pascal_case(id)))
        }
    }
}

/// Deterministic winner between two candidate destinations for the same key: the higher
/// source-set variant rank wins, then the lexicographically smaller `(file, id)`.
fn ranked_destination_is_better(
    rank: u8,
    dest: &knav_android::NavigationDestination,
    old_rank: u8,
    old_dest: &knav_android::NavigationDestination,
) -> bool {
    rank > old_rank
        || (rank == old_rank
            && (dest.file.as_path(), &dest.id) < (old_dest.file.as_path(), &old_dest.id))
}

/// Ranked navigation destinations shared by every module's SafeArgs synthesis.
///
/// Ranking a destination canonicalizes its file and scans every module's source sets, so
/// doing it inside the per-module synthesis loop was O(modules x destinations) on projects
/// with many modules and a large navigation graph (#551 follow-up). Build this once per
/// synthesis refresh and reuse it for every module.
struct NavigationSafeArgsPlan<'a> {
    /// Destinations grouped by owning module, so the per-module loop never scans the graph.
    by_module: FxHashMap<u32, Vec<&'a knav_android::NavigationDestination>>,
    /// Target destination id -> argument surface, ranked across the merged graph.
    args_by_id: BTreeMap<&'a str, Vec<knav_binary::BinaryParam>>,
    /// Digest of the merged-graph argument surface, folded into every module's signature.
    args_signature: u64,
    /// Destination file -> source-set variant rank (one ranking per distinct file).
    rank_by_file: FxHashMap<&'a Path, u8>,
}

impl<'a> NavigationSafeArgsPlan<'a> {
    fn build(project: &WorkspaceModel, android_res: &'a AndroidResourceIndex) -> Self {
        // Most workspaces have no navigation graph at all: never pay for the source-set
        // canonicalization below (it would also perturb the layout canonicalization budget).
        if android_res.navigation.is_empty() {
            return Self {
                by_module: FxHashMap::default(),
                args_by_id: BTreeMap::new(),
                args_signature: std::collections::hash_map::DefaultHasher::new().finish(),
                rank_by_file: FxHashMap::default(),
            };
        }
        let rank_dirs = source_set_rank_dirs(project);
        let mut rank_by_file: FxHashMap<&Path, u8> = FxHashMap::default();
        let mut by_module: FxHashMap<u32, Vec<&knav_android::NavigationDestination>> =
            FxHashMap::default();
        for dest in &android_res.navigation {
            rank_by_file
                .entry(dest.file.as_path())
                .or_insert_with(|| source_set_variant_rank_in(&dest.file, &rank_dirs));
            by_module.entry(dest.module_id).or_default().push(dest);
        }

        // Target destination id -> (rank, destination). The id is the Android resource id,
        // which is global across the merged graph, so one deterministic winner per id is
        // enough for every module's action methods (#551).
        let mut args_dest_by_id: BTreeMap<&str, (u8, &knav_android::NavigationDestination)> =
            BTreeMap::new();
        for dest in &android_res.navigation {
            let Some(id) = dest.id.as_deref() else {
                continue;
            };
            let rank = rank_by_file[dest.file.as_path()];
            match args_dest_by_id.entry(id) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((rank, dest));
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let (old_rank, old_dest) = *slot.get();
                    if ranked_destination_is_better(rank, dest, old_rank, old_dest) {
                        slot.insert((rank, dest));
                    }
                }
            }
        }
        // The action parameters depend on destinations owned by other modules, so their
        // surface must be part of every module's synthesis signature. Hash it ONCE here
        // instead of walking the whole graph for every module.
        let mut args_hasher = std::collections::hash_map::DefaultHasher::new();
        for (id, (rank, dest)) in &args_dest_by_id {
            id.hash(&mut args_hasher);
            rank.hash(&mut args_hasher);
            dest.file.hash(&mut args_hasher);
            for arg in &dest.arguments {
                arg.name.hash(&mut args_hasher);
                arg.arg_type.hash(&mut args_hasher);
                arg.default_value.hash(&mut args_hasher);
                arg.nullable.hash(&mut args_hasher);
            }
        }
        let args_signature = args_hasher.finish();
        let args_by_id = args_dest_by_id
            .iter()
            .map(|(id, (_, dest))| (*id, dest.arguments.iter().map(safe_args_param).collect()))
            .collect();
        Self {
            by_module,
            args_by_id,
            args_signature,
            rank_by_file,
        }
    }
}

/// Synthesize unbuilt Navigation SafeArgs classes for one module.
///
/// Duplicate destination FQNs (the same graph in `main` and `freeDebug`) are resolved by
/// [`source_set_variant_rank`]: the higher-ranked source set wins, and equal ranks fall back
/// to the lexicographically smaller path so the result never depends on walk order.
fn synthesize_navigation_safeargs(
    module: &knav_project::ModuleInfo,
    files: &[IndexedFile],
    plan: &NavigationSafeArgsPlan<'_>,
    module_classes: &mut Vec<knav_binary::BinaryClass>,
    hasher: &mut std::collections::hash_map::DefaultHasher,
) {
    use std::hash::Hash;

    let generated_stems: FxHashSet<String> = files
        .iter()
        .filter(|f| f.module_id == module.id && f.is_generated && !f.is_deleted && !f.is_external)
        .filter_map(|f| f.path.file_stem().map(|s| s.to_string_lossy().to_string()))
        .collect();

    // (package, simple) -> (variant rank, destination). Higher rank wins; equal rank keeps
    // the lexicographically smaller file, then the smaller destination id.
    let mut best: BTreeMap<(String, String), (u8, &knav_android::NavigationDestination)> =
        BTreeMap::new();
    for dest in plan.by_module.get(&module.id.0).into_iter().flatten() {
        let Some(key) = safe_args_destination_name(dest) else {
            continue;
        };
        let rank = plan.rank_by_file[dest.file.as_path()];
        match best.entry(key) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert((rank, dest));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let (old_rank, old_dest) = *slot.get();
                if ranked_destination_is_better(rank, dest, old_rank, old_dest) {
                    slot.insert((rank, dest));
                }
            }
        }
    }

    // The action parameters depend on destinations owned by other modules, so their surface
    // is part of this module's signature. The plan already digested it once.
    plan.args_signature.hash(hasher);

    for ((pkg, simple), (rank, dest)) in &best {
        rank.hash(hasher);
        pkg.hash(hasher);
        simple.hash(hasher);
        dest.file.hash(hasher);
        dest.id.hash(hasher);
        for arg in &dest.arguments {
            arg.name.hash(hasher);
            arg.arg_type.hash(hasher);
            arg.default_value.hash(hasher);
            arg.nullable.hash(hasher);
        }
        for action in &dest.actions {
            action.id.hash(hasher);
            action.destination.hash(hasher);
        }

        let args_fqn = format!("{pkg}.{simple}Args");
        let directions_fqn = format!("{pkg}.{simple}Directions");
        let has_args_file = generated_stems.contains(&format!("{simple}Args"));
        let has_directions_file = generated_stems.contains(&format!("{simple}Directions"));
        has_args_file.hash(hasher);
        has_directions_file.hash(hasher);

        let params: Vec<knav_binary::BinaryParam> =
            dest.arguments.iter().map(safe_args_param).collect();

        // <Dest>Args: one property per argument plus `fromBundle` / `fromSavedStateHandle`.
        if !params.is_empty() && !has_args_file {
            let mut members: Vec<knav_binary::BinaryMember> = params
                .iter()
                .map(|p| {
                    knav_binary::BinaryMember::new(
                        p.name.as_str(),
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        None,
                        Vec::new(),
                        Vec::new(),
                        &[],
                        p.ty.clone(),
                    )
                })
                .collect();
            members.push(knav_binary::BinaryMember::new(
                "toBundle",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "android.os.Bundle",
            ));
            module_classes.push(knav_binary::BinaryClass {
                fqn: args_fqn.clone(),
                simple_name: format!("{simple}Args"),
                package: pkg.clone(),
                kind: knav_binary::BinaryClassKind::Class,
                super_fqn: None,
                interfaces: vec!["androidx.navigation.NavArgs".to_string()],
                members,
                ctor_params: vec![params.clone()],
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                value_class_underlying: None,
                jar_id: SYNTHESIZED_JAR_ID,
                is_deprecated: false,
            });
            let companion_members = vec![
                knav_binary::BinaryMember::new(
                    "fromBundle",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["android.os.Bundle".to_string()],
                    vec!["bundle".to_string()],
                    &[],
                    args_fqn.clone(),
                ),
                knav_binary::BinaryMember::new(
                    "fromSavedStateHandle",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["androidx.lifecycle.SavedStateHandle".to_string()],
                    vec!["savedStateHandle".to_string()],
                    &[],
                    args_fqn.clone(),
                ),
            ];
            module_classes.push(knav_binary::BinaryClass {
                fqn: format!("{args_fqn}.Companion"),
                simple_name: "Companion".to_string(),
                package: pkg.clone(),
                kind: knav_binary::BinaryClassKind::Object,
                super_fqn: None,
                interfaces: Vec::new(),
                members: companion_members,
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                value_class_underlying: None,
                jar_id: SYNTHESIZED_JAR_ID,
                is_deprecated: false,
            });
        }

        // <Dest>Directions: a companion action method per <action>, returning NavDirections.
        if !has_directions_file && !dest.actions.is_empty() {
            let mut companion_members = Vec::new();
            let mut seen: FxHashSet<String> = FxHashSet::default();
            for action in &dest.actions {
                let method = match action.id.as_deref() {
                    Some(id) => safe_args_action_method_name(id),
                    None => {
                        let target = action
                            .destination
                            .as_deref()
                            .map(pascal_case)
                            .unwrap_or_else(|| "Destination".to_string());
                        format!("action{simple}To{target}")
                    }
                };
                if !seen.insert(method.clone()) {
                    continue;
                }
                let action_params = action
                    .destination
                    .as_deref()
                    .and_then(|d| plan.args_by_id.get(d))
                    .cloned()
                    .unwrap_or_default();
                companion_members.push(knav_binary::BinaryMember::new(
                    method.as_str(),
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    action_params.iter().map(|p| p.ty.clone()).collect(),
                    action_params.iter().map(|p| p.name.clone()).collect(),
                    &action_params
                        .iter()
                        .map(|p| p.has_default)
                        .collect::<Vec<_>>(),
                    "androidx.navigation.NavDirections",
                ));
                companion_members.push(knav_binary::BinaryMember::new(
                    action_constant_name(&method),
                    false,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "Int",
                ));
            }
            if !companion_members.is_empty() {
                module_classes.push(knav_binary::BinaryClass {
                    fqn: directions_fqn.clone(),
                    simple_name: format!("{simple}Directions"),
                    package: pkg.clone(),
                    kind: knav_binary::BinaryClassKind::Class,
                    super_fqn: None,
                    interfaces: Vec::new(),
                    members: Vec::new(),
                    ctor_params: Vec::new(),
                    type_params: Vec::new(),
                    type_param_decls: Vec::new(),
                    typealiases: Vec::new(),
                    value_class_underlying: None,
                    jar_id: SYNTHESIZED_JAR_ID,
                    is_deprecated: false,
                });
                module_classes.push(knav_binary::BinaryClass {
                    fqn: format!("{directions_fqn}.Companion"),
                    simple_name: "Companion".to_string(),
                    package: pkg.clone(),
                    kind: knav_binary::BinaryClassKind::Object,
                    super_fqn: None,
                    interfaces: Vec::new(),
                    members: companion_members,
                    ctor_params: Vec::new(),
                    type_params: Vec::new(),
                    type_param_decls: Vec::new(),
                    typealiases: Vec::new(),
                    value_class_underlying: None,
                    jar_id: SYNTHESIZED_JAR_ID,
                    is_deprecated: false,
                });
            }
        }
    }
}

/// Merged ViewBinding layout shape across qualifier variants.
#[derive(Default)]
struct LayoutBindingDraft {
    root_type: Option<String>,
    fields: BTreeMap<String, String>,
    /// DataBinding `<variable>` name -> fully-qualified type.
    variables: BTreeMap<String, String>,
    /// Number of qualifier variants seen for this binding name.
    variants: usize,
    /// How many of those opted out with `tools:viewBindingIgnore="true"`.
    ignored_variants: usize,
}

fn binding_field_type(
    namespace: &str,
    view_type: &str,
    android_res: &knav_android::AndroidResourceIndex,
    module_id: u32,
) -> String {
    match view_type.strip_prefix(knav_android::INCLUDED_LAYOUT_TYPE_PREFIX) {
        Some(layout) => {
            // AGP generates the included layout's binding class in the module that OWNS
            // the layout, not in the including module (#461).
            let owner_ns = android_res
                .lookup(
                    None,
                    knav_android::ResourceKind::Layout,
                    layout,
                    &[module_id],
                )
                .first()
                .and_then(|e| e.namespace.as_deref())
                .unwrap_or(namespace);
            format!("{owner_ns}.databinding.{}Binding", pascal_case(layout))
        }
        None => view_type.to_string(),
    }
}

fn compose_resource_type(kind: &str) -> &'static str {
    match kind {
        "string" => "org.jetbrains.compose.resources.StringResource",
        "plurals" => "org.jetbrains.compose.resources.PluralStringResource",
        "string-array" | "array" => "org.jetbrains.compose.resources.StringArrayResource",
        // Compose has no integer-array accessor type: never type it as a string array.
        "integer-array" => "org.jetbrains.compose.resources.RawResource",
        "drawable" | "image" => "org.jetbrains.compose.resources.DrawableResource",
        "font" => "org.jetbrains.compose.resources.FontResource",
        "color" => "org.jetbrains.compose.resources.ColorResource",
        "dimen" => "org.jetbrains.compose.resources.DimenResource",
        "bool" => "org.jetbrains.compose.resources.BoolResource",
        "integer" => "org.jetbrains.compose.resources.IntegerResource",
        _ => "org.jetbrains.compose.resources.RawResource",
    }
}

/// Names declared by `<integer-array name="...">` in a values XML. `knav-android` collapses
/// `string-array`/`integer-array`/`array` into one `array` kind, so this is the only place the
/// integer-array half can be separated without changing the scanner (#433).
fn collect_integer_array_names(text: &str, out: &mut FxHashSet<String>) {
    for chunk in text.split("<integer-array").skip(1) {
        let tag = &chunk[..chunk.find('>').unwrap_or(chunk.len())];
        if let Some(name) = xml_attribute_value(tag, "name") {
            // Same normalization the scanner applies to Compose resource names.
            out.insert(name.replace(['-', '.'], "_"));
        }
    }
}

/// Value of `attr="..."` inside a single XML start tag, or None.
fn xml_attribute_value(tag: &str, attr: &str) -> Option<String> {
    let mut search = tag;
    while let Some(pos) = search.find(attr) {
        let after = &search[pos + attr.len()..];
        let at_boundary = search[..pos]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        if at_boundary {
            if let Some(rest) = after.trim_start().strip_prefix('=') {
                let rest = rest.trim_start();
                let quote = rest.chars().next()?;
                if quote == '"' || quote == '\'' {
                    if let Some(end) = rest[1..].find(quote) {
                        return Some(rest[1..1 + end].to_string());
                    }
                }
            }
        }
        search = after;
    }
    None
}

/// Synthesize the Compose Multiplatform resources API for one module:
///
/// ```text
/// object Res { object string { val app_name: StringResource } }
/// val Res.string.app_name: StringResource   // top-level extension accessor
/// ```
///
/// The nested objects are separate binary classes so `Res.string.app_name` resolves through the
/// existing nested-FQN member lookup, and the accessors live on a `FileFacade` so
/// `import <pkg>.app_name` resolves like any other Kotlin top-level extension.
fn synthesize_compose_res(
    classes: &mut Vec<knav_binary::BinaryClass>,
    package: &str,
    entries: &[knav_android::ComposeResourceEntry],
) {
    let mut by_kind: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for entry in entries {
        // `entries` is already sorted+deduped by (kind, name), so an O(1) last-element
        // check is enough; the old linear `contains` was O(n^2) and never fired (#462).
        let names = by_kind.entry(entry.kind.as_str()).or_default();
        if names.last().is_none_or(|last| *last != entry.name.as_str()) {
            names.push(entry.name.as_str());
        }
    }

    classes.push(knav_binary::BinaryClass {
        fqn: format!("{package}.Res"),
        simple_name: "Res".to_string(),
        package: package.to_string(),
        kind: knav_binary::BinaryClassKind::Object,
        super_fqn: None,
        interfaces: Vec::new(),
        members: Vec::new(),
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: SYNTHESIZED_JAR_ID,
        is_deprecated: false,
    });

    let mut accessors = Vec::new();
    for (kind, names) in by_kind {
        let kind_fqn = format!("{package}.Res.{kind}");
        let return_type = compose_resource_type(kind);
        let mut members = Vec::new();
        for name in names {
            members.push(knav_binary::BinaryMember::new(
                name,
                false,
                false,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                return_type,
            ));
            accessors.push(knav_binary::BinaryMember::new(
                name,
                false,
                true,
                false,
                false,
                false,
                false,
                Some(kind_fqn.clone()),
                Vec::new(),
                Vec::new(),
                &[],
                return_type,
            ));
        }
        classes.push(knav_binary::BinaryClass {
            fqn: kind_fqn,
            simple_name: kind.to_string(),
            package: package.to_string(),
            kind: knav_binary::BinaryClassKind::Object,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: SYNTHESIZED_JAR_ID,
            is_deprecated: false,
        });
    }

    classes.push(knav_binary::BinaryClass {
        fqn: format!("{package}.ResKt"),
        simple_name: "ResKt".to_string(),
        package: package.to_string(),
        kind: knav_binary::BinaryClassKind::FileFacade,
        super_fqn: None,
        interfaces: Vec::new(),
        members: accessors,
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        value_class_underlying: None,
        jar_id: SYNTHESIZED_JAR_ID,
        is_deprecated: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use knav_project::{BuildConfigField, ModelTier, ModuleInfo, SourceSet};
    use std::fs;
    use std::time::{Duration, SystemTime};

    fn single_module_model(root: &Path, src: &Path) -> WorkspaceModel {
        let module = ModuleInfo {
            id: ModuleId(0),
            gradle_path: ":app".to_string(),
            accessor_key: "app".to_string(),
            dir: root.to_path_buf(),
            namespace: Some("com.example".to_string()),
            is_android: false,
            source_sets: vec![SourceSet {
                name: "main".to_string(),
                kind: SourceSetKind::Main,
                source_dirs: vec![src.to_path_buf()],
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
                manifest: None,
                depends_on: Vec::new(),
            }],
            deps: Vec::new(),
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        };
        WorkspaceModel {
            root: root.to_path_buf(),
            tier: ModelTier::StaticZeroGradle,
            modules: vec![module],
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: Vec::new(),
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
            all_reverse_dependents: Default::default(),
            build_scripts: Vec::new(),
            version_catalogs: Vec::new(),
            artifact_resolution: Default::default(),
        }
    }

    /// #490: a two-module workspace where `:app` and `:build-logic` each resolve a different
    /// version of `Foo`; each module must see its own, and `:app` never sees build-logic-only
    /// classes.
    #[test]
    fn module_jar_sets_isolate_conflicting_versions() {
        use knav_binary::{BinaryClass, BinaryClassKind};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\", \":build-logic\")\n",
        )
        .unwrap();
        let app_jar = root.join("app-lib.jar");
        let bl_jar = root.join("build-logic.jar");
        let module = |id: u32, path: &str, dir: PathBuf, lib: &Path| ModuleInfo {
            id: ModuleId(id),
            gradle_path: path.to_string(),
            accessor_key: path.trim_start_matches(':').to_string(),
            dir,
            namespace: None,
            is_android: false,
            source_sets: Vec::new(),
            deps: Vec::new(),
            libraries: vec![knav_project::LibraryEntry {
                coordinates: Some(format!("com.example:foo:{id}.0")),
                jar_path: lib.to_path_buf(),
                sources_jar: None,
            }],
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        };
        let project = WorkspaceModel {
            root: root.clone(),
            tier: ModelTier::StaticZeroGradle,
            modules: vec![
                module(0, ":app", root.join("app"), &app_jar),
                module(1, ":build-logic", root.join("build-logic"), &bl_jar),
            ],
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: vec![vec![ModuleId(0)], vec![ModuleId(1)]],
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
            all_reverse_dependents: Default::default(),
            build_scripts: Vec::new(),
            version_catalogs: Vec::new(),
            artifact_resolution: Default::default(),
        };
        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        let mut binary = BinaryIndex {
            jars: vec![(app_jar, None), (bl_jar, None)],
            classes: vec![
                mk("com.example.Foo", 0),
                mk("com.example.Foo", 1),
                mk("com.example.OnlyBuildLogic", 1),
            ],
            ..BinaryIndex::default()
        };
        binary.rebuild_maps();

        let (module_jars, build_script_jars) = build_module_jar_sets(&project, &binary);
        assert!(module_jars[0].contains(0));
        assert!(!module_jars[0].contains(1));
        assert!(module_jars[1].contains(1));
        assert!(build_script_jars.contains(1));

        let app_scope = JarScope {
            preferred: module_jars[0].clone(),
            build_script_only: build_script_jars.clone(),
        };
        assert_eq!(
            binary
                .lookup_fqn_with_scope("com.example.Foo", Some(&app_scope))
                .unwrap()
                .jar_id,
            0
        );
        assert_eq!(
            binary
                .lookup_fqn_with_scope("com.example.OnlyBuildLogic", Some(&app_scope))
                .map(|c| c.jar_id),
            Some(1),
            "a build-logic-only class stays resolvable as the last candidate"
        );

        let build_logic_scope = JarScope {
            preferred: module_jars[1].clone(),
            build_script_only: build_script_jars,
        };
        assert_eq!(
            binary
                .lookup_fqn_with_scope("com.example.Foo", Some(&build_logic_scope))
                .unwrap()
                .jar_id,
            1
        );
        assert!(binary
            .lookup_fqn_with_scope("com.example.OnlyBuildLogic", Some(&build_logic_scope))
            .is_some());
    }

    /// #490: a single-module workspace with no per-module library information keeps the
    /// historical global binary lookup (never an empty result).
    #[test]
    fn single_module_without_libraries_falls_back_to_global_lookup() {
        use knav_binary::{BinaryClass, BinaryClassKind};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::write(root.join("settings.gradle.kts"), "include(\":app\")\n").unwrap();
        let src = root.join("src");
        let model = single_module_model(&root, &src);
        let mut binary = BinaryIndex {
            jars: vec![(root.join("only.jar"), None)],
            classes: vec![BinaryClass {
                value_class_underlying: None,
                fqn: "com.example.Foo".to_string(),
                simple_name: "Foo".to_string(),
                package: "com.example".to_string(),
                kind: BinaryClassKind::Class,
                super_fqn: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                jar_id: 0,
                is_deprecated: false,
            }],
            ..BinaryIndex::default()
        };
        binary.rebuild_maps();

        let (module_jars, build_script_jars) = build_module_jar_sets(&model, &binary);
        assert!(
            module_jars[0].is_empty(),
            "unknown module classpath must stay empty"
        );
        assert!(build_script_jars.is_empty());

        let scope = JarScope {
            preferred: module_jars[0].clone(),
            build_script_only: build_script_jars,
        };
        assert_eq!(
            binary
                .lookup_fqn_with_scope("com.example.Foo", Some(&scope))
                .unwrap()
                .jar_id,
            0
        );
    }

    /// #122/#154: AGP built-in BuildConfig fields are synthesized for every Android module, and
    /// custom fields carry their declared Kotlin type instead of a hard-coded `String`.
    /// #503: reading a file in module A must not leave A's classpath installed for a binary
    /// lookup reached through a declaration in module B. `decl()` installs B's scope, so the
    /// B-version of a duplicated FQN wins even though A's file was read last.
    #[test]
    fn decl_of_other_module_replaces_stale_binary_scope() {
        use knav_binary::{BinaryClass, BinaryClassKind};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\", \":build-logic\")\n",
        )
        .unwrap();
        let app_src = root.join("app/src");
        let bl_src = root.join("build-logic/src");
        fs::create_dir_all(&app_src).unwrap();
        fs::create_dir_all(&bl_src).unwrap();
        fs::write(app_src.join("App.kt"), "package com.example.app\nclass App\n").unwrap();
        fs::write(
            bl_src.join("Logic.kt"),
            "package com.example.logic\nclass Logic\n",
        )
        .unwrap();
        let app_jar = root.join("app-lib.jar");
        let bl_jar = root.join("build-logic.jar");
        let module = |id: u32, path: &str, dir: PathBuf, src: PathBuf, lib: &Path| ModuleInfo {
            id: ModuleId(id),
            gradle_path: path.to_string(),
            accessor_key: path.trim_start_matches(':').to_string(),
            dir,
            namespace: None,
            is_android: false,
            source_sets: vec![SourceSet {
                name: "main".to_string(),
                kind: SourceSetKind::Main,
                source_dirs: vec![src],
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
                manifest: None,
                depends_on: Vec::new(),
            }],
            deps: Vec::new(),
            libraries: vec![knav_project::LibraryEntry {
                coordinates: Some(format!("com.example:foo:{id}.0")),
                jar_path: lib.to_path_buf(),
                sources_jar: None,
            }],
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        };
        let project = WorkspaceModel {
            root: root.clone(),
            tier: ModelTier::StaticZeroGradle,
            modules: vec![
                module(0, ":app", root.join("app"), app_src.clone(), &app_jar),
                module(
                    1,
                    ":build-logic",
                    root.join("build-logic"),
                    bl_src.clone(),
                    &bl_jar,
                ),
            ],
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: vec![vec![ModuleId(0)], vec![ModuleId(1)]],
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
            all_reverse_dependents: Default::default(),
            build_scripts: Vec::new(),
            version_catalogs: Vec::new(),
            artifact_resolution: Default::default(),
        };
        let mut index = WorkspaceIndex::build_from_model(
            project,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        index.binary.jars = vec![(app_jar, None), (bl_jar, None)];
        index.binary.classes = vec![mk("com.example.Foo", 0), mk("com.example.Foo", 1)];
        index.binary.rebuild_maps();
        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };
        index.set_jar_classpath(vec![set(&[0]), set(&[1])], set(&[1]));

        let app_file = index
            .file_id_for_path(&app_src.join("App.kt"))
            .expect("app file indexed");
        let bl_decl = index
            .fqn_to_decls
            .get("com.example.logic.Logic")
            .and_then(|d| d.first())
            .copied()
            .expect("build-logic declaration indexed");

        // Module A's file is read last...
        index.file(app_file);
        // ...then a declaration in module B is inspected before the binary lookup.
        index.decl(bl_decl);
        assert_eq!(
            index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
            Some(1),
            "module B's classpath must decide the version, not module A's last-read file"
        );

        // The RAII form restores the previous scope instead of leaking B's into the next query.
        index.with_binary_scope(app_file, || {
            assert_eq!(
                index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
                Some(0)
            );
        });
        assert_eq!(
            index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
            Some(1),
            "with_binary_scope must restore the scope it found"
        );

        // The accessor fast path caches the installed scope by the identity of the module's
        // `JarSet`s. Rebuilding the table behind the same `ModuleId` must invalidate that
        // cache, or a stale classpath would silently decide the lookup.
        index.file(app_file);
        assert_eq!(
            index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
            Some(0)
        );
        let old_module_jar = index.module_jars[0].clone();
        let old_build_script = index.build_script_jars.clone();
        let generation_before_rebuild = index.jar_scope_generation;
        index.set_jar_classpath(vec![set(&[1]), set(&[1])], set(&[1]));
        assert_eq!(
            index.jar_scope_generation,
            generation_before_rebuild + 1,
            "a classpath rebuild must bump the fast-path generation"
        );
        index.file(app_file);
        assert_eq!(
            index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
            Some(1),
            "a rebuilt module classpath must replace the cached scope"
        );

        // Force the ABA scenario deterministically: keep the OLD scope installed under the
        // key a pointer-only fast path would compute for the NEW tables (as if the allocator
        // had reused both addresses). The generation in the key must still force a recompute.
        let old_scope = JarScope {
            preferred: old_module_jar.clone(),
            build_script_only: old_build_script.clone(),
        };
        let reused_address_key = (
            Arc::as_ptr(&index.module_jars[0]) as usize,
            Arc::as_ptr(&index.build_script_jars) as usize,
        );
        knav_binary::set_jar_scope(Some(old_scope));
        knav_binary::set_jar_scope_if(reused_address_key, || {
            Some(JarScope {
                preferred: old_module_jar,
                build_script_only: old_build_script,
            })
        });
        index.file(app_file);
        assert_eq!(
            index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
            Some(1),
            "a reused Arc address must not resurrect the pre-rebuild scope"
        );
    }

    /// #533: a scope guard owns the classpath for its whole scan. Inspecting a declaration
    /// from another module inside the guard must not switch the ambient scope away from the
    /// scanned file: rayon reuses worker threads between files, so a leaked switch would make
    /// duplicated-FQN resolution depend on scheduling.
    #[test]
    fn guarded_scope_is_not_switched_by_an_unrelated_declaration() {
        use knav_binary::{BinaryClass, BinaryClassKind};

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        fs::write(
            root.join("settings.gradle.kts"),
            "include(\":app\", \":build-logic\")\n",
        )
        .unwrap();
        let app_src = root.join("app/src");
        let bl_src = root.join("build-logic/src");
        fs::create_dir_all(&app_src).unwrap();
        fs::create_dir_all(&bl_src).unwrap();
        fs::write(app_src.join("App.kt"), "package com.example.app\nclass App\n").unwrap();
        fs::write(
            bl_src.join("Logic.kt"),
            "package com.example.logic\nclass Logic\n",
        )
        .unwrap();

        let mut index = WorkspaceIndex::build(
            &root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        index.binary.jars = vec![
            (root.join("app-lib.jar"), None),
            (root.join("build-logic.jar"), None),
        ];
        index.binary.classes = vec![mk("com.example.Foo", 0), mk("com.example.Foo", 1)];
        index.binary.rebuild_maps();
        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };

        let app_file = index
            .file_id_for_path(&app_src.join("App.kt"))
            .expect("app file indexed");
        let bl_file = index
            .file_id_for_path(&bl_src.join("Logic.kt"))
            .expect("build-logic file indexed");
        let bl_decl = index
            .fqn_to_decls
            .get("com.example.logic.Logic")
            .and_then(|d| d.first())
            .copied()
            .expect("build-logic declaration indexed");
        let app_module = index.files[app_file.0 as usize].module_id.0 as usize;
        let bl_module = index.files[bl_file.0 as usize].module_id.0 as usize;
        let mut module_jars: Vec<Arc<JarSet>> = vec![Arc::new(JarSet::default()); app_module.max(bl_module) + 1];
        module_jars[app_module] = set(&[0]);
        module_jars[bl_module] = set(&[1]);
        index.set_jar_classpath(module_jars, set(&[1]));

        index.with_binary_scope(app_file, || {
            // Reading a file and a declaration from the other module must not re-rank the
            // lookup: the guard, not the last accessor, owns the classpath.
            index.file(bl_file);
            index.decl(bl_decl);
            assert_eq!(
                index.binary.lookup_fqn("com.example.Foo").map(|c| c.jar_id),
                Some(0),
                "the guarded scan's classpath must win over a cross-module accessor"
            );
        });
    }

    #[test]
    fn synthesized_build_config_has_agp_builtins_and_typed_custom_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let src = root.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].is_android = true;
        model.modules[0].build_config_fields = vec![
            BuildConfigField::typed("METADATA_VERSION", "Int"),
            BuildConfigField::untyped("API_URL"),
        ];
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let bc = index
            .binary
            .classes
            .iter()
            .find(|c| c.fqn == "com.example.BuildConfig")
            .expect("BuildConfig must be synthesized for an Android module");
        let member = |name: &str| {
            bc.members
                .iter()
                .find(|m| m.name.as_ref() == name)
                .unwrap_or_else(|| {
                    panic!(
                        "missing {name}: {:?}",
                        bc.members
                            .iter()
                            .map(|m| m.name.as_ref())
                            .collect::<Vec<_>>()
                    )
                })
        };
        assert_eq!(member("DEBUG").return_type.as_ref(), "Boolean");
        assert_eq!(member("VERSION_NAME").return_type.as_ref(), "String");
        assert_eq!(member("VERSION_CODE").return_type.as_ref(), "Int");
        assert_eq!(member("METADATA_VERSION").return_type.as_ref(), "Int");
        assert_eq!(member("API_URL").return_type.as_ref(), "String");
    }

    fn pin_mtime(path: &Path, t: SystemTime) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(t).unwrap();
    }

    /// #127: candidate pruning must visit only declarations that can contain every query byte,
    /// and incremental insert/remove must keep the posting bitsets consistent.
    #[test]
    fn symbol_search_candidates_prune_and_track_updates() {
        let mut s = SymbolSearchIndex::default();
        let a = DeclId {
            file: FileId(0),
            idx: 0,
        };
        let b = DeclId {
            file: FileId(0),
            idx: 1,
        };
        s.insert(a, "Alpha");
        s.insert(b, "BetaWidget");

        // 'z' appears in no declaration: the intersection is empty rather than a full scan.
        let bits = s.candidates(b"zzzz").expect("ascii query is prunable");
        assert_eq!(bits.iter().map(|w| w.count_ones()).sum::<u32>(), 0);

        // Only BetaWidget contains 'w'; the candidate set is a single slot.
        let bits = s.candidates(b"widget").expect("ascii query is prunable");
        assert_eq!(bits.iter().map(|w| w.count_ones()).sum::<u32>(), 1);

        s.remove(b);
        let bits = s.candidates(b"widget").expect("ascii query is prunable");
        assert_eq!(bits.iter().map(|w| w.count_ones()).sum::<u32>(), 0);

        let c = DeclId {
            file: FileId(1),
            idx: 0,
        };
        s.insert(c, "WidgetTwo");
        let bits = s.candidates(b"widget").expect("ascii query is prunable");
        assert_eq!(bits.iter().map(|w| w.count_ones()).sum::<u32>(), 1);
        assert_eq!(s.slots.len(), 2);
    }

    /// #126: the per-slot character sets are inline for ordinary identifiers, and the
    /// heap fallback still follows `swap_remove` correctly when a long name moves slots.
    #[test]
    fn symbol_search_slot_chars_follow_swap_remove() {
        let mut s = SymbolSearchIndex::default();
        let names = [
            "ab",
            "AlphaBetaGammaDeltaEpsilonZeta",
            "xy",
            "WidgetFactoryProviderRepository",
            "q",
            "MediumName",
        ];
        let ids: Vec<DeclId> = (0..names.len() as u32)
            .map(|idx| DeclId {
                file: FileId(0),
                idx,
            })
            .collect();
        for (did, name) in ids.iter().zip(names) {
            s.insert(*did, name);
        }

        let contains = |s: &SymbolSearchIndex, did: DeclId, name: &str| {
            let mut probe = name.to_ascii_lowercase().into_bytes();
            probe.sort_unstable();
            probe.dedup();
            let bits = s.candidates(&probe).expect("ascii query is prunable");
            bits.iter().enumerate().any(|(wi, word)| {
                let mut word = *word;
                let mut found = false;
                while word != 0 {
                    let bit = word.trailing_zeros() as usize;
                    word &= word - 1;
                    found |= s.slots.get(wi * 64 + bit) == Some(&did);
                }
                found
            })
        };

        // Remove slots in an order that forces the last (long) name to move.
        let mut removed = [false; 6];
        for remove_idx in [0usize, 2, 1] {
            let did = ids[remove_idx];
            s.remove(did);
            removed[remove_idx] = true;
            for (i, name) in names.iter().enumerate() {
                if removed[i] {
                    continue;
                }
                assert!(
                    contains(&s, ids[i], name),
                    "missing candidates for {name} after removing {did:?}"
                );
            }
        }
    }

    /// #248: `workspace/symbol` accepts `Class.member` and fully-qualified queries while
    /// plain name queries keep their existing fuzzy behavior.
    #[test]
    fn workspace_symbol_search_accepts_qualified_queries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("A.kt"),
            "package com.example\n\
             class WorkspaceIndex {\n\
                 fun build(): Int = 1\n\
                 val size: Int = 0\n\
                 companion object {\n\
                     fun create(): WorkspaceIndex = WorkspaceIndex()\n\
                 }\n\
             }\n\
             class Other {\n\
                 fun build() {}\n\
             }\n\
             fun topLevel() {}\n",
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let index = WorkspaceIndex::build_from_model(model, opts).unwrap();

        let fqns = |r: &[(DeclId, i32)], index: &WorkspaceIndex| -> Vec<String> {
            r.iter().map(|(d, _)| index.decl(*d).fqn.clone()).collect()
        };

        // `Class.member` scopes the member name to the owning type.
        assert_eq!(
            fqns(&index.search_symbols("WorkspaceIndex.build", 10), &index),
            vec!["com.example.WorkspaceIndex.build"]
        );
        assert_eq!(
            fqns(&index.search_symbols("WorkspaceIndex.size", 10), &index),
            vec!["com.example.WorkspaceIndex.size"]
        );
        // Companion members are reachable through the enclosing type name.
        assert_eq!(
            fqns(&index.search_symbols("WorkspaceIndex.create", 10), &index),
            vec!["com.example.WorkspaceIndex.Companion.create"]
        );

        // Fully-qualified queries pasted from Copy Reference work too.
        assert_eq!(
            fqns(
                &index.search_symbols("com.example.WorkspaceIndex.build", 10),
                &index
            ),
            vec!["com.example.WorkspaceIndex.build"]
        );
        assert_eq!(
            fqns(
                &index.search_symbols("com.example.WorkspaceIndex.Companion.create", 10),
                &index
            ),
            vec!["com.example.WorkspaceIndex.Companion.create"]
        );

        // The owner scopes the member: `Other.build` never returns `WorkspaceIndex.build`.
        assert_eq!(
            fqns(&index.search_symbols("Other.build", 10), &index),
            vec!["com.example.Other.build"]
        );
        // Package-qualified top-level declarations resolve through the FQN fallback.
        assert_eq!(
            fqns(&index.search_symbols("com.example.topLevel", 10), &index),
            vec!["com.example.topLevel"]
        );
        // Owner matching is ASCII case-insensitive, like the rest of the search.
        assert_eq!(
            fqns(&index.search_symbols("workspaceindex.build", 10), &index),
            vec!["com.example.WorkspaceIndex.build"]
        );

        // Plain name queries keep matching every declaration with that name.
        let plain = fqns(&index.search_symbols("build", 10), &index);
        assert!(plain.contains(&"com.example.WorkspaceIndex.build".to_string()));
        assert!(plain.contains(&"com.example.Other.build".to_string()));
        assert!(
            index
                .search_symbols("WorkspaceIndex.missing", 10)
                .is_empty()
        );
    }

    /// #475: a qualified query must apply the same generated/external and companion filters
    /// as the plain symbol index, including the FQN-suffix fallback.
    #[test]
    fn qualified_workspace_symbol_search_respects_generated_and_companion_filters() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        let generated = root.join("build/generated/ksp/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&generated).unwrap();
        fs::write(
            src.join("A.kt"),
            "package com.example\n\
             class Owner {\n\
                 companion object { fun create() {} }\n\
                 fun build() {}\n\
             }\n",
        )
        .unwrap();
        fs::write(
            generated.join("G.kt"),
            "package com.example.generated\nclass Generated { fun build() {} }\n",
        )
        .unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].source_sets[0].generated_dirs = vec![generated.clone()];
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let generated_fid = index
            .file_id_for_path(&generated.join("G.kt"))
            .expect("generated file is indexed");
        assert!(index.file(generated_fid).is_generated);
        assert!(
            index
                .search_symbols("Generated", 10)
                .iter()
                .all(|(d, _)| d.file != generated_fid),
            "the plain query already hides generated declarations"
        );
        let leaked = |index: &WorkspaceIndex, query: &str| -> Vec<String> {
            index
                .search_symbols(query, 10)
                .iter()
                .map(|(d, _)| index.decl(*d).fqn.clone())
                .collect()
        };
        assert!(
            leaked(&index, "Generated.build").is_empty(),
            "qualified queries must not bypass the generated filter: {:?}",
            leaked(&index, "Generated.build")
        );
        assert!(
            leaked(&index, "com.example.generated.Generated.build").is_empty(),
            "the FQN fallback must not resurrect generated declarations"
        );
        assert!(
            leaked(&index, "Owner.Companion").is_empty(),
            "companion objects are not workspace symbols"
        );
        assert_eq!(leaked(&index, "Owner.build"), vec!["com.example.Owner.build"]);
    }

    /// #475: case-insensitive owner matching must search every bucket, not whichever
    /// `FxHashMap` entry iteration visits first.
    #[test]
    fn qualified_owner_lookup_unions_case_insensitive_buckets() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("A.kt"),
            "package com.example\nclass Foo { fun build() {} }\n",
        )
        .unwrap();
        fs::write(
            src.join("B.kt"),
            "package com.example\nclass FOO { fun build() {} }\n",
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let mut fqns: Vec<String> = index
            .search_symbols("foo.build", 10)
            .iter()
            .map(|(d, _)| index.decl(*d).fqn.clone())
            .collect();
        fqns.sort();
        assert_eq!(
            fqns,
            vec!["com.example.FOO.build", "com.example.Foo.build"],
            "every case-insensitive owner bucket must be searched"
        );
    }

    /// #476: a fresh build must produce the same deduplicated subtype postings as an
    /// incremental edit. `class Impl : B, q.B` names the same supertype twice.
    #[test]
    fn subtype_postings_are_deduplicated_on_fresh_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let a = src.join("A.kt");
        fs::write(
            &a,
            "package com.example\nclass B\nclass Impl : B, q.B\n",
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let postings = index.direct_subtypes_of("B").to_vec();
        let mut unique = postings.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(
            postings, unique,
            "fresh build subtype postings must be deduplicated: {postings:?}"
        );

        // The incremental path already deduplicates; both must agree.
        index.update_file(&a, "package com.example\n// edit\nclass B\nclass Impl : B, q.B\n");
        assert_eq!(index.direct_subtypes_of("B"), unique.as_slice());
    }

    fn assert_table_state_eq(a: &WorkspaceIndex, b: &WorkspaceIndex) {
        assert_eq!(a.fqn_to_decls, b.fqn_to_decls, "fqn postings");
        assert_eq!(a.name_to_decls, b.name_to_decls, "name postings");
        assert_eq!(a.pkg_to_decls, b.pkg_to_decls, "package postings");
        assert_eq!(a.extension_by_name, b.extension_by_name, "extension postings");
        assert_eq!(a.members_by_parent, b.members_by_parent, "member postings");
        assert_eq!(a.subtypes_by_super, b.subtypes_by_super, "subtype postings");
        assert_eq!(a.ident_to_files, b.ident_to_files, "identifier postings");
        assert_eq!(a.alias_to_files, b.alias_to_files, "alias postings");
        assert_eq!(a.facade_to_files, b.facade_to_files, "facade postings");
        assert_eq!(a.completion_index.names, b.completion_index.names);
        assert_eq!(a.completion_index.name_bigrams, b.completion_index.name_bigrams);
        assert_eq!(a.completion_index.name_chars, b.completion_index.name_chars);
        assert_eq!(a.completion_index.pkg_names, b.completion_index.pkg_names);
        assert_eq!(a.completion_index.extensions, b.completion_index.extensions);
        assert_eq!(a.completion_index.fqns, b.completion_index.fqns);
        assert_eq!(a.completion_index.annotations, b.completion_index.annotations);
        assert_eq!(a.completion_index.types, b.completion_index.types);
        // #411: the symbol-search index was the only table never compared. `slots` and the
        // by-name postings can legitimately differ in ORDER after a swap-remove on an
        // incremental edit, so compare the posting membership and the actual search results.
        let mut an: Vec<String> = a
            .symbol_index
            .by_name
            .iter()
            .flat_map(|(name, ids)| ids.iter().map(move |id| format!("{}|{:?}", name, id)))
            .collect();
        let mut bn: Vec<String> = b
            .symbol_index
            .by_name
            .iter()
            .flat_map(|(name, ids)| ids.iter().map(move |id| format!("{}|{:?}", name, id)))
            .collect();
        an.sort();
        bn.sort();
        assert_eq!(an, bn, "symbol search postings");
        for query in ["", "a", "gre", "Gr"] {
            let mut ra = a.search_symbols(query, usize::MAX);
            let mut rb = b.search_symbols(query, usize::MAX);
            ra.sort_by_key(|x| format!("{:?}", x));
            rb.sort_by_key(|x| format!("{:?}", x));
            assert_eq!(ra, rb, "workspace symbol results for {query:?}");
        }
    }

    fn assert_summary_eq(a: &WorkspaceIndex, b: &WorkspaceIndex, fid: FileId) {
        let sa = postcard::to_allocvec(&a.files[fid.0 as usize].summary).unwrap();
        let sb = postcard::to_allocvec(&b.files[fid.0 as usize].summary).unwrap();
        assert_eq!(sa, sb, "incremental summary must equal a fresh parse");
    }

    /// #347: a body-only edit must reuse every declaration posting while leaving the index
    /// exactly equal to a fresh build of the edited text.
    #[test]
    fn incremental_body_edit_reuses_postings_and_matches_fresh_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        let before = "package com.example\n\nclass Greeter {\n    fun greet(name: String): String {\n        val prefix = \"Hi\"\n        return prefix + name\n    }\n}\n";
        let after = before.replace("prefix", "salutation");
        fs::write(&file, before).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut incremental =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();

        let counter_before = INCREMENTAL_TABLE_UPDATES.with(|count| count.get());
        let fid = incremental.update_file(&file, &after).unwrap();
        let counter_after = INCREMENTAL_TABLE_UPDATES.with(|count| count.get());
        assert_eq!(
            counter_after,
            counter_before + 1,
            "a body-only edit must take the posting-reuse path"
        );

        fs::write(&file, &after).unwrap();
        let fresh = WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();
        assert_table_state_eq(&incremental, &fresh);
        assert_summary_eq(&incremental, &fresh, fid);
        assert_eq!(incremental.file_text(fid).unwrap().as_ref(), after);
    }

    /// #347: an edit that changes the declaration shape must keep the full rebuild path (and
    /// still land exactly on a fresh build).
    #[test]
    fn structural_edit_falls_back_and_matches_fresh_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "package com.example\nclass Alpha\n").unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut incremental =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();

        let counter_before = INCREMENTAL_TABLE_UPDATES.with(|count| count.get());
        let after = "package com.example\nclass Alpha\nclass Beta\n";
        let fid = incremental.update_file(&file, after).unwrap();
        assert_eq!(
            INCREMENTAL_TABLE_UPDATES.with(|count| count.get()),
            counter_before,
            "adding a declaration must rebuild the postings"
        );

        fs::write(&file, after).unwrap();
        let fresh = WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();
        assert_table_state_eq(&incremental, &fresh);
        assert_summary_eq(&incremental, &fresh, fid);
    }

    fn test_build_opts() -> BuildOptions {
        BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        }
    }

    /// #422: a file indexed under an alias spelling must not leave that key pointing at the
    /// tombstone after `remove_file`, or `file_id_for_path(alias)` returns a dead id.
    #[test]
    fn remove_file_drops_every_alias_path_spelling() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let mut index =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), test_build_opts())
                .unwrap();

        let file = src.join("A.kt");
        let alias = src.join("..").join("kotlin").join("A.kt");
        fs::write(&file, "package com.example\nclass Alias\n").unwrap();
        let fid = index
            .update_file(&alias, "package com.example\nclass Alias\n")
            .unwrap();
        assert_eq!(index.file_id_for_path(&alias), Some(fid));
        assert_eq!(index.file_id_for_path(&file), Some(fid));

        index.remove_file(&file);
        assert_eq!(
            index.file_id_for_path(&alias),
            None,
            "an alternate spelling must not resolve to the removed file's tombstone"
        );
        assert_eq!(index.file_id_for_path(&file), None);
    }

    /// #422: a watched-file DELETED event names a directory, so the whole subtree must leave
    /// the index (and a file-level prefix must remove exactly that file).
    #[test]
    fn remove_tree_drops_every_file_under_a_deleted_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(src.join("pkg/sub")).unwrap();
        fs::create_dir_all(src.join("keep")).unwrap();
        let a = src.join("pkg/A.kt");
        let b = src.join("pkg/sub/B.kt");
        let keep = src.join("keep/C.kt");
        for (path, name) in [(&a, "A"), (&b, "B"), (&keep, "C")] {
            fs::write(path, format!("package com.example\nclass {name}\n")).unwrap();
        }
        let mut index =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), test_build_opts())
                .unwrap();
        assert!(index.file_id_for_path(&a).is_some());
        assert!(index.file_id_for_path(&b).is_some());
        assert!(index.file_id_for_path(&keep).is_some());

        index.remove_tree(&src.join("pkg"));
        assert_eq!(index.file_id_for_path(&a), None);
        assert_eq!(index.file_id_for_path(&b), None);
        assert!(
            index.file_id_for_path(&keep).is_some(),
            "a sibling directory must survive"
        );

        index.remove_tree(&keep);
        assert_eq!(index.file_id_for_path(&keep), None);
    }

    /// #409: incremental edits remove + re-insert one file's declarations, so every posting
    /// list must stay DeclId-ascending exactly like a bulk rebuild. Consumers take
    /// `.first()` on these lists, which made the winner depend on edit history.
    #[test]
    fn incremental_edit_keeps_posting_order_equal_to_fresh_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        // Two files share a package, a FQN, an extension name and a package-level name, so
        // every posting list for file 0 also contains file 1.
        let shared = "package com.example\nfun dup() {}\nfun String.ext() {}\n";
        let file = src.join("A.kt");
        fs::write(&file, shared).unwrap();
        fs::write(src.join("B.kt"), shared).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut incremental =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();

        // A structural edit forces the full remove/insert posting path.
        let after = format!("{shared}fun added() {{}}\n");
        incremental.update_file(&file, &after).unwrap();

        fs::write(&file, &after).unwrap();
        let fresh = WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();
        assert_eq!(
            incremental.fqn_to_decls, fresh.fqn_to_decls,
            "fqn postings must stay DeclId-ascending"
        );
        assert_table_state_eq(&incremental, &fresh);
    }

    /// #410: startup discovery stores the walked (possibly symlinked) path while edits and
    /// deletes arrive canonicalized. Both spellings must resolve to the same FileId, never
    /// fork one file into two entries.
    #[cfg(unix)]
    #[test]
    fn symlinked_source_dir_resolves_canonical_and_walked_paths_to_one_file() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let real = root.join("real");
        let real_src = real.join("main/kotlin");
        fs::create_dir_all(&real_src).unwrap();
        let real_file = real_src.join("A.kt");
        fs::write(&real_file, "package com.example\nclass A\n").unwrap();
        // `root/src` is a symlink to `root/real`, so the walked source dir spells the path
        // differently from its canonical form.
        let link = root.join("src");
        symlink(&real, &link).unwrap();
        let link_src = link.join("main/kotlin");
        let walked_file = link_src.join("A.kt");
        let canonical_file = std::fs::canonicalize(&real_file).unwrap();
        assert_ne!(walked_file, canonical_file);

        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index =
            WorkspaceIndex::build_from_model(single_module_model(&root, &link_src), opts).unwrap();
        let fid = index
            .file_id_for_path(&walked_file)
            .expect("walked path is indexed");
        assert_eq!(
            index.file_id_for_path(&canonical_file),
            Some(fid),
            "canonical path must resolve to the walked file's id"
        );

        let files_before = index.files.len();
        let updated = index
            .update_file(&canonical_file, "package com.example\nclass A2\n")
            .unwrap();
        assert_eq!(updated, fid, "canonical edit must update the indexed file");
        assert_eq!(
            index.files.len(),
            files_before,
            "canonical edit must not fork a second FileId"
        );

        index.remove_file(&walked_file);
        assert!(index.file(fid).is_deleted, "walked delete hits the same file");

        // The opposite direction: startup stores the canonical path and the caller passes
        // the symlinked one.
        let mut index =
            WorkspaceIndex::build_from_model(single_module_model(&root, &real_src), opts).unwrap();
        let fid = index.file_id_for_path(&canonical_file).unwrap();
        let updated = index
            .update_file(&walked_file, "package com.example\nclass A3\n")
            .unwrap();
        assert_eq!(updated, fid);
        index.remove_file(&walked_file);
        assert!(index.file(fid).is_deleted);
    }

    /// #417: Kotlin capitalizes the file stem when it generates the facade class
    /// (`foo.kt` -> `FooKt`), and sanitizes non-identifier characters. An explicit
    /// `@file:JvmName` stays authoritative.
    #[test]
    fn file_facade_fqn_capitalizes_and_sanitizes_the_stem() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("foo.kt"), "package com.example\nfun top() {}\n").unwrap();
        fs::write(
            src.join("createMapForCache.kt"),
            "package com.example\nfun map() {}\n",
        )
        .unwrap();
        fs::write(
            src.join("my-file.kt"),
            "package com.example\nfun dashed() {}\n",
        )
        .unwrap();
        fs::write(
            src.join("renamed.kt"),
            "@file:JvmName(\"Custom\")\npackage com.example\nfun custom() {}\n",
        )
        .unwrap();
        let index = WorkspaceIndex::build_from_model(
            single_module_model(&root, &src),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let facade = |name: &str| {
            let fid = index.file_id_for_path(&src.join(name)).unwrap();
            file_facade_fqn(index.file(fid))
        };
        assert_eq!(facade("foo.kt").as_deref(), Some("com.example.FooKt"));
        assert_eq!(
            facade("createMapForCache.kt").as_deref(),
            Some("com.example.CreateMapForCacheKt")
        );
        assert_eq!(facade("my-file.kt").as_deref(), Some("com.example.My_fileKt"));
        assert_eq!(facade("renamed.kt").as_deref(), Some("com.example.Custom"));
    }

    /// Protobuf/KSP output does not exist in a checkout: `.proto` sources are synthesized as
    /// generated declarations so `UserPreferences.themeBrand` and enum entries resolve.
    #[test]
    fn proto_sources_are_synthesized_as_generated_decls() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();
        let proto = root.join("src/main/proto/user_preferences.proto");
        fs::create_dir_all(proto.parent().unwrap()).unwrap();
        fs::write(
            &proto,
            r#"syntax = "proto3";
option java_package = "com.example.datastore";
option java_multiple_files = true;

enum ThemeBrandProto {
  THEME_BRAND_UNSPECIFIED = 0;
  THEME_BRAND_DEFAULT = 1;
}

message UserPreferences {
  string display_name = 1;
  bool has_done = 2;
  ThemeBrandProto theme_brand = 3;
  repeated int32 followed_topic_ids = 4;
}
"#,
        )
        .unwrap();
        let model = single_module_model(&root, &src);
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let message = index
            .fqn_to_decls
            .get("com.example.datastore.UserPreferences")
            .and_then(|ids| ids.first())
            .copied()
            .expect("proto message was not indexed");
        assert_eq!(index.decl(message).kind, DeclKind::Class);
        let member = |name: &str| {
            index
                .fqn_to_decls
                .get(&format!("com.example.datastore.UserPreferences.{name}"))
                .and_then(|ids| ids.first())
                .copied()
                .unwrap_or_else(|| panic!("missing proto member {name}"))
        };
        assert_eq!(
            index.decl(member("themeBrand")).return_type.as_deref(),
            Some("com.example.datastore.ThemeBrandProto")
        );
        assert_eq!(
            index.decl(member("displayName")).return_type.as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(
            index.decl(member("followedTopicIds")).return_type.as_deref(),
            Some("kotlin.collections.List<kotlin.Int>")
        );
        assert!(index
            .fqn_to_decls
            .contains_key("com.example.datastore.ThemeBrandProto.THEME_BRAND_DEFAULT"));
        let fid = index.file_id_for_path(&proto).unwrap();
        assert!(index.file(fid).is_generated);
    }

    /// #418: the version-catalog pseudo-file is generated, not user source, and every
    /// declaration (containers included) must carry an enclosing span so `workspace/symbol`
    /// and `documentSymbol` never report `0:0` entries.
    #[test]
    fn version_catalog_file_is_generated_and_has_enclosing_spans() {
        use knav_project::{CatalogEntryKind, VersionCatalogEntry, VersionCatalogModel};
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();
        let toml_path = root.join("gradle/libs.versions.toml");
        fs::create_dir_all(toml_path.parent().unwrap()).unwrap();
        fs::write(&toml_path, "[versions]\nkotlin = \"2.0\"\n").unwrap();
        let span = |start: u32, end: u32, line: u32| knav_project::TextSpan {
            start_byte: start,
            end_byte: end,
            start_line: line,
            start_col: 0,
            end_line: line,
            end_col: end - start,
        };
        let mut model = single_module_model(&root, &src);
        model.version_catalogs = vec![VersionCatalogModel {
            name: "libs".to_string(),
            toml_path: toml_path.clone(),
            entries: vec![
                VersionCatalogEntry {
                    path: vec!["versions".to_string(), "kotlin".to_string()],
                    kind: CatalogEntryKind::Version,
                    span: span(10, 30, 2),
                    value: Some("2.0".to_string()),
                },
                VersionCatalogEntry {
                    path: vec![
                        "libraries".to_string(),
                        "compose".to_string(),
                        "ui".to_string(),
                    ],
                    kind: CatalogEntryKind::Library,
                    span: span(40, 70, 4),
                    value: Some("g:a:1".to_string()),
                },
                VersionCatalogEntry {
                    path: vec!["plugins".to_string(), "android".to_string()],
                    kind: CatalogEntryKind::Plugin,
                    span: span(80, 100, 6),
                    value: Some("com.android".to_string()),
                },
            ],
        }];
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let fid = index.file_id_for_path(&toml_path).unwrap();
        let f = index.file(fid);
        assert!(f.is_generated, "the catalog pseudo-file is generated");
        assert!(
            index.search_symbols("libs", 100).iter().all(|(d, _)| d.file != fid),
            "generated declarations must not surface in workspace/symbol"
        );
        // Resolution/completion still uses the populated lookup maps.
        assert_eq!(index.fqn_to_decls.get("libs.versions.kotlin").map(Vec::len), Some(1));
        for (i, d) in f.summary.decls.iter().enumerate() {
            assert!(
                d.full_span.end_byte > d.full_span.start_byte,
                "decl {i} `{}` has an empty span",
                d.fqn
            );
            if let Some(p) = d.parent_idx {
                let parent = &f.summary.decls[p as usize];
                assert!(
                    parent.full_span.start_byte <= d.full_span.start_byte
                        && parent.full_span.end_byte >= d.full_span.end_byte,
                    "decl {i} `{}` is not enclosed by its parent `{}`",
                    d.fqn,
                    parent.fqn
                );
            }
        }
        let root_decl = &f.summary.decls[0];
        for d in &f.summary.decls[1..] {
            assert!(
                root_decl.full_span.start_byte <= d.full_span.start_byte
                    && root_decl.full_span.end_byte >= d.full_span.end_byte,
                "root span must enclose `{}`",
                d.fqn
            );
        }
    }

    /// #385: `subtypes_by_super` is keyed by the import alias name as well as the target
    /// simple name, so renaming only the alias must take the full rebuild path and land on a
    /// fresh build instead of keeping the stale `Base` posting.
    #[test]
    fn alias_rename_falls_back_and_matches_fresh_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(
            &file,
            "package com.example\nimport q.Base as B\nclass Impl : B\n",
        )
        .unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut incremental =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();

        let counter_before = INCREMENTAL_TABLE_UPDATES.with(|count| count.get());
        let after = "package com.example\nimport q.Base as BB\nclass Impl : BB\n";
        let fid = incremental.update_file(&file, after).unwrap();
        assert_eq!(
            INCREMENTAL_TABLE_UPDATES.with(|count| count.get()),
            counter_before,
            "an alias rename changes subtype keys and must rebuild the postings"
        );

        fs::write(&file, after).unwrap();
        let fresh = WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();
        assert_table_state_eq(&incremental, &fresh);
        assert_summary_eq(&incremental, &fresh, fid);
    }

    /// #383: a >300-char prefix match scores below the substring bound, so the prefix fast
    /// path must not return early and hide a short name containing the query.
    #[test]
    fn workspace_symbol_search_prefix_fast_path_keeps_substring_matches() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let query = "zq383";
        let long = format!("{query}{}", "A".repeat(320));
        let short = format!("X{query}");
        fs::write(
            src.join("A.kt"),
            format!("package com.example\nclass {long}\nclass {short}\n"),
        )
        .unwrap();

        let index = WorkspaceIndex::build_from_model(
            single_module_model(&root, &src),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let best = index.search_symbols(query, 1);
        assert_eq!(best.len(), 1);
        assert_eq!(
            index.decl(best[0].0).name,
            short,
            "the substring match outranks the long prefix match"
        );
    }

    /// #383: startup discovery keeps the walked (symlinked) path while edits arrive
    /// canonicalized; both must map to one FileId instead of duplicating postings.
    #[cfg(unix)]
    #[test]
    fn symlinked_source_dir_update_reuses_the_existing_file_id() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let real = root.join("real/main/kotlin");
        fs::create_dir_all(&real).unwrap();
        let file = real.join("A.kt");
        fs::write(&file, "package com.example\nclass A\n").unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(root.join("real"), &link).unwrap();
        let src = link.join("main/kotlin");

        let mut index = WorkspaceIndex::build_from_model(
            single_module_model(&root, &src),
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        assert_eq!(index.files.len(), 1);

        index
            .update_file(&src.join("A.kt"), "package com.example\nclass A { fun f() {} }\n")
            .unwrap();
        assert_eq!(
            index.files.len(),
            1,
            "a symlinked source path must not create a second FileId"
        );
        assert_eq!(
            index.name_to_decls["A"].len(),
            1,
            "postings must not double"
        );
    }

    #[test]
    fn workspace_symbol_search_survives_incremental_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(
            &file,
            "package com.example\nclass Alpha\nclass BetaWidget\n",
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();

        let names = |r: &[(DeclId, i32)], index: &WorkspaceIndex| -> Vec<String> {
            r.iter().map(|(d, _)| index.decl(*d).name.clone()).collect()
        };
        assert!(
            names(&index.search_symbols("widget", 10), &index).contains(&"BetaWidget".to_string())
        );
        assert!(index.search_symbols("zzzz", 10).is_empty());

        index
            .update_file(&file, "package com.example\nclass Omega\n")
            .unwrap();
        let all = names(&index.search_symbols("", 100), &index);
        assert!(
            index.search_symbols("Alpha", 10).is_empty(),
            "all = {all:?}"
        );
        assert!(names(&index.search_symbols("Omega", 10), &index).contains(&"Omega".to_string()));

        index.remove_file(&file);
        assert!(index.search_symbols("Omega", 10).is_empty());
    }

    /// #286: a generated source edited during a session must stay out of `workspace/symbol`,
    /// exactly like a fresh startup, while completion still sees its declarations.
    #[test]
    fn generated_file_edits_never_enter_workspace_symbol() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        let gen_dir = root.join("build/generated/source/kapt/main");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&gen_dir).unwrap();
        let generated = gen_dir.join("G.kt");
        fs::write(
            &generated,
            "package com.example.gen\nclass GeneratedThing\n",
        )
        .unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].source_sets[0].generated_dirs = vec![gen_dir.clone()];
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();

        assert!(index.search_symbols("GeneratedThing", 10).is_empty());
        // Completion is name-based and intentionally keeps generated declarations.
        assert!(index.name_to_decls.contains_key("GeneratedThing"));

        // Regenerating the file (watched CHANGED / didOpen) must not flip it into the symbol index.
        index
            .update_file(
                &generated,
                "package com.example.gen\nclass GeneratedThing\nclass FreshGenerated\n",
            )
            .unwrap();
        assert!(index.search_symbols("GeneratedThing", 10).is_empty());
        assert!(index.search_symbols("FreshGenerated", 10).is_empty());
        assert!(index.name_to_decls.contains_key("FreshGenerated"));

        // Removal must not leave a dangling symbol posting behind either.
        index.remove_file(&generated);
        assert!(index.search_symbols("FreshGenerated", 10).is_empty());
    }

    /// Regression: `CompletionIndex::names` postings are removed with `binary_search`, so they
    /// must stay sorted across incremental edits. Appending unsorted left stale `DeclIds` that
    /// pointed past a file's declaration array and panicked completion.
    #[test]
    fn completion_name_postings_stay_sorted_across_incremental_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let a = src.join("A.kt");
        let b = src.join("B.kt");
        let c = src.join("C.kt");
        fs::write(&a, "class Foo\n").unwrap();
        fs::write(&b, "class Foo\n").unwrap();
        fs::write(&c, "class Foo\n").unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();

        // Two edits that grow then shrink A's declaration list. The old postings must be
        // removed exactly, even though other files' ids sit around them.
        index.update_file(&a, "class Foo\nclass Foo\n").unwrap();
        index.update_file(&a, "class Foo\n").unwrap();

        let posting = &index.completion_index.names["foo"];
        let mut expected: Vec<DeclId> = Vec::new();
        for fid in [FileId(0), FileId(1), FileId(2)] {
            expected.push(DeclId { file: fid, idx: 0 });
        }
        expected.sort_unstable();
        assert_eq!(posting, &expected, "stale or missing name postings");
        // Every posting must point at an existing declaration (no out-of-bounds).
        for did in index.completion_index.names.values().flatten() {
            let file = index.get_file(did.file).unwrap();
            assert!(
                (did.idx as usize) < file.summary.decls.len(),
                "dangling {did:?}"
            );
        }
    }

    /// Regression: the bulk completion rebuild merges per-thread partial postings. The
    /// merged bigram/char postings must still equal the union of every name's declarations
    /// (sorted and deduplicated), exactly as the previous sequential append-then-sort did.
    #[test]
    fn completion_bigram_and_char_postings_match_name_postings() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("A.kt"),
            "package com.example\nclass Alpha\nclass Alaska\nfun beta() {}\n",
        )
        .unwrap();
        fs::write(
            src.join("B.kt"),
            "package com.example\nclass Alabama\nfun alphabet() {}\ninterface Zeta\n",
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let index = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let ci = &index.completion_index;

        let mut bigrams: FxHashMap<[u8; 2], Vec<DeclId>> = FxHashMap::default();
        let mut chars: FxHashMap<u8, Vec<DeclId>> = FxHashMap::default();
        for (name, decls) in &ci.names {
            for bg in CompletionIndex::unique_bigrams(name) {
                bigrams.entry(bg).or_default().extend_from_slice(decls);
            }
            for ch in CompletionIndex::unique_chars(name) {
                chars.entry(ch).or_default().extend_from_slice(decls);
            }
        }
        for posting in bigrams.values_mut() {
            posting.sort_unstable();
            posting.dedup();
        }
        for posting in chars.values_mut() {
            posting.sort_unstable();
            posting.dedup();
        }
        assert_eq!(ci.name_bigrams, bigrams);
        assert_eq!(ci.name_chars, chars);
    }

    fn assert_completion_index_eq(a: &WorkspaceIndex, b: &WorkspaceIndex) {
        assert_eq!(a.completion_index.names, b.completion_index.names, "names");
        assert_eq!(
            a.completion_index.name_bigrams, b.completion_index.name_bigrams,
            "name_bigrams"
        );
        assert_eq!(
            a.completion_index.name_chars, b.completion_index.name_chars,
            "name_chars"
        );
        assert_eq!(
            a.completion_index.pkg_names, b.completion_index.pkg_names,
            "pkg_names"
        );
        assert_eq!(
            a.completion_index.extensions, b.completion_index.extensions,
            "extensions"
        );
        assert_eq!(
            a.completion_index.extensions_by_receiver, b.completion_index.extensions_by_receiver,
            "extensions_by_receiver"
        );
        assert_eq!(
            a.completion_index.generic_extensions, b.completion_index.generic_extensions,
            "generic_extensions"
        );
        assert_eq!(a.completion_index.fqns, b.completion_index.fqns, "fqns");
        assert_eq!(
            a.completion_index.annotations, b.completion_index.annotations,
            "annotations"
        );
        assert_eq!(a.completion_index.types, b.completion_index.types, "types");
    }

    /// #488: a long sequence of declaration-adding/renaming/removing edits plus a file
    /// delete/restore must leave every `CompletionIndex` posting exactly equal to a fresh
    /// rebuild. The batch diff only skips slots that are provably unchanged, so this is the
    /// safety net for the diff predicate.
    #[test]
    fn completion_index_batch_diff_matches_fresh_rebuild_over_twenty_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let a = src.join("A.kt");
        let b = src.join("B.kt");
        let mut a_text = String::from("package com.example\n\nclass Alpha\ninterface Beta\n");
        fs::write(&a, &a_text).unwrap();
        fs::write(&b, "package com.example\n\nclass Gamma\n").unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut incremental =
            WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();

        for step in 0..20 {
            match step % 5 {
                0 => a_text.push_str(&format!("class Added{step}\n")),
                1 => {
                    a_text =
                        a_text.replace(&format!("Added{}", step - 1), &format!("Renamed{step}"))
                }
                2 => a_text.push_str(&format!("fun helper{step}(): Int = {step}\n")),
                3 => {
                    a_text = a_text.replace(
                        &format!("fun helper{}(): Int = {}\n", step - 1, step - 1),
                        "",
                    )
                }
                _ => {
                    // Delete B once. It is intentionally not restored: a fresh build
                    // would reuse the tombstoned FileId while the incremental index never
                    // does, so DeclId parity is only meaningful without a resurrection.
                    if b.exists() {
                        incremental.remove_file(&b);
                        fs::remove_file(&b).unwrap();
                    }
                }
            }
            fs::write(&a, &a_text).unwrap();
            incremental.update_file(&a, &a_text).unwrap();

            let fresh =
                WorkspaceIndex::build_from_model(single_module_model(&root, &src), opts).unwrap();
            assert_completion_index_eq(&incremental, &fresh);
        }
    }

    /// #488: on 50k declarations a one-declaration edit performs exactly two `DeclId`
    /// updates (one remove + one insert) instead of one per declaration in each direction.
    /// A deterministic operation counter is used instead of flaky wall-clock timing.
    #[test]
    fn completion_batch_diff_touches_only_changed_declarations_on_50k() {
        let span = TextSpan::default();
        let decls: Vec<DeclSummary> = (0..50_000)
            .map(|i| {
                catalog_decl(
                    format!("item{i}"),
                    format!("p.Item{i}"),
                    DeclKind::Class,
                    None,
                    span,
                    None,
                )
            })
            .collect();
        let fid = FileId(0);
        let mut ci = CompletionIndex::default();
        ci.insert_file_decls(fid, "p", &decls);

        // Rename exactly one declaration; every DeclId slot keeps its position.
        let mut edited = decls.clone();
        edited[30].name = "renamedItem".to_string();
        edited[30].fqn = "p.RenamedItem".to_string();

        COMPLETION_DECL_UPDATES.with(|count| count.set(0));
        ci.replace_file_decls(fid, "p", &decls, "p", &edited);
        let batch_updates = COMPLETION_DECL_UPDATES.with(|count| count.get());
        let naive_updates = decls.len() + edited.len();
        assert_eq!(batch_updates, 2, "only the changed slot may be touched");
        assert!(
            naive_updates >= 5 * batch_updates,
            "batch diff must be at least 5x cheaper: {batch_updates} vs {naive_updates}"
        );

        let mut fresh = CompletionIndex::default();
        fresh.insert_file_decls(fid, "p", &edited);
        assert_eq!(ci.names, fresh.names);
        assert_eq!(ci.name_bigrams, fresh.name_bigrams);
        assert_eq!(ci.name_chars, fresh.name_chars);
        assert_eq!(ci.pkg_names, fresh.pkg_names);
        assert_eq!(ci.extensions, fresh.extensions);
        assert_eq!(ci.extensions_by_receiver, fresh.extensions_by_receiver);
        assert_eq!(ci.generic_extensions, fresh.generic_extensions);
        assert_eq!(ci.fqns, fresh.fqns);
        assert_eq!(ci.annotations, fresh.annotations);
        assert_eq!(ci.types, fresh.types);
    }

    /// #489: receiver buckets are maintained by insert/replace/remove exactly like a fresh
    /// insertion, companion owners are reachable from the owner name, and generic receivers
    /// go to the always-queried generic list instead of a name bucket.
    #[test]
    fn completion_receiver_buckets_follow_edits() {
        let span = TextSpan::default();
        let mut row = catalog_decl(
            "weight".into(),
            "androidx.RowScope.weight".into(),
            DeclKind::Function,
            None,
            span,
            None,
        );
        row.modifiers.is_extension = true;
        row.receiver_type = Some("RowScope".into());
        let mut generic = catalog_decl(
            "letIt".into(),
            "p.letIt".into(),
            DeclKind::Function,
            None,
            span,
            None,
        );
        generic.modifiers.is_extension = true;
        generic.receiver_type = Some("T".into());
        generic.type_params = vec!["T".into()];
        let mut companion = catalog_decl(
            "create".into(),
            "p.Foo.Companion.create".into(),
            DeclKind::Function,
            None,
            span,
            None,
        );
        companion.modifiers.is_extension = true;
        companion.receiver_type = Some("Foo.Companion".into());
        let decls = vec![row, generic, companion];
        let did = |idx: u32| DeclId { file: FileId(0), idx };

        let mut ci = CompletionIndex::default();
        ci.insert_file_decls(FileId(0), "p", &decls);
        assert_eq!(ci.extensions_by_receiver["rowscope"], vec![did(0)]);
        assert_eq!(ci.extensions_by_receiver["foo"], vec![did(2)]);
        assert_eq!(ci.extensions_by_receiver["companion"], vec![did(2)]);
        assert_eq!(ci.generic_extensions, vec![did(1)]);

        // A receiver rewrite moves the posting; unrelated buckets stay untouched.
        let mut edited = decls.clone();
        edited[0].receiver_type = Some("ColumnScope".into());
        ci.replace_file_decls(FileId(0), "p", &decls, "p", &edited);
        assert!(!ci.extensions_by_receiver.contains_key("rowscope"));
        assert_eq!(ci.extensions_by_receiver["columnscope"], vec![did(0)]);
        assert_eq!(ci.extensions_by_receiver["foo"], vec![did(2)]);
        assert_eq!(ci.generic_extensions, vec![did(1)]);

        let mut fresh = CompletionIndex::default();
        fresh.insert_file_decls(FileId(0), "p", &edited);
        assert_eq!(ci.extensions_by_receiver, fresh.extensions_by_receiver);
        assert_eq!(ci.generic_extensions, fresh.generic_extensions);

        ci.remove_file_decls(FileId(0), "p", &edited);
        assert!(ci.extensions_by_receiver.is_empty());
        assert!(ci.generic_extensions.is_empty());
    }

    /// Regression for #73: a same-byte-length rewrite inside the same mtime tick must not
    /// be served from the workspace disk cache.
    #[test]
    fn workspace_cache_invalidates_same_size_same_mtime_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "fun alphaOne(): Int = 1\n").unwrap();
        let pinned = SystemTime::UNIX_EPOCH
            + Duration::from_secs(1_700_000_000)
            + Duration::from_nanos(123_456_789);
        pin_mtime(&file, pinned);

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };

        let first = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(first.last_stats.cache_hits, 0);
        assert_eq!(first.last_stats.parsed_fresh, 1);
        assert!(first.name_to_decls.contains_key("alphaOne"));

        // Unchanged file (same size, mtime and content) is still a cache hit.
        let second = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(second.last_stats.cache_hits, 1);
        assert_eq!(second.last_stats.parsed_fresh, 0);
        assert!(second.name_to_decls.contains_key("alphaOne"));

        // Same byte length and the exact same mtime: only the content hash can detect this.
        fs::write(&file, "fun betaTwoX(): Int = 2\n").unwrap();
        pin_mtime(&file, pinned);

        let third = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(third.last_stats.cache_hits, 0);
        assert_eq!(third.last_stats.parsed_fresh, 1);
        assert!(third.name_to_decls.contains_key("betaTwoX"));
        assert!(!third.name_to_decls.contains_key("alphaOne"));
    }

    /// #142: a warm build must trust the cached stat stamp (size, mtime, ctime, inode)
    /// instead of re-opening and SHA-256-hashing every source file, and a real edit must
    /// still re-parse exactly that file.
    #[test]
    fn warm_cache_hit_does_not_rehash_unchanged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "fun unchangedOne(): Int = 1\n").unwrap();

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };
        let first = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(first.last_stats.parsed_fresh, 1);

        HASH_FILE_CALLS.store(0, std::sync::atomic::Ordering::Relaxed);
        let second = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(second.last_stats.cache_hits, 1);
        assert_eq!(second.last_stats.parsed_fresh, 0);
        assert!(second.name_to_decls.contains_key("unchangedOne"));
        #[cfg(unix)]
        assert_eq!(
            HASH_FILE_CALLS.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "warm cache hits must not hash/read the file"
        );

        // A real edit changes the stamp and must re-parse exactly that file.
        fs::write(&file, "fun changedTwo(): Int = 2\n").unwrap();
        let third = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(third.last_stats.cache_hits, 0);
        assert_eq!(third.last_stats.parsed_fresh, 1);
        assert!(third.name_to_decls.contains_key("changedTwo"));
        assert!(!third.name_to_decls.contains_key("unchangedOne"));
    }

    /// Warm startup must reproduce the cold index exactly: same files, same summaries and
    /// every derived lookup table byte-for-byte equal after loading from the disk cache.
    #[test]
    fn warm_cache_load_builds_identical_index_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("A.kt"),
            "package com.example.a\n\n\
             class Alpha { fun member(): Int = 1 }\n\n\
             fun Alpha.extension(): Int = member()\n\n\
             object Holder { val value = Alpha() }\n\n\
             fun topLevel(x: Int): Int = x\n",
        )
        .unwrap();
        fs::write(
            src.join("B.kt"),
            "package com.example.b\n\n\
             import com.example.a.Alpha\nimport com.example.a.extension\n\n\
             class Beta : Alpha() {\n\
                 fun use() = extension()\n\
                 fun named(arg: Int = 1) = arg\n\
             }\n\n\
             fun callSite() = Beta().named(arg = 2)\n",
        )
        .unwrap();

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };
        let cold = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(cold.last_stats.parsed_fresh, 2);
        let warm = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(warm.last_stats.cache_hits, 2);
        assert_eq!(warm.last_stats.parsed_fresh, 0);

        assert_eq!(cold.path_to_file, warm.path_to_file);
        assert_eq!(cold.fqn_to_decls, warm.fqn_to_decls);
        assert_eq!(cold.name_to_decls, warm.name_to_decls);
        assert_eq!(cold.pkg_to_decls, warm.pkg_to_decls);
        assert_eq!(cold.extension_by_name, warm.extension_by_name);
        assert_eq!(cold.members_by_parent, warm.members_by_parent);
        assert_eq!(cold.subtypes_by_super, warm.subtypes_by_super);
        assert_eq!(cold.ident_to_files, warm.ident_to_files);
        assert_eq!(cold.alias_to_files, warm.alias_to_files);
        assert_eq!(cold.facade_to_files, warm.facade_to_files);
        assert_eq!(cold.android_res.entries.len(), warm.android_res.entries.len());
        assert_eq!(cold.binary.classes.len(), warm.binary.classes.len());
        assert_eq!(cold.files.len(), warm.files.len());
        for (c, w) in cold.files.iter().zip(&warm.files) {
            assert_eq!(c.id, w.id);
            assert_eq!(c.path, w.path);
            assert_eq!(c.summary.package, w.summary.package);
            assert_eq!(c.summary.decls.len(), w.summary.decls.len());
            assert_eq!(c.summary.occurrences.len(), w.summary.occurrences.len());
            assert_eq!(c.summary.imports.len(), w.summary.imports.len());
        }
    }

    /// #221: a stat stamp is only trusted when it carries ctime + inode and sub-second
    /// timestamps. Otherwise a same-size rewrite inside one timestamp tick would be served
    /// stale, so the content hash decides instead.
    #[test]
    fn workspace_cache_hashes_when_the_stat_stamp_is_untrusted() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("A.kt");
        fs::write(&file, "fun oldName(): Int = 1\n").unwrap();
        let stamp = file_stamp(&file).unwrap();
        let summary = parse_file(&file, "class A\n").unwrap();
        let old_hash = hash_bytes(b"fun oldName(): Int = 1\n");
        let new_hash = hash_bytes(b"fun newName(): Int = 1\n");

        let entry = |stamp: FileStamp, hash: [u8; 32]| CachedFileEntry {
            path: file.clone(),
            size: stamp.size,
            mtime_secs: stamp.mtime_secs,
            mtime_nanos: stamp.mtime_nanos,
            ctime_secs: stamp.ctime_secs,
            ctime_nanos: stamp.ctime_nanos,
            inode: stamp.inode,
            hash,
            summary: summary.clone(),
        };

        // A full sub-second stamp is trusted and must not hash.
        assert!(stamp.is_trusted());
        let trusted = entry(stamp, old_hash);
        assert!(cached_entry_is_fresh_with(&trusted, stamp, || panic!(
            "a trusted stamp must not hash"
        )));

        // No ctime/inode (non-Unix): the content hash decides.
        let untrusted = FileStamp {
            ctime_secs: 0,
            ctime_nanos: 0,
            inode: 0,
            ..stamp
        };
        assert!(!untrusted.is_trusted());
        let cached = entry(untrusted, old_hash);
        assert!(cached_entry_is_fresh_with(&cached, untrusted, || Some(old_hash)));
        // Same size, same stamp, different content: the hash still detects the rewrite.
        assert!(!cached_entry_is_fresh_with(&cached, untrusted, || Some(new_hash)));

        // Coarse timestamps (whole seconds) are not trusted even with ctime/inode.
        let coarse = FileStamp {
            mtime_nanos: 0,
            ctime_nanos: 0,
            ..stamp
        };
        assert!(!coarse.is_trusted());
        // A changed stamp never reaches the hash at all.
        let changed = FileStamp {
            size: untrusted.size + 1,
            ..untrusted
        };
        assert!(!cached_entry_is_fresh_with(&cached, changed, || panic!(
            "a mismatched stamp must not hash"
        )));
    }

    /// #477: the layout and Compose synthesis caches must defer to the content hash when the
    /// stat stamp cannot prove a file unchanged (coarse timestamps or no ctime/inode).
    #[test]
    fn synthesis_cache_keys_hash_untrusted_stamps() {
        let trusted = FileStamp {
            size: 4,
            mtime_secs: 10,
            mtime_nanos: 7,
            ctime_secs: 10,
            ctime_nanos: 7,
            inode: 42,
        };
        assert!(trusted.is_trusted());
        assert_eq!(
            layout_source_key(None, Some(trusted), || panic!(
                "a trusted stamp must not hash"
            )),
            layout_source_key(None, Some(trusted), || panic!(
                "a trusted stamp must not hash"
            ))
        );
        assert_eq!(
            compose_file_key(None, Some(trusted), || panic!(
                "a trusted stamp must not hash"
            )),
            compose_file_key(None, Some(trusted), || panic!(
                "a trusted stamp must not hash"
            ))
        );

        let untrusted = FileStamp {
            mtime_nanos: 0,
            ..trusted
        };
        assert!(!untrusted.is_trusted());
        assert_ne!(
            layout_source_key(None, Some(untrusted), || Some([1; 32])),
            layout_source_key(None, Some(untrusted), || Some([2; 32])),
            "an untrusted layout stamp must defer to the content hash"
        );
        assert_ne!(
            compose_file_key(None, Some(untrusted), || Some([1; 32])),
            compose_file_key(None, Some(untrusted), || Some([2; 32])),
            "an untrusted Compose stamp must defer to the content hash"
        );
    }

    /// #221: the Android resource cache compares content hashes when a stamp is untrusted.
    #[test]
    fn android_res_cache_hashes_when_the_stat_stamp_is_untrusted() {
        let path = PathBuf::from("/tmp/res/values/strings.xml");
        let stamp = FileStamp {
            size: 10,
            mtime_secs: 5,
            mtime_nanos: 0,
            ctime_secs: 0,
            ctime_nanos: 0,
            inode: 0,
        };
        let entry = |stamp: FileStamp, hash: [u8; 32]| ResFileStamp {
            path: path.clone(),
            module_id: 0,
            namespace: Some("com.example".to_string()),
            stamp,
            hash,
        };
        assert!(!stamp.is_trusted());
        assert!(res_stamp_matches(&entry(stamp, [1; 32]), &entry(stamp, [1; 32])));
        assert!(
            !res_stamp_matches(&entry(stamp, [1; 32]), &entry(stamp, [2; 32])),
            "a same-size rewrite inside one timestamp tick must invalidate the cache"
        );

        let trusted = FileStamp {
            mtime_nanos: 9,
            ctime_secs: 5,
            ctime_nanos: 9,
            inode: 7,
            ..stamp
        };
        assert!(trusted.is_trusted());
        assert!(
            res_stamp_matches(&entry(trusted, [1; 32]), &entry(trusted, [2; 32])),
            "a trusted stamp does not need the hash"
        );
        let other = FileStamp {
            size: trusted.size + 1,
            ..trusted
        };
        assert!(!res_stamp_matches(
            &entry(trusted, [1; 32]),
            &entry(other, [1; 32])
        ));
    }

    /// #379: #309 changed the indexed resource set (styleable `<attr>` children become
    /// `R.attr` entries) without bumping the cache format. A cache written by an older
    /// version must be rejected outright instead of being reused with entries missing.
    #[test]
    fn android_res_cache_rejects_an_older_format_version() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let stale = (
            ANDROID_RES_CACHE_VERSION - 1,
            (Vec::<ResFileStamp>::new(), AndroidResourceIndex::default()),
        );
        fs::write(
            cache_dir.join("android_res.bin"),
            postcard::to_allocvec(&stale).unwrap(),
        )
        .unwrap();
        assert!(
            load_android_res_cache(&cache_dir, &[]).is_none(),
            "an older cache format must never be reused"
        );
    }

    /// #379/#380: v7 added `tools:` URI references and the merged-table reference set. A v6
    /// cache must be rejected outright instead of being reused with references missing.
    #[test]
    fn android_res_cache_v6_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let stale = (
            6u32,
            (Vec::<ResFileStamp>::new(), AndroidResourceIndex::default()),
        );
        fs::write(
            cache_dir.join("android_res.bin"),
            postcard::to_allocvec(&stale).unwrap(),
        )
        .unwrap();
        assert!(ANDROID_RES_CACHE_VERSION > 6);
        assert!(
            load_android_res_cache(&cache_dir, &[]).is_none(),
            "a v6 cache predates the tools-URI and merged-table reference changes"
        );
    }

    /// #460: the cache manifest stamps files only, so an AAR-only module (namespace, no res
    /// files) added after the cache was written must still refresh the namespace allow-list.
    #[test]
    fn android_res_cache_refreshes_workspace_namespaces() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let res = root.join("app/res");
        fs::create_dir_all(res.join("values")).unwrap();
        fs::write(
            res.join("values/strings.xml"),
            "<resources><string name=\"app_name\">App</string></resources>",
        )
        .unwrap();
        let cache = root.join(".knav/cache");
        fs::create_dir_all(&cache).unwrap();
        let app = vec![(0u32, Some("com.app".to_string()), vec![res])];
        let first = android_resource_index(Some(&cache), &app, &[]);
        assert!(first.has_namespace("com.app"));
        assert!(!first.has_namespace("com.lib"));

        // `:lib` has a namespace but its resources come from an AAR: no file changes, so
        // the cached index is reused and its namespace set must be refreshed from inputs.
        let mut with_lib = app;
        with_lib.push((1, Some("com.lib".to_string()), Vec::new()));
        let second = android_resource_index(Some(&cache), &with_lib, &[]);
        assert!(second.has_namespace("com.lib"));
    }

    /// #142: the Android resource index is persisted and reused while every input file
    /// is unchanged; touching one XML file forces a rebuild from disk.
    #[test]
    fn android_resource_cache_is_reused_until_a_file_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let res = root.join("src/main/res");
        let values = res.join("values");
        fs::create_dir_all(&values).unwrap();
        let strings = values.join("strings.xml");
        fs::write(
            &strings,
            "<resources><string name=\"hello\">Hi</string></resources>\n",
        )
        .unwrap();
        fs::write(
            root.join("src/main/AndroidManifest.xml"),
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application android:label=\"@string/hello\" />\n</manifest>\n",
        )
        .unwrap();

        let inputs = vec![(0u32, Some("com.example".to_string()), vec![res.clone()])];
        let cache_dir = root.join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();

        let first = android_resource_index(Some(&cache_dir), &inputs, &[]);
        assert!(first.entries.iter().any(|e| e.name == "hello"));

        // Seed the cache with a sentinel: if the warm call rebuilds instead of loading,
        // the sentinel disappears.
        let manifest = collect_res_manifest(&inputs, &[]);
        let mut sentinel = AndroidResourceIndex::default();
        sentinel.entries.push(knav_android::ResourceEntry {
            module_id: 0,
            namespace: Some("com.example".to_string()),
            kind: knav_android::ResourceKind::String,
            name: "sentinel".to_string(),
            file: res.join("sentinel.xml"),
            line: 0,
            col: 0,
            value_preview: None,
            name_span: None,
        });
        save_android_res_cache(&cache_dir, &manifest, &sentinel);

        let warm = android_resource_index(Some(&cache_dir), &inputs, &[]);
        assert!(warm.entries.iter().any(|e| e.name == "sentinel"));
        assert!(!warm.entries.iter().any(|e| e.name == "hello"));

        // A real edit invalidates the manifest and rebuilds from the XML.
        fs::write(
            &strings,
            "<resources><string name=\"hello\">Hello again</string><string name=\"other\">O</string></resources>\n",
        )
        .unwrap();
        let rebuilt = android_resource_index(Some(&cache_dir), &inputs, &[]);
        assert!(!rebuilt.entries.iter().any(|e| e.name == "sentinel"));
        assert!(rebuilt.entries.iter().any(|e| e.name == "hello"));
        assert!(rebuilt.entries.iter().any(|e| e.name == "other"));
    }

    /// #431: a manifest owned by a source set without `res/` is a first-class project input
    /// and its `@string/app_name` reference resolves to another module's `strings.xml`.
    #[test]
    fn manifest_only_reference_resolves_to_another_modules_string() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let manifest = root.join("feature/src/debug/AndroidManifest.xml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(
            &manifest,
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application android:label=\"@string/app_name\"/>\n</manifest>\n",
        )
        .unwrap();
        let strings = root.join("app/src/main/res/values/strings.xml");
        fs::create_dir_all(strings.parent().unwrap()).unwrap();
        fs::write(
            &strings,
            "<resources><string name=\"app_name\">App</string></resources>\n",
        )
        .unwrap();

        let mut model = single_module_model(root, &root.join("src"));
        model.modules[0].namespace = Some("com.feature".to_string());
        model.modules[0].source_sets[0].source_dirs.clear();
        model.modules[0].source_sets[0].manifest = Some(manifest.clone());

        let mut app = model.modules[0].clone();
        app.id = ModuleId(1);
        app.gradle_path = ":app".to_string();
        app.accessor_key = "app".to_string();
        app.dir = root.join("app");
        app.namespace = Some("com.app".to_string());
        app.source_sets[0].resource_dirs = vec![root.join("app/src/main/res")];
        app.source_sets[0].manifest = None;
        model.modules.push(app);

        let index = WorkspaceIndex::build_from_model(model, test_build_opts()).unwrap();

        let refs = index.android_res.references_to(
            Some("com.feature"),
            knav_android::ResourceKind::String,
            "app_name",
            true,
        );
        assert_eq!(refs.len(), 1, "{refs:?}");
        assert!(refs[0].file.ends_with("AndroidManifest.xml"));

        let entries = index.android_res.lookup(
            Some("com.feature"),
            knav_android::ResourceKind::String,
            "app_name",
            &[0],
        );
        assert!(
            entries
                .iter()
                .any(|e| e.file == canonicalize_best_effort(&strings)),
            "the manifest reference must resolve to the other module's strings.xml: {entries:?}"
        );
    }

    /// #431: the resource cache's stamped read set includes explicit manifests, so editing a
    /// manifest that has no adjacent `res/` invalidates the cached index.
    #[test]
    fn android_res_cache_tracks_manifest_only_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let manifest = root.join("app/src/debug/AndroidManifest.xml");
        fs::create_dir_all(manifest.parent().unwrap()).unwrap();
        fs::write(
            &manifest,
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application android:label=\"@string/first\"/>\n</manifest>\n",
        )
        .unwrap();
        let manifests = vec![(0u32, Some("com.example".to_string()), manifest.clone())];
        let cache_dir = root.join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();

        let first = android_resource_index(Some(&cache_dir), &[], &manifests);
        assert!(!first
            .references_to(None, knav_android::ResourceKind::String, "first", false)
            .is_empty());

        fs::write(
            &manifest,
            "<manifest xmlns:android=\"http://schemas.android.com/apk/res/android\">\n  <application android:label=\"@string/second\"/>\n</manifest>\n",
        )
        .unwrap();
        let second = android_resource_index(Some(&cache_dir), &[], &manifests);
        assert!(second
            .references_to(None, knav_android::ResourceKind::String, "first", false)
            .is_empty());
        assert!(!second
            .references_to(None, knav_android::ResourceKind::String, "second", false)
            .is_empty());
    }

    /// Wait (briefly) for the process-global interner to reclaim a test-unique prefix.
    /// Reclamation is deferred while any test in the process holds an `InternGuard`, so a
    /// plain count assertion would be racy under a parallel test run.
    fn assert_symbols_reclaimed(prefix: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let n = knav_syntax::interned_symbol_count_with_prefix(prefix);
            if n == 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{n} symbols with prefix {prefix} were never released"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// #223: a cache from another layout must be rejected from its version header, before
    /// postcard decodes (and interns) every summary in the payload.
    #[test]
    fn workspace_cache_version_is_rejected_before_decoding() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let src = tmp.path().join("A.kt");
        let prefix = "zq223ver";
        let content = format!("package com.example\nclass {prefix}Alpha(val {prefix}Beta: Int)\n");
        fs::write(&src, &content).unwrap();
        let summary = parse_file(&src, &content).unwrap();

        let stale = WorkspaceFileCacheRef {
            format_version: WORKSPACE_CACHE_VERSION - 1,
            entries: vec![CachedFileEntryRef {
                path: &src,
                size: content.len() as u64,
                mtime_secs: 0,
                mtime_nanos: 0,
                ctime_secs: 0,
                ctime_nanos: 0,
                inode: 0,
                hash: [0u8; 32],
                summary: &summary,
            }],
        };
        let bytes = postcard::to_allocvec(&stale).unwrap();
        drop(stale);
        // `parse_file` interned the names without retaining them; release so the assertion
        // measures only what `load_file_cache` itself decodes.
        release_summary_symbols(&summary);
        drop(summary);
        assert_symbols_reclaimed(prefix);

        fs::write(cache_dir.join("workspace_files.bin"), bytes).unwrap();
        assert!(load_file_cache(&cache_dir).is_empty());
        assert_symbols_reclaimed(prefix);
    }

    /// #383: a discarded cache payload was never retained in an index, so releasing it must
    /// not steal the symbol references owned by a live index that shares a name.
    #[test]
    fn workspace_cache_discard_keeps_live_owners_symbols() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let prefix = "zq223tail";
        fs::write(
            src.join("Live.kt"),
            format!("package com.example\nclass {prefix}Gamma\n"),
        )
        .unwrap();

        let model = single_module_model(&root, &src);
        let live = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        assert_eq!(knav_syntax::file_owned_symbol_count_with_prefix(prefix), 1);

        // A cache entry sharing that name, followed by trailing bytes so it is discarded.
        let cache_dir = root.join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let cached_path = root.join("Deleted.kt");
        let content = format!("package com.example\nclass {prefix}Gamma\n");
        fs::write(&cached_path, &content).unwrap();
        let summary = parse_file(&cached_path, &content).unwrap();
        // Never release `summary`: it was never retained and shares the live name.
        let current = WorkspaceFileCacheRef {
            format_version: WORKSPACE_CACHE_VERSION,
            entries: vec![CachedFileEntryRef {
                path: &cached_path,
                size: content.len() as u64,
                mtime_secs: 0,
                mtime_nanos: 0,
                ctime_secs: 0,
                ctime_nanos: 0,
                inode: 0,
                hash: [0u8; 32],
                summary: &summary,
            }],
        };
        let mut bytes = postcard::to_allocvec(&current).unwrap();
        bytes.extend_from_slice(&[0xde, 0xad]);
        drop(current);
        drop(summary);
        fs::write(cache_dir.join("workspace_files.bin"), bytes).unwrap();

        assert!(load_file_cache(&cache_dir).is_empty());
        assert_eq!(
            knav_syntax::file_owned_symbol_count_with_prefix(prefix),
            1,
            "discarding a never-retained summary must leave the live owner intact"
        );
        drop(live);
        assert_symbols_reclaimed(prefix);
    }

    /// #223: cached entries for files that no longer exist are decoded and then dropped by
    /// `parse_all_files`. They were never retained, so dropping them must not release the
    /// symbols a live index still owns.
    #[test]
    fn workspace_cache_releases_unused_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let gone = src.join("Gone.kt");
        let prefix = "zq223left";
        fs::write(
            &gone,
            format!("package com.example\nclass {prefix}Epsilon(val {prefix}Zeta: Int)\n"),
        )
        .unwrap();

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };
        let first = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(first.last_stats.parsed_fresh, 1);
        let owned = knav_syntax::file_owned_symbol_count_with_prefix(prefix);
        assert!(owned > 0);

        // Remove the cached file and add another one so the cache is loaded but the entry
        // for `Gone.kt` is never used while `first` still owns the shared names.
        fs::remove_file(&gone).unwrap();
        fs::write(src.join("Kept.kt"), "package com.example\nclass Kept\n").unwrap();
        let second = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(second.last_stats.parsed_fresh, 1);
        assert_eq!(
            knav_syntax::file_owned_symbol_count_with_prefix(prefix),
            owned,
            "discarding a never-retained cache entry must not release a live index's symbols"
        );
        drop(second);
        drop(first);
        assert_symbols_reclaimed(prefix);
    }

    /// #532: a warm-cache entry that is decoded but not reused (because the file changed)
    /// must release its unique interned names. Only the reused entry's names may stay
    /// owned by the new index.
    #[test]
    fn workspace_cache_releases_discarded_entries_symbols() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let changed = src.join("Changed.kt");
        let kept = src.join("Kept.kt");
        let old_prefix = "zq532old";
        let new_prefix = "zq532new";
        let kept_prefix = "zq532keep";
        fs::write(
            &changed,
            format!("package com.example\nclass {old_prefix}Alpha\n"),
        )
        .unwrap();
        fs::write(
            &kept,
            format!("package com.example\nclass {kept_prefix}Beta\n"),
        )
        .unwrap();

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };
        let cold = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(cold.last_stats.parsed_fresh, 2);
        drop(cold);
        assert_symbols_reclaimed(old_prefix);
        assert_symbols_reclaimed(kept_prefix);

        // Change `Changed.kt` (different length, so the stat stamp cannot match) while
        // `Kept.kt` stays a cache hit.
        fs::write(
            &changed,
            format!("package com.example\nclass {new_prefix}GammaLonger\n"),
        )
        .unwrap();
        let warm = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(warm.last_stats.cache_hits, 1);
        assert_eq!(warm.last_stats.parsed_fresh, 1);

        // The discarded entry's unique names must be gone; the reused entry's stay owned.
        assert_symbols_reclaimed(old_prefix);
        assert!(
            knav_syntax::file_owned_symbol_count_with_prefix(new_prefix) > 0,
            "the re-parsed file must own its new names"
        );
        assert!(
            knav_syntax::file_owned_symbol_count_with_prefix(kept_prefix) > 0,
            "the reused cache entry must stay retained"
        );

        drop(warm);
        assert_symbols_reclaimed(new_prefix);
        assert_symbols_reclaimed(kept_prefix);
    }

    /// #217: a cache written by an older `ParsedFileSummary` layout carries an older
    /// format version and must be rejected before postcard can misinterpret the summary.
    /// Trailing bytes after a valid payload must also be rejected.
    #[test]
    fn workspace_cache_rejects_stale_layout_and_trailing_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let cache_dir = tmp.path().join(".knav/cache");
        fs::create_dir_all(&cache_dir).unwrap();
        let cache_path = cache_dir.join("workspace_files.bin");
        let src = tmp.path().join("A.kt");
        fs::write(&src, "class A\n").unwrap();
        let summary = parse_file(&src, "class A\n").unwrap();

        // 18 is the version that shipped before `jvm_name_annotations` changed tuple arity.
        // A non-empty entry makes acceptance distinguishable from a clean rejection.
        let stale = WorkspaceFileCacheRef {
            format_version: 18,
            entries: vec![CachedFileEntryRef {
                path: &src,
                size: 8,
                mtime_secs: 0,
                mtime_nanos: 0,
                ctime_secs: 0,
                ctime_nanos: 0,
                inode: 0,
                hash: [0u8; 32],
                summary: &summary,
            }],
        };
        fs::write(&cache_path, postcard::to_allocvec(&stale).unwrap()).unwrap();
        assert!(
            load_file_cache(&cache_dir).is_empty(),
            "a cache from a previous summary layout must be rejected"
        );

        let current = WorkspaceFileCacheRef {
            format_version: WORKSPACE_CACHE_VERSION,
            entries: vec![CachedFileEntryRef {
                path: &src,
                size: 8,
                mtime_secs: 0,
                mtime_nanos: 0,
                ctime_secs: 0,
                ctime_nanos: 0,
                inode: 0,
                hash: [0u8; 32],
                summary: &summary,
            }],
        };
        let mut bytes = postcard::to_allocvec(&current).unwrap();
        bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
        fs::write(&cache_path, bytes).unwrap();
        assert!(
            load_file_cache(&cache_dir).is_empty(),
            "trailing bytes must never decode as a valid cache"
        );
    }

    /// #24: a fully warm build (zero freshly parsed files) must not re-serialize the workspace
    /// cache. Serializing would copy every cached `ParsedFileSummary` into a second in-memory
    /// buffer only to write back identical bytes.
    #[test]
    fn workspace_cache_is_not_rewritten_on_fully_warm_build() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "package com.example\nclass Warm\n").unwrap();

        let model = single_module_model(root, &src);
        let opts = BuildOptions {
            use_disk_cache: true,
            index_binaries: false,
            static_project_only: true,
        };

        let first = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        assert_eq!(first.last_stats.parsed_fresh, 1);
        let cache_path = root.join(".knav/cache/workspace_files.bin");
        let cold_bytes = fs::read(&cache_path).unwrap();

        let second = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(second.last_stats.cache_hits, 1);
        assert_eq!(second.last_stats.parsed_fresh, 0);
        assert!(second.name_to_decls.contains_key("Warm"));
        assert_eq!(
            fs::read(&cache_path).unwrap(),
            cold_bytes,
            "fully warm build must not rewrite the workspace cache"
        );
    }

    /// #152: Compose Multiplatform `Res` and its nested accessors are synthesized from
    /// `composeResources/**` without any Gradle run or generated sources on disk.
    #[test]
    fn compose_multiplatform_res_is_synthesized_from_compose_resources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
        let module = root.join("shared");
        let compose = module.join("src/commonMain/composeResources");
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::create_dir_all(compose.join("drawable")).unwrap();
        fs::create_dir_all(compose.join("files")).unwrap();
        fs::write(
            module.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
        )
        .unwrap();
        fs::write(
            compose.join("values/strings.xml"),
            r#"<resources>
  <string name="app_name">App</string>
  <plurals name="items"><item quantity="one">One</item></plurals>
  <string-array name="tabs"><item>A</item></string-array>
</resources>"#,
        )
        .unwrap();
        fs::write(compose.join("drawable/icon.xml"), "<shape/>").unwrap();
        fs::write(compose.join("files/data.json"), "{}").unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        assert_eq!(
            model.modules[0].compose_resources_package.as_deref(),
            Some("com.example.shared.resources")
        );
        assert_eq!(model.modules[0].compose_resources_dirs.len(), 1);
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let strings = index
            .binary
            .lookup_fqn("com.example.shared.resources.Res.string")
            .expect("Res.string object");
        assert!(strings.members.iter().any(|m| &*m.name == "app_name"));
        assert!(
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.plurals")
                .is_some()
        );
        assert!(
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.array")
                .is_some()
        );
        assert!(
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.drawable")
                .is_some()
        );
        assert!(
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.files")
                .is_some()
        );
        let accessors = index
            .binary
            .lookup_facade_member("com.example.shared.resources", "app_name");
        assert!(accessors.iter().any(|(_, m)| {
            m.receiver_type.as_deref() == Some("com.example.shared.resources.Res.string")
        }));
    }

    /// #433: Compose values kinds must map to their real resource types, and an
    /// `integer-array` must not be synthesized as a `StringArrayResource`.
    #[test]
    fn compose_res_synthesizes_dimen_bool_integer_and_drops_integer_arrays() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
        let module = root.join("shared");
        let compose = module.join("src/commonMain/composeResources");
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::write(
            module.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
        )
        .unwrap();
        fs::write(
            compose.join("values/values.xml"),
            r#"<resources>
  <dimen name="gap">8dp</dimen>
  <bool name="enabled">true</bool>
  <integer name="count">3</integer>
  <string-array name="tabs"><item>A</item></string-array>
  <integer-array name="nums"><item>1</item></integer-array>
</resources>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let pkg = "com.example.shared.resources";
        let member_type = |kind: &str, name: &str| {
            index
                .binary
                .lookup_fqn(&format!("{pkg}.Res.{kind}"))
                .and_then(|c| {
                    c.members
                        .iter()
                        .find(|m| &*m.name == name)
                        .map(|m| m.return_type.to_string())
                })
        };
        assert_eq!(
            member_type("dimen", "gap").as_deref(),
            Some("org.jetbrains.compose.resources.DimenResource")
        );
        assert_eq!(
            member_type("bool", "enabled").as_deref(),
            Some("org.jetbrains.compose.resources.BoolResource")
        );
        assert_eq!(
            member_type("integer", "count").as_deref(),
            Some("org.jetbrains.compose.resources.IntegerResource")
        );
        assert_eq!(
            member_type("array", "tabs").as_deref(),
            Some("org.jetbrains.compose.resources.StringArrayResource")
        );
        assert_eq!(
            member_type("array", "nums"),
            None,
            "integer-array must not be typed as a string array"
        );
    }

    /// #311: `tools:viewBindingIgnore="true"` on a layout root suppresses synthesis, and a
    /// qualifier variant only disappears when every variant of that binding opts out.
    #[test]
    fn view_binding_synthesis_respects_tools_view_binding_ignore() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        for dir in ["layout", "layout-land"] {
            fs::create_dir_all(app.join("src/main/res").join(dir)).unwrap();
        }
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        let ignored = |id: &str| {
            format!(
                r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:tools="http://schemas.android.com/tools"
    tools:viewBindingIgnore="true">
  <TextView android:id="@+id/{id}" />
</FrameLayout>"#
            )
        };
        let active = |id: &str| {
            format!(
                r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/{id}" />
</FrameLayout>"#
            )
        };
        let layout = app.join("src/main/res/layout");
        let land = app.join("src/main/res/layout-land");
        // Every variant opts out -> no binding at all.
        fs::write(layout.join("all_ignored.xml"), ignored("gone")).unwrap();
        fs::write(land.join("all_ignored.xml"), ignored("gone_land")).unwrap();
        // One active variant keeps the binding (and merges the other variant's ids).
        fs::write(layout.join("mostly_ignored.xml"), ignored("portrait_only")).unwrap();
        fs::write(land.join("mostly_ignored.xml"), active("landscape_only")).unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        assert!(
            index
                .binary
                .lookup_fqn("com.ex.app.databinding.AllIgnoredBinding")
                .is_none(),
            "AGP generates no binding when every variant opts out"
        );
        let binding = index
            .binary
            .lookup_fqn("com.ex.app.databinding.MostlyIgnoredBinding")
            .expect("one active variant keeps the binding");
        let names: Vec<&str> = binding.members.iter().map(|m| &*m.name).collect();
        assert!(names.contains(&"landscapeOnly"), "{names:?}");
        assert!(
            !names.contains(&"portraitOnly"),
            "an ignored variant must not contribute ids: {names:?}"
        );
    }

    /// #379: qualifier variants merge in AGP preference order (default configuration
    /// first), not directory-walk order. Reversing `android_res.entries` must not change
    /// the synthesized binding's root or field types.
    #[test]
    fn view_binding_qualifier_merge_is_independent_of_entry_order() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        let layout = app.join("src/main/res/layout");
        let land = app.join("src/main/res/layout-land");
        fs::create_dir_all(&layout).unwrap();
        fs::create_dir_all(&land).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            layout.join("activity_main.xml"),
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/title" />
</LinearLayout>"#,
        )
        .unwrap();
        fs::write(
            land.join("activity_main.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <Button android:id="@+id/title" />
</FrameLayout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let merged_types = |index: &WorkspaceIndex| -> Vec<(String, String)> {
            index
                .binary
                .lookup_fqn("com.ex.app.databinding.ActivityMainBinding")
                .expect("ActivityMainBinding")
                .members
                .iter()
                .filter(|m| matches!(&*m.name, "root" | "title"))
                .map(|m| (m.name.to_string(), m.return_type.to_string()))
                .collect()
        };

        let forward = merged_types(&index);
        assert!(
            forward
                .iter()
                .any(|(n, t)| n == "root" && t == "android.widget.LinearLayout"),
            "the default configuration must win the root type: {forward:?}"
        );
        assert!(
            forward
                .iter()
                .any(|(n, t)| n == "title" && t == "android.widget.TextView"),
            "the default configuration must win a field type: {forward:?}"
        );

        index.android_res.entries.reverse();
        index.refresh_android_synthesis();
        assert_eq!(
            merged_types(&index),
            forward,
            "qualifier merge must not depend on resource entry order"
        );
    }

    /// #483: Navigation SafeArgs classes are synthesized when AGP has not generated them,
    /// with action methods on the Directions companion and Args properties/factories.
    #[test]
    fn navigation_safeargs_is_synthesized_when_not_generated() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let src = root.join("src/main/kotlin");
        let res = root.join("src/main/res");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(res.join("navigation")).unwrap();
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();
        fs::write(
            res.join("navigation/nav_graph.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android"
    xmlns:app="http://schemas.android.com/apk/res-auto" android:id="@+id/nav_graph">
  <fragment android:id="@+id/homeFragment" android:name="com.example.ui.home.HomeFragment">
    <action android:id="@+id/action_homeFragment_to_detailFragment"
        app:destination="@id/detailFragment" />
    <argument android:name="userId" app:argType="string" />
    <argument android:name="count" app:argType="integer" android:defaultValue="0" />
  </fragment>
  <fragment android:id="@+id/detailFragment" android:name="com.example.ui.detail.DetailFragment">
    <argument android:name="itemId" app:argType="long" />
  </fragment>
</navigation>"#,
        )
        .unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].is_android = true;
        model.modules[0].source_sets[0].resource_dirs = vec![res];
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let args = index
            .binary
            .lookup_fqn("com.example.ui.home.HomeFragmentArgs")
            .expect("HomeFragmentArgs");
        let ctor = &args.ctor_params[0];
        assert_eq!(
            ctor.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            vec!["userId", "count"]
        );
        assert_eq!(ctor[0].ty, "String");
        assert_eq!(ctor[1].ty, "Int");
        assert!(ctor[1].has_default, "android:defaultValue gives a default");
        assert!(args.members.iter().any(|m| &*m.name == "userId"));
        assert!(args.members.iter().any(|m| &*m.name == "toBundle"));

        let args_companion = index
            .binary
            .lookup_fqn("com.example.ui.home.HomeFragmentArgs.Companion")
            .expect("Args companion");
        for name in ["fromBundle", "fromSavedStateHandle"] {
            let m = args_companion
                .members
                .iter()
                .find(|m| &*m.name == name)
                .unwrap_or_else(|| panic!("missing {name}"));
            assert_eq!(&*m.return_type, "com.example.ui.home.HomeFragmentArgs");
        }

        let directions = index
            .binary
            .lookup_fqn("com.example.ui.home.HomeFragmentDirections.Companion")
            .expect("Directions companion");
        let action = directions
            .members
            .iter()
            .find(|m| &*m.name == "actionHomeFragmentToDetailFragment")
            .expect("action method");
        assert_eq!(&*action.return_type, "androidx.navigation.NavDirections");
        assert_eq!(
            action
                .params
                .as_ref()
                .unwrap()
                .names
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>(),
            vec!["itemId"],
            "action parameters come from the target destination"
        );
        assert!(
            directions
                .members
                .iter()
                .any(|m| &*m.name == "ACTION_HOME_FRAGMENT_TO_DETAIL_FRAGMENT")
        );

        // A generated Args file on disk suppresses only that class.
        let generated = root.join("build/generated/safeargs");
        fs::create_dir_all(&generated).unwrap();
        fs::write(
            generated.join("HomeFragmentArgs.kt"),
            "package com.example.ui.home\nclass HomeFragmentArgs\n",
        )
        .unwrap();
        let mut model2 = single_module_model(&root, &src);
        model2.modules[0].is_android = true;
        model2.modules[0].source_sets[0].resource_dirs =
            vec![root.join("src/main/res")];
        model2.modules[0].source_sets[0].generated_dirs = vec![generated];
        let index2 = WorkspaceIndex::build_from_model(
            model2,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        assert!(
            index2
                .binary
                .lookup_fqn("com.example.ui.home.HomeFragmentArgs")
                .is_none(),
            "generated Args must suppress synthesis"
        );
        assert!(
            index2
                .binary
                .lookup_fqn("com.example.ui.home.HomeFragmentDirections.Companion")
                .is_some(),
            "Directions still synthesize"
        );
    }

    /// #551: an action may target a destination declared in ANOTHER module. SafeArgs runs on
    /// the merged graph, so the action method still takes that destination's arguments;
    /// same-module action arguments must not change.
    #[test]
    fn safeargs_action_args_include_cross_module_destination() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let app_src = root.join("app/src/main/kotlin");
        let app_res = root.join("app/src/main/res");
        let feature_res = root.join("feature/src/main/res");
        fs::create_dir_all(&app_src).unwrap();
        fs::create_dir_all(app_res.join("navigation")).unwrap();
        fs::create_dir_all(feature_res.join("navigation")).unwrap();
        fs::write(app_src.join("A.kt"), "package com.example.app\nclass A\n").unwrap();
        fs::write(
            app_res.join("navigation/app_nav.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android" xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:id="@+id/home" android:name="com.example.app.Home">
    <action android:id="@+id/toDetail" app:destination="@id/detail" />
    <action android:id="@+id/toLocal" app:destination="@id/local" />
  </fragment>
  <fragment android:id="@+id/local" android:name="com.example.app.Local">
    <argument android:name="title" app:argType="string" />
  </fragment>
</navigation>"#,
        )
        .unwrap();
        fs::write(
            feature_res.join("navigation/feature_nav.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android" xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:id="@+id/detail" android:name="com.example.feature.Detail">
    <argument android:name="id" app:argType="integer" />
  </fragment>
</navigation>"#,
        )
        .unwrap();

        let mut model = single_module_model(&root, &app_src);
        model.modules[0].is_android = true;
        model.modules[0].namespace = Some("com.example.app".to_string());
        model.modules[0].source_sets[0].resource_dirs = vec![app_res];
        let mut feature = model.modules[0].clone();
        feature.id = ModuleId(1);
        feature.gradle_path = ":feature".to_string();
        feature.accessor_key = "feature".to_string();
        feature.dir = root.join("feature");
        feature.namespace = Some("com.example.feature".to_string());
        feature.source_sets[0].source_dirs = Vec::new();
        feature.source_sets[0].resource_dirs = vec![feature_res];
        model.modules.push(feature);

        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let directions = index
            .binary
            .lookup_fqn("com.example.app.HomeDirections.Companion")
            .expect("HomeDirections companion");
        let params = |method: &str| -> Vec<(String, String)> {
            let m = directions
                .members
                .iter()
                .find(|m| &*m.name == method)
                .unwrap_or_else(|| panic!("missing {method}"));
            let p = m.params.as_ref().unwrap();
            p.names
                .iter()
                .zip(p.types.iter())
                .map(|(n, t)| (n.to_string(), t.to_string()))
                .collect()
        };
        assert_eq!(
            params("actionToDetail"),
            vec![("id".to_string(), "Int".to_string())],
            "a destination in another module contributes its arguments"
        );
        assert_eq!(
            params("actionToLocal"),
            vec![("title".to_string(), "String".to_string())],
            "same-module action arguments are unchanged"
        );
    }

    /// #551 follow-up: the merged-graph destination ranking runs ONCE per synthesis refresh,
    /// not once per module. Ranking scans every module's source sets, so per-module work made
    /// synthesis O(modules x destinations) on large multi-module projects.
    #[test]
    fn safeargs_ranks_navigation_destinations_once_per_refresh() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let src = root.join("app/src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.kt"), "package com.example.app\nclass A\n").unwrap();

        let mut res_dirs = Vec::new();
        for i in 0..3 {
            let res = root.join(format!("m{i}/src/main/res"));
            fs::create_dir_all(res.join("navigation")).unwrap();
            fs::write(
                res.join("navigation/nav.xml"),
                format!(
                    r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android" xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:id="@+id/dest{i}" android:name="com.example.D{i}">
    <argument android:name="arg{i}" app:argType="string" />
  </fragment>
</navigation>"#
                ),
            )
            .unwrap();
            res_dirs.push(res);
        }

        let mut model = single_module_model(&root, &src);
        model.modules[0].is_android = true;
        model.modules[0].namespace = Some("com.example.m0".to_string());
        model.modules[0].source_sets[0].resource_dirs = vec![res_dirs[0].clone()];
        for i in 1..3usize {
            let mut module = model.modules[0].clone();
            module.id = ModuleId(i as u32);
            module.gradle_path = format!(":m{i}");
            module.accessor_key = format!("m{i}");
            module.dir = root.join(format!("m{i}"));
            module.namespace = Some(format!("com.example.m{i}"));
            module.source_sets[0].source_dirs = Vec::new();
            module.source_sets[0].resource_dirs = vec![res_dirs[i].clone()];
            model.modules.push(module);
        }

        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let rank_calls = || SOURCE_SET_RANK_CALLS.with(|count| count.get());
        let before = rank_calls();
        index.refresh_android_synthesis();
        assert_eq!(
            rank_calls() - before,
            3,
            "each distinct navigation file is ranked once per refresh, independent of module count"
        );
    }

    /// #483: duplicate destination FQNs across `main` and `freeDebug` resolve to the variant
    /// source set (`main` < build type < flavor < variant), independent of walk order.
    #[test]
    fn safeargs_duplicate_fqn_prefers_variant_source_set() {
        assert!(
            source_set_variant_rank_name("main")
                < source_set_variant_rank_name("debug")
        );
        assert!(
            source_set_variant_rank_name("debug")
                < source_set_variant_rank_name("free")
        );
        assert!(
            source_set_variant_rank_name("free")
                < source_set_variant_rank_name("freeDebug")
        );
        assert_eq!(source_set_variant_rank_name("androidTest"), 0);

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let src = root.join("src/main/kotlin");
        let main_res = root.join("src/main/res");
        let variant_res = root.join("src/freeDebug/res");
        fs::create_dir_all(&src).unwrap();
        for res in [&main_res, &variant_res] {
            fs::create_dir_all(res.join("navigation")).unwrap();
        }
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();
        fs::write(
            main_res.join("navigation/nav.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android" xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:id="@+id/homeFragment" android:name="com.example.HomeFragment">
    <argument android:name="fromMain" app:argType="string" />
  </fragment>
</navigation>"#,
        )
        .unwrap();
        fs::write(
            variant_res.join("navigation/nav.xml"),
            r#"<navigation xmlns:android="http://schemas.android.com/apk/res/android" xmlns:app="http://schemas.android.com/apk/res-auto">
  <fragment android:id="@+id/homeFragment" android:name="com.example.HomeFragment">
    <argument android:name="fromVariant" app:argType="integer" />
  </fragment>
</navigation>"#,
        )
        .unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].is_android = true;
        model.modules[0].source_sets[0].resource_dirs = vec![main_res.clone()];
        model.modules[0].source_sets.push(SourceSet {
            name: "freeDebug".to_string(),
            kind: SourceSetKind::Main,
            source_dirs: Vec::new(),
            generated_dirs: Vec::new(),
            resource_dirs: vec![variant_res.clone()],
            manifest: None,
            depends_on: Vec::new(),
        });
        assert!(
            source_set_variant_rank(&model, &variant_res.join("navigation/nav.xml"))
                > source_set_variant_rank(&model, &main_res.join("navigation/nav.xml"))
        );
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let args = index
            .binary
            .lookup_fqn("com.example.HomeFragmentArgs")
            .expect("HomeFragmentArgs");
        let names: Vec<&str> = args.ctor_params[0]
            .iter()
            .map(|p| p.name.as_str())
            .collect();
        assert_eq!(names, vec!["fromVariant"], "freeDebug wins over main");
    }

    /// #153: synthesized ViewBinding classes expose typed id fields plus static
    /// `inflate`/`bind`, and `<include>` fields use the included binding type.
    #[test]
    fn synthesized_view_binding_has_typed_fields_and_static_factories() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(app.join("src/main/res/layout")).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            app.join("src/main/res/layout/main_view.xml"),
            r#"<layout xmlns:android="http://schemas.android.com/apk/res/android">
  <LinearLayout android:id="@+id/root_container">
    <androidx.recyclerview.widget.RecyclerView android:id="@+id/recycler" />
    <TextView android:id="@+id/title" />
    <include android:id="@+id/header" layout="@layout/header" />
  </LinearLayout>
</layout>"#,
        )
        .unwrap();
        fs::write(
            app.join("src/main/res/layout/header.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/header_title" />
</FrameLayout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let binding = index
            .binary
            .lookup_fqn("com.ex.app.databinding.MainViewBinding")
            .expect("MainViewBinding");
        let member = |name: &str| {
            binding
                .members
                .iter()
                .find(|m| &*m.name == name)
                .unwrap_or_else(|| panic!("missing member {name}"))
        };
        assert_eq!(&*member("root").return_type, "android.widget.LinearLayout");
        assert_eq!(
            &*member("recycler").return_type,
            "androidx.recyclerview.widget.RecyclerView"
        );
        assert_eq!(&*member("title").return_type, "android.widget.TextView");
        assert_eq!(
            &*member("header").return_type,
            "com.ex.app.databinding.HeaderBinding"
        );
        assert!(
            index
                .binary
                .lookup_fqn("com.ex.app.databinding.HeaderBinding")
                .is_some()
        );
        let inflates: Vec<_> = binding
            .members
            .iter()
            .filter(|m| &*m.name == "inflate")
            .collect();
        assert_eq!(inflates.len(), 3, "three inflate overloads");
        assert!(inflates.iter().all(|m| {
            m.is_static() && &*m.return_type == "com.ex.app.databinding.MainViewBinding"
        }));
        let bind = member("bind");
        assert!(bind.is_static());
        assert_eq!(&*bind.return_type, "com.ex.app.databinding.MainViewBinding");
    }

    /// #461: an `<include>` field must use the namespace of the module that OWNS the
    /// included layout, and a DataBinding `<layout>` must synthesize its variables.
    #[test]
    fn include_binding_uses_layout_owner_namespace_and_data_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":app", ":design")"#,
        )
        .unwrap();
        let app = root.join("app");
        let design = root.join("design");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(design.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(app.join("src/main/res/layout")).unwrap();
        fs::create_dir_all(design.join("src/main/res/layout")).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { dataBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            design.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.design"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            design.join("src/main/res/layout/toolbar.xml"),
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/title" />
</FrameLayout>"#,
        )
        .unwrap();
        fs::write(
            app.join("src/main/res/layout/main.xml"),
            r#"<layout xmlns:android="http://schemas.android.com/apk/res/android">
  <data>
    <variable name="vm" type="com.ex.app.MainViewModel"/>
  </data>
  <LinearLayout android:id="@+id/root_container">
    <include android:id="@+id/header" layout="@layout/toolbar" />
  </LinearLayout>
</layout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let binding = index
            .binary
            .lookup_fqn("com.ex.app.databinding.MainBinding")
            .expect("MainBinding");
        let member = |name: &str| {
            binding
                .members
                .iter()
                .find(|m| &*m.name == name)
                .unwrap_or_else(|| panic!("missing member {name}"))
        };
        assert_eq!(
            &*member("header").return_type,
            "com.ex.design.databinding.ToolbarBinding",
            "the include field belongs to the layout owner, not the including module"
        );
        assert_eq!(&*member("vm").return_type, "com.ex.app.MainViewModel");
        assert_eq!(&*member("setVm").return_type, "Unit");
    }

    /// #550: an `<include>` field type depends on the namespace of the module that OWNS the
    /// included layout, so deleting that layout must invalidate the INCLUDING module's
    /// synthesis signature even though none of its own layout inputs changed.
    #[test]
    fn deleting_included_layout_owner_invalidates_dependent_binding_signature() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(
            root.join("settings.gradle.kts"),
            r#"include(":feat", ":ui")"#,
        )
        .unwrap();
        let feat = root.join("feat");
        let ui = root.join("ui");
        for module in [&feat, &ui] {
            fs::create_dir_all(module.join("src/main/kotlin")).unwrap();
            fs::create_dir_all(module.join("src/main/res/layout")).unwrap();
        }
        fs::write(
            feat.join("build.gradle.kts"),
            r#"android {
    namespace = "com.feat"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            ui.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ui"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        fs::write(
            feat.join("src/main/res/layout/row.xml"),
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <include android:id="@+id/cell" layout="@layout/cell" />
</LinearLayout>"#,
        )
        .unwrap();
        let cell = ui.join("src/main/res/layout/cell.xml");
        fs::write(
            &cell,
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android" />"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let cell_type = |index: &WorkspaceIndex| -> String {
            index
                .binary
                .lookup_fqn("com.feat.databinding.RowBinding")
                .expect("RowBinding")
                .members
                .iter()
                .find(|m| &*m.name == "cell")
                .expect("cell member")
                .return_type
                .to_string()
        };
        assert_eq!(cell_type(&index), "com.ui.databinding.CellBinding");

        // A watched delete of the owning module's layout: `:feat`'s own layouts are untouched.
        fs::remove_file(&cell).unwrap();
        index.android_res.remove_file(&cell);
        index.refresh_android_synthesis();
        assert_eq!(
            cell_type(&index),
            "com.feat.databinding.CellBinding",
            "deleting the owning module's layout must invalidate the dependent module's synthesis"
        );
    }

    /// #285: an incremental layout update must refresh the synthesized ViewBinding surface
    /// instead of freezing it at startup. The final index must match a fresh build.
    #[test]
    fn view_binding_synthesis_refreshes_after_incremental_layout_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        let layouts = app.join("src/main/res/layout");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(&layouts).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        let main = layouts.join("activity_main.xml");
        fs::write(
            &main,
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/root_container">
  <TextView android:id="@+id/title" />
</LinearLayout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        let module_id = index.project.modules[0].id.0;
        let names = |index: &WorkspaceIndex, fqn: &str| -> Vec<String> {
            index
                .binary
                .lookup_fqn(fqn)
                .map(|c| c.members.iter().map(|m| m.name.to_string()).collect())
                .unwrap_or_default()
        };

        let binding = "com.ex.app.databinding.ActivityMainBinding";
        assert!(names(&index, binding).contains(&"title".to_string()));
        assert!(!names(&index, binding).contains(&"submit".to_string()));

        // Edit the layout: one id disappears, another appears.
        fs::write(
            &main,
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android" android:id="@+id/root_container">
  <Button android:id="@+id/submit" />
</LinearLayout>"#,
        )
        .unwrap();
        index
            .android_res
            .update_file(module_id, Some("com.ex.app"), &main);
        index.refresh_android_synthesis();
        let after_edit = names(&index, binding);
        assert!(after_edit.contains(&"submit".to_string()), "{after_edit:?}");
        assert!(!after_edit.contains(&"title".to_string()), "{after_edit:?}");

        // A brand-new layout gets its binding without a restart.
        let detail = layouts.join("fragment_detail.xml");
        fs::write(
            &detail,
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android"><TextView android:id="@+id/heading" /></FrameLayout>"#,
        )
        .unwrap();
        index
            .android_res
            .update_file(module_id, Some("com.ex.app"), &detail);
        index.refresh_android_synthesis();
        assert!(
            index
                .binary
                .lookup_fqn("com.ex.app.databinding.FragmentDetailBinding")
                .is_some()
        );

        // Deleting it removes the synthesized class again.
        fs::remove_file(&detail).unwrap();
        index.android_res.remove_file(&detail);
        index.refresh_android_synthesis();
        assert!(
            index
                .binary
                .lookup_fqn("com.ex.app.databinding.FragmentDetailBinding")
                .is_none()
        );

        // The incremental index must equal a fresh startup over the same files.
        let fresh = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let synthesized_fqns = |index: &WorkspaceIndex| -> Vec<String> {
            index
                .binary
                .classes
                .iter()
                .filter(|c| c.jar_id == SYNTHESIZED_JAR_ID)
                .map(|c| c.fqn.clone())
                .collect()
        };
        assert_eq!(synthesized_fqns(&index), synthesized_fqns(&fresh));
    }

    /// #384: an XML keystroke must only re-parse the layout that changed, and the (very
    /// expensive) binary map rebuild must only run when the synthesized class set changes.
    #[test]
    fn synthesis_reparses_only_changed_layouts_and_rebuilds_maps_on_change() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        let layouts = app.join("src/main/res/layout");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(&layouts).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        let main = layouts.join("activity_main.xml");
        let detail = layouts.join("fragment_detail.xml");
        fs::write(
            &main,
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/title" />
</LinearLayout>"#,
        )
        .unwrap();
        fs::write(
            &detail,
            r#"<FrameLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <Button android:id="@+id/submit" />
</FrameLayout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let module_id = index.project.modules[0].id.0;
        let parses = || LAYOUT_BINDING_PARSES.with(|count| count.get());
        let rebuilds = || SYNTHESIS_MAP_REBUILDS.with(|count| count.get());

        let parses_before = parses();
        CANONICALIZE_CALLS.with(|count| count.set(0));
        index.refresh_android_synthesis();
        assert_eq!(
            parses(),
            parses_before,
            "an unchanged refresh must not re-parse any layout"
        );
        assert_eq!(
            CANONICALIZE_CALLS.with(|count| count.get()),
            2,
            "each layout is canonicalized exactly once per refresh (#476)"
        );

        // A comment-only edit re-parses that one layout, but the binding shape (and so the
        // synthesized class set) is unchanged: maps must not be rebuilt.
        fs::write(
            &main,
            r#"<!-- note --><LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/title" />
</LinearLayout>"#,
        )
        .unwrap();
        index
            .android_res
            .update_file(module_id, Some("com.ex.app"), &main);
        let rebuilds_before = rebuilds();
        index.refresh_android_synthesis();
        assert_eq!(
            parses(),
            parses_before + 1,
            "only the changed layout is re-parsed"
        );
        assert_eq!(
            rebuilds(),
            rebuilds_before,
            "an unchanged synthesized class set must not rebuild the binary maps"
        );

        // A real id change alters the synthesized surface, so the maps are rebuilt.
        fs::write(
            &main,
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <Button android:id="@+id/confirm" />
</LinearLayout>"#,
        )
        .unwrap();
        index
            .android_res
            .update_file(module_id, Some("com.ex.app"), &main);
        index.refresh_android_synthesis();
        assert_eq!(parses(), parses_before + 2);
        assert_eq!(rebuilds(), rebuilds_before + 1);
        let members: Vec<String> = index
            .binary
            .lookup_fqn("com.ex.app.databinding.ActivityMainBinding")
            .expect("ActivityMainBinding")
            .members
            .iter()
            .map(|m| m.name.to_string())
            .collect();
        assert!(members.contains(&"confirm".to_string()), "{members:?}");
        assert!(!members.contains(&"title".to_string()), "{members:?}");
    }

    /// #477: `rebuild_maps` dedupes synthesized FQNs shared across modules, so the stored
    /// signature must describe the post-rebuild list or the next identical refresh skips a
    /// required rebuild and leaves duplicate classes behind.
    #[test]
    fn synthesis_signature_is_recorded_after_rebuild_maps() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].namespace = Some("com.example".to_string());
        let mut second = model.modules[0].clone();
        second.id = ModuleId(1);
        second.gradle_path = ":lib".to_string();
        second.accessor_key = "lib".to_string();
        model.modules.push(second);

        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let duplicates = |index: &WorkspaceIndex| -> Vec<String> {
            let mut seen: FxHashSet<String> = FxHashSet::default();
            let mut dup = Vec::new();
            for class in index
                .binary
                .classes
                .iter()
                .filter(|c| c.jar_id == SYNTHESIZED_JAR_ID)
            {
                if !seen.insert(class.fqn.clone()) {
                    dup.push(class.fqn.clone());
                }
            }
            dup
        };
        assert!(duplicates(&index).is_empty());

        // Two identical refreshes: the second must not skip the dedupe rebuild.
        index.refresh_android_synthesis();
        index.refresh_android_synthesis();
        assert!(
            duplicates(&index).is_empty(),
            "a skipped rebuild leaves duplicate synthesized FQNs: {:?}",
            duplicates(&index)
        );
    }

    /// #285: Compose Multiplatform `Res` is synthesized from `composeResources/**` and must
    /// track incremental resource edits just like a restart would.
    #[test]
    fn compose_res_synthesis_refreshes_after_incremental_resource_updates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
        let module = root.join("shared");
        let compose = module.join("src/commonMain/composeResources");
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::write(
            module.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
        )
        .unwrap();
        let strings = compose.join("values/strings.xml");
        fs::write(
            &strings,
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        let has = |index: &WorkspaceIndex, kind: &str, name: &str| -> bool {
            index
                .binary
                .lookup_fqn(&format!("com.example.shared.resources.Res.{kind}"))
                .is_some_and(|c| c.members.iter().any(|m| &*m.name == name))
        };

        assert!(has(&index, "string", "app_name"));
        assert!(!has(&index, "string", "other_name"));

        fs::write(
            &strings,
            r#"<resources>
  <string name="app_name">App</string>
  <string name="other_name">Other</string>
</resources>"#,
        )
        .unwrap();
        index.refresh_android_synthesis();
        assert!(has(&index, "string", "other_name"));
        assert!(
            index
                .binary
                .lookup_facade_member("com.example.shared.resources", "other_name")
                .iter()
                .any(|(_, m)| m.receiver_type.as_deref()
                    == Some("com.example.shared.resources.Res.string"))
        );

        fs::write(&strings, r#"<resources></resources>"#).unwrap();
        index.refresh_android_synthesis();
        assert!(!has(&index, "string", "app_name"));
        assert!(!has(&index, "string", "other_name"));

        let fresh = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let synthesized_fqns = |index: &WorkspaceIndex| -> Vec<String> {
            index
                .binary
                .classes
                .iter()
                .filter(|c| c.jar_id == SYNTHESIZED_JAR_ID)
                .map(|c| c.fqn.clone())
                .collect()
        };
        assert_eq!(synthesized_fqns(&index), synthesized_fqns(&fresh));
    }

    /// #475: a deleted generated file is a tombstone, not evidence that the generator still
    /// owns the symbol: it must stop suppressing Compose/ViewBinding synthesis.
    #[test]
    fn deleted_generated_files_do_not_suppress_synthesis() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        let compose = root.join("src/commonMain/composeResources");
        let generated = root.join("build/generated/res");
        let layouts = root.join("src/main/res/layout");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::create_dir_all(&generated).unwrap();
        fs::create_dir_all(&layouts).unwrap();
        fs::write(
            compose.join("values/strings.xml"),
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();
        fs::write(
            layouts.join("activity_main.xml"),
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android">
  <TextView android:id="@+id/title" />
</LinearLayout>"#,
        )
        .unwrap();
        let res_kt = generated.join("Res.kt");
        fs::write(
            &res_kt,
            "package com.example.shared.resources\nobject Res\n",
        )
        .unwrap();
        let binding_kt = generated.join("ActivityMainBinding.kt");
        fs::write(
            &binding_kt,
            "package com.example.databinding\nclass ActivityMainBinding\n",
        )
        .unwrap();

        let mut model = single_module_model(&root, &src);
        model.modules[0].compose_resources_package =
            Some("com.example.shared.resources".to_string());
        model.modules[0].compose_resources_dirs = vec![compose];
        model.modules[0].view_binding = true;
        model.modules[0].source_sets[0].generated_dirs = vec![generated];
        model.modules[0].source_sets[0].resource_dirs = vec![root.join("src/main/res")];
        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let res_present = |index: &WorkspaceIndex| {
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.string")
                .is_some_and(|c| c.members.iter().any(|m| &*m.name == "app_name"))
        };
        let binding_present = |index: &WorkspaceIndex| {
            index
                .binary
                .lookup_fqn("com.example.databinding.ActivityMainBinding")
                .is_some()
        };
        assert!(!res_present(&index), "the generated Res.kt suppresses synthesis");
        assert!(
            !binding_present(&index),
            "the generated ActivityMainBinding.kt suppresses synthesis"
        );

        index.remove_file(&res_kt);
        index.remove_file(&binding_kt);
        index.refresh_android_synthesis();
        assert!(
            res_present(&index),
            "a tombstoned Res.kt must not suppress Compose synthesis"
        );
        assert!(
            binding_present(&index),
            "a tombstoned ActivityMainBinding.kt must not suppress ViewBinding synthesis"
        );
    }

    /// #552: a directory stamp that cannot prove the tree unchanged (coarse timestamps or
    /// no ctime/inode) must force a re-walk, so a file added inside one timestamp tick
    /// still synthesizes its `Res` accessor.
    #[test]
    fn compose_listing_rewalks_untrusted_dir_stamps() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = canonicalize_best_effort(tmp.path());
        let trusted = file_stamp(&dir).unwrap();
        let listing = |stamp: FileStamp| CachedComposeListing {
            dirs: vec![(dir.clone(), stamp)],
            files: Vec::new(),
        };
        assert!(
            listing(trusted).is_current(),
            "a trusted, matching stamp reuses the last walk"
        );

        let untrusted = FileStamp {
            mtime_nanos: 0,
            ..trusted
        };
        assert!(!untrusted.is_trusted());
        // The stamp is byte-for-byte the one on disk, yet it cannot prove that nothing was
        // added inside the same timestamp tick, so the listing must not be reused.
        assert!(
            !listing(untrusted).is_current_with(|_| Some(untrusted)),
            "an untrusted directory stamp must force a re-walk"
        );
    }

    /// #462: an unchanged refresh must reuse the scanned Compose entries instead of
    /// re-walking/re-reading every values XML; a real edit re-scans exactly once.
    #[test]
    fn compose_res_scan_is_cached_until_an_input_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
        let module = root.join("shared");
        let compose = module.join("src/commonMain/composeResources");
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::write(
            module.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
        )
        .unwrap();
        let strings = compose.join("values/strings.xml");
        fs::write(
            &strings,
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let mut index = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let scans = || COMPOSE_RESOURCE_SCANS.with(|count| count.get());
        let walks = || COMPOSE_DIR_WALKS.with(|count| count.get());
        let after_build = scans();
        assert!(after_build >= 1);
        let walks_after_build = walks();
        assert!(walks_after_build >= 1);
        index.refresh_android_synthesis();
        assert_eq!(
            scans(),
            after_build,
            "an unchanged refresh must not re-scan Compose resources"
        );
        assert_eq!(
            walks(),
            walks_after_build,
            "an unchanged refresh must not re-walk Compose resource dirs"
        );

        fs::write(
            &strings,
            r#"<resources><string name="app_name">App</string><string name="other_name">Other</string></resources>"#,
        )
        .unwrap();
        index.refresh_android_synthesis();
        assert_eq!(
            scans(),
            after_build + 1,
            "a changed Compose file re-scans exactly once"
        );
    }

    /// #344: an unsaved layout buffer feeds BOTH `android_res` and ViewBinding synthesis, so
    /// the binding surface can never contradict the `R` index built from the same text.
    #[test]
    fn view_binding_synthesis_uses_unsaved_layout_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        let app = root.join("app");
        let layouts = app.join("src/main/res/layout");
        fs::create_dir_all(app.join("src/main/kotlin")).unwrap();
        fs::create_dir_all(&layouts).unwrap();
        fs::write(
            app.join("build.gradle.kts"),
            r#"android {
    namespace = "com.ex.app"
    buildFeatures { viewBinding = true }
}"#,
        )
        .unwrap();
        let main = layouts.join("activity_main.xml");
        fs::write(
            &main,
            r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><TextView android:id="@+id/title" /></LinearLayout>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model.clone(), opts).unwrap();
        let module_id = index.project.modules[0].id.0;
        let binding = "com.ex.app.databinding.ActivityMainBinding";
        let names = |index: &WorkspaceIndex| -> Vec<String> {
            index
                .binary
                .lookup_fqn(binding)
                .map(|c| c.members.iter().map(|m| m.name.to_string()).collect())
                .unwrap_or_default()
        };
        let has_r_id = |index: &WorkspaceIndex, name: &str| -> bool {
            !index
                .android_res
                .lookup(
                    Some("com.ex.app"),
                    knav_android::ResourceKind::Id,
                    name,
                    &[],
                )
                .is_empty()
        };
        assert!(names(&index).contains(&"title".to_string()));
        assert!(has_r_id(&index, "title"));

        // Unsaved buffer only: no write to disk, no save, no restart.
        let buffer = r#"<LinearLayout xmlns:android="http://schemas.android.com/apk/res/android"><Button android:id="@+id/submit" /></LinearLayout>"#;
        index
            .android_res
            .update_file_with_text(module_id, Some("com.ex.app"), &main, Some(buffer));
        index.set_path_text_overlay(&main, buffer.to_string());
        index.refresh_android_synthesis();

        let after = names(&index);
        assert!(after.contains(&"submit".to_string()), "{after:?}");
        assert!(!after.contains(&"title".to_string()), "{after:?}");
        assert!(has_r_id(&index, "submit"));
        assert!(!has_r_id(&index, "title"));

        // Invariant: the incremental (overlay) state equals a fresh build once the buffer is
        // what disk holds.
        fs::write(&main, buffer).unwrap();
        let fresh = WorkspaceIndex::build_from_model(model, opts).unwrap();
        assert_eq!(names(&index), names(&fresh));
    }

    /// #344: an unsaved `composeResources/values/*.xml` buffer must feed the synthesized
    /// Compose `Res` surface, not the stale on-disk copy.
    #[test]
    fn compose_res_synthesis_uses_unsaved_resource_overlay() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::write(root.join("settings.gradle.kts"), r#"include(":shared")"#).unwrap();
        let module = root.join("shared");
        let compose = module.join("src/commonMain/composeResources");
        fs::create_dir_all(compose.join("values")).unwrap();
        fs::write(
            module.join("build.gradle.kts"),
            r#"compose.resources { packageOfResClass = "com.example.shared.resources" }"#,
        )
        .unwrap();
        let strings = compose.join("values/strings.xml");
        fs::write(
            &strings,
            r#"<resources><string name="app_name">App</string></resources>"#,
        )
        .unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let has = |index: &WorkspaceIndex, name: &str| -> bool {
            index
                .binary
                .lookup_fqn("com.example.shared.resources.Res.string")
                .is_some_and(|c| c.members.iter().any(|m| &*m.name == name))
        };
        assert!(has(&index, "app_name"));

        let buffer = r#"<resources><string name="other_name">Other</string></resources>"#;
        index.set_path_text_overlay(&strings, buffer.to_string());
        index.refresh_android_synthesis();
        assert!(has(&index, "other_name"));
        assert!(!has(&index, "app_name"));
    }

    /// #212: symbols and qualifier chains owned by a file must be released when the file is
    /// re-indexed or removed. The interners are process-global, so a long-lived `knav serve`
    /// session must not grow without bound as edits introduce fresh identifiers.
    #[test]
    fn interner_reclaims_symbols_and_chains_of_replaced_and_removed_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("A.kt");
        fs::write(&file, "package com.example\nclass Seed\n").unwrap();

        let model = single_module_model(&root, &src);
        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();

        // A process-unique prefix keeps the assertion immune to symbols interned by other
        // tests running in parallel in the same process.
        let prefix = "zq212";
        let mut peak = 0usize;
        for round in 0..24 {
            let content = format!(
                "package com.example\n\
                 class {prefix}Type{round}(val {prefix}Prop{round}: Int) {{\n\
                     fun {prefix}Fun{round}() = {prefix}Root{round}.{prefix}Prop{round}\n\
                 }}\n"
            );
            index.update_file(&file, &content).unwrap();
            let symbols = knav_syntax::file_owned_symbol_count_with_prefix(prefix);
            let chains = knav_syntax::file_owned_chain_count_with_prefix(prefix);
            peak = peak.max(symbols + chains);
        }

        index.remove_file(&file);
        assert_eq!(
            knav_syntax::file_owned_symbol_count_with_prefix(prefix),
            0,
            "a removed file's symbols must be released"
        );
        assert_eq!(
            knav_syntax::file_owned_chain_count_with_prefix(prefix),
            0,
            "a removed file's qualifier chains must be released"
        );
        assert!(
            peak <= 16,
            "interner grew to {peak} entries while editing a single file"
        );
    }

    /// #135: a `build.gradle.kts` outside a regular source root is a workspace file with the
    /// `BuildScript` source-set classification, and its declarations enter the index. It is
    /// marked as a build script so `bench` can exclude it from scored buckets and samples.
    #[test]
    fn gradle_kts_build_script_is_admitted_to_the_workspace_index() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let src = root.join("src/main/kotlin");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("A.kt"), "package com.example\nclass A\n").unwrap();
        let build_script = root.join("build.gradle.kts");
        fs::write(&build_script, "val myFlag = 1\n").unwrap();

        let mut model = single_module_model(root, &src);
        model.build_scripts.push(knav_project::BuildScript {
            path: build_script.clone(),
            module_id: ModuleId(0),
        });
        let idx = WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let fid = idx
            .file_id_for_path(&build_script)
            .expect("build.gradle.kts must be indexed");
        assert_eq!(idx.file(fid).source_set, SourceSetKind::BuildScript);
        assert!(idx.is_build_script(fid));
        assert!(
            idx.file(fid)
                .summary
                .decls
                .iter()
                .any(|d| d.name == "myFlag"),
            "build-script declarations must enter the index"
        );
        assert_eq!(
            idx.classify_source_path(&build_script).map(|c| c.1),
            Some(SourceSetKind::BuildScript)
        );
        // The synthetic Gradle DSL surface is indexed for navigation but is not a scored file.
        let dsl = idx
            .files
            .iter()
            .find(|f| f.path.ends_with("gradle/knav-gradle-dsl.kt"))
            .expect("synthetic Gradle DSL declarations must be indexed");
        assert!(idx.is_build_script(dsl.id));
        assert!(
            dsl.summary
                .decls
                .iter()
                .any(|d| d.name == "implementation" && d.receiver_type.is_some()),
            "dependency configuration accessors must be modeled"
        );
    }

    /// #490: a live model reload keeps every unchanged file's summary (and DeclId) and
    /// parses only the files of newly added modules.
    #[test]
    fn reload_project_model_keeps_untouched_summaries_and_adds_new_modules() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        fs::create_dir_all(root.join("gradle")).unwrap();
        fs::write(root.join("settings.gradle.kts"), "include(\":a\")\n").unwrap();
        fs::write(
            root.join("gradle/libs.versions.toml"),
            "[libraries]\nfoo = \"g:a:1\"\n",
        )
        .unwrap();
        let a_dir = root.join("a/src/main/kotlin");
        fs::create_dir_all(&a_dir).unwrap();
        let a_path = a_dir.join("A.kt");
        fs::write(&a_path, "package a\nclass A\n").unwrap();

        let opts = BuildOptions {
            use_disk_cache: false,
            index_binaries: false,
            static_project_only: true,
        };
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let mut index = WorkspaceIndex::build_from_model(model, opts).unwrap();
        let a_fid = index.file_id_for_path(&a_path).expect("A indexed");
        let a_did = index
            .fqn_to_decls
            .get("a.A")
            .and_then(|v| v.first().copied())
            .expect("A declaration");
        assert_eq!(index.fqn_to_decls.get("libs.foo").map(Vec::len), Some(1));

        // Add a version-catalog library and a whole new module with one source file.
        fs::write(
            root.join("gradle/libs.versions.toml"),
            "[libraries]\nfoo = \"g:a:1\"\nbar = \"g:b:2\"\n",
        )
        .unwrap();
        fs::write(root.join("settings.gradle.kts"), "include(\":a\", \":b\")\n").unwrap();
        let b_dir = root.join("b/src/main/kotlin");
        fs::create_dir_all(&b_dir).unwrap();
        fs::write(b_dir.join("B.kt"), "package b\nclass B\n").unwrap();

        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let stats = index.reload_from_model(model);
        assert_eq!(
            stats.reparsed_files, 1,
            "only the new module's source is parsed"
        );
        assert_eq!(stats.added_files, 1);
        assert_eq!(stats.removed_files, 0);
        assert_eq!(
            index.file_id_for_path(&a_path),
            Some(a_fid),
            "an untouched file keeps its slot"
        );
        assert_eq!(
            index
                .fqn_to_decls
                .get("a.A")
                .and_then(|v| v.first().copied()),
            Some(a_did),
            "an untouched declaration keeps its DeclId"
        );
        assert_eq!(index.fqn_to_decls.get("libs.foo").map(Vec::len), Some(1));
        assert_eq!(index.fqn_to_decls.get("libs.bar").map(Vec::len), Some(1));
        assert_eq!(index.fqn_to_decls.get("b.B").map(Vec::len), Some(1));

        // A catalog-only change re-parses nothing at all.
        fs::write(
            root.join("gradle/libs.versions.toml"),
            "[libraries]\nfoo = \"g:a:1\"\nbar = \"g:b:2\"\nbaz = \"g:c:3\"\n",
        )
        .unwrap();
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let stats = index.reload_from_model(model);
        assert_eq!(stats.reparsed_files, 0);
        assert_eq!(stats.added_files, 0);
        assert_eq!(index.fqn_to_decls.get("libs.baz").map(Vec::len), Some(1));

        // Idempotent: reloading the same model again changes nothing.
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let stats = index.reload_from_model(model);
        assert_eq!(stats.reparsed_files, 0);
        assert_eq!(stats.added_files, 0);
        assert_eq!(stats.removed_files, 0);

        // Deleting a source removes exactly that file.
        fs::remove_file(b_dir.join("B.kt")).unwrap();
        let model = WorkspaceModel::discover_static_only(&root).unwrap();
        let stats = index.reload_from_model(model);
        assert_eq!(stats.removed_files, 1, "only b/B.kt leaves");
        assert_eq!(index.fqn_to_decls.get("b.B").map(Vec::len), None);
        assert_eq!(index.fqn_to_decls.get("a.A").map(Vec::len), Some(1));
    }
}

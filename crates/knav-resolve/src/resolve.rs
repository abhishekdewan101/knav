use crate::types::{
    TypeExpr, find_matching_angle, infer_stdlib_step, split_top_level_args, strip_variance,
};
use knav_android::{ResourceEntry, ResourceKind};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{
    ArgTypeHint, DeclKind, DeclSummary, IdentOccurrence, InitExprHint, LocalBinding, OccKind,
    SmartCast, TextSpan, Visibility,
};
use rustc_hash::{FxHashMap, FxHashSet};

// Test-only count of source-file reads performed while resolving supertype bindings on this
// thread. Thread-local so parallel unit tests never observe each other's reads (#345).
#[cfg(test)]
thread_local! {
    static SUPERTYPE_SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_supertype_source_reads() {
    SUPERTYPE_SOURCE_READS.with(|c| c.set(0));
}

#[cfg(test)]
fn supertype_source_reads() -> usize {
    SUPERTYPE_SOURCE_READS.with(|c| c.get())
}

/// Per-request memo of implicit receiver scopes (`enclosing_implicit_receiver_types`).
///
/// A reference/completion request resolves the same enclosing lambda/context scope for every
/// occurrence inside it. The scope set only changes where a local's scope begins or ends, so a
/// region key made of the containing local spans identifies every distinct answer exactly. The
/// cache is thread-local and only active between [`ResolveSessionGuard::enter`] and its
/// drop: outside a request nothing is retained (a stale entry after an edit would be a bug).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ImplicitScopeRegion {
    file_id: FileId,
    enclosing: Option<u32>,
    strict: bool,
    containing_spans: Vec<(u32, u32)>,
}

/// Key for `infer_decl_type_with_mode` memoization. `mode` is part of the key so a Strict query
/// can never observe a Lenient answer (and vice versa). The Java call-site flag changes overload
/// selection (Kotlin default arguments), so it is part of the key too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct DeclTypeKey {
    decl: DeclId,
    mode: ResolveMode,
    java_call_site: bool,
}

/// Key for `infer_local_binding_type_with_mode` memoization. The byte offset identifies the
/// binding inside the file; `enclosing` and `mode` complete the inputs that can change the answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct LocalTypeKey {
    file: FileId,
    byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    java_call_site: bool,
}

/// Key for `collect_binary_supertypes` memoization. Strict and Lenient resolve supertypes with
/// different fallbacks, so the mode must be part of the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BinarySupertypesKey {
    decl: DeclId,
    mode: ResolveMode,
}

/// One request's memo tables. Every value is owned (`TypeExpr` / `Vec<String>` / `Vec<TypeExpr>`),
/// never a `Symbol`/`QualifierChain` handle, so an index mutation during the request cannot leave
/// a recycled interner slot behind.
#[derive(Default)]
struct ResolveSessionCaches {
    implicit_scopes: FxHashMap<ImplicitScopeRegion, Vec<TypeExpr>>,
    /// The `u8` is the recursion depth the answer was computed at. A cached answer may only be
    /// served to an equal-or-deeper query: a shallower query has more recursion budget left and
    /// could reach a target the cached (possibly truncated) answer never saw.
    decl_types: FxHashMap<DeclTypeKey, (u8, Option<TypeExpr>)>,
    local_types: FxHashMap<LocalTypeKey, (u8, Option<TypeExpr>)>,
    binary_supertypes: FxHashMap<BinarySupertypesKey, Vec<String>>,
}

thread_local! {
    static RESOLVE_SESSION_CACHE: std::cell::RefCell<Option<ResolveSessionCaches>> =
        const { std::cell::RefCell::new(None) };
    static RESOLVE_SESSION_CACHE_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Non-zero while a re-entrant resolution helper (implicit/lambda receiver discovery) is on
    /// the stack. Those helpers deliberately truncate their answers to break cycles, so an
    /// inference computed inside them must never be memoized: it would poison later queries in
    /// the same request with the truncated answer.
    static RESOLUTION_REENTRANCY: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

struct ResolutionReentrancyGuard;

impl ResolutionReentrancyGuard {
    fn enter() -> Self {
        RESOLUTION_REENTRANCY.with(|c| c.set(c.get() + 1));
        Self
    }
}

impl Drop for ResolutionReentrancyGuard {
    fn drop(&mut self) {
        RESOLUTION_REENTRANCY.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

fn resolution_is_reentrant() -> bool {
    RESOLUTION_REENTRANCY.with(|c| c.get() > 0)
}

/// Scopes resolver memoization to one request (or one file of a parallel reference scan).
/// Nested guards share the outermost cache; the last drop clears it. Panic-safe: clearing lives
/// in `Drop`, so an unwinding request never leaks entries into the next one.
pub(crate) struct ResolveSessionGuard {
    active: bool,
}

impl ResolveSessionGuard {
    pub(crate) fn enter() -> Self {
        #[cfg(test)]
        if SESSION_CACHE_BYPASS.with(|b| b.get()) {
            return Self { active: false };
        }
        RESOLVE_SESSION_CACHE_DEPTH.with(|d| {
            let depth = d.get();
            if depth == 0 {
                RESOLVE_SESSION_CACHE
                    .with(|c| *c.borrow_mut() = Some(ResolveSessionCaches::default()));
            }
            d.set(depth + 1);
        });
        Self { active: true }
    }
}

impl Drop for ResolveSessionGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        RESOLVE_SESSION_CACHE_DEPTH.with(|d| {
            let depth = d.get().saturating_sub(1);
            d.set(depth);
            if depth == 0 {
                RESOLVE_SESSION_CACHE.with(|c| *c.borrow_mut() = None);
            }
        });
    }
}

// Test-only switch that makes [`ResolveSessionGuard::enter`] a no-op, so an entry point can be
// run with and without memoization and the two results compared.
#[cfg(test)]
thread_local! {
    static SESSION_CACHE_BYPASS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn with_session_cache_bypassed<T>(f: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SESSION_CACHE_BYPASS.with(|b| b.set(self.0));
        }
    }
    let previous = SESSION_CACHE_BYPASS.with(|b| b.replace(true));
    let _reset = Reset(previous);
    f()
}

#[cfg(test)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionCacheStats {
    pub decl_computes: usize,
    pub decl_hits: usize,
    pub local_computes: usize,
    pub local_hits: usize,
    pub binary_computes: usize,
    pub binary_hits: usize,
}

#[cfg(test)]
thread_local! {
    static SESSION_CACHE_STATS: std::cell::RefCell<SessionCacheStats> =
        const { std::cell::RefCell::new(SessionCacheStats {
            decl_computes: 0,
            decl_hits: 0,
            local_computes: 0,
            local_hits: 0,
            binary_computes: 0,
            binary_hits: 0,
        }) };
}

#[cfg(test)]
pub(crate) fn reset_session_cache_stats() {
    SESSION_CACHE_STATS.with(|s| *s.borrow_mut() = SessionCacheStats::default());
}

#[cfg(test)]
pub(crate) fn session_cache_stats() -> SessionCacheStats {
    SESSION_CACHE_STATS.with(|s| *s.borrow())
}

/// Memoize one `infer_decl_type_with_mode` answer for the duration of the request.
fn memoized_decl_type(
    did: DeclId,
    mode: ResolveMode,
    depth: u8,
    compute: impl FnOnce() -> Option<TypeExpr>,
) -> Option<TypeExpr> {
    if depth > 16 || resolution_is_reentrant() || has_extra_implicit_receivers() {
        return compute();
    }
    let key = DeclTypeKey {
        decl: did,
        mode,
        java_call_site: JAVA_CALL_SITE.with(|c| c.get()),
    };
    if let Some((cached_depth, cached)) = RESOLVE_SESSION_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|m| m.decl_types.get(&key).cloned())
    }) {
        if depth >= cached_depth {
            #[cfg(test)]
            SESSION_CACHE_STATS.with(|s| s.borrow_mut().decl_hits += 1);
            return cached;
        }
    }
    let value = compute();
    RESOLVE_SESSION_CACHE.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            if m.decl_types
                .get(&key)
                .is_none_or(|(cached_depth, _)| depth < *cached_depth)
            {
                m.decl_types.insert(key, (depth, value.clone()));
            }
        }
    });
    #[cfg(test)]
    SESSION_CACHE_STATS.with(|s| s.borrow_mut().decl_computes += 1);
    value
}

/// Memoize one `infer_local_binding_type_with_mode` answer for the duration of the request.
fn memoized_local_type(
    file_id: FileId,
    lb: &LocalBinding,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    compute: impl FnOnce() -> Option<TypeExpr>,
) -> Option<TypeExpr> {
    if depth > 16 || resolution_is_reentrant() || has_extra_implicit_receivers() {
        return compute();
    }
    let key = LocalTypeKey {
        file: file_id,
        byte: lb.decl_span.start_byte,
        enclosing,
        mode,
        java_call_site: JAVA_CALL_SITE.with(|c| c.get()),
    };
    if let Some((cached_depth, cached)) = RESOLVE_SESSION_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|m| m.local_types.get(&key).cloned())
    }) {
        if depth >= cached_depth {
            #[cfg(test)]
            SESSION_CACHE_STATS.with(|s| s.borrow_mut().local_hits += 1);
            return cached;
        }
    }
    let value = compute();
    RESOLVE_SESSION_CACHE.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            if m.local_types
                .get(&key)
                .is_none_or(|(cached_depth, _)| depth < *cached_depth)
            {
                m.local_types.insert(key, (depth, value.clone()));
            }
        }
    });
    #[cfg(test)]
    SESSION_CACHE_STATS.with(|s| s.borrow_mut().local_computes += 1);
    value
}

/// Memoize one `collect_binary_supertypes` answer for the duration of the request.
fn memoized_binary_supertypes(
    type_decl: DeclId,
    mode: ResolveMode,
    compute: impl FnOnce() -> Vec<String>,
) -> Vec<String> {
    if resolution_is_reentrant() || has_extra_implicit_receivers() {
        return compute();
    }
    let key = BinarySupertypesKey {
        decl: type_decl,
        mode,
    };
    if let Some(cached) = RESOLVE_SESSION_CACHE.with(|c| {
        c.borrow()
            .as_ref()
            .and_then(|m| m.binary_supertypes.get(&key).cloned())
    }) {
        #[cfg(test)]
        SESSION_CACHE_STATS.with(|s| s.borrow_mut().binary_hits += 1);
        return cached;
    }
    let value = compute();
    RESOLVE_SESSION_CACHE.with(|c| {
        if let Some(m) = c.borrow_mut().as_mut() {
            m.binary_supertypes.insert(key, value.clone());
        }
    });
    #[cfg(test)]
    SESSION_CACHE_STATS.with(|s| s.borrow_mut().binary_computes += 1);
    value
}

#[cfg(test)]
thread_local! {
    static IMPLICIT_SCOPE_COMPUTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static IMPLICIT_SCOPE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_implicit_scope_cache_stats() {
    IMPLICIT_SCOPE_COMPUTES.with(|c| c.set(0));
    IMPLICIT_SCOPE_HITS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn implicit_scope_cache_stats() -> (usize, usize) {
    (
        IMPLICIT_SCOPE_COMPUTES.with(|c| c.get()),
        IMPLICIT_SCOPE_HITS.with(|c| c.get()),
    )
}

fn implicit_scope_region(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> ImplicitScopeRegion {
    let mut containing_spans: Vec<(u32, u32)> = Vec::new();
    if let Some(byte) = at_byte {
        for lb in &idx.file(file_id).summary.locals {
            if lb.scope_span.contains_byte(byte) {
                containing_spans.push((lb.scope_span.start_byte, lb.scope_span.end_byte));
            }
        }
        containing_spans.sort_unstable();
        containing_spans.dedup();
    }
    ImplicitScopeRegion {
        file_id,
        enclosing: from_enclosing,
        strict: mode == ResolveMode::Strict,
        containing_spans,
    }
}

/// Controls whether speculative/heuristic fallbacks are permitted.
/// - `Lenient`: used for interactive go-to-definition & hover (prefers a best-effort answer when receiver type is opaque).
/// - `Strict`: used for `findReferences`, `callHierarchy`, and `planRename` (NEVER guesses across unrelated types!).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ResolveMode {
    Lenient,
    Strict,
}

#[derive(Debug, Clone)]
pub enum ResolvedTarget {
    WorkspaceDecl(DeclId),
    LocalVar {
        file: FileId,
        binding_idx: usize,
        name: String,
        span: TextSpan,
    },
    NamedParam {
        decl: DeclId,
        param_name: String,
        span: TextSpan,
    },
    AndroidResource {
        namespace: Option<String>,
        kind: ResourceKind,
        name: String,
        entries: Vec<ResourceEntry>,
        /// True when the target is the `R.<kind>` object itself (`import pkg.R.string`,
        /// `string.foo`) rather than one concrete resource (`R.string.foo`).
        is_kind: bool,
    },
    BinarySymbol {
        fqn: String,
        member_name: Option<String>,
        /// Index of the selected overload in `BinaryClass::members`, preserving overload identity
        /// after lookup (#256). `None` for type targets and for paths that only know the FQN.
        member_index: Option<u32>,
    },
    AndroidNamespace {
        namespace: String,
    },
    TypeParam {
        decl: DeclId,
        name: String,
        span: TextSpan,
    },
    /// A Kotlin file's synthetic JVM facade class (`FooKt`, or `@file:JvmName("Utils")`)
    /// referenced from Java or another JVM language (#163).
    FileFacade {
        file: FileId,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetIdentity {
    WorkspaceDecl(DeclId),
    LocalVar(FileId, TextSpan),
    AndroidResource(ResourceKind, String),
    BinarySymbol(String, Option<String>),
    AndroidNamespace(String),
    TypeParam(FileId, TextSpan),
    FileFacade(FileId),
}

impl ResolvedTarget {
    pub fn identity(&self) -> Option<TargetIdentity> {
        match self {
            Self::WorkspaceDecl(d) => Some(TargetIdentity::WorkspaceDecl(*d)),
            Self::LocalVar { file, span, .. } => Some(TargetIdentity::LocalVar(*file, *span)),
            Self::AndroidResource { kind, name, .. } => {
                Some(TargetIdentity::AndroidResource(*kind, name.clone()))
            }
            // Identity intentionally stays name-based: references for a binary member span all
            // of its overloads, exactly as before #256.
            Self::BinarySymbol { fqn, member_name, .. } => Some(TargetIdentity::BinarySymbol(
                fqn.clone(),
                member_name.clone(),
            )),
            Self::AndroidNamespace { namespace } => {
                Some(TargetIdentity::AndroidNamespace(namespace.clone()))
            }
            Self::TypeParam { decl, span, .. } => Some(TargetIdentity::TypeParam(decl.file, *span)),
            Self::FileFacade { file } => Some(TargetIdentity::FileFacade(*file)),
            Self::NamedParam { .. } => None,
        }
    }
}

/// Resolve the symbol under 0-based `(line, col)` in `file_id`.
pub fn resolve_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Option<ResolvedTarget> {
    resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Lenient)
}

pub fn resolve_at_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let file = idx.get_file(file_id)?;
    if let Some((_oi, occ)) = file.summary.occurrence_at(line, col) {
        return resolve_occurrence_with_mode(idx, file_id, occ, mode);
    }
    if let Some((didx, _)) = file.summary.decl_at_name(line, col) {
        return Some(ResolvedTarget::WorkspaceDecl(DeclId {
            file: file_id,
            idx: didx,
        }));
    }
    None
}

/// Core semantic occurrence resolver (lenient mode for navigation/hover).
pub fn resolve_occurrence(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
) -> Option<ResolvedTarget> {
    resolve_occurrence_with_mode(idx, file_id, occ, ResolveMode::Lenient)
}

pub fn resolve_occurrence_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let file = idx.get_file(file_id)?;
    let _java_call_site = JavaCallSiteGuard::enter(
        file.summary.language == knav_syntax::SourceLanguage::Java,
    );

    // 0. If cursor is directly on a declaration name
    if occ.kind == OccKind::DeclName {
        // Generic type parameter declaration (`<T>`): first-class TypeParam target.
        if let Some((decl, span)) =
            find_enclosing_type_param(idx, file_id, occ.enclosing_decl, &occ.name)
        {
            if span == occ.span {
                return Some(ResolvedTarget::TypeParam {
                    decl,
                    name: occ.name.to_string(),
                    span,
                });
            }
        }
        if let Some(enclosing) = occ.enclosing_decl {
            if let Some(d) = file.summary.decls.get(enclosing as usize) {
                if d.name_span == occ.span {
                    return Some(ResolvedTarget::WorkspaceDecl(DeclId {
                        file: file_id,
                        idx: enclosing,
                    }));
                }
            }
        }
        // Check local bindings (including function & constructor parameters!)
        if let Some((bi, lb)) = file
            .summary
            .locals
            .iter()
            .enumerate()
            .find(|(_, l)| l.decl_span == occ.span)
        {
            return Some(ResolvedTarget::LocalVar {
                file: file_id,
                binding_idx: bi,
                name: lb.name.clone(),
                span: lb.decl_span,
            });
        }
    }

    // 1. Import line navigation
    if occ.kind == OccKind::ImportRef {
        // The alias token of `import a.Widget as W` refers to the imported path, not to `W`.
        let aliased_path = file
            .summary
            .imports
            .iter()
            .find(|imp| {
                imp.alias.as_deref() == Some(occ.name.as_str())
                    && imp.span.contains_byte(occ.span.start_byte)
            })
            .map(|imp| imp.path.clone());
        // `R` segments of imports (`import pkg.R`, `import pkg.R as AppR`) navigate to the
        // Android namespace instead of an unindexed generated class.
        if occ.name == "R" && !occ.qualifier_chain.is_empty() {
            let ns = occ.qualifier_chain.join(".");
            if let Some(ns) = android_r_namespace(idx, &ns) {
                return Some(ResolvedTarget::AndroidNamespace { namespace: ns });
            }
        }
        if let Some(path) = aliased_path.as_deref() {
            if let Some(ns) = path.strip_suffix(".R") {
                if let Some(ns) = android_r_namespace(idx, ns) {
                    return Some(ResolvedTarget::AndroidNamespace { namespace: ns });
                }
            }
        }
        let import_path = aliased_path.unwrap_or_else(|| {
            if occ.qualifier_chain.is_empty() {
                occ.name.to_string()
            } else {
                format!("{}.{}", occ.qualifier_chain.join("."), occ.name)
            }
        });
        // `import pkg.R.<kind>` imports the generated `R.<kind>` object, not a workspace class.
        if let Some((prefix, kind_str)) = import_path.rsplit_once(".R.") {
            if let Some(kind) = ResourceKind::from_r_class_name(kind_str) {
                if let Some(ns) = android_r_namespace(idx, prefix) {
                    return Some(android_kind_target(idx, &ns, kind));
                }
            }
        }
        return resolve_fqn_target(idx, file_id, occ.enclosing_decl, &import_path, None, &[], false);
    }

    // 2. Android R.<kind>.<name> or imported `drawable.<name>` navigation into XML resources
    if let Some(res) = try_resolve_android_resource(idx, file_id, occ) {
        return Some(res);
    }

    // 3. Named argument: `ForYouScreen(isSyncing = ...)` or `User(name = "Ada")`
    if occ.kind == OccKind::NamedArg {
        if let Some(ref callee) = occ.callee_hint {
            if let Some((decl_id, param_span)) =
                resolve_named_arg_target(idx, file_id, occ, callee, mode)
            {
                return Some(named_param_identity(idx, occ, decl_id, param_span));
            }
            if let Some(target) = resolve_binary_named_arg_target(idx, file_id, occ, callee, mode) {
                return Some(target);
            }
            // `constructor() : super(name = ...)` delegates to the superclass constructor, but
            // the extractor can only hint the first supertype, which may be an interface (#372).
            if let Some(target) =
                resolve_super_delegation_named_arg(idx, file_id, occ, callee, mode)
            {
                return Some(target);
            }
            if mode == ResolveMode::Lenient {
                if let Some(target) = lenient_binary_named_arg_fallback(idx, occ, callee) {
                    return Some(target);
                }
            }
        }
        return None;
    }

    // 4. Qualified access / call / nested type (`a.b.c`)
    if !occ.qualifier_chain.is_empty() {
        return resolve_qualified(idx, file_id, occ, mode);
    }

    // 5. Unqualified type / supertype / annotation reference
    if matches!(
        occ.kind,
        OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef
    ) {
        return resolve_type_target_with_mode(idx, file_id, &occ.name, occ.enclosing_decl, mode);
    }

    // 6. Unqualified expression / call / simple reference
    resolve_unqualified_expr(idx, file_id, occ, mode)
}

/// Identity of a resolved named-argument parameter: annotation elements and primary-constructor
/// `val`/`var` parameters unify with their member declaration instead of a bare parameter.
fn named_param_identity(
    idx: &WorkspaceIndex,
    occ: &IdentOccurrence,
    decl_id: DeclId,
    param_span: TextSpan,
) -> ResolvedTarget {
    // Annotation elements are the named-arg target declaration itself (`@Ann(value = ...)`
    // -> `Ann.value()`), not a parameter of it: return the member so references and
    // rename use the normal declaration family (#177).
    let dd = idx.decl(decl_id);
    if dd.kind == DeclKind::Function && dd.name == occ.name && dd.name_span == param_span {
        return ResolvedTarget::WorkspaceDecl(decl_id);
    }
    // If this parameter is a primary constructor `val`/`var` property, unify identity
    // directly with the WorkspaceDecl property! The resolved target can be the type
    // itself or its primary `Constructor` (e.g. `this(prop = ...)` delegation).
    let owner_type = if idx.decl(decl_id).kind.is_type() {
        Some(decl_id)
    } else if idx.decl(decl_id).kind == DeclKind::Constructor {
        idx.decl(decl_id).parent_idx.map(|pidx| DeclId {
            file: decl_id.file,
            idx: pidx,
        })
    } else {
        None
    };
    if let Some(owner) = owner_type {
        if let Some(&prop_id) = idx.members_of(owner).iter().find(|&&m| {
            let md = idx.decl(m);
            md.kind == DeclKind::Property && md.name == occ.name && md.name_span == param_span
        }) {
            return ResolvedTarget::WorkspaceDecl(prop_id);
        }
    }
    ResolvedTarget::NamedParam {
        decl: decl_id,
        param_name: occ.name.to_string(),
        span: param_span,
    }
}

fn resolve_named_arg_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    callee: &str,
    mode: ResolveMode,
) -> Option<(DeclId, TextSpan)> {
    let file = idx.file(file_id);
    let param_name = &occ.name;
    // The named-argument occurrence carries the call's argument-type hints under its own span,
    // so an inapplicable same-named-parameter overload cannot win on the default-argument
    // tie-break (#369).
    let arg_hints = file.summary.call_arg_hints(occ.span);

    // 1. Synthesize a callee occurrence so we resolve the callee using full lexical/import/receiver scoping!
    let synth_callee = IdentOccurrence {
        name: (callee.to_string()).into(),
        span: occ.span,
        kind: if occ.qualifier_chain.is_empty() {
            OccKind::Call
        } else {
            OccKind::MemberCall
        },
        qualifier_chain: occ.qualifier_chain,
        enclosing_decl: occ.enclosing_decl,
        arg_count: occ.arg_count,
        callee_hint: None,
        qualifier_segment: false,
    };
    let mut resolved_callee_did: Option<DeclId> = None;
    match resolve_occurrence_with_mode(idx, file_id, &synth_callee, mode) {
        Some(ResolvedTarget::WorkspaceDecl(mut callee_did)) => {
            // Expand `typealias UserAlias = RealUser` when calling `UserAlias(title = "Ada")`
            if idx.decl(callee_did).kind == DeclKind::TypeAlias {
                let expanded = expand_typealias(
                    idx,
                    callee_did.file,
                    &TypeExpr::parse(&idx.decl(callee_did).fqn),
                    idx.decl(callee_did).parent_idx,
                    mode,
                    0,
                );
                if let Some(ResolvedTarget::WorkspaceDecl(target_did)) =
                    resolve_type_target_with_mode(
                        idx,
                        callee_did.file,
                        &expanded.base,
                        idx.decl(callee_did).parent_idx,
                        mode,
                    )
                {
                    callee_did = target_did;
                }
            } else if matches!(
                idx.decl(callee_did).kind,
                DeclKind::Property | DeclKind::Field
            ) {
                // In Strict mode, `propGreeter(greeting = "hello")` resolves `propGreeter` to the
                // property itself; resolve `operator fun invoke` on its type for named-arg lookup!
                if let Some(prop_ty) = infer_decl_type_with_mode(idx, callee_did, mode, 0) {
                    let expanded = expand_typealias(
                        idx,
                        callee_did.file,
                        &prop_ty,
                        idx.decl(callee_did).parent_idx,
                        mode,
                        0,
                    );
                    if let Some(hit) = function_type_named_arg_target(
                        idx,
                        occ,
                        &expanded,
                        Some(callee_did),
                    ) {
                        return Some(hit);
                    }
                    if let Some(ResolvedTarget::WorkspaceDecl(inv_did)) =
                        resolve_member_on_type_with_mode(
                            idx,
                            file_id,
                            &expanded,
                            "invoke",
                            occ.arg_count,
                            occ.enclosing_decl,
                            mode,
                            true,
                            false,
                        )
                    {
                        callee_did = inv_did;
                    }
                }
            }
            resolved_callee_did = Some(callee_did);
        }
        Some(ResolvedTarget::LocalVar {
            file: lf,
            binding_idx,
            ..
        }) => {
            // In Strict mode, `g(greeting = "hello")` resolves `g` to the local variable;
            // resolve `operator fun invoke` on `g`'s type for named-arg lookup!
            let lb = &idx.file(lf).summary.locals[binding_idx];
            if let Some(local_ty) =
                infer_local_binding_type_with_mode(idx, lf, lb, occ.enclosing_decl, mode, 0)
            {
                let expanded = expand_typealias(idx, lf, &local_ty, occ.enclosing_decl, mode, 0);
                let owner = occ.enclosing_decl.map(|d| DeclId {
                    file: file_id,
                    idx: d,
                });
                if let Some(hit) = function_type_named_arg_target(idx, occ, &expanded, owner) {
                    return Some(hit);
                }
                if let Some(ResolvedTarget::WorkspaceDecl(inv_did)) =
                    resolve_member_on_type_with_mode(
                        idx,
                        file_id,
                        &expanded,
                        "invoke",
                        occ.arg_count,
                        occ.enclosing_decl,
                        mode,
                        true,
                        false,
                    )
                {
                    resolved_callee_did = Some(inv_did);
                }
            }
        }
        _ => {}
    }

    if let Some(callee_did) = resolved_callee_did {
        let lookup_param_on = |target_did: DeclId, allow_type_fallback: bool| -> Option<(DeclId, TextSpan)> {
            let td = idx.decl(target_did);
            // Check the already-resolved callee directly first so disjoint-receiver overloads
            // sharing an FQN (e.g. `Int.fmt` vs `String.fmt`) never hijack each other!
            if arg_count_penalty(td, occ.arg_count) == 0 {
                if let Some(p) = td.params.iter().find(|p| p.name == *param_name) {
                    return Some((target_did, p.span));
                }
            }
            let target_recv_base = td
                .receiver_type
                .as_deref()
                .map(|r| TypeExpr::parse(r).simple_base().to_string());
            let fqn = &td.fqn;
            let siblings: Vec<DeclId> = idx
                .fqn_to_decls
                .get(fqn)
                .map(|v| {
                    v.iter()
                        .copied()
                        .filter(|&d| {
                            if d == target_did {
                                return false;
                            }
                            let cd = idx.decl(d);
                            if cd.kind != td.kind
                                || !is_decl_visible_from(idx, file_id, occ.enclosing_decl, d)
                                || !cd.params.iter().any(|p| p.name == *param_name)
                            {
                                return false;
                            }
                            let cand_recv_base = cd
                                .receiver_type
                                .as_deref()
                                .map(|r| TypeExpr::parse(r).simple_base().to_string());
                            target_recv_base == cand_recv_base
                        })
                        .collect()
                })
                .unwrap_or_default();
            if let Some(best) = pick_best_decl(idx, file.id, &siblings, occ.arg_count, arg_hints) {
                if let Some(p) = idx.decl(best).params.iter().find(|p| p.name == *param_name) {
                    return Some((best, p.span));
                }
            }
            // A type's own params are its PRIMARY constructor's params. Do not fall back to
            // them before the secondary-constructor candidates below: `Person(name = 5)` must
            // be able to bind `constructor(name: Int)` instead of the primary `name` (#373).
            if td.kind.is_type() && !allow_type_fallback {
                return None;
            }
            if let Some(p) = td.params.iter().find(|p| p.name == *param_name) {
                return Some((target_did, p.span));
            }
            None
        };
        if let Some(hit) = lookup_param_on(callee_did, false) {
            return Some(hit);
        }
        // Fallback for `operator fun invoke`:
        // 1. `object Greeter { operator fun invoke(greeting: String) }` / `class Builder { companion object { operator fun invoke(label: String) } }`
        // 2. Chained call `getGreeter()(greeting = "hi")` where `getGreeter` returns a type defining `invoke`!
        let cd = idx.decl(callee_did);
        if cd.kind.is_type() {
            // Secondary-constructor parameters are not on the type declaration itself:
            // `class Sec { constructor(name: String) }; Sec(name = "x")`.
            let ctor_cands: Vec<DeclId> = idx
                .members_of(callee_did)
                .iter()
                .copied()
                .filter(|&m| {
                    let md = idx.decl(m);
                    md.kind == DeclKind::Constructor
                        && md.params.iter().any(|p| p.name == *param_name)
                })
                .collect();
            if let Some(best) = pick_best_decl(idx, file.id, &ctor_cands, occ.arg_count, arg_hints)
            {
                if let Some(p) = idx.decl(best).params.iter().find(|p| p.name == *param_name) {
                    return Some((best, p.span));
                }
            }
            // No secondary constructor owns this named argument: fall back to the primary
            // constructor's parameter (synthesized `data class` `.copy(...)` deliberately
            // resolves to the type so its named args unify with the properties).
            if let Some(p) = cd.params.iter().find(|p| p.name == *param_name) {
                return Some((callee_did, p.span));
            }
            if let Some(inv_did) = lookup_member_in_workspace_type(
                idx,
                file_id,
                occ.enclosing_decl,
                callee_did,
                "invoke",
                occ.arg_count,
                &[],
                mode,
                true,
            ) {
                if let Some(hit) = lookup_param_on(inv_did, true) {
                    return Some(hit);
                }
            }
            // Java/Kotlin annotation elements are zero-arg methods, not constructor parameters:
            // `@Ann(value = "x")` must bind `value` to `Ann.value()` (#177).
            if cd.kind == DeclKind::AnnotationClass {
                let elements: Vec<DeclId> = idx
                    .members_of(callee_did)
                    .iter()
                    .copied()
                    .filter(|&m| {
                        let md = idx.decl(m);
                        md.kind == DeclKind::Function
                            && md.name == *param_name
                            && md.params.is_empty()
                            && is_decl_visible_from(
                                idx,
                                file_id,
                                occ.enclosing_decl,
                                m,
                            )
                    })
                    .collect();
                if let Some(best) =
                    pick_best_decl(idx, file.id, &elements, occ.arg_count, arg_hints)
                {
                    return Some((best, idx.decl(best).name_span));
                }
            }
        } else if cd.kind == DeclKind::Constructor {
            // `this(prop = ...)`: primary-ctor `val`/`var` parameters live as Property members of
            // the owning type, not as Constructor params. Return the owner + property span so the
            // caller's identity unification yields the property.
            if let Some(pidx) = cd.parent_idx {
                let owner = DeclId {
                    file: callee_did.file,
                    idx: pidx,
                };
                if let Some(&prop) = idx.members_of(owner).iter().find(|&&m| {
                    let md = idx.decl(m);
                    md.kind == DeclKind::Property && md.name == *param_name
                }) {
                    return Some((owner, idx.decl(prop).name_span));
                }
            }
        } else if cd.kind == DeclKind::Function {
            if let Some(ret_ty) = infer_decl_type_with_mode(idx, callee_did, mode, 0) {
                let expanded =
                    expand_typealias(idx, callee_did.file, &ret_ty, cd.parent_idx, mode, 0);
                if let Some(hit) =
                    function_type_named_arg_target(idx, occ, &expanded, Some(callee_did))
                {
                    return Some(hit);
                }
                if let Some(ResolvedTarget::WorkspaceDecl(inv_did)) =
                    resolve_member_on_type_with_mode(
                        idx,
                        file_id,
                        &expanded,
                        "invoke",
                        occ.arg_count,
                        occ.enclosing_decl,
                        mode,
                        true,
                        false,
                    )
                {
                    if let Some(hit) = lookup_param_on(inv_did, true) {
                        return Some(hit);
                    }
                }
            }
        }
    }

    // 2. Lenient-only fallback across workspace declarations by callee name
    if mode == ResolveMode::Lenient {
        let cands = idx.name_to_decls.get(callee)?;
        let with_param: Vec<DeclId> = cands
            .iter()
            .copied()
            .filter(|&d| {
                is_decl_visible_from(idx, file_id, occ.enclosing_decl, d)
                    && idx.decl(d).params.iter().any(|p| p.name == *param_name)
            })
            .collect();
        let best = pick_best_decl(idx, file.id, &with_param, occ.arg_count, arg_hints)?;
        let p = idx
            .decl(best)
            .params
            .iter()
            .find(|p| p.name == *param_name)?;
        return Some((best, p.span));
    }
    None
}

fn is_interface_target(idx: &WorkspaceIndex, target: &ResolvedTarget) -> bool {
    match target {
        ResolvedTarget::WorkspaceDecl(d) => idx.decl(*d).kind == DeclKind::Interface,
        ResolvedTarget::BinarySymbol { fqn, .. } => idx
            .binary
            .lookup_fqn(fqn)
            .is_some_and(|c| c.kind == knav_binary::BinaryClassKind::Interface),
        _ => false,
    }
}

/// #372: `: super(name = ...)` always delegates to the superclass constructor, never to an
/// interface, even when the supertype list puts an interface first (so the extractor's
/// `callee_hint` names the interface). Retry every non-interface supertype of the enclosing
/// constructor's owner.
fn resolve_super_delegation_named_arg(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    callee: &str,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let enc_idx = occ.enclosing_decl?;
    let enc = DeclId {
        file: file_id,
        idx: enc_idx,
    };
    if idx.decl(enc).kind != DeclKind::Constructor {
        return None;
    }
    let parent_idx = idx.decl(enc).parent_idx?;
    let parent = DeclId {
        file: file_id,
        idx: parent_idx,
    };
    let pdecl = idx.decl(parent);
    // Only `super(...)`: the hint names one of the owner's supertypes.
    if !pdecl
        .supertypes
        .iter()
        .any(|s| TypeExpr::parse(s).simple_base() == callee)
    {
        return None;
    }
    let param_name = &occ.name;
    for sup in &pdecl.supertypes {
        let base = TypeExpr::parse(sup).base;
        let Some(target) =
            resolve_type_target_with_mode(idx, file_id, &base, Some(parent_idx), mode)
        else {
            continue;
        };
        match target {
            ResolvedTarget::WorkspaceDecl(td) => {
                let td_decl = idx.decl(td);
                if td_decl.kind == DeclKind::Interface {
                    continue;
                }
                if let Some(p) = td_decl.params.iter().find(|p| p.name == *param_name) {
                    return Some(named_param_identity(idx, occ, td, p.span));
                }
                let ctors: Vec<DeclId> = idx
                    .members_of(td)
                    .iter()
                    .copied()
                    .filter(|&m| {
                        let md = idx.decl(m);
                        md.kind == DeclKind::Constructor
                            && md.params.iter().any(|p| p.name == *param_name)
                    })
                    .collect();
                if let Some(best) = pick_best_decl(idx, file_id, &ctors, occ.arg_count, &[]) {
                    if let Some(p) = idx.decl(best).params.iter().find(|p| p.name == *param_name) {
                        return Some(named_param_identity(idx, occ, best, p.span));
                    }
                }
                // Primary-constructor `val`/`var` parameters live as Property members.
                if let Some(&prop) = idx.members_of(td).iter().find(|&&m| {
                    let md = idx.decl(m);
                    md.kind == DeclKind::Property && md.name == *param_name
                }) {
                    return Some(ResolvedTarget::WorkspaceDecl(prop));
                }
            }
            ResolvedTarget::BinarySymbol { fqn, .. } => {
                let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
                    continue;
                };
                if cls.kind == knav_binary::BinaryClassKind::Interface {
                    continue;
                }
                if cls.ctor_params.iter().any(|ps| {
                    ps.iter()
                        .any(|p| p.name.as_str() == param_name.as_str())
                }) {
                    return Some(ResolvedTarget::BinarySymbol {
                        fqn: cls.fqn.clone(),
                        member_name: None,
                        member_index: None,
                    });
                }
            }
            _ => continue,
        }
    }
    None
}

/// #178: a named argument on a function-typed value (`block(input = ...)`) names a source-level
/// label of the function type, not `FunctionN.invoke`'s synthetic `p1`.
fn function_type_named_arg_target(
    idx: &WorkspaceIndex,
    occ: &IdentOccurrence,
    ty: &TypeExpr,
    owner: Option<DeclId>,
) -> Option<(DeclId, TextSpan)> {
    let arity = ty.function_arity()?;
    let param_index = (0..arity).find(|&i| {
        ty.function_param_name(i)
            .is_some_and(|n| n == occ.name.as_str())
    })?;
    let owner = owner?;
    let span = function_type_param_label_span(idx, owner, &occ.name, param_index)
        .unwrap_or_else(|| idx.decl(owner).name_span);
    Some((owner, span))
}

/// Best-effort source span for a function-type parameter label. `TypeExpr` is text-only, so the
/// label is located inside the owner declaration's indexed source range.
fn function_type_param_label_span(
    idx: &WorkspaceIndex,
    owner: DeclId,
    label: &str,
    ordinal: usize,
) -> Option<TextSpan> {
    let d = idx.decl(owner);
    // Never slice disk text with in-memory spans: verify the declaration name still sits at its
    // recorded span before trusting the buffer text (#138).
    let text = idx.file_text(owner.file)?;
    let (ns, ne) = (
        d.name_span.start_byte as usize,
        d.name_span.end_byte as usize,
    );
    if ne > text.len()
        || !text.is_char_boundary(ns)
        || !text.is_char_boundary(ne)
        || &text[ns..ne] != d.name.as_str()
    {
        return None;
    }
    let start = d.full_span.start_byte as usize;
    let end = (d.full_span.end_byte as usize).min(text.len());
    let region = text.get(start..end)?;
    let mut hits = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = region[from..].find(label) {
        let abs = from + rel;
        let before = region[..abs].chars().next_back();
        let after = region[abs + label.len()..].trim_start();
        if after.starts_with(':')
            && !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
        {
            hits.push(abs);
        }
        from = abs + label.len();
    }
    let rel = *hits.get(ordinal).or_else(|| hits.first())?;
    let byte = start + rel;
    let prefix = &text[..byte];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = (byte - line_start) as u32;
    Some(TextSpan {
        start_byte: byte as u32,
        end_byte: (byte + label.len()) as u32,
        start_line: line,
        start_col: col,
        end_line: line,
        end_col: col + label.len() as u32,
    })
}

/// Resolve a named argument whose callee is a binary symbol to the matching binary member
/// (`re.find(input = ...)` -> `kotlin.text.Regex.find`, `println(message = ...)` -> `ConsoleKt.println`).
fn resolve_binary_named_arg_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    callee: &str,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let synth_callee = IdentOccurrence {
        name: (callee.to_string()).into(),
        span: occ.span,
        kind: if occ.qualifier_chain.is_empty() {
            OccKind::Call
        } else {
            OccKind::MemberCall
        },
        qualifier_chain: occ.qualifier_chain,
        enclosing_decl: occ.enclosing_decl,
        arg_count: occ.arg_count,
        callee_hint: None,
        qualifier_segment: false,
    };
    let (fqn, member_name) = match resolve_occurrence_with_mode(idx, file_id, &synth_callee, mode)?
    {
        ResolvedTarget::BinarySymbol { fqn, member_name, ..} => (fqn, member_name),
        _ => return None,
    };
    let param_name = occ.name.as_str();
    if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
        if let Some(mname) = member_name.as_deref() {
            if let Some(m) = pick_binary_member_with_param(cls, mname, param_name, occ.arg_count) {
                return Some(binary_member_target(cls, m));
            }
        } else if ctor_declares_param(cls, param_name) {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: cls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
        // Binary annotation attributes are zero-arg instance methods (#177).
        if cls.kind == knav_binary::BinaryClassKind::Annotation {
            if let Some(m) = cls.members.iter().find(|m| {
                m.is_method()
                    && !m.is_static()
                    && m.param_types().is_empty()
                    && &*m.name == param_name
            }) {
                return Some(binary_member_target(cls, m));
            }
        }
    }
    // The callee resolved to one facade overload that does not declare this parameter (e.g. the
    // synthetic 0-param `kotlin.println`); look across same-named facade members for the overload
    // that actually has it (`kotlin.io.println(message: Any?)`).
    if occ.qualifier_chain.is_empty() {
        let hits = idx.binary.lookup_facade_by_name(callee);
        if let Some((cls, mem)) = hits
            .into_iter()
            .filter(|(_, m)| m.param_names().iter().any(|n| n.as_ref() == param_name))
            .min_by_key(|(c, m)| {
                (
                    binary_arity_penalty(m, occ.arg_count),
                    c.fqn != fqn,
                    m.is_method(),
                )
            })
        {
            return Some(binary_member_target(cls, mem));
        }
    }
    None
}

/// Whether a constructor declares `param_name`, including non-public constructors recorded as
/// resolution-only [`knav_binary::HIDDEN_CTOR_MEMBER`] members (#283).
fn ctor_declares_param(cls: &knav_binary::BinaryClass, param_name: &str) -> bool {
    cls.ctor_params
        .iter()
        .any(|ps| ps.iter().any(|p| p.name == param_name))
        || cls
            .members
            .iter()
            .any(|m| &*m.name == knav_binary::HIDDEN_CTOR_MEMBER
                && m.param_names().iter().any(|n| &**n == param_name))
}

/// Parameter types of the constructor that best matches `arg_count`, preferring the callable
/// `ctor_params` and falling back to the resolution-only non-public constructor members.
fn ctor_param_types(cls: &knav_binary::BinaryClass, arg_count: usize) -> Option<Vec<String>> {
    if let Some(ps) = cls
        .ctor_params
        .iter()
        .filter(|ps| ps.len() >= arg_count)
        .min_by_key(|ps| ps.len())
    {
        return Some(ps.iter().map(|p| p.ty.clone()).collect());
    }
    let m = cls
        .members
        .iter()
        .filter(|m| &*m.name == knav_binary::HIDDEN_CTOR_MEMBER && m.param_types().len() >= arg_count)
        .min_by_key(|m| m.param_types().len())?;
    Some(m.param_types().iter().map(|t| t.to_string()).collect())
}

fn ctor_param_names(cls: &knav_binary::BinaryClass, arg_count: usize) -> Option<Vec<String>> {
    if let Some(ps) = cls
        .ctor_params
        .iter()
        .filter(|ps| ps.len() >= arg_count)
        .min_by_key(|ps| ps.len())
    {
        return Some(ps.iter().map(|p| p.name.clone()).collect());
    }
    let m = cls
        .members
        .iter()
        .filter(|m| &*m.name == knav_binary::HIDDEN_CTOR_MEMBER && m.param_types().len() >= arg_count)
        .min_by_key(|m| m.param_types().len())?;
    Some(m.param_names().iter().map(|n| n.to_string()).collect())
}

fn pick_binary_member_with_param<'a>(
    cls: &'a knav_binary::BinaryClass,
    member_name: &str,
    param_name: &str,
    arg_count: Option<u16>,
) -> Option<&'a knav_binary::BinaryMember> {
    cls.members
        .iter()
        .filter(|m| {
            &*m.name == member_name && m.param_names().iter().any(|n| n.as_ref() == param_name)
        })
        .min_by_key(|m| (binary_arity_penalty(m, arg_count), m.is_method()))
}

/// Lenient fallback for named args: NEVER return an unrelated same-named member that does not
/// declare the named parameter, and only fall back globally for an unqualified callee.
fn lenient_binary_named_arg_fallback(
    idx: &WorkspaceIndex,
    occ: &IdentOccurrence,
    callee: &str,
) -> Option<ResolvedTarget> {
    if !occ.qualifier_chain.is_empty() {
        return None;
    }
    let param_name = occ.name.as_str();
    let facade_hits = idx.binary.lookup_facade_by_name(callee);
    if let Some((cls, mem)) = facade_hits
        .into_iter()
        .filter(|(_, m)| m.param_names().iter().any(|n| n.as_ref() == param_name))
        .min_by_key(|(_, m)| (binary_arity_penalty(m, occ.arg_count), m.is_method()))
    {
        return Some(binary_member_target(cls, mem));
    }
    for cls in idx.binary.lookup_simple(callee) {
        if let Some(m) = cls
            .members
            .iter()
            .filter(|m| m.param_names().iter().any(|n| n.as_ref() == param_name))
            .min_by_key(|m| (binary_arity_penalty(m, occ.arg_count), m.is_method()))
        {
            return Some(binary_member_target(cls, m));
        }
        if ctor_declares_param(cls, param_name) {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: cls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
    }
    None
}

/// Resolve `R` for `ns` without hijacking a real `R` class. Only namespaces that belong to a
/// workspace Android module (or have indexed resources) qualify, so `android.R` is never chosen.
fn android_r_namespace(idx: &WorkspaceIndex, ns: &str) -> Option<String> {
    if ns.is_empty() {
        return None;
    }
    let r_fqn = format!("{ns}.R");
    if idx.binary.lookup_fqn(&r_fqn).is_some() || idx.fqn_to_decls.contains_key(&r_fqn) {
        return None;
    }
    let known = idx.android_res.has_namespace(ns)
        || idx
            .project
            .modules
            .iter()
            .any(|m| m.namespace.as_deref() == Some(ns));
    known.then(|| ns.to_string())
}

/// The `R.<kind>` object for an Android namespace: every indexed entry of that kind (preferring
/// the namespace's default, non-localized declarations) so hover/definition have a real XML target.
fn android_kind_target(
    idx: &WorkspaceIndex,
    namespace: &str,
    kind: ResourceKind,
) -> ResolvedTarget {
    let strict = idx.android_res.has_namespace(namespace);
    let mut entries: Vec<ResourceEntry> = idx
        .android_res
        .entries
        .iter()
        .filter(|e| e.kind == kind && (!strict || e.namespace.as_deref() == Some(namespace)))
        .cloned()
        .collect();
    entries.sort_by_key(|e| {
        let qualified = e
            .file
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().contains('-'))
            .unwrap_or(false);
        (qualified, e.file.clone(), e.line, e.col)
    });
    ResolvedTarget::AndroidResource {
        namespace: Some(namespace.to_string()),
        kind,
        name: format!("R.{}", kind.as_r_class_name()),
        entries,
        is_kind: true,
    }
}

fn try_resolve_android_resource(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
) -> Option<ResolvedTarget> {
    let file = idx.file(file_id);
    let chain = &occ.qualifier_chain;

    // Case 0: root `R` or an aliased `AppR` / `AppScaffoldR` with no qualifier chain.
    if chain.is_empty() {
        // Prefer an imported `*.R` namespace that actually has indexed resources.
        let mut alias_ns: Option<String> = None;
        for imp in &file.summary.imports {
            if !imp.path.ends_with(".R")
                || !(imp.alias.as_deref() == Some(occ.name.as_str())
                    || imp.path.rsplit('.').next() == Some(occ.name.as_str()))
            {
                continue;
            }
            // `import com.other.R` where R is a REAL class is not an Android namespace alias.
            let is_real_class = idx.binary.lookup_fqn(&imp.path).is_some()
                || idx.fqn_to_decls.contains_key(&imp.path);
            if is_real_class {
                continue;
            }
            let ns = imp.path.trim_end_matches(".R").to_string();
            if idx.android_res.has_namespace(&ns) {
                alias_ns = Some(ns);
                break;
            }
            if alias_ns.is_none() {
                alias_ns = Some(ns);
            }
        }
        // A lexical binding, type parameter or workspace type named `R` always wins over the
        // implicit Android `R` (otherwise `fun <R> f()` would resolve uses of `R` to AndroidNamespace).
        let shadowed_by_scope =
            find_local_in_scope_for(file, &occ.name, occ.span.start_byte, occ.enclosing_decl)
                .is_some()
                || find_enclosing_type_param(idx, file_id, occ.enclosing_decl, &occ.name).is_some();
        let shadowed_by_type = idx
            .pkg_to_decls
            .contains_key(&(file.summary.package.clone(), occ.name.to_string()));
        let shadowed_by_import = file.summary.imports.iter().any(|imp| {
            !imp.is_wildcard
                && !imp.path.ends_with(".R")
                && (imp.alias.as_deref() == Some(occ.name.as_str())
                    || imp.path.rsplit('.').next() == Some(occ.name.as_str()))
        });
        if !shadowed_by_scope
            && !shadowed_by_type
            && !shadowed_by_import
            && (occ.name == "R" || alias_ns.is_some())
        {
            let ns = alias_ns.or_else(|| {
                idx.project
                    .module(file.module_id)
                    .and_then(|m| m.namespace.clone())
            });
            if let Some(ns) = ns {
                return Some(ResolvedTarget::AndroidNamespace { namespace: ns });
            }
        }
        // Bare `<kind>` qualifier from `import pkg.R.<kind>`: `string.foo`.
        if !shadowed_by_scope && !shadowed_by_type {
            for imp in &file.summary.imports {
                if imp.is_wildcard {
                    continue;
                }
                let local = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
                if local != Some(occ.name.as_str()) {
                    continue;
                }
                if let Some((prefix, kind_str)) = imp.path.rsplit_once(".R.") {
                    if let Some(kind) = ResourceKind::from_r_class_name(kind_str) {
                        if let Some(ns) = android_r_namespace(idx, prefix) {
                            return Some(android_kind_target(idx, &ns, kind));
                        }
                    }
                }
            }
        }
        return None;
    }

    // Case R-root: the `R` segment of a fully-qualified chain (`com.ex.R.string.foo`).
    if occ.name == "R" {
        let ns = chain.join(".");
        if let Some(ns) = android_r_namespace(idx, &ns) {
            return Some(ResolvedTarget::AndroidNamespace { namespace: ns });
        }
    }

    // Case A: `R.<kind>` itself (e.g. hovering on `string` in `R.string.app_name`)
    if chain.len() >= 1 && ResourceKind::from_r_class_name(&occ.name).is_some() {
        let prev = chain.last().map(|s| s.as_str()).unwrap_or("");
        let is_r_alias = prev == "R"
            || file.summary.imports.iter().any(|imp| {
                imp.path.ends_with(".R")
                    && (imp.alias.as_deref() == Some(prev)
                        || imp.path.rsplit('.').next() == Some(prev))
            });
        if is_r_alias {
            let kind = ResourceKind::from_r_class_name(&occ.name)?;
            return Some(ResolvedTarget::AndroidResource {
                namespace: None,
                kind,
                name: format!("R.{}", kind.as_r_class_name()),
                entries: Vec::new(),
                is_kind: true,
            });
        }
    }

    // Case B: Imported `R.<kind>` directly: `import com.foo.R.drawable` + `drawable.ic_bar`
    if chain.len() == 1 {
        let seg = chain[0].as_str();
        for imp in &file.summary.imports {
            if imp.is_wildcard {
                continue;
            }
            let local = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
            if local == Some(seg) {
                if let Some((prefix, kind_str)) = imp.path.rsplit_once(".R.") {
                    if let Some(kind) = ResourceKind::from_r_class_name(kind_str) {
                        let preferred: Vec<u32> = idx
                            .project
                            .module_search_order(file.module_id)
                            .into_iter()
                            .map(|m| m.0)
                            .collect();
                        let entries = idx.android_res.lookup_with_mode(
                            Some(prefix),
                            kind,
                            &occ.name,
                            &preferred,
                            idx.android_res.has_namespace(prefix),
                        );
                        if !entries.is_empty() {
                            return Some(ResolvedTarget::AndroidResource {
                                namespace: Some(prefix.to_string()),
                                kind,
                                name: occ.name.to_string(),
                                entries: entries.into_iter().cloned().collect(),
                                is_kind: false,
                            });
                        }
                    }
                }
            }
        }
        return None;
    }

    if chain.len() < 2 {
        return None;
    }
    let kind_str = chain.last()?.as_str();
    let r_ident = chain[chain.len() - 2].as_str();
    let kind = ResourceKind::from_r_class_name(kind_str)?;

    let mut explicit_ns: Option<String> = None;
    if r_ident == "R" && chain.len() >= 3 {
        explicit_ns = Some(chain[..chain.len() - 2].join("."));
    } else {
        for imp in &file.summary.imports {
            let imported_alias = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
            if imported_alias == Some(r_ident) && imp.path.ends_with(".R") {
                explicit_ns = Some(imp.path.trim_end_matches(".R").to_string());
                break;
            }
        }
    }

    if r_ident != "R" && explicit_ns.is_none() {
        return None;
    }

    // Stay strict only when the namespace actually owns indexed resources; otherwise the
    // module namespace is not statically known and entries carry `namespace: None`.
    let strict_ns = explicit_ns
        .as_deref()
        .is_some_and(|ns| idx.android_res.has_namespace(ns));
    let ns = explicit_ns.as_deref().or_else(|| {
        idx.project
            .module(file.module_id)
            .and_then(|m| m.namespace.as_deref())
    });
    let preferred: Vec<u32> = idx
        .project
        .module_search_order(file.module_id)
        .into_iter()
        .map(|m| m.0)
        .collect();

    let entries = idx
        .android_res
        .lookup_with_mode(ns, kind, &occ.name, &preferred, strict_ns);
    if entries.is_empty() {
        return None;
    }
    let resolved_ns = entries
        .first()
        .and_then(|e| e.namespace.clone())
        .or_else(|| ns.map(|s| s.to_string()));
    Some(ResolvedTarget::AndroidResource {
        namespace: resolved_ns,
        kind,
        name: occ.name.to_string(),
        entries: entries.into_iter().cloned().collect(),
        is_kind: false,
    })
}

pub(crate) fn find_enclosing_type_param(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
    name: &str,
) -> Option<(DeclId, TextSpan)> {
    while let Some(eidx) = enclosing {
        let did = DeclId {
            file: file_id,
            idx: eidx,
        };
        let d = idx.get_decl(did)?;
        if let Some((_, sp)) = d.type_param_spans.iter().find(|(n, _)| n == name) {
            return Some((did, *sp));
        }
        // Static boundaries: outer type parameters are NOT in scope inside a `companion object`
        // or a non-`inner` nested class/interface/enum.
        if d.kind == DeclKind::CompanionObject {
            break;
        }
        if d.kind.is_type() && !d.modifiers.is_inner {
            if let Some(pidx) = d.parent_idx {
                let parent = idx.get_decl(DeclId {
                    file: file_id,
                    idx: pidx,
                });
                if parent.map_or(false, |p| p.kind.is_type()) {
                    break;
                }
            }
        }
        enclosing = d.parent_idx;
    }
    None
}

/// Full type written at `occ` (`qualifier_chain` + name).
fn occurrence_type_expr(occ: &IdentOccurrence) -> TypeExpr {
    let mut full = occ.qualifier_chain.join(".");
    if !full.is_empty() {
        full.push('.');
    }
    full.push_str(&occ.name);
    TypeExpr::parse(&full)
}

/// Identifier tokens of a type expression, in source order (`Map<K, V>` -> Map, K, V).
fn type_ident_tokens(raw: &str) -> Vec<String> {
    const KEYWORDS: &[&str] = &[
        "out",
        "in",
        "suspend",
        "fun",
        "vararg",
        "noinline",
        "crossinline",
    ];
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            cur.push(ch);
        } else if !cur.is_empty() {
            if !KEYWORDS.contains(&cur.as_str()) {
                out.push(std::mem::take(&mut cur));
            } else {
                cur.clear();
            }
        }
    }
    if !cur.is_empty() && !KEYWORDS.contains(&cur.as_str()) {
        out.push(cur);
    }
    out
}

/// End byte of the occurrence run spelling `type_str` at/after `from`, or `from` when the
/// type cannot be located. Used to skip parameter/return types before the `where` clause.
fn skip_type_expr_run(
    occs: &[&IdentOccurrence],
    from: u32,
    type_str: &str,
    allow_supertype_root: bool,
) -> u32 {
    let tokens = type_ident_tokens(type_str);
    let Some(first) = tokens.first() else {
        return from;
    };
    let Some(start_pos) = occs.iter().position(|o| {
        o.span.start_byte >= from
            && o.name == first.as_str()
            && (o.kind == OccKind::TypeRef
                || (allow_supertype_root && o.kind == OccKind::SupertypeRef))
    }) else {
        return from;
    };
    let mut pos = start_pos;
    let mut end = occs[pos].span.end_byte;
    for tok in &tokens[1..] {
        let mut j = pos + 1;
        while j < occs.len()
            && matches!(occs[j].kind, OccKind::TypeRef | OccKind::AnnotationRef)
            && occs[j].name != tok.as_str()
        {
            j += 1;
        }
        if j < occs.len() && occs[j].name == tok.as_str() {
            end = occs[j].span.end_byte;
            pos = j;
        } else {
            break;
        }
    }
    end
}

/// Start byte of the receiver type that immediately precedes the declaration name.
fn receiver_type_ref_start(
    occs: &[&IdentOccurrence],
    name_span: TextSpan,
    receiver_type: &str,
) -> Option<u32> {
    let name_pos = occs
        .iter()
        .position(|o| o.kind == OccKind::DeclName && o.span == name_span)?;
    let mut run: Vec<&IdentOccurrence> = Vec::new();
    let mut i = name_pos;
    while i > 0 {
        i -= 1;
        if matches!(occs[i].kind, OccKind::TypeRef | OccKind::AnnotationRef) {
            run.push(occs[i]);
        } else {
            break;
        }
    }
    run.reverse();
    let tokens = type_ident_tokens(receiver_type);
    if tokens.is_empty() || run.len() < tokens.len() {
        return None;
    }
    let tail = &run[run.len() - tokens.len()..];
    if tail
        .iter()
        .zip(tokens.iter())
        .all(|(o, t)| o.name == t.as_str())
    {
        Some(tail[0].span.start_byte)
    } else {
        None
    }
}

/// Declared upper bounds of type parameter `name` on `decl`, recovered from the existing
/// summary. Kotlin writes the declaration name before `<...>` and before `where`, so the
/// bound window is derived from the declaration header rather than `name_span`. ALL bounds
/// are returned (inline, `where T : A, T : B`), in source order.
fn type_param_upper_bounds(
    idx: &WorkspaceIndex,
    file_id: FileId,
    decl: DeclId,
    name: &str,
) -> Vec<TypeExpr> {
    let d = idx.decl(decl);
    let Some(pos) = d.type_param_spans.iter().position(|(n, _)| n == name) else {
        return Vec::new();
    };
    let span = d.type_param_spans[pos].1;
    let file = idx.file(file_id);
    let occs: Vec<&IdentOccurrence> = file
        .summary
        .occurrences
        .iter()
        .filter(|o| o.enclosing_decl == Some(decl.idx))
        .collect();

    let source = idx.file_text(decl.file);
    let mut bounds: Vec<TypeExpr> = Vec::new();
    let is_type_param = |name: &str| d.type_params.iter().any(|t| t == name);
    fn push_bound(bounds: &mut Vec<TypeExpr>, te: TypeExpr) {
        if !bounds.contains(&te) {
            bounds.push(te);
        }
    }
    let add_occ = |bounds: &mut Vec<TypeExpr>, occ: &IdentOccurrence| {
        push_bound(bounds, occurrence_type_expr(occ));
    };

    // Inline bounds `<T : Bound, U : Other>`: between this parameter's name and the next
    // parameter (or the end of the type-parameter list / receiver / declaration name).
    let inline_end = if let Some((_, next)) = d.type_param_spans.get(pos + 1) {
        next.start_byte
    } else if d.kind.is_type() {
        let mut end = d.full_span.end_byte;
        for o in &occs {
            if o.kind == OccKind::SupertypeRef {
                end = end.min(o.span.start_byte);
            }
        }
        for p in &d.params {
            end = end.min(p.span.start_byte);
        }
        for child in &file.summary.decls {
            if child.parent_idx == Some(decl.idx) {
                end = end.min(child.full_span.start_byte);
            }
        }
        end
    } else if d.modifiers.is_extension {
        receiver_type_ref_start(&occs, d.name_span, d.receiver_type.as_deref().unwrap_or(""))
            .unwrap_or(d.name_span.start_byte)
    } else {
        d.name_span.start_byte
    };
    let inline_refs: Vec<&IdentOccurrence> = occs
        .iter()
        .copied()
        .filter(|o| {
            o.kind == OccKind::TypeRef
                && o.span.start_byte > span.end_byte
                && o.span.start_byte < inline_end
                && !is_type_param(o.name.as_ref())
        })
        .collect();
    match source.as_deref() {
        // Recover the whole written bound (`Box<Int>`), not one entry per flattened TypeRef.
        Some(src) if !inline_refs.is_empty() => {
            let start = inline_refs[0].span.start_byte as usize;
            for comp in bound_type_components(src, start, inline_end as usize) {
                push_bound(&mut bounds, TypeExpr::parse(&comp));
            }
        }
        _ => {
            for o in &inline_refs {
                add_occ(&mut bounds, o);
            }
        }
    }

    // `where` clause bounds: start after parameter/return types so they cannot be mistaken
    // for constraint markers.
    let mut where_start = span.end_byte;
    for p in &d.params {
        where_start = where_start.max(p.span.end_byte);
        if let Some(tr) = &p.type_ref {
            where_start = where_start.max(skip_type_expr_run(&occs, p.span.end_byte, tr, false));
        }
    }
    if !d.kind.is_type() {
        if let Some(rt) = &d.return_type {
            where_start = where_start.max(skip_type_expr_run(&occs, where_start, rt, false));
        }
    }
    let where_end = if d.kind.is_type() {
        let mut end = d.full_span.end_byte;
        for child in &file.summary.decls {
            if child.parent_idx == Some(decl.idx) {
                end = end.min(child.full_span.start_byte);
            }
        }
        end
    } else {
        let mut end = d.full_span.end_byte;
        for o in &occs {
            if o.span.start_byte >= where_start
                && !matches!(o.kind, OccKind::TypeRef | OccKind::AnnotationRef)
            {
                end = end.min(o.span.start_byte);
                break;
            }
        }
        end
    };
    let mut marker: Option<&str> = None;
    let mut bound_done = false;
    for o in &occs {
        if o.kind != OccKind::TypeRef
            || o.span.start_byte < where_start
            || o.span.start_byte >= where_end
        {
            continue;
        }
        // A constraint starts at a type parameter that is immediately followed by `:`;
        // a type parameter inside a bound (`Comparable<T>`) is not a new constraint.
        let starts_constraint = is_type_param(o.name.as_ref())
            && source.as_deref().is_some_and(|src| {
                src.get(o.span.end_byte as usize..)
                    .is_some_and(|rest| rest.trim_start().starts_with(':'))
            });
        if starts_constraint {
            marker = Some(o.name.as_ref());
            bound_done = false;
            continue;
        }
        if marker.is_none() {
            continue;
        }
        match source.as_deref() {
            Some(src) if !bound_done => {
                for comp in
                    bound_type_components(src, o.span.start_byte as usize, where_end as usize)
                {
                    push_bound(&mut bounds, TypeExpr::parse(&comp));
                }
                bound_done = true;
            }
            Some(_) => {}
            None => add_occ(&mut bounds, o),
        }
    }
    bounds
}

/// Bound type components starting at `start`: split on top-level `&` (intersection bounds) and
/// stop at the first top-level `,`, `=`, `{`, `}`, or the `>` closing the type-parameter list.
/// `<...>` and `(...)` are balanced and the `>` of a `->` is ignored.
fn bound_type_components(src: &str, start: usize, limit: usize) -> Vec<String> {
    if start >= src.len() || !src.is_char_boundary(start) {
        return Vec::new();
    }
    let limit = limit.min(src.len());
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut paren = 0i32;
    let mut comp_start = start;
    let mut i = start;
    while i < limit {
        match bytes[i] {
            b'<' => depth += 1,
            b'>' if i > 0 && bytes[i - 1] == b'-' => {}
            b'>' if depth > 0 => depth -= 1,
            b'>' => break,
            b'(' => paren += 1,
            b')' => paren -= 1,
            b',' | b'=' | b'{' | b'}' if depth == 0 && paren == 0 => break,
            b'&' if depth == 0 && paren == 0 => {
                let t = src[comp_start..i].trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
                comp_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let t = src[comp_start..i].trim();
    if !t.is_empty() {
        out.push(t.to_string());
    }
    out
}

fn workspace_type_decl_by_fqn(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    fqn: &str,
) -> Option<DeclId> {
    let decls = idx.fqn_to_decls.get(fqn)?;
    let visible: Vec<DeclId> = decls
        .iter()
        .copied()
        .filter(|&d| {
            idx.decl(d).kind.is_type()
                && is_decl_visible_from(idx, from_file, from_enclosing, d)
                && enclosing_containers_visible_from(idx, from_file, from_enclosing, d)
        })
        .collect();
    pick_best_decl(idx, from_file, &visible, None, &[])
}

fn resolve_fqn_target(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    fqn: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    types_only: bool,
) -> Option<ResolvedTarget> {
    if let Some(decls) = idx.fqn_to_decls.get(fqn) {
        let visible: Vec<DeclId> = decls
            .iter()
            .copied()
            .filter(|&d| {
                (!types_only || idx.decl(d).kind.is_type())
                    && is_decl_visible_from(idx, from_file, from_enclosing, d)
                    && enclosing_containers_visible_from(idx, from_file, from_enclosing, d)
            })
            .collect();
        if let Some(best) = pick_best_decl(idx, from_file, &visible, arg_count, arg_hints) {
            return Some(ResolvedTarget::WorkspaceDecl(best));
        }
    }
    if let Some(bcls) = idx.binary.lookup_fqn(fqn) {
        return Some(ResolvedTarget::BinarySymbol {
            fqn: bcls.fqn.clone(),
            member_name: None,
            member_index: None,
        });
    }
    // Kotlin file facade class (`pkg.FooKt`, `pkg.Utils` for `@file:JvmName`): Java imports and
    // type references name the synthetic class, which the workspace indexes as the Kotlin file
    // rather than a declaration (#163).
    if let Some(fid) = facade_file_by_fqn(idx, from_file, fqn) {
        return Some(ResolvedTarget::FileFacade { file: fid });
    }
    // A workspace owner named through its class name: `import pkg.Cls.cmember` for a companion
    // member, or `pkg.Cls.Helper` for a companion-nested type (the indexed FQN is
    // `pkg.Cls.Companion.*`). The binary fallback below only descends into binary owners (#459).
    if let Some((owner_or_pkg, member)) = fqn.rsplit_once('.') {
        if let Some(owner) = workspace_type_decl_by_fqn(idx, from_file, from_enclosing, owner_or_pkg)
        {
            if let Some(target) = lookup_member_in_workspace_type_ex(
                idx,
                from_file,
                from_enclosing,
                owner,
                member,
                arg_count,
                arg_hints,
                None,
                ResolveMode::Strict,
                true,
                true,
            ) {
                return Some(ResolvedTarget::WorkspaceDecl(target));
            }
        }
    }
    if types_only {
        return None;
    }
    // Check Kotlin FileFacade top-level member import (e.g. `androidx.compose.foundation.layout.padding`)
    // AND static/companion member imports on regular binary classes (e.g. `android.os.Build.VERSION.SDK_INT`,
    // `java.lang.Math.max`, `java.util.Collections.emptyList`).
    if let Some((owner_or_pkg, member)) = fqn.rsplit_once('.') {
        // Static import of a top-level Kotlin declaration through its file facade
        // (`import static pkg.ContextKt.navigateTo`).
        if facade_file_by_fqn(idx, from_file, owner_or_pkg).is_some() {
            if let Some(facade_name) = owner_or_pkg.rsplit('.').next() {
                if let Some(did) = lookup_workspace_file_facade_member(
                    idx,
                    from_file,
                    from_enclosing,
                    facade_name,
                    member,
                    arg_count,
                    arg_hints,
                ) {
                    return Some(ResolvedTarget::WorkspaceDecl(did));
                }
            }
        }
        if let Some((bcls, bmem)) =
            pick_facade_member_best(idx, owner_or_pkg, member, arg_count, arg_hints)
        {
            return Some(binary_member_target(bcls, bmem));
        }
        if idx.binary.lookup_fqn(owner_or_pkg).is_some() {
            if let Some(target) = lookup_member_in_binary_type(
                idx,
                Some(from_file),
                from_enclosing,
                ResolveMode::Strict,
                None,
                owner_or_pkg,
                member,
                true,
                true,
                true,
                arg_count,
                arg_hints,
            ) {
                return Some(target);
            }
        }
        // Binary `object`/`Companion` member extension (`okio.ByteString.Companion.encodeUtf8`).
        // Only for object/Companion owners, and preferring members declared on the owner itself.
        if let Some(owner_cls) = idx.binary.lookup_fqn(owner_or_pkg) {
            if owner_cls.kind == knav_binary::BinaryClassKind::Object
                || owner_or_pkg.ends_with(".Companion")
            {
                let mut ext_hits = idx.binary.lookup_member_extensions_on(owner_or_pkg, member);
                ext_hits.sort_by_key(|(c, _)| if c.fqn == owner_or_pkg { 0 } else { 1 });
                if let Some((bcls, bmem)) = ext_hits.first() {
                    return Some(binary_member_target(bcls, bmem));
                }
            }
        }
    }
    None
}

/// Resolve a member of a workspace Kotlin file facade (`ContextKt.navigateTo` for
/// `Context.kt`). Java sees top-level Kotlin declarations through `<FileName>Kt`; the workspace
/// index stores them as ordinary top-level declarations, not as a facade class.
fn lookup_workspace_file_facade_member(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    facade_name: &str,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
) -> Option<DeclId> {
    let from_mod = idx.file(from_file).module_id;
    let mut best: Option<(u32, DeclId)> = None;
    for fid in facade_file_candidates(idx, from_file, facade_name) {
        let f = idx.file(fid);
        if f.is_external || f.is_deleted {
            continue;
        }
        let accessor_props = java_accessor_property_names(member_name);
        let cands: Vec<DeclId> = f
            .summary
            .decls
            .iter()
            .enumerate()
            .filter(|(i, d)| {
                if d.parent_idx.is_some() {
                    return false;
                }
                if d.name == member_name {
                    return true;
                }
                let did = DeclId {
                    file: fid,
                    idx: *i as u32,
                };
                // A function-level `@JvmName("x")` is the name Java sees on the facade.
                if d.kind == DeclKind::Function
                    && jvm_name_annotations_for(idx, did)
                        .iter()
                        .any(|n| n == member_name)
                {
                    return true;
                }
                if !matches!(d.kind, DeclKind::Property | DeclKind::Field) {
                    return false;
                }
                if accessor_props.iter().any(|p| p == &d.name) {
                    return true;
                }
                // `@get:JvmName("x")` / `@JvmName` pinned accessors are visible from Java
                // under the annotation's name, not the Kotlin property name (#163).
                property_jvm_names(idx, did).iter().any(|n| n == member_name)
            })
            .map(|(i, _)| DeclId {
                file: fid,
                idx: i as u32,
            })
            .filter(|&d| is_decl_visible_from(idx, from_file, from_enclosing, d))
            .collect();
        if let Some(did) = pick_best_decl(idx, from_file, &cands, arg_count, arg_hints) {
            let rank = idx
                .project
                .module_rank(from_mod, idx.file(did.file).module_id);
            if best.as_ref().map_or(true, |(r, _)| rank < *r) {
                best = Some((rank, did));
            }
        }
    }
    best.map(|(_, d)| d)
}

/// Kotlin file facades visible unqualified from `from_file`: same package plus every
/// explicit/wildcard import that names (or is rooted at) the facade class.
fn facade_file_candidates(idx: &WorkspaceIndex, from_file: FileId, facade_name: &str) -> Vec<FileId> {
    let file = idx.file(from_file);
    let mut packages: Vec<String> = Vec::new();
    let mut push_pkg = |pkg: &str| {
        if !pkg.is_empty() && !packages.iter().any(|p| p == pkg) {
            packages.push(pkg.to_string());
        }
    };
    push_pkg(&file.summary.package);
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            push_pkg(&imp.path);
            continue;
        }
        let segs: Vec<&str> = imp.path.split('.').collect();
        if segs.last() == Some(&facade_name) {
            push_pkg(&segs[..segs.len() - 1].join("."));
        } else if segs.len() >= 2 && segs[segs.len() - 2] == facade_name {
            push_pkg(&segs[..segs.len() - 2].join("."));
        }
    }

    let mut out: Vec<FileId> = Vec::new();
    for pkg in packages {
        let fqn = format!("{pkg}.{facade_name}");
        if let Some(files) = idx.facade_to_files.get(&fqn) {
            for &fid in files {
                let f = idx.file(fid);
                if !f.is_external && !f.is_deleted && !out.contains(&fid) {
                    out.push(fid);
                }
            }
        }
    }
    out
}

/// Best workspace file generating the exact JVM facade class `fqn`.
fn facade_file_by_fqn(idx: &WorkspaceIndex, from_file: FileId, fqn: &str) -> Option<FileId> {
    let from_mod = idx.file(from_file).module_id;
    idx.facade_to_files
        .get(fqn)?
        .iter()
        .copied()
        .filter(|&fid| {
            let f = idx.file(fid);
            !f.is_external && !f.is_deleted
        })
        .min_by_key(|&fid| idx.project.module_rank(from_mod, idx.file(fid).module_id))
}

fn resolve_qualified(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let file = idx.file(file_id);
    let arg_hints = file.summary.call_arg_hints(occ.span);
    let full_chain_fqn = format!("{}.{}", occ.qualifier_chain.join("."), occ.name);
    let is_type_occ = matches!(
        occ.kind,
        OccKind::TypeRef | OccKind::SupertypeRef | OccKind::AnnotationRef
    );

    // 0. Unqualified `super.member` checks ALL supertypes of the enclosing class (multi-supertype!)
    // plus parent `EnumClass` when inside an `EnumEntry` body (`FAST { override fun run() { super.run() } }`)!
    if occ.qualifier_chain.len() == 1 && occ.qualifier_chain[0] == "super" {
        if let Some(enc) = enclosing_type_decl(idx, file_id, occ.enclosing_decl) {
            let enc_d = idx.decl(enc);
            if enc_d.kind == DeclKind::EnumEntry {
                if let Some(pidx) = enc_d.parent_idx {
                    let parent_enum = DeclId {
                        file: enc.file,
                        idx: pidx,
                    };
                    if let Some(mem) = lookup_member_in_workspace_type_ex(
                        idx,
                        file_id,
                        occ.enclosing_decl,
                        parent_enum,
                        &occ.name,
                        occ.arg_count,
                        arg_hints,
                        None,
                        mode,
                        false,
                        false,
                    ) {
                        return Some(ResolvedTarget::WorkspaceDecl(mem));
                    }
                }
            }
            for sup in &enc_d.supertypes {
                let sup_ty = TypeExpr::parse(sup);
                if let Some(target) = resolve_member_on_type_with_mode_h(
                    idx,
                    file_id,
                    &sup_ty,
                    &occ.name,
                    occ.arg_count,
                    arg_hints,
                    occ.enclosing_decl,
                    mode,
                    !is_type_occ,
                    false,
                ) {
                    return Some(target);
                }
            }
        }
    }

    // 0b. Java -> Kotlin file-facade call: `ContextKt.navigateTo(...)` where `Context.kt` is a
    // workspace Kotlin file. Workspace facades are not indexed under their JVM `<File>Kt` name, so
    // a same-named binary facade from a dependency would otherwise win.
    if occ.qualifier_chain.len() == 1 {
        let qualifier = &occ.qualifier_chain[0];
        let has_facade = !facade_file_candidates(idx, file_id, qualifier).is_empty();
        // `@file:JvmName("Utils")` facades have no `Kt` suffix to disambiguate them from real
        // classes, so only treat the qualifier as a facade when no actual type of that name is
        // in scope. The legacy `FooKt` path stays unconditional (it must beat same-named binary
        // facades from dependencies), matching the pre-#163 behavior.
        let shadows = has_facade
            && !qualifier.ends_with("Kt")
            && resolve_qualifier_as_type_target(
                idx,
                file_id,
                &occ.qualifier_chain,
                occ.enclosing_decl,
                Some(occ.span.start_byte),
                ResolveMode::Strict,
            )
            .is_some();
        if has_facade && !shadows {
            if let Some(did) = lookup_workspace_file_facade_member(
                idx,
                file_id,
                occ.enclosing_decl,
                qualifier,
                &occ.name,
                occ.arg_count,
                arg_hints,
            ) {
                return Some(ResolvedTarget::WorkspaceDecl(did));
            }
        }
    }

    // 1. Direct FQN hit (e.g. `com.example.Foo.Bar` or `NewsUiState.Success`)
    if let Some(t) = resolve_fqn_target(
        idx,
        file_id,
        occ.enclosing_decl,
        &full_chain_fqn,
        if is_type_occ { None } else { occ.arg_count },
        arg_hints,
        is_type_occ,
    ) {
        return Some(t);
    }

    // 2 + 2b. Single-pass type-qualifier check (skip if chain[0] is a local variable in expression position)
    let mut step2_fallback: Option<ResolvedTarget> = None;
    let first_seg = occ
        .qualifier_chain
        .first()
        .map(|s| s.as_str())
        .unwrap_or("");
    let is_instance_kw =
        first_seg == "this" || first_seg.starts_with("this@") || first_seg.starts_with("super<");
    let first_is_local = !is_type_occ
        && !is_instance_kw
        && !first_seg.is_empty()
        && !first_seg.ends_with("()")
        && find_local_in_scope_for(
            idx.file(file_id),
            first_seg,
            occ.span.start_byte,
            occ.enclosing_decl,
        )
        .is_some();

    if !first_is_local {
        match resolve_qualifier_as_type_target(
            idx,
            file_id,
            &occ.qualifier_chain,
            occ.enclosing_decl,
            Some(occ.span.start_byte),
            mode,
        ) {
            Some(QualifierTypeTarget::Workspace(qual_type_decl)) => {
                let static_only = !is_instance_kw && occ.kind != OccKind::CallableRef;
                if let Some(mem) = lookup_member_in_workspace_type_ex(
                    idx,
                    file_id,
                    occ.enclosing_decl,
                    qual_type_decl,
                    &occ.name,
                    occ.arg_count,
                    arg_hints,
                    None,
                    mode,
                    !is_instance_kw,
                    static_only,
                ) {
                    if is_type_occ || arg_count_penalty(idx.decl(mem), occ.arg_count) == 0 {
                        return Some(ResolvedTarget::WorkspaceDecl(mem));
                    }
                    // Mismatched arity on member/companion/object method: check extensions in Step 3 first!
                    step2_fallback = Some(ResolvedTarget::WorkspaceDecl(mem));
                }
                if step2_fallback.is_none() {
                    if let Some(target) =
                        resolve_enum_member(idx, qual_type_decl, &occ.name, occ.arg_count)
                    {
                        return Some(target);
                    }
                }
            }
            Some(QualifierTypeTarget::Binary(bin_fqn)) => {
                if let Some(target) = lookup_member_in_binary_type(
                    idx,
                    Some(file_id),
                    occ.enclosing_decl,
                    mode,
                    None,
                    &bin_fqn,
                    &occ.name,
                    !is_type_occ,
                    !is_type_occ,
                    occ.kind != OccKind::CallableRef,
                    occ.arg_count,
                    arg_hints,
                ) {
                    if is_type_occ || binary_target_arity_penalty(idx, &target, occ.arg_count) == 0
                    {
                        return Some(target);
                    }
                    // Mismatched arity on a binary member: keep as fallback and let
                    // extensions/other members be consulted first (mirroring the workspace rule).
                    step2_fallback = Some(target);
                }
                if is_type_occ {
                    return None;
                }
            }
            None => {}
        }
    }

    // 3. Infer receiver type of `qualifier_chain` and resolve member or extension on that type!
    let recv_info = infer_chain_type_ex(
        idx,
        file_id,
        &occ.qualifier_chain,
        occ.span.start_byte,
        occ.enclosing_decl,
        mode,
        0,
    );
    let recv_type = recv_info.as_ref().map(|(t, _)| t);
    let recv_is_type_ref = recv_info.as_ref().map_or(false, |(_, is_tr)| *is_tr);
    let recv_static_only = recv_is_type_ref && occ.kind != OccKind::CallableRef;
    if let Some(rt) = recv_type {
        if let Some(target) = resolve_member_on_type_ex_h(
            idx,
            file_id,
            rt,
            &occ.name,
            occ.arg_count,
            arg_hints,
            occ.enclosing_decl,
            mode,
            !is_type_occ,
            recv_is_type_ref,
            recv_static_only,
            Some(occ.span.start_byte),
        ) {
            // A zero-argument member call (`c.isDark()`) is parsed either as a navigation suffix
            // with no arg-count or as a call with `arg_count == Some(0)`, so it looks like a
            // property access. If we bound a non-callable property but a same-named function
            // exists, prefer the function.
            if let ResolvedTarget::WorkspaceDecl(did) = &target {
                let d = idx.decl(*did);
                let prop_is_fn_typed = d.return_type.as_deref().map_or(false, |rt| {
                    rt.contains("->") || rt.trim_start().starts_with("Function")
                });
                if matches!(d.kind, DeclKind::Property | DeclKind::Field)
                    && !prop_is_fn_typed
                    && matches!(occ.arg_count, None | Some(0))
                    && occ_followed_by_call_paren(idx, file_id, occ)
                {
                    if let Some(ext) = resolve_extension_by_name(
                        idx,
                        file_id,
                        occ.enclosing_decl,
                        Some(occ.span.start_byte),
                        Some(rt),
                        &occ.name,
                        Some(0),
                        arg_hints,
                        mode == ResolveMode::Strict,
                        recv_is_type_ref,
                        mode,
                    ) {
                        if matches!(
                            idx.decl(ext).kind,
                            DeclKind::Function | DeclKind::Constructor
                        ) {
                            return Some(ResolvedTarget::WorkspaceDecl(ext));
                        }
                    }
                }
            }
            return Some(target);
        }
    }

    // 4 + 5. When receiver type could NOT be inferred, check workspace & binary extensions by name
    // (When `recv_type.is_some()` and `!is_type_occ`, Step 3 `resolve_member_on_type_ex` ALREADY ran both!)
    if !is_type_occ && recv_type.is_none() {
        if let Some(ext) = resolve_extension_by_name(
            idx,
            file_id,
            occ.enclosing_decl,
            Some(occ.span.start_byte),
            None,
            &occ.name,
            occ.arg_count,
            arg_hints,
            mode == ResolveMode::Strict,
            recv_is_type_ref,
            mode,
        ) {
            if step2_fallback.is_none() || arg_count_penalty(idx.decl(ext), occ.arg_count) == 0 {
                return Some(ResolvedTarget::WorkspaceDecl(ext));
            }
        }

        // 5. Explicitly imported & implicit Kotlin stdlib binary facade extensions +
        // enclosing binary member extension scopes (`RowScope.weight`, `BoxScope.align`)
        let allow_bin_ext = match &step2_fallback {
            None => true,
            Some(ResolvedTarget::BinarySymbol { .. }) => true,
            _ => false,
        };
        if allow_bin_ext {
            if let Some(bin_ext) = resolve_binary_extension(
                idx,
                file_id,
                occ.enclosing_decl,
                Some(occ.span.start_byte),
                None,
                &occ.name,
                occ.arg_count,
                arg_hints,
                mode,
                recv_is_type_ref,
            ) {
                return Some(bin_ext);
            }
        }
    }

    if let Some(fb) = step2_fallback {
        return Some(fb);
    }

    // 6. Lenient-only fallback (NEVER used in Strict mode for findReferences / planRename!)
    if mode == ResolveMode::Lenient && recv_type.is_none() {
        if let Some(cands) = idx.name_to_decls.get(occ.name.as_str()) {
            let member_cands: Vec<DeclId> = cands
                .iter()
                .copied()
                .filter(|&d| {
                    let decl = idx.decl(d);
                    let kind_ok = if occ.kind == OccKind::MemberCall {
                        decl.kind.is_callable()
                    } else {
                        !decl.kind.is_type()
                            || decl.kind == DeclKind::EnumEntry
                            || decl.parent_idx.is_some()
                    };
                    kind_ok
                        && is_decl_visible_from(idx, file_id, occ.enclosing_decl, d)
                        && enclosing_containers_visible_from(
                            idx,
                            file_id,
                            occ.enclosing_decl,
                            d,
                        )
                })
                .collect();
            if let Some(best) =
                pick_best_decl(idx, file.id, &member_cands, occ.arg_count, &[])
            {
                return Some(ResolvedTarget::WorkspaceDecl(best));
            }
        }
    }

    None
}

enum QualifierTypeTarget {
    Workspace(DeclId),
    Binary(String),
}

fn resolve_qualifier_as_type_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Option<QualifierTypeTarget> {
    if chain.is_empty() || chain.iter().any(|s| s.ends_with("()")) {
        return None;
    }
    let first = &chain[0];
    if first == "this" {
        // An implicit lambda receiver shadows the enclosing type for `this`, so defer to the
        // chain-inference path (which consults `enclosing_lambda_receiver_types`).
        if let Some(byte) = at_byte {
            if !enclosing_lambda_receiver_types(idx, file_id, enclosing, Some(byte), mode)
                .is_empty()
            {
                return None;
            }
        }
        if enclosing_extension_receiver(idx, file_id, enclosing).is_some() {
            return None;
        }
        let mut curr = enclosing_type_decl(idx, file_id, enclosing)?;
        for seg in &chain[1..] {
            curr = idx
                .members_of(curr)
                .iter()
                .copied()
                .find(|&m| idx.decl(m).name == *seg)?;
        }
        return Some(QualifierTypeTarget::Workspace(curr));
    }
    if let Some(label) = first.strip_prefix("this@") {
        if enclosing_labeled_extension_receiver(idx, file_id, enclosing, label).is_some() {
            return None;
        }
        let mut curr = enclosing_labeled_type_decl(idx, file_id, enclosing, label)?;
        for seg in &chain[1..] {
            curr = idx
                .members_of(curr)
                .iter()
                .copied()
                .find(|&m| idx.decl(m).name == *seg)?;
        }
        return Some(QualifierTypeTarget::Workspace(curr));
    }
    if let Some(inner) = first
        .strip_prefix("super<")
        .and_then(|s| s.strip_suffix('>'))
    {
        let mut curr = match resolve_type_target_with_mode(idx, file_id, inner, enclosing, mode)? {
            ResolvedTarget::WorkspaceDecl(d) => d,
            _ => return None,
        };
        for seg in &chain[1..] {
            curr = idx
                .members_of(curr)
                .iter()
                .copied()
                .find(|&m| idx.decl(m).name == *seg)?;
        }
        return Some(QualifierTypeTarget::Workspace(curr));
    }
    if chain.len() > 1 {
        let full = chain.join(".");
        if let Some(bcls) = idx.binary.lookup_fqn(&full) {
            return Some(QualifierTypeTarget::Binary(bcls.fqn.clone()));
        }
    }
    match resolve_type_target_with_mode(idx, file_id, first, enclosing, mode)? {
        ResolvedTarget::WorkspaceDecl(mut curr) => {
            // `expect class Date` + `actual typealias Date = GregorianCalendar`:
            // static/companion access must go through the alias RHS (#59).
            let alias_did = if idx.decl(curr).kind == DeclKind::TypeAlias {
                Some(curr)
            } else {
                actual_typealias_for(idx, file_id, curr)
            };
            if let Some(alias) = alias_did {
                if let Some(ref rhs) = idx.decl(alias).return_type {
                    match resolve_type_target_with_mode(
                        idx,
                        alias.file,
                        rhs,
                        idx.decl(alias).parent_idx,
                        mode,
                    ) {
                        Some(ResolvedTarget::WorkspaceDecl(td)) => curr = td,
                        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                            let mut cur = fqn;
                            for seg in &chain[1..] {
                                let next = format!("{cur}.{seg}");
                                if idx.binary.lookup_fqn(&next).is_some() {
                                    cur = next;
                                } else {
                                    return None;
                                }
                            }
                            return Some(QualifierTypeTarget::Binary(cur));
                        }
                        _ => {}
                    }
                }
            }
            for seg in &chain[1..] {
                curr = idx
                    .members_of(curr)
                    .iter()
                    .copied()
                    .find(|&m| {
                        idx.decl(m).name == *seg
                            && is_decl_visible_from(idx, file_id, enclosing, m)
                    })?;
            }
            Some(QualifierTypeTarget::Workspace(curr))
        }
        ResolvedTarget::BinarySymbol { fqn, .. } => {
            let mut cur = fqn;
            for seg in &chain[1..] {
                let next = format!("{cur}.{seg}");
                if idx.binary.lookup_fqn(&next).is_some() {
                    cur = next;
                } else {
                    return None;
                }
            }
            Some(QualifierTypeTarget::Binary(cur))
        }
        _ => None,
    }
}

pub(crate) fn resolve_qualifier_as_type_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    enclosing: Option<u32>,
    mode: ResolveMode,
) -> Option<DeclId> {
    match resolve_qualifier_as_type_target(idx, file_id, chain, enclosing, None, mode) {
        Some(QualifierTypeTarget::Workspace(d)) => Some(d),
        _ => None,
    }
}

pub(crate) fn resolve_qualifier_as_binary_fqn(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    enclosing: Option<u32>,
    mode: ResolveMode,
) -> Option<String> {
    match resolve_qualifier_as_type_target(idx, file_id, chain, enclosing, None, mode) {
        Some(QualifierTypeTarget::Binary(fqn)) => Some(fqn),
        _ => None,
    }
}

fn resolve_unqualified_expr(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    resolve_unqualified_expr_inner(idx, file_id, occ, mode)
        .or_else(|| resolve_enum_entry_hint(idx, file_id, occ, mode))
}

/// Binds an unqualified enum constant in a `when` branch or Java `switch` label to the entry of
/// the subject's enum type (`when (c) { RED -> }`, `case RED:`). The syntax extractor records the
/// simple subject name in `callee_hint`; this is a fallback only, so ordinary lexical/import
/// lookup always wins and an unrelated same-named symbol is never re-bound.
fn resolve_enum_entry_hint(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    if occ.kind != OccKind::SimpleRef || !occ.qualifier_chain.is_empty() {
        return None;
    }
    let subject = occ.callee_hint.as_deref()?;
    let synth = IdentOccurrence {
        name: (subject.to_string()).into(),
        span: occ.span,
        kind: OccKind::SimpleRef,
        qualifier_chain: Vec::new().into(),
        enclosing_decl: occ.enclosing_decl,
        arg_count: None,
        callee_hint: None,
        qualifier_segment: false,
    };
    let subject_ty = match resolve_occurrence_with_mode(idx, file_id, &synth, mode)? {
        ResolvedTarget::LocalVar {
            file, binding_idx, ..
        } => {
            let lb = &idx.file(file).summary.locals[binding_idx];
            infer_local_binding_type_with_mode(idx, file, lb, occ.enclosing_decl, mode, 0)?
        }
        ResolvedTarget::WorkspaceDecl(did) => infer_decl_type_with_mode(idx, did, mode, 0)?,
        ResolvedTarget::NamedParam { decl, span, .. } => {
            let p = idx.decl(decl).params.iter().find(|p| p.span == span)?;
            TypeExpr::parse(p.type_ref.as_deref()?)
        }
        _ => return None,
    };
    match resolve_member_on_type_with_mode(
        idx,
        file_id,
        &subject_ty,
        &occ.name,
        None,
        occ.enclosing_decl,
        mode,
        true,
        true,
    )? {
        ResolvedTarget::WorkspaceDecl(did) if idx.decl(did).kind == DeclKind::EnumEntry => {
            Some(ResolvedTarget::WorkspaceDecl(did))
        }
        _ => None,
    }
}

fn resolve_unqualified_expr_inner(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let file = idx.file(file_id);
    let arg_hints = file.summary.call_arg_hints(occ.span);

    // Labeled `this@Outer` / `this@ext` references (#66).
    if let Some(label) = occ.name.strip_prefix("this@") {
        if let Some(ext) = enclosing_labeled_extension_decl(idx, file_id, occ.enclosing_decl, label)
        {
            return Some(ResolvedTarget::WorkspaceDecl(ext));
        }
        if let Some(td) = enclosing_labeled_type_decl(idx, file_id, occ.enclosing_decl, label) {
            return Some(ResolvedTarget::WorkspaceDecl(td));
        }
        // Bare `this@parZip` inside `parZip { ... }`: the label is the lambda's implicit label
        // (its callee name), so resolve to that lambda's receiver type (#459).
        if let Some(recv) = enclosing_labeled_lambda_receiver_types(
            idx,
            file_id,
            occ.enclosing_decl,
            occ.span.start_byte,
            mode,
            label,
        )
        .into_iter()
        .next()
        {
            if let Some(target) =
                resolve_type_target_with_mode(idx, file_id, &recv.base, occ.enclosing_decl, mode)
            {
                return Some(target);
            }
        }
    }

    // `this(...)` / `super(...)` constructor delegation (#114).
    if occ.kind == OccKind::Call && matches!(occ.name.as_str(), "this" | "super") {
        if let Some(enc) = enclosing_type_decl(idx, file_id, occ.enclosing_decl) {
            if occ.name == "this" {
                return Some(ResolvedTarget::WorkspaceDecl(enc));
            }
            let d = idx.decl(enc);
            // `super(...)` always delegates to the superclass constructor: skip interface
            // supertypes even when one is listed first (#459).
            for sup in &d.supertypes {
                let Some(t) =
                    resolve_type_target_with_mode(idx, file_id, sup, d.parent_idx, mode)
                else {
                    continue;
                };
                if is_interface_target(idx, &t) {
                    continue;
                }
                return Some(t);
            }
        }
    }

    // 1. Local variable / parameter / lambda parameter in innermost lexical scope
    if occ.kind != OccKind::Call {
        if let Some((bi, lb)) =
            find_local_in_scope_for(file, &occ.name, occ.span.start_byte, occ.enclosing_decl)
        {
            return Some(ResolvedTarget::LocalVar {
                file: file_id,
                binding_idx: bi,
                name: lb.name.clone(),
                span: lb.decl_span,
            });
        }
    } else {
        // A call `onClick()` could invoke:
        // (a) a local function-typed parameter/variable (including unannotated lambdas & function typealiases!)
        // (b) a local object/use-case with `operator fun invoke(...)` (e.g. `getFollowableTopics()`)
        if let Some((bi, lb)) =
            find_local_in_scope_for(file, &occ.name, occ.span.start_byte, occ.enclosing_decl)
        {
            let local_ty =
                infer_local_binding_type_with_mode(idx, file_id, lb, occ.enclosing_decl, mode, 0);
            if let Some(te) = local_ty {
                let expanded = expand_typealias(idx, file_id, &te, occ.enclosing_decl, mode, 0);
                let is_fn_type =
                    expanded.base.contains("->") || expanded.simple_base().starts_with("Function");
                if is_fn_type {
                    let arity_matches = if expanded.base.contains("->") {
                        // `Receiver.() -> A` is `Function1<Receiver, A>`: an explicit receiver
                        // argument counts toward the call arity (#69).
                        let expected = expanded.function_arity().map(|a| {
                            a + usize::from(expanded.function_receiver_type().is_some())
                        });
                        match (expected, occ.arg_count) {
                            (Some(expected), Some(actual)) => expected == actual as usize,
                            _ => true,
                        }
                    } else {
                        true
                    };
                    if arity_matches {
                        return Some(ResolvedTarget::LocalVar {
                            file: file_id,
                            binding_idx: bi,
                            name: lb.name.clone(),
                            span: lb.decl_span,
                        });
                    }
                } else {
                    // Scope the `invoke` lookup strictly even in Lenient mode: a non-imported
                    // generic extension (`fun <T> T.invoke(...)` from an unrelated dependency)
                    // matches every receiver and would otherwise hijack a call that is really the
                    // imported same-name extension (`transformations(transformations)` where a
                    // local `val transformations` shadows the imported `Builder.transformations`).
                    if let Some(inv) = resolve_member_on_type_with_mode_h(
                        idx,
                        file_id,
                        &expanded,
                        "invoke",
                        occ.arg_count,
                        arg_hints,
                        occ.enclosing_decl,
                        ResolveMode::Strict,
                        true,
                        false,
                    ) {
                        // In Lenient mode (go-to-definition / hover), jump to `operator fun invoke`.
                        // In Strict mode (findReferences / rename / semantic tokens), preserve the
                        // local variable's identity so renaming `localGreeter` renames `localGreeter()`!
                        if mode == ResolveMode::Lenient {
                            return Some(inv);
                        }
                        return Some(ResolvedTarget::LocalVar {
                            file: file_id,
                            binding_idx: bi,
                            name: lb.name.clone(),
                            span: lb.decl_span,
                        });
                    }
                }
            }
        }
    }

    // 1b. Function-local `fun` declarations (nested functions) are DeclSummary children of the
    // enclosing function, not LocalBindings, so the local-binding scan above never sees them (#48).
    if matches!(
        occ.kind,
        OccKind::Call | OccKind::SimpleRef | OccKind::CallableRef
    ) && find_local_in_scope_for(file, &occ.name, occ.span.start_byte, occ.enclosing_decl)
        .is_none()
    {
        if let Some(local_fn) = find_local_function_in_scope(
            idx,
            file_id,
            &occ.name,
            occ.span.start_byte,
            occ.enclosing_decl,
        ) {
            return Some(ResolvedTarget::WorkspaceDecl(local_fn));
        }
    }

    // 1c. Version-catalog accessor root (`libs`) when no local binding shadows it.
    if occ.qualifier_chain.is_empty() {
        if let Some(root) = version_catalog_root_decl(idx, &occ.name) {
            return Some(ResolvedTarget::WorkspaceDecl(root));
        }
    }

    // Type parameter used as an expression receiver (`T::class`, `T::class.java`): locals win
    // above, but a type parameter beats member/import lookup.
    if matches!(occ.kind, OccKind::SimpleRef) {
        if let Some((decl, span)) =
            find_enclosing_type_param(idx, file_id, occ.enclosing_decl, &occ.name)
        {
            return Some(ResolvedTarget::TypeParam {
                decl,
                name: occ.name.to_string(),
                span,
            });
        }
    }

    // 2a. Implicit receivers in scope, innermost first: trailing-lambda receivers
    // (`build { }`, `x.apply { }`, `with(x) { }`, Compose builders), the enclosing extension
    // receiver, and context parameters/receivers. Extension receiver members take precedence
    // over the enclosing dispatch receiver (`Host`), matching Kotlin scoping!
    let mut enclosing_fallback: Option<ResolvedTarget> = None;
    // Java-bean getter aliases (`None` -> `isNone`) are only a last-resort fallback for
    // unqualified names; an exact same-package/imported declaration must win (#68).
    let mut bean_fallback: Option<ResolvedTarget> = None;
    for recv_ty in enclosing_implicit_receiver_types(
        idx,
        file_id,
        occ.enclosing_decl,
        Some(occ.span.start_byte),
        mode,
    ) {
        let Some(target) = resolve_member_on_type_ex_h(
            idx,
            file_id,
            &recv_ty,
            &occ.name,
            occ.arg_count,
            arg_hints,
            occ.enclosing_decl,
            mode,
            true,
            false,
            false,
            Some(occ.span.start_byte),
        ) else {
            continue;
        };
        if let ResolvedTarget::WorkspaceDecl(did) = &target {
            if idx.decl(*did).name != occ.name {
                if bean_fallback.is_none() {
                    bean_fallback = Some(target);
                }
                continue;
            }
        }
        let exact = match &target {
            ResolvedTarget::WorkspaceDecl(did) => {
                arg_count_penalty(idx.decl(*did), occ.arg_count) == 0
            }
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                binary_target_arity_penalty(idx, &target, occ.arg_count) == 0
                    || (member_name.is_none() && idx.binary.lookup_fqn(fqn).is_some())
            }
            _ => true,
        };
        if exact {
            return Some(target);
        }
        if enclosing_fallback.is_none() {
            enclosing_fallback = Some(target);
        }
    }

    // 2b. Member of enclosing class / inner outer classes / supertypes (never leak outer instance members
    // into static nested classes or `companion object`s!)
    let inst_chain = enclosing_instance_type_chain(idx, file_id, occ.enclosing_decl);
    for &enclosing_type in &inst_chain {
        if let Some(mem) = lookup_member_in_workspace_type(
            idx,
            file_id,
            occ.enclosing_decl,
            enclosing_type,
            &occ.name,
            occ.arg_count,
            arg_hints,
            mode,
            true,
        ) {
            let md = idx.decl(mem);
            if md.name != occ.name {
                if bean_fallback.is_none() {
                    bean_fallback = Some(ResolvedTarget::WorkspaceDecl(mem));
                }
                continue;
            }
            if arg_count_penalty(md, occ.arg_count) == 0 {
                if mode == ResolveMode::Lenient
                    && occ.kind == OccKind::Call
                    && md.kind == DeclKind::Property
                {
                    if let Some(ref rt) = md.return_type {
                        let te = expand_typealias(
                            idx,
                            mem.file,
                            &TypeExpr::parse(rt),
                            md.parent_idx,
                            mode,
                            0,
                        );
                        if !te.base.contains("->") && !te.simple_base().starts_with("Function") {
                            if let Some(inv) = resolve_member_on_type_with_mode_h(
                                idx,
                                file_id,
                                &te,
                                "invoke",
                                occ.arg_count,
                                arg_hints,
                                occ.enclosing_decl,
                                mode,
                                true,
                                false,
                            ) {
                                return Some(inv);
                            }
                        }
                    }
                }
                return Some(ResolvedTarget::WorkspaceDecl(mem));
            }
            if enclosing_fallback.is_none() {
                enclosing_fallback = Some(ResolvedTarget::WorkspaceDecl(mem));
            }
        }
    }
    // 2b-bis. Inherited binary members through workspace supertypes (`MyActivity : ComponentActivity`).
    // Arity-mismatched hits stay as a fallback so exact-arity extensions still win.
    for &enclosing_type in &inst_chain {
        for bfqn in collect_binary_supertypes(idx, enclosing_type, mode) {
            if let Some(target) = lookup_member_in_binary_type(
                idx,
                Some(file_id),
                occ.enclosing_decl,
                mode,
                None,
                &bfqn,
                &occ.name,
                true,
                true,
                false,
                occ.arg_count,
                arg_hints,
            ) {
                let penalty = binary_target_arity_penalty(idx, &target, occ.arg_count);
                if penalty == 0 {
                    return Some(target);
                }
                if enclosing_fallback.is_none() {
                    enclosing_fallback = Some(target);
                }
            }
        }
    }
    // 2b-ter. A local/anonymous object captures the extension receiver of the function it is
    // declared in. It is an *outer* dispatch scope: consult it only after the object's own
    // members, and let an exact-arity outer member beat an arity-mismatched inner fallback
    // (`addListener("k", listener = l)` in an override of `addListener(listener)`).
    if let Some(ext_recv) =
        enclosing_captured_extension_receiver(idx, file_id, occ.enclosing_decl)
    {
        let recv_ty = TypeExpr::parse(&ext_recv);
        if let Some(target) = resolve_member_on_type_ex_h(
            idx,
            file_id,
            &recv_ty,
            &occ.name,
            occ.arg_count,
            arg_hints,
            occ.enclosing_decl,
            mode,
            true,
            false,
            false,
            Some(occ.span.start_byte),
        ) {
            let exact = match &target {
                ResolvedTarget::WorkspaceDecl(did) => {
                    arg_count_penalty(idx.decl(*did), occ.arg_count) == 0
                }
                ResolvedTarget::BinarySymbol { fqn, member_name, .. } => {
                    binary_target_arity_penalty(idx, &target, occ.arg_count) == 0
                        || (member_name.is_none() && idx.binary.lookup_fqn(fqn).is_some())
                }
                _ => true,
            };
            if exact || enclosing_fallback.is_none() {
                return Some(target);
            }
        }
    }

    // Check workspace extensions targeting an enclosing instance type (e.g. `fun Widget.work(a: Int)`
    // called unqualified as `work(1)` inside `Widget` when `Widget.work(a, b)` mismatches arity).
    // Always enforce `strict_import = true` here so an unimported `fun <T> T.check()` in another
    // module can NEVER shadow `kotlin.check()` or explicit imports inside a class!
    for &enclosing_type in &inst_chain {
        let enc_ty = TypeExpr::parse(&idx.decl(enclosing_type).fqn);
        if let Some(ext) = resolve_extension_by_name(
            idx,
            file_id,
            occ.enclosing_decl,
            Some(occ.span.start_byte),
            Some(&enc_ty),
            &occ.name,
            occ.arg_count,
            arg_hints,
            true,
            true,
            mode,
        ) {
            if enclosing_fallback.is_none() || arg_count_penalty(idx.decl(ext), occ.arg_count) == 0
            {
                return Some(ResolvedTarget::WorkspaceDecl(ext));
            }
        }
    }
    if let Some(fb) = enclosing_fallback {
        return Some(fb);
    }
    // For outer classes beyond a static boundary (`class Nested` or `companion object`),
    // only outer companion members & outer nested types are lexically accessible!
    for outer_type in enclosing_type_chain(idx, file_id, occ.enclosing_decl) {
        if inst_chain.contains(&outer_type) {
            continue;
        }
        if let Some(mem) = lookup_static_or_nested_member_in_workspace_type(
            idx,
            file_id,
            occ.enclosing_decl,
            outer_type,
            &occ.name,
            occ.arg_count,
        ) {
            return Some(ResolvedTarget::WorkspaceDecl(mem));
        }
    }

    // #174: an unqualified call may only bind an extension whose receiver is an implicit
    // receiver in scope. The receiver sets are computed lazily: most unqualified names have no
    // extension candidate at all. They are only used to *demote* an extension below callable
    // candidates, never to drop it: implicit-receiver inference is necessarily incomplete
    // (binary DSL scopes, annotated lambda types), so an out-of-scope extension stays as a
    // last-resort fallback instead of losing the call.
    let mut implicit_receivers: Option<Vec<Vec<String>>> = None;
    // Last-resort extension binding when nothing callable was found in the unqualified steps.
    let mut deferred_ext: Option<ResolvedTarget> = None;

    // 3. Explicit import (including aliased imports `import a.b.Foo as Bar`)
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            continue;
        }
        let local_name = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
        if local_name == Some(occ.name.as_str()) {
            if let Some(t) = resolve_fqn_target(
                idx,
                file_id,
                occ.enclosing_decl,
                &imp.path,
                occ.arg_count,
                arg_hints,
                false,
            ) {
                if unqualified_target_in_scope(
                    idx,
                    file_id,
                    occ,
                    mode,
                    &t,
                    &mut implicit_receivers,
                ) {
                    return Some(t);
                }
                // The imported extension's receiver is not in scope: a callable declaration
                // sharing the same FQN may still be imported.
                if let Some(best) = pick_in_scope_fqn_decl(
                    idx,
                    file_id,
                    occ,
                    mode,
                    &imp.path,
                    arg_hints,
                    &mut implicit_receivers,
                ) {
                    return Some(ResolvedTarget::WorkspaceDecl(best));
                }
                return Some(t);
            }
        }
    }

    // Literal receivers (`"x".only()`, `1.only()`) are not part of the qualifier chain, so the
    // chain-based inference above cannot type them. Recover the literal type from the source text
    // immediately before the occurrence and use it to disambiguate same-name extensions.
    // Only workspace extensions are consulted below, so skip the source read entirely when no
    // extension has this name (the common case on large generated files).
    let literal_recv = if idx.extension_by_name.contains_key(occ.name.as_str()) {
        infer_literal_receiver_from_source(idx, file_id, occ)
    } else {
        None
    };
    if let Some(ref lr) = literal_recv {
        if let Some(ext) = resolve_extension_by_name(
            idx,
            file_id,
            occ.enclosing_decl,
            Some(occ.span.start_byte),
            Some(lr),
            &occ.name,
            occ.arg_count,
            arg_hints,
            mode == ResolveMode::Strict,
            false,
            mode,
        ) {
            return Some(ResolvedTarget::WorkspaceDecl(ext));
        }
    }

    // 4. Same-package top-level declarations (prefer visible modules)
    if let Some(decls) = idx
        .pkg_to_decls
        .get(&(file.summary.package.clone(), occ.name.to_string()))
    {
        let visible: Vec<DeclId> = decls
            .iter()
            .copied()
            .filter(|&d| is_decl_visible_from(idx, file_id, occ.enclosing_decl, d))
            .collect();
        let (visible, all_deferred) = prefer_callable_decls(
            idx,
            file_id,
            occ,
            mode,
            visible,
            &mut implicit_receivers,
        );
        if let Some(best) = pick_best_decl(idx, file.id, &visible, occ.arg_count, arg_hints)
        {
            if !all_deferred {
                return Some(ResolvedTarget::WorkspaceDecl(best));
            }
            deferred_ext.get_or_insert(ResolvedTarget::WorkspaceDecl(best));
        }
    }
    // A binary context-receiver function/property is callable from an implicit dispatch
    // scope (`with(logger) { log() }`, `logger.run { }`) exactly like a member extension.
    if let Some((bcls, bmem)) = binary_context_member_in_dispatch_scope(
        idx,
        file_id,
        occ.enclosing_decl,
        Some(occ.span.start_byte),
        &occ.name,
        occ.arg_count,
        arg_hints,
        mode,
    ) {
        return Some(binary_member_target(bcls, bmem));
    }
    // Same-package binary facade members (top-level functions/properties from a library in
    // the caller's own package) are in unqualified scope without an import, exactly like
    // same-package workspace declarations (#282).
    if let Some((bcls, bmem)) = pick_facade_member_best(
        idx,
        &file.summary.package,
        &occ.name,
        occ.arg_count,
        arg_hints,
    ) {
        return Some(binary_member_target(bcls, bmem));
    }

    // 5. Wildcard imports (`import com.example.core.*`)
    for imp in &file.summary.imports {
        if !imp.is_wildcard {
            continue;
        }
        // A Java `import static com.pkg.UtilKt.*;` brings every top-level member of the
        // Kotlin file facade `UtilKt` into scope. `UtilKt` is a facade, not a package, so the
        // ordinary package lookup below can never see it (#486).
        if imp.is_static && occ.qualifier_chain.is_empty() {
            if let Some(facade_files) = idx.facade_to_files.get(&imp.path) {
                let pkg = imp
                    .path
                    .rsplit_once('.')
                    .map(|(pkg, _)| pkg)
                    .unwrap_or("");
                let fqn = format!("{pkg}.{}", occ.name);
                if let Some(t) = resolve_fqn_target(
                    idx,
                    file_id,
                    occ.enclosing_decl,
                    &fqn,
                    occ.arg_count,
                    arg_hints,
                    false,
                ) {
                    if matches!(&t, ResolvedTarget::WorkspaceDecl(did) if facade_files.contains(&did.file))
                    {
                        return Some(t);
                    }
                }
            }
        }
        if let Some(decls) = idx
            .pkg_to_decls
            .get(&(imp.path.clone(), occ.name.to_string()))
        {
            let visible: Vec<DeclId> = decls
                .iter()
                .copied()
                .filter(|&d| is_decl_visible_from(idx, file_id, occ.enclosing_decl, d))
                .collect();
            let (visible, all_deferred) = prefer_callable_decls(
                idx,
                file_id,
                occ,
                mode,
                visible,
                &mut implicit_receivers,
            );
            if let Some(best) =
                pick_best_decl(idx, file.id, &visible, occ.arg_count, arg_hints)
            {
                if !all_deferred {
                    return Some(ResolvedTarget::WorkspaceDecl(best));
                }
                deferred_ext.get_or_insert(ResolvedTarget::WorkspaceDecl(best));
            }
        }
        let fqn = format!("{}.{}", imp.path, occ.name);
        if let Some(t) = resolve_fqn_target(
            idx,
            file_id,
            occ.enclosing_decl,
            &fqn,
            occ.arg_count,
            arg_hints,
            false,
        ) {
            if unqualified_target_in_scope(
                idx,
                file_id,
                occ,
                mode,
                &t,
                &mut implicit_receivers,
            ) {
                return Some(t);
            }
            if let Some(best) = pick_in_scope_fqn_decl(
                idx,
                file_id,
                occ,
                mode,
                &fqn,
                arg_hints,
                &mut implicit_receivers,
            ) {
                return Some(ResolvedTarget::WorkspaceDecl(best));
            }
            deferred_ext.get_or_insert(t);
        }
        if let Some((bcls, bmem)) =
            pick_facade_member_best(idx, &imp.path, &occ.name, occ.arg_count, arg_hints)
        {
            let target = |bcls: &knav_binary::BinaryClass,
                          bmem: &knav_binary::BinaryMember| {
                binary_member_target(bcls, bmem)
            };
            if unqualified_extension_visible_from(
                idx,
                file_id,
                occ.enclosing_decl,
                occ.span.start_byte,
                mode,
                file_id,
                bmem.receiver_type.as_deref(),
                &mut implicit_receivers,
            ) {
                return Some(target(bcls, bmem));
            }
            if let Some((b2, m2)) = pick_facade_member_best_filtered(
                idx,
                &imp.path,
                &occ.name,
                occ.arg_count,
                arg_hints,
                |m| {
                    unqualified_extension_visible_from(
                        idx,
                        file_id,
                        occ.enclosing_decl,
                        occ.span.start_byte,
                        mode,
                        file_id,
                        m.receiver_type.as_deref(),
                        &mut implicit_receivers,
                    )
                },
            ) {
                return Some(target(b2, m2));
            }
            deferred_ext.get_or_insert(target(bcls, bmem));
        }
    }

    if let Some(bean) = bean_fallback {
        return Some(bean);
    }

    // 5b. Same-package / wildcard-imported Kotlin file facade referenced as a value
    // (`ContextKt.navigateTo` from Java; `ContextKt` is its own SimpleRef occurrence). Only a
    // fallback: a real declaration or an explicit import of that name always wins above.
    if occ.kind == OccKind::SimpleRef && !has_explicit_import_for(file, &occ.name) {
        if let Some(fid) = facade_file_candidates(idx, file_id, &occ.name)
            .into_iter()
            .min_by_key(|&fid| {
                idx.project
                    .module_rank(file.module_id, idx.file(fid).module_id)
            })
        {
            return Some(ResolvedTarget::FileFacade { file: fid });
        }
    }

    // 6. Implicit Kotlin stdlib & java.lang binary types / facade functions
    for &pkg in crate::imports::default_import_packages(file.summary.language) {
        let fqn = format!("{pkg}.{}", occ.name);
        if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: bcls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
        if let Some((bcls, bmem)) =
            pick_facade_member_best(idx, pkg, &occ.name, occ.arg_count, arg_hints)
        {
            return Some(binary_member_target(bcls, bmem));
        }
    }

    // Nothing callable was found in scope: in Lenient mode keep the extension candidate as a
    // last resort rather than losing the call (#174). The candidate is a cross-receiver guess,
    // so Strict consumers (references, rename, semantic tokens) must never bind it (#548).
    if mode == ResolveMode::Lenient {
        if let Some(d) = deferred_ext {
            return Some(d);
        }
    }

    // 7 & 8: Lenient-only fallbacks (never used in Strict mode for rename/references!)
    // An explicit import is authoritative: if it failed above, do not guess a global
    // same-named symbol from an unrelated package (#60).
    if mode == ResolveMode::Lenient && !has_explicit_import_for(file, &occ.name) {
        if let Some(decl_id) = resolve_unqualified_workspace_decl(
            idx,
            file_id,
            &occ.name,
            occ.enclosing_decl,
            occ.arg_count,
            false,
        ) {
            return Some(ResolvedTarget::WorkspaceDecl(decl_id));
        }

        if let Some(bcls) = idx
            .binary
            .lookup_simple(&occ.name)
            .into_iter()
            .find(|c| binary_package_in_unqualified_scope(idx, file_id, &c.package))
        {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: bcls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
        if let Some((bcls, bmem)) = idx
            .binary
            .lookup_facade_by_name(&occ.name)
            .into_iter()
            .find(|(c, _)| binary_package_in_unqualified_scope(idx, file_id, &c.package))
        {
            return Some(binary_member_target(bcls, bmem));
        }
    }

    None
}

/// Parse the `(anon:<object keyword byte>)` marker emitted by the syntax extractor and bind it
/// to the exact `AnonymousObject` declaration (#313).
fn anonymous_object_marker_byte(text: &str) -> Option<u32> {
    text.strip_prefix("(anon:")
        .and_then(|s| s.strip_suffix(')'))
        .and_then(|s| s.parse::<u32>().ok())
}

fn anonymous_object_marker_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    text: &str,
) -> Option<DeclId> {
    let byte = anonymous_object_marker_byte(text)?;
    let file = idx.file(file_id);
    let pos = file
        .summary
        .decls
        .iter()
        .position(|d| d.name == "AnonymousObject" && d.name_span.start_byte == byte)?;
    Some(DeclId {
        file: file_id,
        idx: pos as u32,
    })
}

pub fn resolve_type_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    type_name: &str,
    enclosing: Option<u32>,
) -> Option<ResolvedTarget> {
    resolve_type_target_with_mode(idx, file_id, type_name, enclosing, ResolveMode::Lenient)
}

/// Root declaration of a synthesized version-catalog accessor tree (`libs`), when a catalog
/// with that name exists in the workspace.
fn version_catalog_root_decl(idx: &WorkspaceIndex, name: &str) -> Option<DeclId> {
    let cat = idx
        .project
        .version_catalogs
        .iter()
        .find(|c| c.name == name)?;
    let fid = idx.file_id_for_path(&cat.toml_path)?;
    let file = idx.file(fid);
    file.summary
        .decls
        .iter()
        .position(|d| d.parent_idx.is_none() && d.name == cat.name)
        .map(|i| DeclId {
            file: fid,
            idx: i as u32,
        })
}

pub fn resolve_type_target_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    type_name: &str,
    enclosing: Option<u32>,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    // Anonymous object literal marker emitted by the syntax extractor (#313): bind it to the
    // exact `AnonymousObject` declaration at that `object` keyword offset, so the variable's
    // type is the object body (and its supertypes), not just the first supertype.
    if anonymous_object_marker_byte(type_name).is_some() {
        if let Some(did) = anonymous_object_marker_decl(idx, file_id, type_name) {
            return Some(ResolvedTarget::WorkspaceDecl(did));
        }
    }
    let clean = TypeExpr::parse(type_name);
    let simple = clean.simple_base();
    let file = idx.file(file_id);

    // 0. Enclosing generic type parameters (`<T>`, `<K, V>`) shadow imports and global types!
    if !clean.base.contains('.') && clean.args.is_empty() {
        if let Some((decl, span)) = find_enclosing_type_param(idx, file_id, enclosing, simple) {
            return Some(ResolvedTarget::TypeParam {
                decl,
                name: simple.to_string(),
                span,
            });
        }
    }

    // Version-catalog accessor roots (`libs`, or a custom `<name>.versions.toml` catalog) are
    // synthesized as objects in the catalog TOML file, independent of the caller's package.
    if !clean.base.contains('.') && clean.args.is_empty() {
        if let Some(root) = version_catalog_root_decl(idx, simple) {
            return Some(ResolvedTarget::WorkspaceDecl(root));
        }
    }

    if clean.base.contains('.') {
        if let Some(t) = resolve_fqn_target(idx, file_id, enclosing, &clean.base, None, &[], true) {
            return Some(t);
        }
        // Handle nested class path like `NewsFeedUiState.Success` or `AlertDialog.Builder`!
        let segs: Vec<String> = clean.base.split('.').map(|s| s.to_string()).collect();
        if segs.len() >= 2 {
            if let Some(decl_id) =
                resolve_qualifier_as_type_decl(idx, file_id, &segs, enclosing, mode)
            {
                return Some(ResolvedTarget::WorkspaceDecl(decl_id));
            }
            if let Some(bfqn) =
                resolve_qualifier_as_binary_fqn(idx, file_id, &segs, enclosing, mode)
            {
                return Some(ResolvedTarget::BinarySymbol {
                    fqn: bfqn,
                    member_name: None,
                    member_index: None,
                });
            }
        }
    }

    for enc_type in enclosing_type_chain(idx, file_id, enclosing) {
        if let Some(nested) = lookup_member_in_workspace_type(
            idx, file_id, enclosing, enc_type, simple, None, &[], mode, false,
        ) {
            if idx.decl(nested).kind.is_type() {
                return Some(ResolvedTarget::WorkspaceDecl(nested));
            }
        }
    }

    for imp in &file.summary.imports {
        if imp.is_wildcard {
            continue;
        }
        let local_name = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
        if local_name == Some(simple) {
            if let Some(t) = resolve_fqn_target(idx, file_id, enclosing, &imp.path, None, &[], true)
            {
                return Some(t);
            }
            // The imported FQN may name a binary `@Metadata` typealias whose registered FQN
            // uses the JVM package (`@file:JvmPackageName`), e.g. `kotlin.test.Test` is
            // declared in `kotlin.test.junit.annotations` (#242).
            if let Some(t) = resolve_binary_typealias_target(
                idx,
                file_id,
                enclosing,
                &TypeExpr::parse(&imp.path),
                mode,
            ) {
                return Some(t);
            }
        }
    }

    if let Some(decls) = idx
        .pkg_to_decls
        .get(&(file.summary.package.clone(), simple.to_string()))
    {
        let types: Vec<DeclId> = decls
            .iter()
            .copied()
            .filter(|&d| {
                idx.decl(d).kind.is_type() && is_decl_visible_from(idx, file_id, enclosing, d)
            })
            .collect();
        if let Some(best) = pick_best_decl(idx, file.id, &types, None, &[]) {
            return Some(ResolvedTarget::WorkspaceDecl(best));
        }
    }

    // Same-package Kotlin file facade class (`FooKt`, `@file:JvmName`): Java can name it as a
    // type even though the workspace indexes only the file's top-level declarations (#163).
    if !clean.base.contains('.') {
        if let Some(fid) = facade_file_candidates(idx, file_id, simple)
            .into_iter()
            .min_by_key(|&fid| {
                idx.project
                    .module_rank(file.module_id, idx.file(fid).module_id)
            })
        {
            return Some(ResolvedTarget::FileFacade { file: fid });
        }
    }

    // Same-package binary class (e.g. synthesized `BuildConfig`, `MainViewBinding`) as a fallback
    // so a workspace declaration of the same FQN always wins!
    let same_pkg_binary = format!("{}.{simple}", file.summary.package);
    if let Some(bcls) = idx.binary.lookup_fqn(&same_pkg_binary) {
        return Some(ResolvedTarget::BinarySymbol {
            fqn: bcls.fqn.clone(),
            member_name: None,
            member_index: None,
        });
    }

    for imp in &file.summary.imports {
        if !imp.is_wildcard {
            continue;
        }
        let fqn = format!("{}.{simple}", imp.path);
        if let Some(t) = resolve_fqn_target(idx, file_id, enclosing, &fqn, None, &[], true) {
            return Some(t);
        }
        if let Some(t) =
            resolve_binary_typealias_target(idx, file_id, enclosing, &TypeExpr::parse(&fqn), mode)
        {
            return Some(t);
        }
    }

    for &pkg in crate::imports::default_import_packages(file.summary.language) {
        let fqn = format!("{pkg}.{simple}");
        if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: bcls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
    }

    if mode == ResolveMode::Lenient && !has_explicit_import_for(file, simple) {
        if let Some(decl_id) =
            resolve_unqualified_workspace_decl(idx, file_id, simple, enclosing, None, true)
        {
            return Some(ResolvedTarget::WorkspaceDecl(decl_id));
        }
        if let Some(bcls) = idx.binary.lookup_simple(simple).first() {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: bcls.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
    }

    None
}

/// True when the file has an explicit non-wildcard import for `name`. Such an import is
/// authoritative: if it cannot be resolved, Lenient mode must NOT fall back to an unrelated
/// same-named symbol elsewhere in the workspace/binary index.
fn has_explicit_import_for(file: &knav_index::IndexedFile, name: &str) -> bool {
    file.summary.imports.iter().any(|imp| {
        !imp.is_wildcard
            && imp
                .alias
                .as_deref()
                .or_else(|| imp.path.rsplit('.').next())
                == Some(name)
    })
}

/// Is a declaration nameable without qualification from `file_id` (same package, explicit or
/// wildcard import, or a Kotlin/Java default-import package)? Used to keep Lenient fallbacks
/// from jumping into unrelated packages.
fn decl_in_unqualified_scope(
    idx: &WorkspaceIndex,
    file_id: FileId,
    d: DeclId,
) -> bool {
    let file = idx.file(file_id);
    let decl = idx.decl(d);
    let df = idx.file(d.file);
    if df.summary.package == file.summary.package {
        return true;
    }
    if crate::imports::is_default_import_package(&df.summary.package, file.summary.language) {
        return true;
    }
    file.summary.imports.iter().any(|imp| {
        if imp.is_wildcard {
            imp.path == df.summary.package
        } else {
            imp.path == decl.fqn
                || imp.path == format!("{}.{}", df.summary.package, decl.name)
        }
    })
}

fn binary_package_in_unqualified_scope(
    idx: &WorkspaceIndex,
    file_id: FileId,
    package: &str,
) -> bool {
    let file = idx.file(file_id);
    if package == file.summary.package {
        return true;
    }
    if crate::imports::is_default_import_package(package, file.summary.language) {
        return true;
    }
    file.summary
        .imports
        .iter()
        .any(|imp| imp.is_wildcard && imp.path == package)
}

fn resolve_unqualified_workspace_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    name: &str,
    enclosing: Option<u32>,
    arg_count: Option<u16>,
    types_only: bool,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    let _ = enclosing;
    let cands = idx.name_to_decls.get(name)?;
    let filtered: Vec<DeclId> = cands
        .iter()
        .copied()
        .filter(|&d| {
            let decl = idx.decl(d);
            if types_only && !decl.kind.is_type() {
                return false;
            }
            if !types_only && decl.parent_idx.is_some() && !decl.kind.is_type() {
                return false;
            }
            is_decl_visible_from(idx, file_id, enclosing, d)
                && decl_in_unqualified_scope(idx, file_id, d)
        })
        .collect();
    pick_best_decl(idx, file.id, &filtered, arg_count, &[])
}

/// Infer the Kotlin/Java type of a qualified expression chain `["viewModel", "uiState", "value"]`.
pub fn infer_chain_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    at_byte: u32,
    enclosing: Option<u32>,
    depth: u8,
) -> Option<TypeExpr> {
    infer_chain_type_with_mode(
        idx,
        file_id,
        chain,
        at_byte,
        enclosing,
        ResolveMode::Lenient,
        depth,
    )
}

pub fn infer_chain_type_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    infer_chain_type_ex(idx, file_id, chain, at_byte, enclosing, mode, depth).map(|(t, _)| t)
}

/// [`infer_chain_type_with_mode`] with explicit root-call type arguments (#237).
#[allow(clippy::too_many_arguments)]
fn infer_chain_type_with_mode_args(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    root_type_args: &[String],
) -> Option<TypeExpr> {
    infer_chain_type_ex_args(
        idx,
        file_id,
        chain,
        at_byte,
        enclosing,
        mode,
        depth,
        root_type_args,
    )
    .map(|(t, _)| t)
}

pub(crate) fn infer_chain_type_ex(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<(TypeExpr, bool)> {
    infer_chain_type_ex_args(idx, file_id, chain, at_byte, enclosing, mode, depth, &[])
}

/// Like [`infer_chain_type_ex`], additionally binding explicit call-site type arguments of the
/// root call (`viewModel<Vm>()`) before inferring the rest of the chain (#237).
#[allow(clippy::too_many_arguments)]
fn infer_chain_type_ex_args(
    idx: &WorkspaceIndex,
    file_id: FileId,
    chain: &[String],
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    root_type_args: &[String],
) -> Option<(TypeExpr, bool)> {
    if chain.is_empty() || depth > 16 {
        return None;
    }

    // One text cache per chain-resolution request: every supertype hop and member segment
    // below reuses it instead of re-reading the same source file (#345).
    let mut supertype_text_cache = SupertypeTextCache::default();

    let file = idx.file(file_id);

    // Multi-supertype `super.prop.bar()` support: check ALL supertypes (and parent EnumClass) for `chain[1]`!
    let (mut current_type, mut is_type_ref, start_idx) = if chain[0] == "super" && chain.len() >= 2
    {
        let enc = enclosing_type_decl(idx, file_id, enclosing)?;
        let enc_d = idx.decl(enc);
        let mut sup_types: Vec<TypeExpr> = Vec::new();
        if enc_d.kind == DeclKind::EnumEntry {
            if let Some(pidx) = enc_d.parent_idx {
                sup_types.push(TypeExpr::parse(
                    &idx.decl(DeclId {
                        file: enc.file,
                        idx: pidx,
                    })
                    .fqn,
                ));
            }
        }
        for s in &enc_d.supertypes {
            sup_types.push(TypeExpr::parse(s));
        }
        let mut resolved_step: Option<(TypeExpr, bool)> = None;
        for sup_ty in &sup_types {
            match resolve_member_on_type_ex(
                idx,
                file_id,
                sup_ty,
                &chain[1],
                None,
                enclosing,
                mode,
                true,
                false,
                false,
                Some(at_byte),
            ) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    let d = idx.decl(did);
                    if d.kind.is_type() {
                        resolved_step = Some((TypeExpr::parse(&d.fqn), true));
                        break;
                    } else if let Some(ref rt) = d.return_type {
                        resolved_step = Some((
                            substitute_type_params_cached(
                                idx,
                                file_id,
                                enclosing,
                                Some(at_byte),
                                mode,
                                sup_ty,
                                did,
                                rt,
                                &mut supertype_text_cache,
                            ),
                            false,
                        ));
                        break;
                    } else if let Some(inferred) =
                        infer_decl_type_with_mode(idx, did, mode, depth + 1)
                    {
                        resolved_step = Some((inferred, false));
                        break;
                    }
                }
                Some(ResolvedTarget::BinarySymbol {
                    fqn,
                    member_name,
                    member_index,
                }) => {
                    if let Some(mname) = member_name {
                        if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
                            if let Some(bmem) =
                                binary_member_for_inference(idx, &fqn, &mname, member_index)
                            {
                                resolved_step = Some((
                                    substitute_binary_return_type(sup_ty, bcls, bmem),
                                    false,
                                ));
                                break;
                            }
                        }
                    } else {
                        resolved_step = Some((TypeExpr::parse(&fqn), true));
                        break;
                    }
                }
                _ => {}
            }
        }
        let (t, tr) = resolved_step?;
        (t, tr, 2usize)
    } else {
        let (root_seg, root_suffix_call) = match chain[0].strip_suffix("()") {
            Some(s) => (s, true),
            None => (chain[0].as_str(), false),
        };
        // A lowercase call (`mapper(...)`, `f()`) is not marked with a `()` suffix in the
        // qualifier chain, so recover call-ness from the call occurrence before `at_byte`.
        let root_is_call = root_suffix_call || segment_is_call_before(file, root_seg, at_byte, false);
        let (t, tr) =
            infer_root_segment_type(idx, file_id, root_seg, at_byte, enclosing, mode, depth + 1)?;
        let mut t = t;
        if root_is_call {
            if let Some(ret) = call_result_type(&t) {
                t = ret;
            }
        }
        // A generic call (`staticCompositionLocalOf { BackgroundTheme() }`, `localOf(Thing())`,
        // `pairOf(Thing(), Other())`) leaves its type parameters unbound when only the return type
        // is known. Bind them from the argument expressions when each argument is a single
        // occurrence after the callee (so `localOf(a + b)` is never guessed).
        if chain.len() == 1 {
            if let Some(refined) = refine_generic_call_result(
                idx,
                file_id,
                root_seg,
                at_byte,
                enclosing,
                mode,
                depth + 1,
                &t,
                root_type_args,
            ) {
                t = refined;
            }
        } else if root_is_call {
            // Multi-step chain: the root call occurrence lies *before* the query byte, so refine
            // from its recorded argument hints before the chain continues
            // (`make(Item()).value.title` binds `T = Item`). The positional fallback is unsafe
            // here because the occurrence scan is bounded by the query byte, not by the call.
            let root_occ = file
                .summary
                .occurrences
                .iter()
                .filter(|o| {
                    o.name == root_seg
                        && o.span.end_byte <= at_byte
                        && matches!(o.kind, OccKind::Call | OccKind::MemberCall)
                })
                .max_by_key(|o| o.span.start_byte);
            if let Some(root_occ) = root_occ {
                if let Some(refined) = refine_generic_call_result_for_occurrence(
                    idx,
                    file_id,
                    root_occ,
                    at_byte,
                    enclosing,
                    mode,
                    depth + 1,
                    &t,
                    root_type_args,
                    false,
                ) {
                    t = refined;
                }
            }
        }
        (t, tr && !root_is_call, 1usize)
    };

    let mut prev_seg_was_call = if start_idx >= 1 {
        let prev_raw = &chain[start_idx - 1];
        let prev_seg = prev_raw.strip_suffix("()").unwrap_or(prev_raw);
        prev_raw.ends_with("()") || segment_is_call_before(file, prev_seg, at_byte, false)
    } else {
        false
    };
    for (seg_i, raw_seg) in chain[start_idx..].iter().enumerate() {
        // A call on a function-typed value yields the function's return type (#229):
        // `mapper(...).await()` must look `await` up on `QueryResult`, not on `FunctionN`.
        if prev_seg_was_call {
            if let Some(ret) = call_result_type(&current_type) {
                current_type = ret;
            }
        }
        let (seg, seg_suffix_call) = match raw_seg.strip_suffix("()") {
            Some(s) => (s, true),
            None => (raw_seg.as_str(), false),
        };
        // The queried segment's own occurrence starts exactly at `at_byte`, so the last segment
        // must search inclusively for its call occurrence.
        let is_last_segment = start_idx + seg_i + 1 == chain.len();
        let seg_is_call =
            seg_suffix_call || segment_is_call_before(file, seg, at_byte, is_last_segment);
        prev_seg_was_call = seg_is_call;
        // A call segment must be looked up with its real arity: a same-named property
        // (`HttpUrl.Builder.host: String?`) otherwise wins over the overload actually being
        // invoked (`fun host(host: String): Builder`) and the chain collapses to the property's
        // type, breaking every later segment (#495).
        let seg_arg_count = if seg_is_call {
            segment_arg_count_before(file, seg, at_byte, is_last_segment)
        } else {
            None
        };
        // Elvis sentinel emitted by the syntax extractor: `nullable ?: fallback` is non-null.
        if seg == "?:" {
            current_type.nullable = false;
            is_type_ref = false;
            continue;
        }
        current_type = expand_typealias(idx, file_id, &current_type, enclosing, mode, 0);
        // Apply stdlib/reactive shortcuts FIRST only for standard container/reactive types so custom
        // workspace classes with methods like `.filter()` / `.take()` / `.size` are never shadowed!
        if !is_type_ref
            && stdlib_shortcut_applies(idx, file_id, enclosing, mode, &current_type, seg)
        {
            if let Some(next) = infer_stdlib_step(&current_type, seg) {
                current_type = next;
                is_type_ref = false;
                continue;
            }
        }
        // Resolve member on `current_type` and take its return type
        match resolve_member_on_type_ex(
            idx,
            file_id,
            &current_type,
            seg,
            seg_arg_count,
            enclosing,
            mode,
            true,
            is_type_ref,
            is_type_ref,
            Some(at_byte),
        ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                let d = idx.decl(did);
                if d.kind.is_type() {
                    if seg == "copy" && d.modifiers.is_data {
                        // Synthesized `data class` `.copy(...)` returns the same parameterized type!
                        is_type_ref = false;
                        continue;
                    }
                    current_type = TypeExpr::parse(&d.fqn);
                    is_type_ref = !seg_is_call;
                } else if let Some(ref rt) = d.return_type {
                    let subbed = substitute_type_params_cached(
                        idx,
                        file_id,
                        enclosing,
                        Some(at_byte),
                        mode,
                        &current_type,
                        did,
                        rt,
                        &mut supertype_text_cache,
                    );
                    current_type = qualify_return_type(idx, did, subbed, mode);
                    is_type_ref = false;
                } else if let Some(InitExprHint::Chain { segments, .. }) = &d.init_hint {
                    // Receiver-preserving fluent setters (`fun header(...) = apply { ... }`):
                    // keep the exact receiver type (subclass & generic args) instead of inferring `T`.
                    if segments.len() == 1 && matches!(segments[0].as_str(), "apply" | "also") {
                        is_type_ref = false;
                    } else if segments.len() == 1
                        && matches!(segments[0].as_str(), "takeIf" | "takeUnless")
                    {
                        current_type.nullable = true;
                        is_type_ref = false;
                    } else if let Some(inferred) =
                        infer_decl_type_with_mode(idx, did, mode, depth + 1)
                    {
                        current_type = inferred;
                        is_type_ref = false;
                    } else {
                        return None;
                    }
                } else if let Some(inferred) = infer_decl_type_with_mode(idx, did, mode, depth + 1)
                {
                    current_type = inferred;
                    is_type_ref = false;
                } else if let Some(next) = infer_stdlib_step(&current_type, seg) {
                    current_type = next;
                    is_type_ref = false;
                } else {
                    return None;
                }
            }
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name,
                member_index,
            }) => {
                if let Some(mname) = member_name {
                    // Source-enum generated statics: `Enum.entries` is `List<Enum>`,
                    // `Enum.values()` is `Array<Enum>` (synthesized without bytecode).
                    if matches!(mname.as_str(), "entries" | "values") {
                        if let Some(owner) = fqn.strip_suffix(".Companion") {
                            if let Some(ResolvedTarget::WorkspaceDecl(edid)) =
                                resolve_type_target_with_mode(idx, file_id, owner, enclosing, mode)
                            {
                                if idx.decl(edid).kind == DeclKind::EnumClass {
                                    let efqn = idx.decl(edid).fqn.clone();
                                    current_type = if mname == "entries" {
                                        TypeExpr::parse(&format!("List<{efqn}>"))
                                    } else {
                                        TypeExpr::parse(&format!("Array<{efqn}>"))
                                    };
                                    is_type_ref = false;
                                    continue;
                                }
                            }
                        }
                    }
                    // Receiver-preserving Kotlin stdlib scope & nullability extensions
                    // (`apply`, `also`, `takeIf`, `takeUnless`, `orEmpty`) must preserve the exact
                    // receiver type & generic arguments rather than collapsing to `T` or `List`!
                    if matches!(mname.as_str(), "apply" | "also") {
                        is_type_ref = false;
                        continue;
                    }
                    if matches!(mname.as_str(), "takeIf" | "takeUnless") {
                        current_type.nullable = true;
                        is_type_ref = false;
                        continue;
                    }
                    if mname == "orEmpty"
                        && matches!(
                            current_type.simple_base(),
                            "String"
                                | "CharSequence"
                                | "List"
                                | "MutableList"
                                | "Set"
                                | "MutableSet"
                                | "Collection"
                                | "Map"
                                | "MutableMap"
                        )
                    {
                        current_type.nullable = false;
                        is_type_ref = false;
                        continue;
                    }
                    if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
                        if let Some(bmem) =
                            binary_member_for_inference(idx, &fqn, &mname, member_index)
                        {
                            let is_t_recv = bmem.receiver_type.as_deref() == Some("T");
                            let inherited = binary_member_inherited_mapping(
                                idx,
                                file_id,
                                enclosing,
                                mode,
                                &current_type,
                                bcls,
                                bmem,
                                &mut supertype_text_cache,
                            );
                            let subbed = substitute_binary_return_type_ex(
                                &current_type,
                                bcls,
                                bmem,
                                is_t_recv,
                                inherited.as_deref().unwrap_or(&[]),
                            );
                            // If a stdlib container step gives a sharper parameterized type than an
                            // erased `List`/`Any` binary signature, prefer `infer_stdlib_step`!
                            if matches!(
                                subbed.simple_base(),
                                "Any" | "Object" | "List" | "Set" | "Map"
                            ) && subbed.args.is_empty()
                            {
                                if let Some(next) = infer_stdlib_step(&current_type, seg) {
                                    current_type = next;
                                    is_type_ref = false;
                                    continue;
                                }
                            }
                            current_type = subbed;
                            is_type_ref = false;
                            continue;
                        }
                    }
                    if let Some(next) = infer_stdlib_step(&current_type, seg) {
                        current_type = next;
                        is_type_ref = false;
                        continue;
                    }
                    return None;
                } else {
                    current_type = TypeExpr::parse(&fqn);
                    is_type_ref = !seg_is_call;
                }
            }
            _ => {
                if let Some(next) = infer_stdlib_step(&current_type, seg) {
                    current_type = next;
                    is_type_ref = false;
                    continue;
                }
                return None;
            }
        }
    }

    Some((
        expand_typealias(idx, file_id, &current_type, enclosing, mode, 0),
        is_type_ref,
    ))
}

fn substitute_binary_return_type(
    recv: &TypeExpr,
    bcls: &knav_binary::BinaryClass,
    bmem: &knav_binary::BinaryMember,
) -> TypeExpr {
    substitute_binary_return_type_ex(recv, bcls, bmem, false, &[])
}

/// True when `seg` is invoked as a call (with parentheses) before `at_byte` in `file`.
/// The qualifier chain only marks constructor-like calls with a `()` suffix, so lowercase
/// calls (`mapper(...)`, `f()`) need this occurrence-based check.
fn segment_is_call_before(
    file: &knav_index::IndexedFile,
    seg: &str,
    at_byte: u32,
    inclusive: bool,
) -> bool {
    // Only the CLOSEST preceding occurrence of `seg` describes this chain segment: an
    // unrelated earlier `Token()` call must not make `Token.create()` look like a call on
    // a value (which would drop the type-qualifier/companion handling).
    file.summary
        .occurrences
        .iter()
        .filter(|o| {
            o.name == seg
                && if inclusive {
                    o.span.start_byte <= at_byte
                } else {
                    o.span.start_byte < at_byte
                }
                && o.span.end_byte <= at_byte
        })
        .max_by_key(|o| o.span.start_byte)
        .is_some_and(|o| {
            matches!(o.kind, OccKind::Call | OccKind::MemberCall) && o.arg_count.is_some()
        })
}

/// Argument count of the closest call occurrence of `seg` at or before `at_byte`, used to keep
/// chain inference arity-aware when a property and a function share a name (#495). The queried
/// segment's own occurrence starts exactly at `at_byte`, so the last segment searches inclusively.
fn segment_arg_count_before(
    file: &knav_index::IndexedFile,
    seg: &str,
    at_byte: u32,
    inclusive: bool,
) -> Option<u16> {
    file.summary
        .occurrences
        .iter()
        .filter(|o| {
            o.name == seg
                && if inclusive {
                    o.span.start_byte <= at_byte
                } else {
                    o.span.start_byte < at_byte
                }
                && o.span.end_byte <= at_byte
        })
        .max_by_key(|o| o.span.start_byte)
        .filter(|o| matches!(o.kind, OccKind::Call | OccKind::MemberCall))
        .and_then(|o| o.arg_count)
}

/// Return type of a function-typed value (`() -> Box`, `(A) -> B`, `FunctionN<..., R>`).
fn call_result_type(t: &TypeExpr) -> Option<TypeExpr> {
    if let Some(ret) = t.function_return_type() {
        return Some(ret);
    }
    let base = t.simple_base();
    let suffix = base.strip_prefix("Function")?;
    if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
        return t.args.last().map(|a| TypeExpr::parse(a));
    }
    None
}

/// Map a binary receiver's type arguments onto the type parameters that the resolved
/// member actually sees:
/// - member extensions (`fun <K, V> Map<K, V>.getValue(...)`) use the receiver type
///   declared in their own metadata (`Map<K, V>`);
/// - regular/inherited members use the type parameters of the class that declares them
///   (`Pair<A, B>.first`, `Map.Entry<K, V>.value`, `Function2<P1, P2, R>.invoke`).
///
/// A member's own type parameters shadow same-named class parameters, so they are never
/// bound from the receiver.
fn binary_receiver_type_mapping(
    recv: &TypeExpr,
    bcls: &knav_binary::BinaryClass,
    bmem: &knav_binary::BinaryMember,
    inherited: &[(String, String)],
) -> Vec<(String, String)> {
    let mut mapping: Vec<(String, String)> = Vec::new();
    let member_tps = bmem.type_params();
    let mut insert = |name: &str, value: &str| {
        if !name.is_empty()
            && !value.is_empty()
            && !mapping.iter().any(|(existing, _)| existing == name)
        {
            mapping.push((name.to_string(), value.to_string()));
        }
    };
    // The supertype path (#263/#404) resolved the declaring class's type parameters from
    // concrete arguments (`class MyAdapter : Adapter<MyVH>`, `class Box<T> : Iterable<Pair<T, Int>>`),
    // so it wins over the positional zip of the receiver's own arguments. Extension members
    // (`Iterable<T>.firstOrNull()`) see the type parameters of their declared receiver type.
    for (param, value) in inherited {
        if member_tps.iter().any(|t| t.as_ref() == param.as_str()) {
            continue;
        }
        insert(param, value);
    }
    if let Some(raw_recv) = bmem.receiver_type.as_deref() {
        let declared_recv = TypeExpr::parse(raw_recv);
        // `fun <A, B> A.to(that: B): Pair<A, B>`: the declared receiver is the function's own
        // type parameter, so the actual receiver type binds it directly.
        if declared_recv.args.is_empty()
            && (is_simple_type_param(&declared_recv.base)
                || member_tps.iter().any(|t| t.as_ref() == declared_recv.base))
        {
            insert(&declared_recv.base, &recv.format());
        }
        for (param, arg) in declared_recv.args.iter().zip(recv.args.iter()) {
            let param = TypeExpr::parse(strip_variance(param));
            if !param.args.is_empty() {
                continue;
            }
            let is_var = is_simple_type_param(&param.base)
                || member_tps.iter().any(|t| t.as_ref() == param.base);
            if is_var {
                insert(&param.base, arg);
            }
        }
    } else {
        for (param, arg) in bcls.type_params.iter().zip(recv.args.iter()) {
            if member_tps.iter().any(|t| t.as_ref() == param.as_str()) {
                continue;
            }
            insert(param, arg);
        }
    }
    mapping
}

fn substitute_binary_return_type_ex(
    recv: &TypeExpr,
    bcls: &knav_binary::BinaryClass,
    bmem: &knav_binary::BinaryMember,
    is_t_receiver: bool,
    inherited: &[(String, String)],
) -> TypeExpr {
    let member_name = bmem.name.as_ref();
    let parsed = TypeExpr::parse(&bmem.return_type);
    let sb = parsed.simple_base();
    if is_t_receiver && sb == "T" {
        let mut out = recv.clone();
        if parsed.nullable {
            out.nullable = true;
        }
        return out;
    }
    let mapping = binary_receiver_type_mapping(recv, bcls, bmem, inherited);
    // Substitute the whole return type, not only a bare type-variable base: `Pair<A, B>` must
    // become `Pair<KeyA, B>` once the receiver binds `A`.
    if mapping
        .iter()
        .any(|(param, _)| type_mentions_param(&bmem.return_type, param))
    {
        return parsed.substitute(&mapping);
    }
    // Legacy fallback for synthetic binaries without `@Metadata` type parameters: a
    // single type argument still binds a one-letter return type variable.
    if mapping.is_empty() && recv.args.len() == 1 {
        let is_single_type_param = sb.len() == 1 && sb.chars().all(|c| c.is_ascii_uppercase());
        if is_single_type_param
            || (member_name == "current"
                && recv.simple_base().contains("CompositionLocal")
                && matches!(sb, "Object" | "Any"))
        {
            let mut out = TypeExpr::parse(&recv.args[0]);
            if parsed.nullable {
                out.nullable = true;
            }
            return out;
        }
    }
    parsed
}

fn is_simple_type_param(name: &str) -> bool {
    name.len() == 1 && name.chars().all(|c| c.is_ascii_uppercase())
}

fn collect_simple_type_params(te: &TypeExpr, out: &mut Vec<String>) {
    if is_simple_type_param(&te.base) && !out.iter().any(|n| n == &te.base) {
        out.push(te.base.clone());
    }
    for a in &te.args {
        collect_simple_type_params(&TypeExpr::parse(a), out);
    }
}

fn type_mentions_param(raw: &str, name: &str) -> bool {
    let te = TypeExpr::parse(raw);
    if te.base == name {
        return true;
    }
    // Function types (`() -> T`, `suspend (T) -> R`) live in `base` as raw text, so scan it
    // token-by-token rather than substring-matching (`T` must not match inside `Thing`).
    let base_tokens_match = te
        .base
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .any(|tok| tok == name);
    if base_tokens_match {
        return true;
    }
    te.args.iter().any(|a| type_mentions_param(a, name))
}

/// Bind unbound type parameters of a generic call result from its argument expressions.
/// `staticCompositionLocalOf { BackgroundTheme() }` -> `ProvidableCompositionLocal<BackgroundTheme>`,
/// `pairOf(Thing(), Other())` -> `Pair<Thing, Other>`. Only simple positional calls are refined:
/// every argument must contribute exactly one occurrence after the callee, so `localOf(a + b)` or
/// nested multi-occurrence expressions are never guessed.
#[allow(clippy::too_many_arguments)]
fn refine_generic_call_result(
    idx: &WorkspaceIndex,
    file_id: FileId,
    callee: &str,
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    current: &TypeExpr,
    explicit: &[String],
) -> Option<TypeExpr> {
    let file = idx.file(file_id);
    // Innermost declaration containing `at_byte` gives the initializer's span boundary even when
    // the caller passes the *parent* of a top-level property (`enclosing == None`).
    let scope_idx = enclosing.or_else(|| {
        file.summary
            .decls
            .iter()
            .enumerate()
            .filter(|(_, d)| d.full_span.contains_byte(at_byte))
            .min_by_key(|(_, d)| d.full_span.len())
            .map(|(i, _)| i as u32)
    });
    let end_byte = scope_idx
        .and_then(|ei| file.summary.decls.get(ei as usize))
        .map(|d| d.full_span.end_byte)
        .unwrap_or(u32::MAX);
    let callee_occ = file
        .summary
        .occurrences
        .iter()
        .filter(|o| {
            o.name == callee
                && o.span.start_byte >= at_byte
                && o.span.start_byte < end_byte
                && matches!(o.kind, OccKind::Call | OccKind::MemberCall)
        })
        .min_by_key(|o| o.span.start_byte)?;
    refine_generic_call_result_for_occurrence(
        idx,
        file_id,
        callee_occ,
        end_byte,
        enclosing,
        mode,
        depth,
        current,
        explicit,
        true,
    )
}

/// [`refine_generic_call_result`] for an already-located call occurrence. Used both for the
/// root call of a chain (which may sit *before* the query byte, #485) and for the regular
/// at-or-after lookup. `allow_positional_fallback` is disabled for mid-chain calls: the
/// occurrence scan is bounded by the query byte and would otherwise pair later segments'
/// occurrences with this call's parameters.
#[allow(clippy::too_many_arguments)]
fn refine_generic_call_result_for_occurrence(
    idx: &WorkspaceIndex,
    file_id: FileId,
    callee_occ: &IdentOccurrence,
    end_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    current: &TypeExpr,
    explicit: &[String],
    allow_positional_fallback: bool,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    thread_local! {
        static IN_REFINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    struct RefineGuard;
    impl Drop for RefineGuard {
        fn drop(&mut self) {
            IN_REFINE.with(|c| c.set(false));
        }
    }
    if IN_REFINE.with(|c| c.replace(true)) {
        // Re-entrant refinement: resolving the callee/argument re-enters this same path. Bail out
        // instead of recursing forever (the outer refinement still returns a usable type).
        return None;
    }
    let _refine_guard = RefineGuard;
    let mut unbound = Vec::new();
    collect_simple_type_params(current, &mut unbound);
    // A bare constructor type (`Box(...)`) carries no arguments yet, so its class type
    // parameters are not visible in `current`; they are still bindable from the call args.
    if unbound.is_empty() && current.args.is_empty() {
        if let Some(ResolvedTarget::WorkspaceDecl(td)) =
            resolve_type_target_with_mode(idx, file_id, &current.base, enclosing, mode)
        {
            unbound.extend(idx.decl(td).type_params.iter().cloned());
        }
    }
    let file = idx.file(file_id);
    // Explicit call-site type arguments bind the callee's leading type parameters before any
    // argument-based refinement (#237): `viewModel<Vm>()` -> `Vm`, `listOf<Item>()` -> `List<Item>`.
    if !explicit.is_empty() {
        if let Some(target) = resolve_occurrence_with_mode(idx, file_id, callee_occ, mode) {
            let type_params: Vec<String> = match target {
                ResolvedTarget::WorkspaceDecl(did) => idx.decl(did).type_params.clone(),
                ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                    let cls = idx.binary.lookup_fqn(&fqn)?;
                    match member_name.as_deref() {
                        Some(mn) => cls
                            .members
                            .iter()
                            .filter(|m| &*m.name == mn)
                            .min_by_key(|m| binary_arity_penalty(m, callee_occ.arg_count))
                            .map(|m| m.type_params().iter().map(|t| t.to_string()).collect())
                            .unwrap_or_default(),
                        None => cls
                            .type_params
                            .iter()
                            .map(|t| t.to_string())
                            .collect(),
                    }
                }
                _ => Vec::new(),
            };
            let mapping: Vec<(String, String)> = type_params
                .into_iter()
                .zip(explicit.iter().cloned())
                .collect();
            if !mapping.is_empty() {
                let refined = current.substitute(&mapping);
                if refined != *current {
                    return Some(refined);
                }
                // A bare constructor type (`ZD<Int>()`) has no argument slots yet: the
                // explicit arguments bind the type's own parameters, so build the
                // parameterized type instead of dropping them (#442).
                if current.args.is_empty() {
                    if let Some(ResolvedTarget::WorkspaceDecl(td)) =
                        resolve_type_target_with_mode(idx, file_id, &current.base, enclosing, mode)
                    {
                        let d = idx.decl(td);
                        if d.kind.is_type() && d.type_params.len() == mapping.len() {
                            // Keep slots aligned: an unmapped trailing parameter stays
                            // as itself instead of shifting the mapped ones left.
                            let args = d
                                .type_params
                                .iter()
                                .map(|tp| {
                                    mapping
                                        .iter()
                                        .find(|(k, _)| k == tp)
                                        .map(|(_, v)| v.clone())
                                        .unwrap_or_else(|| tp.clone())
                                })
                                .collect();
                            return Some(TypeExpr {
                                args,
                                ..current.clone()
                            });
                        }
                    }
                }
            }
        }
    }
    // Without an unbound type parameter there is nothing left to refine from arguments.
    if unbound.is_empty() {
        return None;
    }
    let arg_count = callee_occ.arg_count? as usize;
    if arg_count == 0 {
        return None;
    }
    let (param_types, param_names): (Vec<String>, Vec<String>) =
        match resolve_occurrence_with_mode(idx, file_id, callee_occ, mode)? {
            ResolvedTarget::WorkspaceDecl(did) => {
                let d = idx.decl(did);
                if d.kind.is_type() && d.params.is_empty() {
                    // `Box(Settings())`: the call target is the class, but its callable
                    // parameters live on the primary/secondary Constructor members.
                    let ctor_candidates: Vec<DeclId> = idx
                        .members_of(did)
                        .iter()
                        .copied()
                        .filter(|&m| {
                            let md = idx.decl(m);
                            md.kind == DeclKind::Constructor && !md.params.is_empty()
                        })
                        .collect();
                    match pick_best_decl(
                        idx,
                        file_id,
                        &ctor_candidates,
                        Some(arg_count as u16),
                        &[],
                    ) {
                        Some(best) => {
                            let ctor = idx.decl(best);
                            (
                                ctor.params
                                    .iter()
                                    .map(|p| p.type_ref.clone().unwrap_or_default())
                                    .collect(),
                                ctor.params.iter().map(|p| p.name.clone()).collect(),
                            )
                        }
                        None => (Vec::new(), Vec::new()),
                    }
                } else {
                    (
                        d.params
                            .iter()
                            .map(|p| p.type_ref.clone().unwrap_or_default())
                            .collect(),
                        d.params.iter().map(|p| p.name.clone()).collect(),
                    )
                }
            }
            ResolvedTarget::BinarySymbol {
                fqn,
                member_name,
                ..
            } => {
                let cls = idx.binary.lookup_fqn(&fqn)?;
                match member_name.as_deref() {
                    Some(mn) => {
                        let m = cls
                            .members
                            .iter()
                            .filter(|m| &*m.name == mn)
                            .min_by_key(|m| binary_arity_penalty(m, Some(arg_count as u16)))?;
                        (
                            m.param_types().iter().map(|t| t.to_string()).collect(),
                            m.param_names().iter().map(|n| n.to_string()).collect(),
                        )
                    }
                    None => (
                        ctor_param_types(cls, arg_count)?,
                        ctor_param_names(cls, arg_count).unwrap_or_default(),
                    ),
                }
            }
            _ => return None,
        };
    let mut mapping: Vec<(String, String)> = Vec::new();
    // Argument hints are recorded once per written argument (named arguments keep their
    // name), so each hint pairs with its parameter even when an argument expression
    // contains nested calls (#353).
    let hints = file.summary.call_arg_hints(callee_occ.span);
    if hints.len() == arg_count {
        let mut used = vec![false; param_types.len()];
        let mut next_slot = 0usize;
        for hint in hints {
            let param_idx = match hint.name() {
                Some(name) => param_names.iter().position(|p| p == name),
                None => {
                    while next_slot < param_types.len() && used[next_slot] {
                        next_slot += 1;
                    }
                    let slot = (next_slot < param_types.len()).then_some(next_slot);
                    next_slot += 1;
                    slot
                }
            };
            let Some(pi) = param_idx else { continue };
            if let Some(u) = used.get_mut(pi) {
                *u = true;
            }
            let Some(pt) = param_types.get(pi).filter(|t| !t.is_empty()) else {
                continue;
            };
            let mentioned: Vec<&String> = unbound
                .iter()
                .filter(|tp| type_mentions_param(pt, tp))
                .collect();
            if mentioned.len() != 1 {
                continue;
            }
            let tp = mentioned[0];
            if mapping.iter().any(|(k, _)| k == tp) {
                continue;
            }
            let Some(arg_ty) = arg_hint_type(idx, file_id, hint.value(), enclosing, mode, depth + 1)
            else {
                continue;
            };
            if arg_ty.base == *tp && arg_ty.args.is_empty() {
                continue;
            }
            mapping.push((tp.clone(), arg_ty.format()));
        }
    }
    if mapping.is_empty() && allow_positional_fallback {
        // Fallback for calls without argument hints: only simple positional calls are
        // refined, where every argument contributes exactly one occurrence after the
        // callee, so `localOf(a + b)` or nested multi-occurrence expressions are never
        // guessed.
        if arg_count > 1
            && file.summary.occurrences.iter().any(|o| {
                o.kind == OccKind::NamedArg
                    && o.span.start_byte > callee_occ.span.end_byte
                    && o.span.start_byte < end_byte
            })
        {
            return None;
        }
        let after: Vec<&IdentOccurrence> = file
            .summary
            .occurrences
            .iter()
            .filter(|o| {
                o.span.start_byte > callee_occ.span.end_byte
                    && o.span.end_byte <= end_byte
                    && !matches!(
                        o.kind,
                        OccKind::NamedArg | OccKind::ImportRef | OccKind::DeclName
                    )
            })
            .collect();
        if after.len() != arg_count {
            return None;
        }
        for (i, arg_occ) in after.iter().enumerate() {
            let Some(pt) = param_types.get(i).filter(|t| !t.is_empty()) else {
                continue;
            };
            let mentioned: Vec<&String> = unbound
                .iter()
                .filter(|tp| type_mentions_param(pt, tp))
                .collect();
            if mentioned.len() != 1 {
                continue;
            }
            let tp = mentioned[0];
            if mapping.iter().any(|(k, _)| k == tp) {
                continue;
            }
            let Some(arg_ty) = occurrence_expr_type(idx, file_id, arg_occ, mode, depth + 1) else {
                continue;
            };
            if arg_ty.base == *tp && arg_ty.args.is_empty() {
                continue;
            }
            mapping.push((tp.clone(), arg_ty.format()));
        }
    }
    if mapping.is_empty() {
        None
    } else {
        let refined = current.substitute(&mapping);
        if refined == *current && current.args.is_empty() {
            if let Some(ResolvedTarget::WorkspaceDecl(td)) =
                resolve_type_target_with_mode(idx, file_id, &current.base, enclosing, mode)
            {
                let declared = &idx.decl(td).type_params;
                // Align with the declared parameter list; never compact the arguments.
                let args: Vec<String> = declared
                    .iter()
                    .map(|tp| {
                        mapping
                            .iter()
                            .find(|(k, _)| k == tp)
                            .map(|(_, v)| v.clone())
                            .unwrap_or_else(|| tp.clone())
                    })
                    .collect();
                if !args.is_empty() {
                    return Some(TypeExpr {
                        args,
                        ..current.clone()
                    });
                }
            }
        }
        Some(refined)
    }
}

/// Resolve one recorded argument hint to a type expression. Positional literals and
/// constructor calls arrive as [`ArgTypeHint::Type`]; navigation chains go through the
/// normal chain inference.
fn arg_hint_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    hint: &ArgTypeHint,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    match hint {
        ArgTypeHint::Type(name) => Some(TypeExpr::parse(name)),
        ArgTypeHint::Chain { segments, at_byte } => infer_chain_type_with_mode(
            idx, file_id, segments, *at_byte, enclosing, mode, depth,
        ),
        // A lambda argument's inferred return type binds the callee's type parameter
        // (`fun <T> build(block: () -> T): Box<T>` called as `build { Item() }`) (#485).
        ArgTypeHint::Lambda { return_hint, .. } => return_hint.as_deref().and_then(|hint| {
            arg_hint_type(idx, file_id, hint, enclosing, mode, depth)
        }),
        _ => None,
    }
}

fn occurrence_expr_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    match resolve_occurrence_with_mode(idx, file_id, occ, mode)? {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            if d.kind.is_type() {
                Some(TypeExpr::parse(&d.fqn))
            } else {
                infer_decl_type_with_mode(idx, did, mode, depth + 1)
            }
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => {
            let cls = idx.binary.lookup_fqn(&fqn)?;
            match member_name.as_deref() {
                Some(mn) => Some(TypeExpr::parse(
                    &binary_member_for_target(idx, &fqn, Some(mn), member_index)?.return_type,
                )),
                None => Some(TypeExpr::parse(&cls.fqn)),
            }
        }
        _ => None,
    }
}

/// Package prefixes whose container/reactive members [`infer_stdlib_step`] models.
///
/// `kotlinx.coroutines.flow.` is covered by `kotlinx.coroutines.` but is listed explicitly so
/// the Flow/StateFlow/SharedFlow family is documented where it is handled.
const STDLIB_REACTIVE_PACKAGES: &[&str] = &[
    "kotlin.",
    "kotlinx.coroutines.",
    "kotlinx.coroutines.flow.",
    "androidx.compose.runtime.",
    "androidx.lifecycle.",
];

fn is_stdlib_reactive_fqn(fqn: &str) -> bool {
    STDLIB_REACTIVE_PACKAGES
        .iter()
        .any(|prefix| fqn.starts_with(prefix))
}

/// Whether the stdlib/reactive shortcut may run for `ty` before member lookup (#501).
///
/// The shortcut is keyed on a bare simple name, so a workspace `State<T>`, `Result<T>` or
/// `Flow<T>` would otherwise be treated as the stdlib container and its own members skipped.
/// The O(1) `name_to_decls` probe keeps the common case (no workspace type shares the name)
/// free; only when a same-named declaration exists do we pay for a resolution.
///
/// The resolved workspace type only shadows the shortcut when it actually provides `member`
/// (directly or inherited): then member lookup below is authoritative and yields the declared
/// type (`State<T>(val value: String).value` is `String`, not `T`). When it has no such member,
/// the shortcut still wins on purpose - `Flow<T>.map { }` must keep the element type instead of
/// binding the unbound lambda result parameter `R` from a workspace `fun Flow<T>.map(...)`.
/// Binary types are always allowed so `java.util.List` still gets the shortcut even though it
/// is not under one of the listed packages.
fn stdlib_shortcut_applies(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    ty: &TypeExpr,
    member: &str,
) -> bool {
    let simple = ty.simple_base();
    if !is_stdlib_container_type(simple) {
        return false;
    }
    if !idx.name_to_decls.contains_key(simple) {
        return true;
    }
    // A qualified type already names its package: resolve the full base so an unrelated
    // workspace `List` cannot disable the shortcut for `java.util.List`.
    let type_name = if ty.base.contains('.') { &ty.base } else { simple };
    match resolve_type_target_with_mode(idx, file_id, type_name, enclosing, mode) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => {
            if is_stdlib_reactive_fqn(&idx.decl(did).fqn) {
                return true;
            }
            lookup_member_in_workspace_type_ex(
                idx,
                file_id,
                enclosing,
                did,
                member,
                None,
                &[],
                Some(ty),
                mode,
                false,
                false,
            )
            .is_none()
        }
        // A generic type parameter shadows the stdlib name inside its scope.
        Some(ResolvedTarget::TypeParam { .. }) => false,
        _ => true,
    }
}

fn is_stdlib_container_type(simple: &str) -> bool {
    matches!(
        simple,
        "List"
            | "MutableList"
            | "Set"
            | "MutableSet"
            | "Collection"
            | "Iterable"
            | "Sequence"
            | "Array"
            | "Map"
            | "MutableMap"
            | "Flow"
            | "StateFlow"
            | "MutableStateFlow"
            | "SharedFlow"
            | "MutableSharedFlow"
            | "State"
            | "MutableState"
            | "LiveData"
            | "MutableLiveData"
            | "Result"
            | "Lazy"
            | "Optional"
            | "Channel"
            | "ReceiveChannel"
            | "Deferred"
            | "PagingData"
    )
}

fn is_bare_type_param_type(ty: &str) -> bool {
    let t = ty.trim().trim_end_matches('?');
    let bytes = t.as_bytes();
    if !bytes.first().map_or(false, |b| b.is_ascii_uppercase()) {
        return false;
    }
    t.len() == 1 || t[1..].bytes().all(|b| b.is_ascii_digit())
}

/// True when the occurrence is immediately followed by a call parenthesis in source.
fn occ_followed_by_call_paren(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
) -> bool {
    let Some(src) = idx.file_text(file_id) else {
        return false;
    };
    let (start, end) = (occ.span.start_byte as usize, occ.span.end_byte as usize);
    // Spans come from the in-memory buffer; only trust the text when the occurrence still sits
    // exactly at its recorded span (an unsaved edit may shift every offset, #138).
    if end > src.len()
        || start > end
        || !src.is_char_boundary(start)
        || !src.is_char_boundary(end)
        || &src[start..end] != occ.name.as_str()
    {
        return false;
    }
    src[end..].trim_start().starts_with('(')
}

fn literal_receiver_type_from_prefix(prefix: &str) -> Option<TypeExpr> {
    let before_dot = prefix.strip_suffix('.')?.trim_end();
    if before_dot.is_empty() {
        return None;
    }
    let token_start = before_dot
        .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | ',' | '=' | '+' | '-' | '*' | '/'))
        .map(|i| i + 1)
        .unwrap_or(0);
    let token = &before_dot[token_start..];
    let ty = if token.starts_with('"') || token.starts_with("\"\"\"") {
        "String"
    } else if token.starts_with('\'') {
        "Char"
    } else if token == "true" || token == "false" {
        "Boolean"
    } else if token.ends_with('L') && token[..token.len() - 1].chars().all(|c| c.is_ascii_digit()) {
        "Long"
    } else if token.ends_with('f') || token.ends_with('F') {
        "Float"
    } else if token.ends_with('d') || token.ends_with('D') || token.contains('.') {
        "Double"
    } else if token.chars().all(|c| c.is_ascii_digit()) && !token.is_empty() {
        "Int"
    } else {
        return None;
    };
    Some(TypeExpr::parse(ty))
}

/// Infer the Kotlin type of a literal receiver written immediately before `.name`
/// (`"x".name`, `1.name`, `true.name`, `'c'.name`, `1.5f.name`) from the live buffer text.
fn infer_literal_receiver_from_source(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
) -> Option<TypeExpr> {
    let src = idx.file_text(file_id)?;
    let (start, end) = (occ.span.start_byte as usize, occ.span.end_byte as usize);
    // Only infer from text that still matches the indexed occurrence; a shifted offset after an
    // unsaved edit must fall back instead of reading the wrong receiver token (#138).
    if end > src.len()
        || start > end
        || !src.is_char_boundary(start)
        || !src.is_char_boundary(end)
        || &src[start..end] != occ.name.as_str()
    {
        return None;
    }
    literal_receiver_type_from_prefix(src[..start].trim_end())
}

fn infer_root_segment_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    seg: &str,
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<(TypeExpr, bool)> {
    let mut supertype_text_cache = SupertypeTextCache::default();
    if depth > 16 {
        return None;
    }
    let file = idx.file(file_id);

    if seg == "this" {
        // `this` is the innermost lambda receiver, else the enclosing extension receiver,
        // else the enclosing type declaration (anonymous objects included).
        if let Some(recv) =
            enclosing_lambda_receiver_types(idx, file_id, enclosing, Some(at_byte), mode)
                .into_iter()
                .next()
        {
            return Some((recv, false));
        }
        if let Some(ext_recv) = enclosing_extension_receiver(idx, file_id, enclosing) {
            return Some((TypeExpr::parse(&ext_recv), false));
        }
        let enc = enclosing_type_decl(idx, file_id, enclosing)?;
        return Some((TypeExpr::parse(&idx.decl(enc).fqn), false));
    }
    if let Some(label) = seg.strip_prefix("this@") {
        if let Some(ext_recv) = enclosing_labeled_extension_receiver(idx, file_id, enclosing, label)
        {
            return Some((TypeExpr::parse(&ext_recv), false));
        }
        if let Some(enc) = enclosing_labeled_type_decl(idx, file_id, enclosing, label) {
            return Some((TypeExpr::parse(&idx.decl(enc).fqn), false));
        }
        // `this@parZip` inside `parZip { ... }`: the label is the lambda's implicit label
        // (its callee name), so resolve to that lambda's receiver type (#312).
        if let Some(recv) =
            enclosing_labeled_lambda_receiver_types(idx, file_id, enclosing, at_byte, mode, label)
                .into_iter()
                .next()
        {
            return Some((recv, false));
        }
        return None;
    }
    if seg == "super" {
        let enc = enclosing_type_decl(idx, file_id, enclosing)?;
        let enc_d = idx.decl(enc);
        if enc_d.kind == DeclKind::EnumEntry {
            if let Some(pidx) = enc_d.parent_idx {
                return Some((
                    TypeExpr::parse(
                        &idx.decl(DeclId {
                            file: enc.file,
                            idx: pidx,
                        })
                        .fqn,
                    ),
                    false,
                ));
            }
        }
        // Skip interface supertypes: `super` never names an interface (#459).
        let mut fallback = None;
        for sup in &enc_d.supertypes {
            let ty = TypeExpr::parse(sup);
            if fallback.is_none() {
                fallback = Some(ty.clone());
            }
            match resolve_type_target_with_mode(idx, file_id, &ty.base, enc_d.parent_idx, mode) {
                Some(t) if is_interface_target(idx, &t) => continue,
                Some(_) => return Some((ty, false)),
                None => return Some((ty, false)),
            }
        }
        return fallback.map(|ty| (ty, false));
    }
    if let Some(inner) = seg.strip_prefix("super<").and_then(|s| s.strip_suffix('>')) {
        return Some((TypeExpr::parse(inner), false));
    }

    // Synthetic literal receiver segment from `scan_qualifier_chain_backward` (`"x".`, `'c'.`).
    if let Some(lit_ty) = seg.strip_prefix("(lit:").and_then(|s| s.strip_suffix(')')) {
        return Some((TypeExpr::parse(lit_ty), false));
    }

    // 0 & 1. Local variable / parameter / smart-cast narrowing (respecting inner shadowing & ctor-param scope!)
    let local_in_scope = find_local_in_scope_for(file, seg, at_byte, enclosing);
    if let Some(sc) = find_smart_cast_any(&file.summary.smart_casts, seg, at_byte) {
        let shadowed = local_in_scope.map_or(false, |(_, lb)| {
            lb.decl_span.start_byte >= sc.scope_span.start_byte
        });
        if !shadowed {
            if sc.cast_type == NON_NULL_SMART_CAST {
                // Null-check narrowing (`x != null`, `x?.let`): keep the declaration's type
                // but drop `?`. Without a local declaration we fall through to the ordinary
                // member lookup below, which already ignores nullability.
                if let Some((_, lb)) = local_in_scope {
                    if let Some(mut ty) = infer_local_binding_type_with_mode(
                        idx,
                        file_id,
                        lb,
                        enclosing,
                        mode,
                        depth + 1,
                    ) {
                        ty.nullable = false;
                        return Some((ty, false));
                    }
                }
            } else {
                return Some((TypeExpr::parse(&sc.cast_type), false));
            }
        }
    }
    if let Some((_, lb)) = local_in_scope {
        return infer_local_binding_type_with_mode(idx, file_id, lb, enclosing, mode, depth + 1)
            .map(|t| (t, false));
    }
    // 2a. Member of enclosing extension receiver (`fun Target.ext() { prop.fire() }`) takes
    // precedence over enclosing host class members (`Host.prop`), matching Kotlin scoping!
    if let Some(ext_recv) = enclosing_extension_receiver(idx, file_id, enclosing) {
        let ext_ty = TypeExpr::parse(&ext_recv);
        match resolve_member_on_type_with_mode(
            idx, file_id, &ext_ty, seg, None, enclosing, mode, true, false,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(mem)) => {
                if let Some(ty) = infer_decl_type_with_mode(idx, mem, mode, depth + 1) {
                    return Some((ty, idx.decl(mem).kind.is_type()));
                }
            }
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name: Some(mname),
                member_index,
            }) => {
                if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
                    if let Some(bmem) =
                        binary_member_for_inference(idx, &fqn, &mname, member_index)
                    {
                        return Some((substitute_binary_return_type(&ext_ty, bcls, bmem), false));
                    }
                }
            }
            _ => {}
        }
    }

    // 2a-bis. Member of an implicit lambda / context receiver scope (`with(x) { member }`,
    // `build { member() }`, `flow { emit(...) }`, `BoxWithConstraints { maxWidth }`).
    for recv_ty in enclosing_implicit_receiver_types(idx, file_id, enclosing, Some(at_byte), mode) {
        match resolve_member_on_type_with_mode(
            idx, file_id, &recv_ty, seg, None, enclosing, mode, true, false,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(mem)) => {
                if let Some(ty) = infer_decl_type_with_mode(idx, mem, mode, depth + 1) {
                    return Some((ty, idx.decl(mem).kind.is_type()));
                }
            }
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name: Some(mname),
                member_index,
            }) => {
                if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
                    if let Some(bmem) =
                        binary_member_for_target(idx, &fqn, Some(&mname), member_index)
                    {
                        return Some((substitute_binary_return_type(&recv_ty, bcls, bmem), false));
                    }
                }
            }
            _ => {}
        }
    }

    // 2b. Member of enclosing class / inner outer classes / companion / supertypes
    let inst_chain = enclosing_instance_type_chain(idx, file_id, enclosing);
    for &enc_type in &inst_chain {
        if let Some(mem) = lookup_member_in_workspace_type(
            idx, file_id, enclosing, enc_type, seg, None, &[], mode, true,
        ) {
            if let Some(ty) = infer_decl_type_with_mode(idx, mem, mode, depth + 1) {
                return Some((ty, idx.decl(mem).kind.is_type()));
            }
        }
    }
    // 2b-bis. Inherited binary members through workspace supertypes (`MainActivity : ComponentActivity`)
    for &enc_type in &inst_chain {
        for bfqn in collect_binary_supertypes(idx, enc_type, mode) {
            if let Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name: Some(mname),
                member_index,
            }) = lookup_member_in_binary_type(
                idx,
                Some(file_id),
                enclosing,
                mode,
                None,
                &bfqn,
                seg,
                true,
                true,
                false,
                None,
                &[],
            )
            {
                if let Some(bcls) = idx.binary.lookup_fqn(&fqn) {
                    if let Some(bmem) =
                        binary_member_for_target(idx, &fqn, Some(&mname), member_index)
                    {
                        let recv_ty = TypeExpr::parse(&idx.decl(enc_type).fqn);
                        let inherited = binary_member_inherited_mapping(
                            idx,
                            file_id,
                            enclosing,
                            mode,
                            &recv_ty,
                            bcls,
                            bmem,
                            &mut supertype_text_cache,
                        );
                        return Some((
                            substitute_binary_return_type_ex(
                                &recv_ty,
                                bcls,
                                bmem,
                                false,
                                inherited.as_deref().unwrap_or(&[]),
                            ),
                            false,
                        ));
                    }
                }
            }
        }
    }
    for outer_type in enclosing_type_chain(idx, file_id, enclosing) {
        if inst_chain.contains(&outer_type) {
            continue;
        }
        if let Some(mem) = lookup_static_or_nested_member_in_workspace_type(
            idx, file_id, enclosing, outer_type, seg, None,
        ) {
            if let Some(ty) = infer_decl_type_with_mode(idx, mem, mode, depth + 1) {
                return Some((ty, idx.decl(mem).kind.is_type()));
            }
        }
    }

    // 2c. Unqualified receiver-preserving stdlib scope functions (`= apply { }`, `= also { }`,
    //     `= takeIf { }`, `= takeUnless { }`) operate on the implicit dispatch receiver. Checked
    //     AFTER real members so a member named `apply` is never shadowed by stdlib semantics.
    if matches!(seg, "apply" | "also" | "takeIf" | "takeUnless") {
        let recv = if let Some(ext_recv) = enclosing_extension_receiver(idx, file_id, enclosing) {
            Some(TypeExpr::parse(&ext_recv))
        } else {
            enclosing_type_decl(idx, file_id, enclosing)
                .map(|enc| TypeExpr::parse(&idx.decl(enc).fqn))
        };
        if let Some(mut ty) = recv {
            if matches!(seg, "takeIf" | "takeUnless") {
                ty.nullable = true;
            }
            return Some((ty, false));
        }
    }

    // 3. Imported or same-package type / object / binary facade member (e.g. `LocalContext`, `Color`)
    if let Some(target) = resolve_type_target_with_mode(idx, file_id, seg, enclosing, mode) {
        match target {
            ResolvedTarget::WorkspaceDecl(did) => {
                let d = idx.decl(did);
                if d.kind.is_type() {
                    return Some((TypeExpr::parse(&d.fqn), true));
                }
                if let Some(ty) = infer_decl_type_with_mode(idx, did, mode, depth + 1) {
                    return Some((ty, false));
                }
            }
            ResolvedTarget::BinarySymbol {
                fqn,
                member_name: None,

                ..} => {
                return Some((TypeExpr::parse(&fqn), true));
            }
            ResolvedTarget::BinarySymbol {
                fqn,
                member_name: Some(mname),
                member_index,
            } => {
                if let Some(bmem) = binary_member_for_inference(idx, &fqn, &mname, member_index)
                {
                    return Some((TypeExpr::parse(&bmem.return_type), false));
                }
            }
            _ => {}
        }
    }

    // 4. Scoped top-level function/property (explicit import, same-package, wildcard import — workspace + binary!)
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            continue;
        }
        let local_name = imp.alias.as_deref().or_else(|| imp.path.rsplit('.').next());
        if local_name == Some(seg) {
            match resolve_fqn_target(idx, file_id, enclosing, &imp.path, None, &[], false) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    if let Some(ty) = infer_decl_type_with_mode(idx, did, mode, depth + 1) {
                        return Some((ty, idx.decl(did).kind.is_type()));
                    }
                }
                Some(ResolvedTarget::BinarySymbol {
                    fqn,
                    member_name: Some(mname),
                    member_index,
                }) => {
                    if let Some(bmem) =
                        binary_member_for_inference(idx, &fqn, &mname, member_index)
                    {
                        return Some((TypeExpr::parse(&bmem.return_type), false));
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(decls) = idx
        .pkg_to_decls
        .get(&(file.summary.package.clone(), seg.to_string()))
    {
        let visible: Vec<DeclId> = decls
            .iter()
            .copied()
            .filter(|&d| is_decl_visible_from(idx, file_id, enclosing, d))
            .collect();
        if let Some(best) = pick_best_decl(idx, file.id, &visible, None, &[]) {
            if let Some(ty) = infer_decl_type_with_mode(idx, best, mode, depth + 1) {
                return Some((ty, idx.decl(best).kind.is_type()));
            }
        }
    }
    if let Some((_, bmem)) = idx
        .binary
        .lookup_facade_member(&file.summary.package, seg)
        .first()
    {
        return Some((TypeExpr::parse(&bmem.return_type), false));
    }
    for imp in &file.summary.imports {
        if !imp.is_wildcard {
            continue;
        }
        if let Some(decls) = idx.pkg_to_decls.get(&(imp.path.clone(), seg.to_string())) {
            let visible: Vec<DeclId> = decls
                .iter()
                .copied()
                .filter(|&d| is_decl_visible_from(idx, file_id, enclosing, d))
                .collect();
            if let Some(best) = pick_best_decl(idx, file.id, &visible, None, &[]) {
                if let Some(ty) = infer_decl_type_with_mode(idx, best, mode, depth + 1) {
                    return Some((ty, idx.decl(best).kind.is_type()));
                }
            }
        }
        let facade_hits = idx.binary.lookup_facade_member(&imp.path, seg);
        if let Some((_, bmem)) = facade_hits
            .iter()
            .find(|(_, m)| !m.is_method())
            .or_else(|| facade_hits.first())
        {
            return Some((TypeExpr::parse(&bmem.return_type), false));
        }
    }

    // 4b. Default-imported Kotlin stdlib top-level function (`listOf`, `maxOf`, `emptyList`, ...):
    //     `val xs = listOf(1)` must infer `List<T>` even without an explicit import (#46).
    let mut default_hits: Vec<(&knav_binary::BinaryClass, &knav_binary::BinaryMember)> = Vec::new();
    for &pkg in crate::imports::default_import_packages(file.summary.language) {
        default_hits.extend(idx.binary.lookup_facade_member(pkg, seg));
    }
    if !default_hits.is_empty() {
        // No argument types are available here, so prefer an unqualified top-level overload
        // (no receiver), then a concrete `Int` return, then any concrete return type.
        let best = default_hits
            .iter()
            .find(|(_, m)| m.receiver_type.is_none() && &*m.return_type == "kotlin.Int")
            .or_else(|| {
                default_hits.iter().find(|(_, m)| {
                    m.receiver_type.is_none() && !is_bare_type_param_type(&m.return_type)
                })
            })
            .or_else(|| default_hits.iter().find(|(_, m)| m.receiver_type.is_none()))
            .or_else(|| default_hits.iter().find(|(_, m)| &*m.return_type == "kotlin.Int"))
            .or_else(|| {
                default_hits
                    .iter()
                    .find(|(_, m)| !is_bare_type_param_type(&m.return_type))
            })
            .or_else(|| default_hits.first());
        if let Some((_, bmem)) = best {
            return Some((TypeExpr::parse(&bmem.return_type), false));
        }
    }

    // 5. Lenient-only global workspace fallback (NEVER used in Strict mode!)
    if mode == ResolveMode::Lenient {
        if let Some(did) =
            resolve_unqualified_workspace_decl(idx, file_id, seg, enclosing, None, false)
        {
            if let Some(ty) = infer_decl_type_with_mode(idx, did, mode, depth + 1) {
                return Some((ty, idx.decl(did).kind.is_type()));
            }
        }
    }

    None
}

/// Infer the type of a workspace declaration, including unannotated member/top-level properties
/// via their `init_hint` (e.g. `val isSyncing = syncManager.isSyncing.stateIn(...)`).
pub fn infer_decl_type(idx: &WorkspaceIndex, did: DeclId, depth: u8) -> Option<TypeExpr> {
    infer_decl_type_with_mode(idx, did, ResolveMode::Lenient, depth)
}

fn infer_decl_type_with_mode(
    idx: &WorkspaceIndex,
    did: DeclId,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    memoized_decl_type(did, mode, depth, || {
        infer_decl_type_compute(idx, did, mode, depth)
    })
}

fn infer_decl_type_compute(
    idx: &WorkspaceIndex,
    did: DeclId,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    let d = idx.decl(did);
    if let Some(ref rt) = d.return_type {
        if anonymous_object_marker_byte(rt).is_some() {
            if let Some(anon) = anonymous_object_marker_decl(idx, did.file, rt) {
                return Some(TypeExpr::parse(&idx.decl(anon).fqn));
            }
        }
        return Some(qualify_type_expr(
            idx,
            did.file,
            d.parent_idx,
            mode,
            &TypeExpr::parse(rt),
        ));
    }
    if let Some(ref hint) = d.init_hint {
        // For expression-bodied functions (`fun Target.getH() = this.helper`), evaluate inside the
        // function's own scope so `this` sees `receiver_type` and parameters are in scope. Anchor
        // at the declaration name, never at the last byte of the body: that byte can sit inside a
        // trailing lambda whose parameters shadow the initializer chain's roots (#485).
        let (eval_byte, eval_enc) = if d.kind == DeclKind::Function {
            (d.name_span.end_byte, Some(did.idx))
        } else {
            (d.name_span.start_byte, d.parent_idx)
        };
        return infer_init_hint_type(idx, did.file, hint, eval_byte, eval_enc, mode, depth + 1);
    }
    if d.kind.is_type() {
        return Some(TypeExpr::parse(&d.fqn));
    }
    None
}

/// Non-null narrowing marker stored in [`SmartCast::cast_type`] by the syntax extractor for
/// null checks (`if (x != null)`, `if (x == null) return`, `x?.let { ... }`). The narrowed
/// variable keeps its declared type but loses nullability.
pub const NON_NULL_SMART_CAST: &str = knav_syntax::kotlin::NON_NULL_SMART_CAST;

pub fn find_smart_cast<'a>(
    smart_casts: &'a [SmartCast],
    name: &str,
    at_byte: u32,
) -> Option<&'a SmartCast> {
    // Callers that turn a cast into a concrete type (completion) cannot interpret the
    // non-null marker, which carries no type of its own.
    find_smart_cast_any(smart_casts, name, at_byte).filter(|sc| sc.cast_type != NON_NULL_SMART_CAST)
}

/// Like [`find_smart_cast`], but also returns non-null narrowing casts.
fn find_smart_cast_any<'a>(
    smart_casts: &'a [SmartCast],
    name: &str,
    at_byte: u32,
) -> Option<&'a SmartCast> {
    let mut best: Option<&'a SmartCast> = None;
    for sc in smart_casts {
        if sc.var_name == name && sc.scope_span.contains_byte(at_byte) {
            // Prefer the innermost scope; on equal scopes prefer the later cast, so
            // `x is Animal && x is Flyer` narrows to `Flyer` (#404).
            if best.map_or(true, |prev| sc.scope_span.len() <= prev.scope_span.len()) {
                best = Some(sc);
            }
        }
    }
    best
}

/// The symbol a smart cast's condition referred to: the nearest same-named occurrence before
/// the narrowed scope (the condition/subject always precedes the branch body).
fn smart_cast_condition_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    file: &knav_index::IndexedFile,
    sc: &SmartCast,
    name: &str,
) -> Option<ResolvedTarget> {
    let cond = file
        .summary
        .occurrences
        .iter()
        .filter(|o| o.name == name && o.span.end_byte <= sc.scope_span.start_byte)
        .max_by_key(|o| o.span.start_byte)?;
    resolve_occurrence(idx, file_id, cond)
}

/// Returns the active smart cast for an occurrence ONLY when it is an unqualified simple reference
/// to the actually smart-casted local variable or property (never member accesses `holder.state`,
/// declarations, or inner shadowing bindings declared inside the smart-cast branch).
pub fn active_smart_cast<'a>(
    idx: &'a WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    target: &ResolvedTarget,
) -> Option<&'a SmartCast> {
    if !occ.qualifier_chain.is_empty() || occ.kind != OccKind::SimpleRef {
        return None;
    }
    let file = idx.get_file(file_id)?;
    let sc = find_smart_cast_any(&file.summary.smart_casts, &occ.name, occ.span.start_byte)?;
    match target {
        ResolvedTarget::LocalVar {
            file: lf,
            binding_idx,
            ..
        } => {
            if *lf != file_id {
                return None;
            }
            let lb = file.summary.locals.get(*binding_idx)?;
            if lb.decl_span.start_byte < sc.scope_span.start_byte {
                Some(sc)
            } else {
                None
            }
        }
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(*did);
            if !matches!(d.kind, DeclKind::Property | DeclKind::Field) {
                return None;
            }
            // The declaration must precede the narrowed scope: a same-named property declared
            // inside the branch (e.g. in a local class) is not the condition's subject.
            if d.name_span.start_byte >= sc.scope_span.start_byte {
                return None;
            }
            // Kotlin never smart casts a mutable property or one with a custom getter.
            if d.modifiers.is_mutable || d.modifiers.has_custom_getter {
                return None;
            }
            // The condition must have referred to this exact symbol, not a shadowing one.
            let cond = smart_cast_condition_target(idx, file_id, file, sc, &occ.name)?;
            (cond.identity() == target.identity()).then_some(sc)
        }
        _ => None,
    }
}

/// The type a null-check smart cast narrows `target` to: its declared/inferred type with
/// nullability removed. Used for `textDocument/typeDefinition` and hover on `x` inside
/// `if (x != null)` / `x?.let { ... }`.
fn non_null_smart_cast_type(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    occ: &IdentOccurrence,
) -> Option<TypeExpr> {
    let mut ty = match target {
        ResolvedTarget::LocalVar {
            file: lf,
            binding_idx,
            ..
        } => {
            let lb = &idx.file(*lf).summary.locals[*binding_idx];
            infer_local_binding_type(idx, *lf, lb, occ.enclosing_decl, 0)?
        }
        ResolvedTarget::WorkspaceDecl(did) => infer_decl_type(idx, *did, 0)?,
        _ => return None,
    };
    ty.nullable = false;
    Some(ty)
}

/// For an `expect class Foo` (or any declaration resolved to the expect side), find the
/// matching `actual typealias Foo = ...` in the same FQN bucket. KMP allows the actual side to be
/// a typealias, and static/companion members must be looked up on the alias RHS.
fn actual_typealias_for(
    idx: &WorkspaceIndex,
    from_file: FileId,
    decl: DeclId,
) -> Option<DeclId> {
    let d = idx.decl(decl);
    let cands = idx.fqn_to_decls.get(&d.fqn)?;
    let filtered: Vec<DeclId> = cands
        .iter()
        .copied()
        .filter(|&c| {
            c != decl
                && idx.decl(c).kind == DeclKind::TypeAlias
                && idx.decl(c).modifiers.is_actual
                && is_decl_visible_from(idx, from_file, None, c)
        })
        .collect();
    pick_best_decl(idx, from_file, &filtered, None, &[])
}

pub(crate) fn expand_typealias(
    idx: &WorkspaceIndex,
    file_id: FileId,
    ty: &TypeExpr,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> TypeExpr {
    let mut visited_aliases: Vec<DeclId> = Vec::new();
    let mut visited_binary: Vec<(String, String)> = Vec::new();
    expand_typealias_guarded(
        idx,
        file_id,
        ty,
        enclosing,
        mode,
        depth,
        &mut visited_aliases,
        &mut visited_binary,
    )
}

/// Expand a typealias chain until a non-alias type is reached. `visited_*` break alias cycles
/// (`typealias A = B; typealias B = A`) so an acyclic chain of any length expands fully; `depth`
/// is only a last-resort guard against pathological input.
fn expand_typealias_guarded(
    idx: &WorkspaceIndex,
    file_id: FileId,
    ty: &TypeExpr,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    visited_aliases: &mut Vec<DeclId>,
    visited_binary: &mut Vec<(String, String)>,
) -> TypeExpr {
    if depth == u8::MAX {
        return ty.clone();
    }
    if let Some(ResolvedTarget::WorkspaceDecl(did)) =
        resolve_type_target_with_mode(idx, file_id, &ty.base, enclosing, mode)
    {
        let d = idx.decl(did);
        let alias_did = if d.kind == DeclKind::TypeAlias {
            Some(did)
        } else {
            actual_typealias_for(idx, file_id, did)
        };
        if let Some(alias_did) = alias_did {
            if visited_aliases.contains(&alias_did) {
                return ty.clone();
            }
            let ad = idx.decl(alias_did);
            if let Some(ref rhs) = ad.return_type {
                let mapping: Vec<(String, String)> = ad
                    .type_params
                    .iter()
                    .zip(ty.args.iter())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                let mut expanded = TypeExpr::parse(rhs).substitute(&mapping);
                if ty.nullable {
                    expanded.nullable = true;
                }
                visited_aliases.push(alias_did);
                return expand_typealias_guarded(
                    idx,
                    alias_did.file,
                    &expanded,
                    ad.parent_idx,
                    mode,
                    depth + 1,
                    visited_aliases,
                    visited_binary,
                );
            }
        }
    }
    // Binary Kotlin `@Metadata` typealiases (`typealias RowContent = RowScope.() -> Unit`):
    // expand with generic substitution, mirroring the workspace branch above.
    if let Some(ta) = binary_typealias_for(idx, file_id, ty, mode) {
        let key = (ta.name.clone(), ta.target.clone());
        if visited_binary.contains(&key) {
            return ty.clone();
        }
        let mapping: Vec<(String, String)> = ta
            .type_params
            .iter()
            .zip(ty.args.iter())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut expanded = TypeExpr::parse(&ta.target).substitute(&mapping);
        if ty.nullable {
            expanded.nullable = true;
        }
        visited_binary.push(key);
        return expand_typealias_guarded(
            idx,
            file_id,
            &expanded,
            enclosing,
            mode,
            depth + 1,
            visited_aliases,
            visited_binary,
        );
    }
    ty.clone()
}

/// Pick a decoded binary typealias for `ty`: an exact FQN lookup when qualified, otherwise the
/// best-ranked simple-name candidate (same package > explicit import > default/wildcard import,
/// then lexicographic FQN for determinism). Unrelated-package aliases are Lenient-only.
fn binary_typealias_for(
    idx: &WorkspaceIndex,
    file_id: FileId,
    ty: &TypeExpr,
    mode: ResolveMode,
) -> Option<knav_binary::BinaryTypeAlias> {
    if ty.base.contains('.') {
        if let Some(ta) = idx.binary.lookup_typealias(&ty.base) {
            return Some(ta.clone());
        }
        // `@file:JvmPackageName` moves a Kotlin declaration into a JVM subpackage, so an
        // imported Kotlin FQN (`kotlin.test.Test`) may not equal the registered alias FQN
        // (`kotlin.test.junit.annotations.Test`). Prefer aliases in the requested package or
        // one of its descendants; parent-package aliases are Lenient-only.
        let (pkg, simple) = ty.base.rsplit_once('.')?;
        let mut best: Option<(u8, &str)> = None;
        for fqn in idx.binary.lookup_typealias_simple(simple) {
            let alias_pkg = fqn.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
            let rank = if alias_pkg == pkg {
                1
            } else if alias_pkg
                .strip_prefix(pkg)
                .is_some_and(|rest| rest.starts_with('.'))
            {
                2
            } else if pkg
                .strip_prefix(alias_pkg)
                .is_some_and(|rest| rest.starts_with('.'))
            {
                3
            } else {
                continue;
            };
            if rank == 3 && mode == ResolveMode::Strict {
                continue;
            }
            let key = (rank, fqn.as_str());
            if best.map_or(true, |b| key < b) {
                best = Some(key);
            }
        }
        return best.and_then(|(_, fqn)| idx.binary.lookup_typealias(fqn).cloned());
    }
    let file = idx.file(file_id);
    let simple = ty.simple_base();
    let mut best: Option<(u8, &str)> = None;
    for fqn in idx.binary.lookup_typealias_simple(simple) {
        let pkg = fqn.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
        let rank = if pkg == file.summary.package {
            0
        } else if file
            .summary
            .imports
            .iter()
            .any(|imp| !imp.is_wildcard && imp.path.as_str() == fqn)
        {
            1
        } else if binary_package_in_unqualified_scope(idx, file_id, pkg) {
            2
        } else {
            3
        };
        if rank == 3 && mode == ResolveMode::Strict {
            continue;
        }
        let key = (rank, fqn.as_str());
        if best.map_or(true, |b| key < b) {
            best = Some(key);
        }
    }
    best.and_then(|(_, fqn)| idx.binary.lookup_typealias(fqn).cloned())
}

/// Resolve a type-position reference through a binary `@Metadata` typealias, substituting
/// the alias's own type parameters and then resolving the expansion.
pub(crate) fn resolve_binary_typealias_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    ty: &TypeExpr,
    mode: ResolveMode,
) -> Option<ResolvedTarget> {
    let ta = binary_typealias_for(idx, file_id, ty, mode)?;
    let mapping: Vec<(String, String)> = ta
        .type_params
        .iter()
        .zip(ty.args.iter())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut target = TypeExpr::parse(&ta.target).substitute(&mapping);
    if ty.nullable {
        target.nullable = true;
    }
    if let Some(t) = resolve_fqn_target(idx, file_id, enclosing, &target.base, None, &[], true) {
        return Some(t);
    }
    target
        .base
        .contains('.')
        .then(|| ResolvedTarget::BinarySymbol {
            fqn: target.base,
            member_name: None,
            member_index: None,
        })
}

pub fn infer_local_binding_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lb: &LocalBinding,
    enclosing: Option<u32>,
    depth: u8,
) -> Option<TypeExpr> {
    infer_local_binding_type_with_mode(idx, file_id, lb, enclosing, ResolveMode::Lenient, depth)
}

/// All caught exception types of a Java multi-catch parameter, e.g.
/// `catch (IOException | SQLException e)` -> `IOException | SQLException`.
/// The syntax extractor stores only the first alternative, so recover the rest from the
/// clause source between `catch (` and the variable name (#341).
fn java_multi_catch_union_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lb: &LocalBinding,
) -> Option<String> {
    if !lb.is_param {
        return None;
    }
    let file = idx.get_file(file_id)?;
    if !file
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("java"))
    {
        return None;
    }
    let src = idx.file_text(file_id)?;
    let scope = src.get(
        lb.scope_span.start_byte as usize..lb.decl_span.start_byte as usize,
    )?;
    if !scope.trim_start().starts_with("catch") {
        return None;
    }
    let open = scope.find('(')?;
    let types = &scope[open + 1..];
    if !types.contains('|') {
        return None;
    }
    let alts: Vec<&str> = types
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    (alts.len() > 1).then(|| alts.join(" | "))
}

/// Split a recovered union type (`A | B`) into its alternatives. Only the multi-catch
/// recovery above produces `|`, so ordinary types are never affected.
fn union_type_alternatives(ty: &TypeExpr) -> Option<Vec<TypeExpr>> {
    if !ty.args.is_empty() || !ty.base.contains('|') {
        return None;
    }
    let alts: Vec<TypeExpr> = ty
        .base
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| TypeExpr {
            base: s.to_string(),
            args: Vec::new(),
            nullable: ty.nullable,
            is_array: ty.is_array,
            outer_args: Vec::new(),
        })
        .collect();
    (alts.len() > 1).then_some(alts)
}

fn infer_local_binding_type_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lb: &LocalBinding,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    memoized_local_type(file_id, lb, enclosing, mode, depth, || {
        infer_local_binding_type_compute(idx, file_id, lb, enclosing, mode, depth)
    })
}

fn infer_local_binding_type_compute(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lb: &LocalBinding,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    if let Some(ref dt) = lb.declared_type {
        // Java multi-catch binds one variable to several exception types. The extractor keeps
        // only the first, so recover the full union from the catch clause source (#341).
        let union = java_multi_catch_union_type(idx, file_id, lb);
        let dt = union.as_deref().unwrap_or(dt);
        if anonymous_object_marker_byte(dt).is_some() {
            if let Some(anon) = anonymous_object_marker_decl(idx, file_id, dt) {
                return Some(TypeExpr::parse(&idx.decl(anon).fqn));
            }
        }
        return Some(TypeExpr::parse(dt));
    }
    infer_init_hint_type(
        idx,
        file_id,
        lb.init_hint.as_ref()?,
        lb.decl_span.start_byte,
        enclosing,
        mode,
        depth,
    )
}

fn infer_init_hint_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    hint: &InitExprHint,
    at_byte: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    match hint {
        InitExprHint::KnownType(t) => Some(TypeExpr::parse(t)),
        InitExprHint::DelegatedValue { inner } => {
            infer_init_hint_type(idx, file_id, inner, at_byte, enclosing, mode, depth + 1)
        }
        InitExprHint::Delegated { inner } => {
            let inner_ty =
                infer_init_hint_type(idx, file_id, inner, at_byte, enclosing, mode, depth + 1)?;
            if let Some(value) = inner_ty.unwrap_element_type() {
                return Some(value);
            }
            // `by` on a user/third-party delegate (`class ZD<T> : ReadOnlyProperty<Any?, T>`)
            // yields the delegate's `getValue` return type, not the delegate type itself (#442).
            if let Some(value) =
                delegate_value_type(
                    idx,
                    file_id,
                    &inner_ty,
                    Some(at_byte),
                    enclosing,
                    mode,
                    depth + 1,
                )
            {
                return Some(value);
            }
            Some(inner_ty)
        }
        InitExprHint::Chain {
            segments,
            type_args,
            ..
        } => infer_chain_type_with_mode_args(
            idx,
            file_id,
            segments,
            at_byte,
            enclosing,
            mode,
            depth + 1,
            type_args,
        ),
        InitExprHint::ForLoopElement {
            iterable_chain,
            destructured_index,
        } => {
            let iter_ty = infer_chain_type_with_mode(
                idx,
                file_id,
                iterable_chain,
                at_byte,
                enclosing,
                mode,
                depth + 1,
            )?;
            // Element type through the `iterator()` / `next()` operator conventions for custom
            // iterables (`for (item in myVec)`), falling back to standard container unwrapping (#111).
            // A map iterates `Map.Entry<K, V>`, not its value type.
            let map_entry_ty = if matches!(iter_ty.simple_base(), "Map" | "MutableMap") {
                match (iter_ty.args.first(), iter_ty.args.get(1)) {
                    (Some(k), Some(v)) => Some(TypeExpr::parse(&format!("Map.Entry<{k}, {v}>"))),
                    _ => None,
                }
            } else {
                None
            };
            let elem_ty = map_entry_ty.or_else(|| iter_ty.unwrap_element_type()).or_else(|| {
                let mut chain = iterable_chain.clone();
                chain.push("iterator".to_string());
                chain.push("next".to_string());
                infer_chain_type_with_mode(
                    idx,
                    file_id,
                    &chain,
                    at_byte,
                    enclosing,
                    mode,
                    depth + 1,
                )
            });
            if let Some(didx) = destructured_index {
                let b = iter_ty.simple_base();
                if matches!(b, "Map" | "MutableMap" | "Pair") {
                    if let Some(arg) = iter_ty.args.get(*didx) {
                        return Some(TypeExpr::parse(arg));
                    }
                }
                if let Some(elem_ty) = elem_ty.as_ref() {
                    if let Some(comp) = extract_destructured_component_type(
                        idx,
                        file_id,
                        elem_ty,
                        *didx,
                        enclosing,
                        mode,
                        depth + 1,
                    ) {
                        return Some(comp);
                    }
                }
            }
            elem_ty
        }
        InitExprHint::DestructuredComponent { inner, index } => {
            let container_ty =
                infer_init_hint_type(idx, file_id, inner, at_byte, enclosing, mode, depth + 1)?;
            extract_destructured_component_type(
                idx,
                file_id,
                &container_ty,
                *index,
                enclosing,
                mode,
                depth + 1,
            )
        }
        InitExprHint::LambdaParam {
            callee_chain,
            param_index,
            arg_index,
            arg_name,
        } => {
            let callee = callee_chain.last()?.as_str();
            let recv_ty = if callee_chain.len() >= 2 {
                infer_chain_type_with_mode(
                    idx,
                    file_id,
                    &callee_chain[..callee_chain.len() - 1],
                    at_byte,
                    enclosing,
                    mode,
                    depth + 1,
                )
            } else {
                None
            };
            // A member-call lambda whose receiver type cannot be inferred has no usable callee
            // binding: resolving the synthetic callee anyway re-enters inference through
            // `enclosing_implicit_receiver_types` and can blow up exponentially. Keep the old
            // prune-before-resolve behaviour (#235 perf follow-up).
            if callee_chain.len() >= 2 && recv_ty.is_none() {
                return None;
            }
            if let Some(recv_ty) = recv_ty.as_ref() {
                match callee {
                    "let" | "also" | "takeIf" | "takeUnless" => return Some(recv_ty.clone()),
                    "map" | "mapNotNull" | "flatMap" | "filter" | "filterNot" | "forEach"
                    | "forEachIndexed" | "any" | "all" | "none" | "find" | "first"
                    | "firstOrNull" | "sortedBy" | "sortedByDescending" | "groupBy"
                    | "associateBy" | "collect" | "collectLatest" | "onEach" | "items"
                    | "mapIndexed" | "mapIndexedNotNull" | "filterIndexed" | "onEachIndexed"
                    | "itemsIndexed" => {
                        // `*Indexed` lambdas receive the element index as their first parameter,
                        // so `forEachIndexed { index, value -> }` must type `index` as `Int`, not
                        // as the element type (#441).
                        if callee.ends_with("Indexed") && *param_index == 0 {
                            return Some(TypeExpr::parse("Int"));
                        }
                        if matches!(recv_ty.simple_base(), "Map" | "MutableMap") {
                            // A `Map` lambda receives `Map.Entry<K, V>`, never `K`/`V` by
                            // positional index (#235). This also lets destructured
                            // `forEach { (key, value) -> }` resolve each component.
                            if let (Some(k), Some(v)) =
                                (recv_ty.args.first(), recv_ty.args.get(1))
                            {
                                return Some(TypeExpr::parse(&format!("Map.Entry<{k}, {v}>")));
                            }
                        }
                        if let Some(elem) = recv_ty.unwrap_element_type() {
                            return Some(elem);
                        }
                        // `map`/`filter`/... also exist as generic members on non-collection
                        // types (`Provider<T>.map((T) -> R)`). No element type means this is
                        // one of those: fall through and resolve the callee for real instead
                        // of giving up and losing the lambda parameter type. A raw collection
                        // (`List` with no argument) keeps the old give-up behaviour: resolving
                        // a generic stdlib receiver there yields a less precise type than none.
                        if matches!(
                            recv_ty.simple_base(),
                            "List" | "MutableList" | "Set" | "MutableSet" | "Collection"
                                | "Iterable" | "Sequence" | "Array" | "Flow" | "StateFlow"
                                | "MutableStateFlow" | "SharedFlow" | "MutableSharedFlow"
                                | "State" | "MutableState" | "LiveData" | "MutableLiveData"
                                | "Result" | "Lazy" | "Optional" | "Channel" | "ReceiveChannel"
                                | "Deferred" | "PagingData" | "Map" | "MutableMap"
                        ) {
                            return None;
                        }
                        // Only when `callee` really is a member of the receiver type: the
                        // element-type shortcut above owns the collection extensions, so a
                        // random `foo.map { }` extension must not start typing `it` here.
                        if !receiver_declares_member(
                            idx, file_id, enclosing, mode, recv_ty, callee,
                        ) {
                            return None;
                        }
                    }
                    _ => {}
                }
            } else if matches!(
                callee,
                "let" | "also" | "apply" | "run" | "takeIf" | "takeUnless"
            ) {
                // Implicit scope-function call (`also { it.isNone() }`, `apply { ... }`): the
                // receiver is the enclosing extension receiver or dispatch receiver. This must
                // work identically in Strict mode so rename/references see the call sites (#70).
                if let Some(recv) = enclosing_extension_receiver(idx, file_id, enclosing)
                    .map(|r| TypeExpr::parse(&r))
                    .or_else(|| {
                        enclosing_type_decl(idx, file_id, enclosing)
                            .map(|d| TypeExpr::parse(&idx.decl(d).fqn))
                    })
                {
                    return Some(recv);
                }
            }
            use std::cell::Cell;
            thread_local! {
                static LAMBDA_CALLEE_DEPTH: Cell<u8> = const { Cell::new(0) };
            }
            struct LambdaDepthGuard;
            impl Drop for LambdaDepthGuard {
                fn drop(&mut self) {
                    LAMBDA_CALLEE_DEPTH.with(|c| c.set(c.get().saturating_sub(1)));
                }
            }
            let cur_depth = LAMBDA_CALLEE_DEPTH.with(|c| c.get());
            if cur_depth < 8 {
                LAMBDA_CALLEE_DEPTH.with(|c| c.set(cur_depth + 1));
                let _guard = LambdaDepthGuard;
                let synth_callee = IdentOccurrence {
                    name: (callee.to_string()).into(),
                    span: TextSpan {
                        start_byte: at_byte,
                        end_byte: at_byte,
                        ..TextSpan::default()
                    },
                    kind: if callee_chain.len() > 1 {
                        OccKind::MemberCall
                    } else {
                        OccKind::Call
                    },
                    qualifier_chain: (callee_chain[..callee_chain.len() - 1].to_vec()).into(),
                    enclosing_decl: enclosing,
                    arg_count: None,
                    callee_hint: None,
                    qualifier_segment: false,
                };
                let target = match resolve_occurrence_with_mode(idx, file_id, &synth_callee, mode)
                {
                    Some(t) => Some(t),
                    None if mode == ResolveMode::Lenient => {
                        resolve_unqualified_workspace_decl(
                            idx, file_id, callee, enclosing, None, false,
                        )
                        .map(ResolvedTarget::WorkspaceDecl)
                    }
                    None => None,
                };
                if let Some(target) = target {
                    let hints = lambda_call_arg_hints(idx.file(file_id), callee, at_byte);
                    if let Some(pt) = lambda_param_type_for_target(
                        idx,
                        file_id,
                        enclosing,
                        mode,
                        &target,
                        recv_ty.as_ref(),
                        hints,
                        *param_index,
                        *arg_index,
                        arg_name.as_deref(),
                    ) {
                        return Some(pt);
                    }
                }
            }
            None
        }
        InitExprHint::LambdaReceiver { .. } => None,
    }
}

/// Whether `member` is declared directly on `recv`'s type (workspace or binary). Used to
/// decide if the collection-element shortcut may fall through to the generic callee path:
/// only a real member justifies typing the lambda parameter from it.
fn receiver_declares_member(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    member: &str,
) -> bool {
    if let Some(ResolvedTarget::WorkspaceDecl(td)) =
        resolve_type_target_with_mode(idx, file_id, &recv.base, enclosing, mode)
        && idx.members_of(td).iter().any(|&m| idx.decl(m).name == member)
    {
        return true;
    }
    let simple = recv.simple_base();
    idx.binary
        .lookup_simple(simple)
        .iter()
        .any(|c| c.members.iter().any(|m| &*m.name == member))
}

/// Value type produced by a property delegate: the return type of `getValue` on the delegate
/// type, with the delegate's type arguments substituted (`ZD<Int>` -> `Int`). Used by `by`
/// when the delegate is not one of the standard containers (#442).
fn delegate_value_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    delegate: &TypeExpr,
    at_byte: Option<u32>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    match resolve_member_on_type_with_mode(
        idx, file_id, delegate, "getValue", None, enclosing, mode, true, false,
    )? {
        ResolvedTarget::WorkspaceDecl(did) => {
            // Expression-bodied `getValue` has no explicit return type: infer it so the
            // delegate's type arguments can still be substituted into the result.
            let ret = match idx.decl(did).return_type.clone() {
                Some(ret) => ret,
                None => infer_decl_type_with_mode(idx, did, mode, depth + 1)?.format(),
            };
            Some(substitute_type_params(
                idx, file_id, enclosing, at_byte, mode, delegate, did, &ret,
            ))
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name: Some(mname),
            member_index,
        } => {
            let bcls = idx.binary.lookup_fqn(&fqn)?;
            let bmem = binary_member_for_inference(idx, &fqn, &mname, member_index)?;
            Some(substitute_binary_return_type(delegate, bcls, bmem))
        }
        _ => None,
    }
}

fn extract_destructured_component_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    container_ty: &TypeExpr,
    index: usize,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
) -> Option<TypeExpr> {
    if depth > 16 {
        return None;
    }
    let expanded = expand_typealias(idx, file_id, container_ty, enclosing, mode, 0);
    let simple = expanded.simple_base();
    if matches!(simple, "Pair" | "Triple" | "Entry" | "Map.Entry") {
        if let Some(arg) = expanded.args.get(index) {
            let clean = arg
                .trim()
                .strip_prefix("out ")
                .or_else(|| arg.trim().strip_prefix("in "))
                .unwrap_or(arg.trim())
                .trim();
            return Some(TypeExpr::parse(clean));
        }
    }
    if matches!(simple, "List" | "MutableList" | "Array") {
        if let Some(elem) = expanded.unwrap_element_type() {
            return Some(elem);
        }
    }
    let comp_name = format!("component{}", index + 1);
    match resolve_type_target_with_mode(idx, file_id, &expanded.base, enclosing, mode) {
        Some(ResolvedTarget::WorkspaceDecl(type_did)) => {
        if let Some(comp_did) = lookup_member_in_workspace_type(
            idx,
            file_id,
            enclosing,
            type_did,
            &comp_name,
            Some(0),
            &[],
            mode,
            false,
        ) {
            if let Some(rt) = infer_decl_type_with_mode(idx, comp_did, mode, depth + 1) {
                return Some(substitute_type_params(
                    idx,
                    file_id,
                    enclosing,
                    None,
                    mode,
                    &expanded,
                    comp_did,
                    &rt.format(),
                ));
            }
        }
        let td = idx.decl(type_did);
        if td.modifiers.is_data {
            if let Some(param) = td.params.get(index) {
                if let Some(ref pty) = param.type_ref {
                    let parsed = TypeExpr::parse(pty);
                    if !expanded.args.is_empty() && !td.type_params.is_empty() {
                        let mapping: Vec<(String, String)> = td
                            .type_params
                            .iter()
                            .zip(expanded.args.iter())
                            .map(|(tp, arg)| (tp.clone(), arg.clone()))
                            .collect();
                        return Some(parsed.substitute(&mapping));
                    }
                    return Some(parsed);
                }
            }
        }
        }
        // A binary `Pair`/`Triple`-like value: `component{N}()` is a real bytecode method, so
        // read its return type instead of giving up on non-workspace containers (#485).
        Some(ResolvedTarget::BinarySymbol {
            fqn,
            member_name: None,
            ..
        }) => {
            if let Some(ResolvedTarget::BinarySymbol {
                fqn: mfqn,
                member_name: Some(mname),
                member_index,
            }) = lookup_member_in_binary_type(
                idx,
                Some(file_id),
                enclosing,
                mode,
                Some(&expanded),
                &fqn,
                &comp_name,
                true,
                false,
                false,
                Some(0),
                &[],
            ) {
                if let Some(bcls) = idx.binary.lookup_fqn(&mfqn) {
                    if let Some(bmem) =
                        binary_member_for_inference(idx, &mfqn, &mname, member_index)
                    {
                        return Some(substitute_binary_return_type(&expanded, bcls, bmem));
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(ext_did) = resolve_extension_by_name(
        idx,
        file_id,
        enclosing,
        None,
        Some(&expanded),
        &comp_name,
        Some(0),
        &[],
        mode == ResolveMode::Strict,
        false,
        mode,
    ) {
        if let Some(rt) = infer_decl_type_with_mode(idx, ext_did, mode, depth + 1) {
            return Some(rt);
        }
    }
    None
}

/// Rewrite every simple type name in `ty` to its fully-qualified form when it resolves in
/// `file_id`'s scope, so a type inferred from a declaration keeps its identity when it is
/// consumed from another file that does not import it (#352). Type parameters, function types
/// and already-qualified names are left untouched.
fn qualify_type_expr(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    ty: &TypeExpr,
) -> TypeExpr {
    let qualify_name = |name: &str| -> String {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed.contains('.')
            || trimmed.contains("->")
            || trimmed.starts_with('(')
            || trimmed.starts_with('@')
        {
            return name.to_string();
        }
        match resolve_type_target_with_mode(idx, file_id, trimmed, enclosing, mode) {
            Some(ResolvedTarget::WorkspaceDecl(d)) if idx.decl(d).kind.is_type() => {
                idx.decl(d).fqn.clone()
            }
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name: None,
                ..
            }) => fqn,
            _ => name.to_string(),
        }
    };
    let qualify_arg = |arg: &str| -> String {
        let trimmed = arg.trim();
        let (prefix, inner) = if let Some(rest) = trimmed.strip_prefix("out ") {
            ("out ", rest.trim())
        } else if let Some(rest) = trimmed.strip_prefix("in ") {
            ("in ", rest.trim())
        } else {
            ("", trimmed)
        };
        let qualified = qualify_type_expr(
            idx,
            file_id,
            enclosing,
            mode,
            &TypeExpr::parse(inner),
        )
        .format();
        format!("{prefix}{qualified}")
    };
    TypeExpr {
        base: qualify_name(&ty.base),
        args: ty.args.iter().map(|a| qualify_arg(a)).collect(),
        nullable: ty.nullable,
        is_array: ty.is_array,
        outer_args: ty
            .outer_args
            .iter()
            .map(|(pos, head, args)| {
                (
                    *pos,
                    qualify_name(head),
                    args.iter().map(|a| qualify_arg(a)).collect(),
                )
            })
            .collect(),
    }
}

fn qualify_return_type(
    idx: &WorkspaceIndex,
    decl_did: DeclId,
    mut ty: TypeExpr,
    mode: ResolveMode,
) -> TypeExpr {
    if !ty.base.contains('.') && !ty.base.contains("->") && !ty.base.starts_with('(') {
        let d = idx.decl(decl_did);
        match resolve_type_target_with_mode(idx, decl_did.file, &ty.base, d.parent_idx, mode) {
            Some(ResolvedTarget::WorkspaceDecl(td)) if idx.decl(td).kind.is_type() => {
                ty.base = idx.decl(td).fqn.clone();
            }
            Some(ResolvedTarget::BinarySymbol {
                fqn,
                member_name: None,

                ..}) => {
                ty.base = fqn;
            }
            _ => {}
        }
    }
    ty
}

/// Record a type-parameter binding, letting the most specific (latest) binding win.
fn set_type_param_mapping(mapping: &mut Vec<(String, String)>, name: &str, value: String) {
    if let Some(entry) = mapping.iter_mut().find(|(k, _)| k == name) {
        entry.1 = value;
    } else {
        mapping.push((name.to_string(), value));
    }
}

/// Top-level type arguments of a supertype written at `from` (`Root<List<T>, U>` ->
/// `["List<T>", "U"]`). `from` is the byte just after the supertype name; the matching
/// angle bracket is found with arrow-aware balancing, so `Node<() -> Unit>` stays whole.
fn supertype_args_from_source(src: &str, from: usize) -> Vec<String> {
    if from >= src.len() || !src.is_char_boundary(from) {
        return Vec::new();
    }
    let rest = &src[from..];
    let trimmed = rest.trim_start();
    if !trimmed.starts_with('<') {
        return Vec::new();
    }
    let open = from + (rest.len() - trimmed.len());
    match find_matching_angle(src, open) {
        Some(close) => split_top_level_args(&src[open + 1..close]),
        None => Vec::new(),
    }
}

/// Reconstruct Java supertype groups (name + top-level type arguments) from the flat
/// `TypeRef` occurrence run: Java never emits `SupertypeRef`, so without this every Java
/// supertype loses its arguments and inherited members keep their unsubstituted type
/// parameters (#340). Only the supertype clause after the type-parameter list is considered,
/// and only top-level occurrences matching a recorded supertype name start a group.
fn java_supertype_groups(
    idx: &WorkspaceIndex,
    decl: DeclId,
    src: &str,
) -> Vec<(String, Vec<String>)> {
    let d = idx.decl(decl);
    if d.supertypes.is_empty() {
        return Vec::new();
    }
    let mut start = d.name_span.end_byte as usize;
    if start > src.len() || !src.is_char_boundary(start) {
        return Vec::new();
    }
    // Skip the type-parameter list: `class Foo<T extends Bound>` bounds are not supertypes.
    let rest = &src[start..];
    let trimmed = rest.trim_start();
    if trimmed.starts_with('<') {
        let open = start + (rest.len() - trimmed.len());
        if let Some(close) = find_matching_angle(src, open) {
            start = close + 1;
        }
    }
    let header_end = src[start..]
        .find(['{', ';'])
        .map(|i| start + i)
        .unwrap_or(src.len());
    // Record components / enum constants before `extends`/`implements` are not supertypes.
    let header = &src[start..header_end];
    let clause = ["extends", "implements"]
        .iter()
        .filter_map(|kw| header.find(kw))
        .min();
    if let Some(off) = clause {
        start += off;
    }
    let mut groups = Vec::new();
    let file = idx.file(decl.file);
    for occ in &file.summary.occurrences {
        if occ.enclosing_decl != Some(decl.idx)
            || occ.kind != OccKind::TypeRef
            || occ.qualifier_segment
            || (occ.span.start_byte as usize) < start
            || (occ.span.end_byte as usize) > header_end
        {
            continue;
        }
        let at = occ.span.start_byte as usize;
        if at > src.len() || !src.is_char_boundary(at) {
            continue;
        }
        // Nested type arguments (`Integer` in `Box<Integer>`) belong to the head's slice.
        let mut depth = 0i32;
        let bytes = src[start..at].as_bytes();
        for (i, &b) in bytes.iter().enumerate() {
            match b {
                b'<' => depth += 1,
                b'>' if i == 0 || bytes[i - 1] != b'-' => depth -= 1,
                _ => {}
            }
        }
        if depth != 0 {
            continue;
        }
        let mut full = occ.qualifier_chain.join(".");
        if !full.is_empty() {
            full.push('.');
        }
        full.push_str(&occ.name);
        if !d.supertypes.iter().any(|s| s == &full) {
            continue;
        }
        let args = supertype_args_from_source(src, occ.span.end_byte as usize);
        groups.push((full, args));
    }
    groups
}

/// Interpret the flat `TypeRef` occurrence run that follows a `SupertypeRef` as the
/// supertype's top-level type arguments. Used only when source text is unavailable.
fn recover_supertype_args(flat: &[String], expected: usize) -> Vec<String> {
    if expected == 0 || flat.is_empty() {
        return Vec::new();
    }
    if flat.len() <= expected {
        return flat.to_vec();
    }
    if expected == 1 {
        // One top-level argument: everything after the head belongs to its nested arguments
        // (`Base<List<T>>` flattens to List, T). `where` bounds are already filtered out.
        return vec![format!("{}<{}>", flat[0], flat[1..].join(", "))];
    }
    flat[..expected].to_vec()
}

/// Per-request source text cache for supertype walks (#345). Each file is read from the index
/// (live overlay first) at most once, however many supertype hops revisit it.
pub(crate) type SupertypeTextCache = rustc_hash::FxHashMap<FileId, Option<String>>;

fn supertype_source_text<'a>(
    idx: &WorkspaceIndex,
    cache: &'a mut SupertypeTextCache,
    file: FileId,
) -> Option<&'a str> {
    cache
        .entry(file)
        .or_insert_with(|| {
            #[cfg(test)]
            SUPERTYPE_SOURCE_READS.with(|c| c.set(c.get() + 1));
            idx.file_text(file).map(|t| t.into_owned())
        })
        .as_deref()
}

/// Direct supertypes of `decl` (workspace or binary) together with their recovered top-level
/// type arguments, in declaration order.
pub(crate) fn resolved_supertype_bindings(
    idx: &WorkspaceIndex,
    decl: DeclId,
    mode: ResolveMode,
    text_cache: &mut SupertypeTextCache,
) -> Vec<(ResolvedTarget, Vec<String>)> {
    let d = idx.decl(decl);
    if d.supertypes.is_empty() {
        return Vec::new();
    }
    let file = idx.file(decl.file);
    let source = supertype_source_text(idx, text_cache, decl.file);
    let is_java = file
        .path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("java"));
    let mut groups: Vec<(String, Vec<String>)> = match (is_java, source.as_deref()) {
        (true, Some(src)) => java_supertype_groups(idx, decl, src),
        _ => Vec::new(),
    };
    let mut saw_decl_name = false;
    for occ in &file.summary.occurrences {
        if occ.enclosing_decl != Some(decl.idx) {
            continue;
        }
        match occ.kind {
            OccKind::SupertypeRef => {
                if is_java {
                    continue;
                }
                let mut full = occ.qualifier_chain.join(".");
                if !full.is_empty() {
                    full.push('.');
                }
                full.push_str(&occ.name);
                // Reconstruct the top-level arguments from source: the flattened `TypeRef`
                // run loses nesting (`Root<List<T>, U>` -> List, T, U) and function types
                // (`Node<() -> Unit>` -> Unit). The source slice keeps `<...>`, `(...)` and
                // `->` intact, and `split_top_level_args` balances them (#257).
                let args = source
                    .as_deref()
                    .map(|src| supertype_args_from_source(src, occ.span.end_byte as usize))
                    .unwrap_or_default();
                groups.push((full, args));
                saw_decl_name = false;
            }
            OccKind::TypeRef => {
                // With source text the arguments were already recovered at the SupertypeRef.
                if source.is_some() {
                    continue;
                }
                // Parameter/body type references after the constructor are not supertype args.
                if saw_decl_name {
                    continue;
                }
                // `where T : Bound` constraints follow the supertype; they are not its arguments.
                if file.summary.where_bound_spans.contains(&occ.span) {
                    continue;
                }
                if let Some((_, args)) = groups.last_mut() {
                    let mut full = occ.qualifier_chain.join(".");
                    if !full.is_empty() {
                        full.push('.');
                    }
                    full.push_str(&occ.name);
                    args.push(full);
                }
            }
            OccKind::DeclName => {
                if d.params.iter().any(|p| p.span == occ.span) {
                    saw_decl_name = true;
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for (base, flat) in groups {
        let Some(mut target) =
            resolve_type_target_with_mode(idx, decl.file, &base, d.parent_idx, mode)
        else {
            continue;
        };
        let mut flat = flat;
        // A generic typealias supertype (`Impl : StringBox`, `typealias StringBox = Box<String>`)
        // declares no supertypes of its own, so expand it here to keep the target's generic
        // arguments mappable (#293).
        if let ResolvedTarget::WorkspaceDecl(sup) = target {
            if idx.decl(sup).kind == DeclKind::TypeAlias {
                let alias_ty = TypeExpr {
                    base,
                    args: recover_supertype_args(&flat, idx.decl(sup).type_params.len()),
                    nullable: false,
                    is_array: false,
                    outer_args: Vec::new(),
                };
                let expanded = expand_typealias(idx, decl.file, &alias_ty, d.parent_idx, mode, 0);
                if let Some(expanded_target) = resolve_type_target_with_mode(
                    idx,
                    decl.file,
                    &expanded.base,
                    d.parent_idx,
                    mode,
                ) {
                    target = expanded_target;
                    flat = expanded.args;
                }
            }
        }
        let args = match &target {
            ResolvedTarget::WorkspaceDecl(sup) => {
                if !idx.decl(*sup).kind.is_type() {
                    continue;
                }
                recover_supertype_args(&flat, idx.decl(*sup).type_params.len())
            }
            ResolvedTarget::BinarySymbol { fqn, .. } => {
                let Some(bcls) = idx.binary.lookup_fqn(fqn) else {
                    continue;
                };
                recover_supertype_args(&flat, bcls.type_params.len())
            }
            _ => continue,
        };
        out.push((target, args));
    }
    out
}

/// Direct workspace supertypes of `decl` together with their recovered top-level type
/// arguments, in declaration order.
fn direct_supertype_bindings(
    idx: &WorkspaceIndex,
    decl: DeclId,
    mode: ResolveMode,
    text_cache: &mut SupertypeTextCache,
) -> Vec<(DeclId, Vec<String>)> {
    resolved_supertype_bindings(idx, decl, mode, text_cache)
        .into_iter()
        .filter_map(|(target, args)| match target {
            ResolvedTarget::WorkspaceDecl(sup) => Some((sup, args)),
            _ => None,
        })
        .collect()
}

/// Seed mapping for a workspace receiver type: its own type arguments (plus enclosing
/// outer-class arguments) bound to the declared type parameters.
fn receiver_root_type_mapping(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
) -> Option<(DeclId, Vec<(String, String)>)> {
    let expanded = expand_typealias(idx, file_id, recv, enclosing, mode, 0);
    let Some(ResolvedTarget::WorkspaceDecl(start)) =
        resolve_type_target_with_mode(idx, file_id, &expanded.base, enclosing, mode)
    else {
        return None;
    };
    if !idx.decl(start).kind.is_type() {
        return None;
    }

    let mut root_mapping: Vec<(String, String)> = Vec::new();
    // Enclosing types first (outermost -> innermost), then the receiver's own parameters so
    // inner declarations shadow outer ones with the same name.
    let mut ancestors = Vec::new();
    let mut parent = idx.decl(start).parent_idx;
    while let Some(pidx) = parent {
        let pdid = DeclId {
            file: start.file,
            idx: pidx,
        };
        let p = idx.decl(pdid);
        if p.kind.is_type() {
            ancestors.push(pdid);
        }
        parent = p.parent_idx;
    }
    for anc in ancestors.into_iter().rev() {
        let ad = idx.decl(anc);
        if let Some((_, _, args)) = expanded
            .outer_args
            .iter()
            .find(|(_, h, _)| h == &ad.name)
        {
            for (tp, arg) in ad.type_params.iter().zip(args.iter()) {
                set_type_param_mapping(&mut root_mapping, tp, arg.clone());
            }
        }
    }
    for (tp, arg) in idx.decl(start).type_params.iter().zip(expanded.args.iter()) {
        set_type_param_mapping(&mut root_mapping, tp, arg.clone());
    }
    Some((start, root_mapping))
}

/// Map the type parameters of a binary class to concrete arguments by walking the workspace
/// supertype graph from `recv` (the #169 BFS, extended over binary supertypes):
/// `class MyAdapter : Adapter<MyVH>()` binds `Adapter`'s `VH` to `MyVH`, so inherited member
/// return types substitute instead of leaking the literal type parameter (#263).
fn binary_supertype_param_mapping(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    target_fqn: &str,
    text_cache: &mut SupertypeTextCache,
) -> Option<Vec<(String, String)>> {
    let (start, root_mapping) = receiver_root_type_mapping(idx, file_id, enclosing, mode, recv)?;
    let mut visited: rustc_hash::FxHashSet<DeclId> = rustc_hash::FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([(start, root_mapping)]);
    while let Some((curr, mapping)) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        for (target, sup_args) in resolved_supertype_bindings(idx, curr, mode, text_cache) {
            match target {
                ResolvedTarget::BinarySymbol { fqn, .. } => {
                    if fqn != target_fqn {
                        continue;
                    }
                    let Some(bcls) = idx.binary.lookup_fqn(&fqn) else {
                        continue;
                    };
                    let mut next = mapping.clone();
                    for (tp, arg) in bcls.type_params.iter().zip(sup_args.iter()) {
                        let concrete = TypeExpr::parse(arg).substitute(&mapping).format();
                        set_type_param_mapping(&mut next, tp, concrete);
                    }
                    return Some(next);
                }
                ResolvedTarget::WorkspaceDecl(sup) => {
                    let mut next = mapping.clone();
                    for (tp, arg) in idx.decl(sup).type_params.iter().zip(sup_args.iter()) {
                        let concrete = TypeExpr::parse(arg).substitute(&mapping).format();
                        set_type_param_mapping(&mut next, tp, concrete);
                    }
                    queue.push_back((sup, next));
                }
                _ => {}
            }
        }
    }
    None
}

/// Map a binary member's receiver type parameters from the actual receiver by walking the
/// workspace supertype graph to the *declared receiver* type (`Iterable<T>`), not the facade
/// class that happens to declare the extension (#404).
fn binary_member_inherited_mapping(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    bcls: &knav_binary::BinaryClass,
    bmem: &knav_binary::BinaryMember,
    text_cache: &mut SupertypeTextCache,
) -> Option<Vec<(String, String)>> {
    let target_fqn = bmem
        .receiver_type
        .as_deref()
        .map(TypeExpr::parse)
        .filter(|te| !te.args.is_empty() || !is_simple_type_param(&te.base))
        .and_then(|te| {
            resolve_type_target_with_mode(idx, file_id, &te.base, enclosing, mode)
        })
        .and_then(|target| match target {
            ResolvedTarget::BinarySymbol { fqn, .. } => Some(fqn),
            _ => None,
        })
        .unwrap_or_else(|| bcls.fqn.clone());
    binary_supertype_param_mapping(
        idx,
        file_id,
        enclosing,
        mode,
        recv,
        &target_fqn,
        text_cache,
    )
}

/// Class type-parameter bindings for one node of a binary member-lookup BFS. Prefers the
/// authoritative workspace-supertype walk (#263); a binary-rooted receiver has no workspace
/// graph to walk, so its own explicit type arguments are bound directly.
fn binary_node_mapping(
    idx: &WorkspaceIndex,
    from_file: Option<FileId>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: Option<&TypeExpr>,
    target_fqn: &str,
    text_cache: &mut SupertypeTextCache,
) -> Vec<(String, String)> {
    let (Some(recv), Some(file_id)) = (recv, from_file) else {
        return Vec::new();
    };
    if let Some(mapping) = binary_supertype_param_mapping(
        idx, file_id, enclosing, mode, recv, target_fqn, text_cache,
    ) {
        if !mapping.is_empty() {
            return mapping;
        }
    }
    let expanded = expand_typealias(idx, file_id, recv, enclosing, mode, 0);
    let Some(ResolvedTarget::BinarySymbol { fqn, .. }) =
        resolve_type_target_with_mode(idx, file_id, &expanded.base, enclosing, mode)
    else {
        return Vec::new();
    };
    if fqn != target_fqn {
        return Vec::new();
    }
    let Some(bcls) = idx.binary.lookup_fqn(target_fqn) else {
        return Vec::new();
    };
    let mut mapping = Vec::new();
    for (tp, arg) in bcls.type_params.iter().zip(expanded.args.iter()) {
        set_type_param_mapping(&mut mapping, tp, arg.clone());
    }
    mapping
}

/// Mapping for a BFS child node: the authoritative walk when it can bind the child, otherwise
/// the parent's bindings carried by matching type-parameter name (binary supertypes store
/// erased FQNs, so their generic arguments cannot be recovered from the index).
#[allow(clippy::too_many_arguments)]
fn binary_child_mapping(
    idx: &WorkspaceIndex,
    from_file: Option<FileId>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: Option<&TypeExpr>,
    parent_mapping: &[(String, String)],
    child_fqn: &str,
    text_cache: &mut SupertypeTextCache,
) -> Vec<(String, String)> {
    if recv.is_none() || from_file.is_none() {
        return Vec::new();
    }
    let computed =
        binary_node_mapping(idx, from_file, enclosing, mode, recv, child_fqn, text_cache);
    if !computed.is_empty() {
        return computed;
    }
    let Some(child) = idx.binary.lookup_fqn(child_fqn) else {
        return Vec::new();
    };
    parent_mapping
        .iter()
        .filter(|(k, _)| child.type_params.iter().any(|tp| tp == k))
        .cloned()
        .collect()
}

/// Map the type parameters of `target` (a member owner) to concrete arguments by walking
/// `recv`'s own declaration and its supertype graph. This makes inherited generic member
/// return types (`Leaf -> Mid<Marker> -> Root<Marker>`) and inner-class outer arguments
/// (`Outer<Marker>.Inner`) substitutable.
fn receiver_type_param_mapping(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    target: DeclId,
    text_cache: &mut SupertypeTextCache,
) -> Option<Vec<(String, String)>> {
    let (start, root_mapping) = receiver_root_type_mapping(idx, file_id, enclosing, mode, recv)?;

    let mut visited: rustc_hash::FxHashSet<DeclId> = rustc_hash::FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([(start, root_mapping)]);
    while let Some((curr, mapping)) = queue.pop_front() {
        if curr == target {
            return Some(mapping);
        }
        if !visited.insert(curr) {
            continue;
        }
        for (sup, sup_args) in direct_supertype_bindings(idx, curr, mode, text_cache) {
            let mut next = mapping.clone();
            for (tp, arg) in idx.decl(sup).type_params.iter().zip(sup_args.iter()) {
                let concrete = TypeExpr::parse(arg).substitute(&mapping).format();
                set_type_param_mapping(&mut next, tp, concrete);
            }
            queue.push_back((sup, next));
        }
    }
    None
}

/// Structurally unify a declared extension receiver pattern (`Source<T>`, `Box<List<T>>`)
/// against the actual receiver type, binding the extension's own type parameters.
fn unify_extension_receiver(
    pattern: &TypeExpr,
    actual: &TypeExpr,
    type_params: &[String],
    out: &mut Vec<(String, String)>,
) {
    // Variance projections (`Map<out K, V>`, `Box<out T>`) match the underlying argument:
    // the projection constrains how the type is used, not which type parameter it binds (#355).
    let projected = strip_variance(&pattern.base);
    if projected != pattern.base {
        unify_extension_receiver(&TypeExpr::parse(projected), actual, type_params, out);
        return;
    }
    if type_params.iter().any(|tp| tp == &pattern.base) && pattern.args.is_empty() {
        set_type_param_mapping(out, &pattern.base, actual.format());
        return;
    }
    if pattern.args.is_empty() || actual.simple_base() != pattern.simple_base() {
        return;
    }
    for (pa, aa) in pattern.args.iter().zip(actual.args.iter()) {
        unify_extension_receiver(&TypeExpr::parse(pa), &TypeExpr::parse(aa), type_params, out);
    }
}

fn substitute_type_params(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    member_did: DeclId,
    raw_ret: &str,
) -> TypeExpr {
    let mut text_cache = SupertypeTextCache::default();
    substitute_type_params_cached(
        idx, file_id, enclosing, at_byte, mode, recv, member_did, raw_ret, &mut text_cache,
    )
}

fn substitute_type_params_cached(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
    recv: &TypeExpr,
    member_did: DeclId,
    raw_ret: &str,
    text_cache: &mut SupertypeTextCache,
) -> TypeExpr {
    let parsed = TypeExpr::parse(raw_ret);
    let member = idx.decl(member_did);
    // A member call on a bare type parameter resolves through its upper bound (#356); use the
    // same bound as the receiver when substituting the member's return type so the bound's
    // type arguments bind (`<T : Box<Num>>` makes `get(): E` become `Num`).
    let bound_recv = if recv.args.is_empty() && is_simple_type_param(&recv.base) {
        find_enclosing_type_param(idx, file_id, enclosing, &recv.base).and_then(|(decl, _)| {
            type_param_upper_bounds(idx, file_id, decl, &recv.base)
                .into_iter()
                .find(|b| b.base != recv.base && !b.args.is_empty())
        })
    } else {
        None
    };
    let recv = bound_recv.as_ref().unwrap_or(recv);
    let mut mapping: Vec<(String, String)> = Vec::new();
    if let Some(parent_idx) = member.parent_idx {
        let owner_did = DeclId {
            file: member_did.file,
            idx: parent_idx,
        };
        let owner = idx.decl(owner_did);
        if let Some(m) = receiver_type_param_mapping(
            idx, file_id, enclosing, mode, recv, owner_did, text_cache,
        ) {
            mapping = m;
        } else {
            // #334: a member extension's owner can be an implicit dispatch receiver
            // (`with(h: Host<Payload>) { t.wrap() }`), whose type arguments bind the owner's
            // type parameters even though the extension receiver is unrelated to them.
            let implicit = enclosing_implicit_receiver_types(
                idx, file_id, enclosing, at_byte, mode,
            )
            .into_iter()
            .find_map(|ty| {
                receiver_type_param_mapping(
                    idx, file_id, enclosing, mode, &ty, owner_did, text_cache,
                )
            });
            if let Some(m) = implicit {
                mapping = m;
            } else {
                for (tp, arg) in owner.type_params.iter().zip(recv.args.iter()) {
                    set_type_param_mapping(&mut mapping, tp, arg.clone());
                }
            }
        }
    }
    // Generic extension functions bind their OWN type parameters through the receiver type
    // (`fun <K, V> Map<K, V>.firstValue(): V` on `Map<String, Thing>` -> `V = Thing`)!
    // #333: walk the actual receiver's supertype graph to the declared extension receiver
    // and unify nested type arguments structurally, so `Source<T>.value()` on
    // `Impl : Source<Payload>` and `Box<List<T>>.flat()` on `Box<List<Payload>>` both bind `T`.
    if let Some(ref recv_raw) = member.receiver_type {
        let ext_recv = TypeExpr::parse(recv_raw);
        let target = resolve_type_target_with_mode(idx, file_id, &ext_recv.base, enclosing, mode);
        let actual = match target {
            Some(ResolvedTarget::WorkspaceDecl(target_did))
                if idx.decl(target_did).kind.is_type() =>
            {
                receiver_type_param_mapping(
                    idx, file_id, enclosing, mode, recv, target_did, text_cache,
                )
                .map(|m| {
                        let td = idx.decl(target_did);
                        let args = td
                            .type_params
                            .iter()
                            .map(|tp| {
                                m.iter()
                                    .find(|(k, _)| k == tp)
                                    .map(|(_, v)| v.clone())
                                    .unwrap_or_else(|| tp.clone())
                            })
                            .collect();
                        TypeExpr {
                            base: td.name.clone(),
                            args,
                            nullable: false,
                            is_array: false,
                            outer_args: Vec::new(),
                        }
                    },
                )
            }
            _ if ext_recv.simple_base() == recv.simple_base() => Some(recv.clone()),
            _ => None,
        };
        if let Some(actual) = actual {
            unify_extension_receiver(&ext_recv, &actual, &member.type_params, &mut mapping);
        }
    }
    if !mapping.is_empty() {
        return parsed.substitute(&mapping);
    }
    // Single-param fallback when owner has no recorded type_params
    if parsed.base.len() == 1
        && parsed.base.chars().all(|c| c.is_ascii_uppercase())
        && recv.args.len() == 1
    {
        return TypeExpr::parse(&recv.args[0]);
    }
    parsed
}

/// Resolve a member, inherited member, or extension function on `recv_type`.
pub fn resolve_member_on_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv_type: &TypeExpr,
    member_name: &str,
    arg_count: Option<u16>,
    enclosing: Option<u32>,
) -> Option<ResolvedTarget> {
    resolve_member_on_type_with_mode(
        idx,
        file_id,
        recv_type,
        member_name,
        arg_count,
        enclosing,
        ResolveMode::Lenient,
        true,
        false,
    )
}

pub fn resolve_member_on_type_with_mode(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv_type: &TypeExpr,
    member_name: &str,
    arg_count: Option<u16>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    allow_getter_fallback: bool,
    include_companion: bool,
) -> Option<ResolvedTarget> {
    resolve_member_on_type_ex(
        idx,
        file_id,
        recv_type,
        member_name,
        arg_count,
        enclosing,
        mode,
        allow_getter_fallback,
        include_companion,
        false,
        None,
    )
}

/// Hint-aware variant of [`resolve_member_on_type_with_mode`]: the already-computed argument
/// type hints reach the overload picker instead of being dropped on these wrapper paths (#241).
#[allow(clippy::too_many_arguments)]
fn resolve_member_on_type_with_mode_h(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv_type: &TypeExpr,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    enclosing: Option<u32>,
    mode: ResolveMode,
    allow_getter_fallback: bool,
    include_companion: bool,
) -> Option<ResolvedTarget> {
    resolve_member_on_type_ex_h(
        idx,
        file_id,
        recv_type,
        member_name,
        arg_count,
        arg_hints,
        enclosing,
        mode,
        allow_getter_fallback,
        include_companion,
        false,
        None,
    )
}

/// Members a source `enum class` gets without declaring them: `java.lang.Enum` instance members
/// (`name`, `ordinal`, `compareTo`, ...) and the compiler-generated statics (`values`, `valueOf`,
/// `entries`). Binary enums carry these in bytecode; source enums need them synthesized.
fn resolve_enum_member(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    member_name: &str,
    arg_count: Option<u16>,
) -> Option<ResolvedTarget> {
    let d = idx.decl(type_decl);
    let enum_decl = if d.kind == DeclKind::EnumClass {
        type_decl
    } else if d.kind == DeclKind::EnumEntry {
        let parent = DeclId {
            file: type_decl.file,
            idx: d.parent_idx?,
        };
        if idx.decl(parent).kind == DeclKind::EnumClass {
            parent
        } else {
            return None;
        }
    } else {
        return None;
    };
    let ed = idx.decl(enum_decl);
    match member_name {
        "values" | "valueOf" | "entries" => {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: format!("{}.Companion", ed.fqn),
                member_name: Some(member_name.to_string()),
                member_index: None,
            });
        }
        _ => {}
    }
    for base in ["java.lang.Enum", "kotlin.Any", "java.lang.Object"] {
        if let Some(target) = lookup_member_in_binary_type(
            idx,
            None,
            None,
            ResolveMode::Strict,
            None,
            base,
            member_name,
            false,
            false,
            false,
            arg_count,
            &[],
        ) {
            return Some(target);
        }
    }
    let owner = match member_name {
        "name" | "ordinal" | "compareTo" | "declaringClass" | "describeConstable" => {
            "java.lang.Enum"
        }
        "toString" | "hashCode" | "equals" | "clone" => "kotlin.Any",
        _ => return None,
    };
    Some(ResolvedTarget::BinarySymbol {
        fqn: owner.to_string(),
        member_name: Some(member_name.to_string()),
        member_index: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_member_on_type_ex(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv_type: &TypeExpr,
    member_name: &str,
    arg_count: Option<u16>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    allow_getter_fallback: bool,
    include_companion: bool,
    static_only: bool,
    at_byte: Option<u32>,
) -> Option<ResolvedTarget> {
    resolve_member_on_type_ex_h(
        idx,
        file_id,
        recv_type,
        member_name,
        arg_count,
        &[],
        enclosing,
        mode,
        allow_getter_fallback,
        include_companion,
        static_only,
        at_byte,
    )
}

/// #57: Kotlin function-type sugar `(A, B) -> R` / `Receiver.(A) -> R` is the JVM `FunctionN`
/// interface (`Function2<A, B, R>` / `Function2<Receiver, A, R>`). Member lookup on the sugar
/// form (`cb.invoke(1)`) must behave exactly like the explicit `FunctionN<...>` receiver, so
/// normalize it before resolving the member target. Arrow-safe: `TypeExpr` parsing keeps
/// `->` intact (see `has_top_level_arrow`).
fn function_type_as_function_n(ty: &TypeExpr) -> Option<TypeExpr> {
    let arity = ty.function_arity()?;
    let receiver = ty.function_receiver_type();
    let type_arg_count = arity + usize::from(receiver.is_some());
    let mut args = Vec::with_capacity(type_arg_count + 1);
    if let Some(recv) = receiver {
        args.push(recv.format());
    }
    for i in 0..arity {
        args.push(ty.function_param_type(i)?.format());
    }
    args.push(
        ty.function_return_type()
            .map(|r| r.format())
            .unwrap_or_else(|| "Unit".to_string()),
    );
    Some(TypeExpr {
        base: format!("kotlin.jvm.functions.Function{type_arg_count}"),
        args,
        nullable: ty.nullable,
        is_array: false,
        outer_args: Vec::new(),
    })
}

/// Simple name of the JVM function interface a Kotlin function type erases to
/// (`(A, B) -> R` -> `Function2`, `Receiver.(A) -> R` -> `Function2`). Cheaper than
/// `function_type_as_function_n`: it never formats the parameter/return types, and it is
/// only called for receivers that actually contain `->`.
fn function_type_simple_name(ty: &TypeExpr) -> Option<String> {
    let arity = ty.function_arity()?;
    let receiver = usize::from(ty.function_receiver_type().is_some());
    Some(format!("Function{}", arity + receiver))
}

#[allow(clippy::too_many_arguments)]
fn resolve_member_on_type_ex_h(
    idx: &WorkspaceIndex,
    file_id: FileId,
    recv_type: &TypeExpr,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    enclosing: Option<u32>,
    mode: ResolveMode,
    allow_getter_fallback: bool,
    include_companion: bool,
    static_only: bool,
    at_byte: Option<u32>,
) -> Option<ResolvedTarget> {
    // A Java multi-catch variable has a union type: try every alternative, in order (#341).
    if let Some(alts) = union_type_alternatives(recv_type) {
        for alt in alts {
            if let Some(target) = resolve_member_on_type_ex_h(
                idx,
                file_id,
                &alt,
                member_name,
                arg_count,
                arg_hints,
                enclosing,
                mode,
                allow_getter_fallback,
                include_companion,
                static_only,
                at_byte,
            ) {
                return Some(target);
            }
        }
        return None;
    }
    let expanded = expand_typealias(idx, file_id, recv_type, enclosing, mode, 0);
    // #57: `(A) -> R` and `Receiver.(A) -> R` resolve members through `FunctionN`, exactly like
    // an explicit `Function1<A, R>` receiver. Extensions still see the sugar form below.
    let function_n = function_type_as_function_n(&expanded);
    let member_ty = function_n.as_ref().unwrap_or(&expanded);

    // JVM array members: Java arrays expose `length: Int` (and Kotlin arrays `size`).
    // The array element type is still used for member lookup on the element itself.
    if (recv_type.is_array || expanded.is_array) && member_name == "length" {
        return Some(ResolvedTarget::BinarySymbol {
            fqn: "kotlin.Array".to_string(),
            member_name: Some("size".to_string()),
            member_index: None,
        });
    }

    // 1 + 2. Single-pass target lookup for `expanded.base` (workspace OR binary!)
    let mut fallback_ws_member: Option<DeclId> = None;
    // Full `(arity, argument type)` penalty of the workspace fallback, so a better-typed
    // inherited binary overload can still win (#428).
    let mut fallback_ws_penalty: Option<(u32, u32)> = None;
    let mut fallback_bin_member: Option<ResolvedTarget> = None;
    match resolve_type_target_with_mode(idx, file_id, &member_ty.base, enclosing, mode) {
        Some(ResolvedTarget::WorkspaceDecl(type_decl)) => {
            if let Some(mem) = lookup_member_in_workspace_type_ex(
                idx,
                file_id,
                enclosing,
                type_decl,
                member_name,
                arg_count,
                arg_hints,
                Some(recv_type),
                mode,
                include_companion,
                static_only,
            ) {
                if arg_count_penalty(idx.decl(mem), arg_count) == 0 {
                    let md = idx.decl(mem);
                    let type_pen = arg_type_penalty(idx, file_id, mem.file, md, arg_hints);
                    if type_pen == 0 {
                        return Some(ResolvedTarget::WorkspaceDecl(mem));
                    }
                    // Exact arity but a worse argument-type match than an inherited binary
                    // overload (`MyContext.getString(String)` vs `Context.getString(Int)`):
                    // keep it as a candidate and compare full penalties below (#428).
                    fallback_ws_penalty = Some((0, type_pen));
                } else {
                    fallback_ws_penalty = Some((arg_count_penalty(idx.decl(mem), arg_count), 0));
                }
                // Mismatched arity on workspace member (e.g. `Foo.diffArity(x, y)` called as `f.diffArity(1)`):
                // check extensions first in case an arity-matching extension `fun Foo.diffArity(x)` exists!
                fallback_ws_member = Some(mem);
            }
            // Synthesized `data class` `.copy(...)` resolves to the data class so named args unify with its properties!
            if !static_only
                && fallback_ws_member.is_none()
                && member_name == "copy"
                && idx.decl(type_decl).modifiers.is_data
            {
                return Some(ResolvedTarget::WorkspaceDecl(type_decl));
            }
            // Inherited binary members through workspace supertypes (`MyEx : RuntimeException`).
            // Keep walking even when a workspace member matched with the wrong arity (#173): an
            // exact-arity inherited overload always wins, and a better-arity binary member
            // outranks the workspace fallback.
            let ws_penalty = fallback_ws_penalty
                .map(|(arity, _)| arity)
                .unwrap_or(u32::MAX);
            // An `object` / `companion object` qualifier is a value, so instance members inherited
            // from binary supertypes stay accessible (`object S : BaseB(); S.hello()`), exactly as
            // `lookup_member_in_workspace_type_ex` already allows for workspace supertypes (#110).
            let root_allows_instance_members = matches!(
                idx.decl(type_decl).kind,
                DeclKind::Object | DeclKind::CompanionObject
            );
            let binary_static_only = static_only && !root_allows_instance_members;
            let mut binary_roots: Vec<(String, bool)> =
                collect_binary_supertypes(idx, type_decl, mode)
                    .into_iter()
                    .map(|fqn| (fqn, binary_static_only))
                    .collect();
            // `Host.inherited()` also reaches inherited members of `Host`'s companion object
            // (`class Host { companion object : Base() }`), matching the workspace companion
            // recursion in `lookup_member_in_workspace_type_ex` (#110).
            if static_only {
                for &m in idx.members_of(type_decl) {
                    if idx.decl(m).kind == DeclKind::CompanionObject {
                        binary_roots.extend(
                            collect_binary_supertypes(idx, m, mode)
                                .into_iter()
                                .map(|fqn| (fqn, false)),
                        );
                    }
                }
            }
            for (bfqn, root_static_only) in binary_roots {
                if let Some(target) = lookup_member_in_binary_type(
                    idx,
                    Some(file_id),
                    enclosing,
                    mode,
                    Some(recv_type),
                    &bfqn,
                    member_name,
                    allow_getter_fallback,
                    include_companion && !static_only,
                    root_static_only,
                    arg_count,
                    arg_hints,
                ) {
                    let penalty = binary_target_arity_penalty(idx, &target, arg_count);
                    if penalty == 0 {
                        let bin_type = binary_target_arg_type_penalty(idx, &target, arg_hints);
                        let ws_wins = fallback_ws_penalty
                            .is_some_and(|(a, t)| a == 0 && t <= bin_type);
                        if !ws_wins {
                            return Some(target);
                        }
                    } else if penalty < ws_penalty
                        && fallback_bin_member.as_ref().map_or(true, |b| {
                            penalty < binary_target_arity_penalty(idx, b, arg_count)
                        })
                    {
                        fallback_bin_member = Some(target);
                    }
                }
            }
            if fallback_ws_member.is_none() && fallback_bin_member.is_none() {
                if let Some(target) = resolve_enum_member(idx, type_decl, member_name, arg_count) {
                    return Some(target);
                }
            }
        }
        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
            if let Some(target) = lookup_member_in_binary_type(
                idx,
                Some(file_id),
                enclosing,
                mode,
                Some(recv_type),
                &fqn,
                member_name,
                allow_getter_fallback,
                include_companion,
                static_only,
                arg_count,
                arg_hints,
            ) {
                if binary_target_arity_penalty(idx, &target, arg_count) == 0 {
                    return Some(target);
                }
                // Arity-mismatched binary member (e.g. the synthetic 0-param `List.map` stub at
                // `xs.map { }`): keep as a fallback and consult extensions first, mirroring the
                // workspace-member rule above!
                fallback_bin_member = Some(target);
            }
        }
        Some(ResolvedTarget::TypeParam { decl, name, .. }) => {
            // A member on a generic type parameter is looked up on its declared upper
            // bound (`A : Animal`, `P : GuiceProvider<T>`), falling back to `Any?`.
            for bound in type_param_upper_bounds(idx, file_id, decl, &name) {
                if bound.base == name {
                    continue;
                }
                if find_enclosing_type_param(idx, file_id, Some(decl.idx), &bound.base).is_some() {
                    continue;
                }
                if let Some(target) = resolve_member_on_type_ex_h(
                    idx,
                    file_id,
                    &bound,
                    member_name,
                    arg_count,
                    arg_hints,
                    enclosing,
                    mode,
                    allow_getter_fallback,
                    include_companion,
                    static_only,
                    at_byte,
                ) {
                    return Some(target);
                }
            }
            for any_fqn in ["kotlin.Any", "java.lang.Object"] {
                if let Some(target) = lookup_member_in_binary_type(
                    idx,
                    Some(file_id),
                    enclosing,
                    mode,
                    None,
                    any_fqn,
                    member_name,
                    allow_getter_fallback,
                    false,
                    static_only,
                    arg_count,
                    arg_hints,
                ) {
                    return Some(target);
                }
            }
        }
        _ => {}
    }

    // 3. Workspace extension functions / properties targeting `expanded` (or any supertype / Companion)
    // #428: one shared guard - an extension only outranks a member fallback when it has exact
    // arity. Both the workspace and the binary member fallbacks must be considered.
    let no_member_fallback = fallback_ws_member.is_none() && fallback_bin_member.is_none();
    if allow_getter_fallback {
        if let Some(ext) = resolve_extension_by_name(
            idx,
            file_id,
            enclosing,
            at_byte,
            Some(&expanded),
            member_name,
            arg_count,
            arg_hints,
            mode == ResolveMode::Strict,
            include_companion,
            mode,
        ) {
            if no_member_fallback || arg_count_penalty(idx.decl(ext), arg_count) == 0 {
                return Some(ResolvedTarget::WorkspaceDecl(ext));
            }
        }

        // 4. Binary FileFacade + member extensions (`Modifier.padding`, `RowScope.weight`, `BoxScope.align`, `WindowInsets.safeDrawing`)
        if let Some(bin_ext) = resolve_binary_extension(
            idx,
            file_id,
            enclosing,
            at_byte,
            Some(&expanded),
            member_name,
            arg_count,
            arg_hints,
            mode,
            include_companion,
        ) {
            // #264: a workspace member with the wrong arity is only a fallback. An exact-arity
            // binary member extension still wins (AGENTS.md 3.3), exactly like the workspace
            // extension step above.
            if no_member_fallback || binary_target_arity_penalty(idx, &bin_ext, arg_count) == 0 {
                return Some(bin_ext);
            }
        }
    }

    match (fallback_ws_member, fallback_bin_member) {
        (Some(w), Some(b))
            if binary_target_arity_penalty(idx, &b, arg_count)
                < arg_count_penalty(idx.decl(w), arg_count) =>
        {
            Some(b)
        }
        (Some(w), _) => Some(ResolvedTarget::WorkspaceDecl(w)),
        (None, b) => b,
    }
}

/// #62: does `decl` carry a kotlinx.serialization `@Serializable` annotation? Annotations are
/// recorded as `AnnotationRef` occurrences owned by the annotated declaration, so no schema
/// change is needed. Qualified annotations (`@kotlinx.serialization.Serializable`) and the
/// unqualified form (with a matching import) are recognized; unrelated same-named annotations
/// are not.
pub(crate) fn decl_has_serializable_annotation(idx: &WorkspaceIndex, decl: DeclId) -> bool {
    let file = idx.file(decl.file);
    let imported = file.summary.imports.iter().any(|imp| {
        imp.path.contains("serialization")
            && (imp.is_wildcard || imp.path.ends_with("Serializable"))
    });
    file.summary.occurrences.iter().any(|o| {
        o.kind == OccKind::AnnotationRef
            && o.enclosing_decl == Some(decl.idx)
            && o.name == "Serializable"
            && (o.qualifier_chain.iter().any(|q| q == "serialization") || imported)
    })
}

#[allow(clippy::too_many_arguments)]
fn lookup_member_in_workspace_type(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    type_decl: DeclId,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    mode: ResolveMode,
    include_companion: bool,
) -> Option<DeclId> {
    lookup_member_in_workspace_type_ex(
        idx,
        from_file,
        from_enclosing,
        type_decl,
        member_name,
        arg_count,
        arg_hints,
        None,
        mode,
        include_companion,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn lookup_member_in_workspace_type_ex(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    type_decl: DeclId,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    recv: Option<&TypeExpr>,
    mode: ResolveMode,
    include_companion: bool,
    static_only: bool,
) -> Option<DeclId> {
    let mut jvm_names = JvmNameCache::default();
    lookup_member_in_workspace_type_ex_cached(
        idx,
        from_file,
        from_enclosing,
        type_decl,
        member_name,
        arg_count,
        arg_hints,
        recv,
        mode,
        include_companion,
        static_only,
        &mut jvm_names,
    )
}

#[allow(clippy::too_many_arguments)]
fn lookup_member_in_workspace_type_ex_cached(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    type_decl: DeclId,
    member_name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    recv: Option<&TypeExpr>,
    mode: ResolveMode,
    include_companion: bool,
    static_only: bool,
    jvm_names: &mut JvmNameCache,
) -> Option<DeclId> {
    // On a type qualifier whose ROOT is an `object`/`companion object` (`Singleton.hello()`,
    // `Host.Companion.hello()`), instance members inherited from supertypes stay accessible.
    // Derive this from the root qualifier, NOT from each BFS node (a plain `class Base0` node
    // would otherwise hide `Base0.hello`).
    let root_allows_instance_members = matches!(
        idx.decl(type_decl).kind,
        DeclKind::Object | DeclKind::CompanionObject
    );
    let mut visited = FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([(type_decl, 0usize)]);
    let mut supertype_text_cache = SupertypeTextCache::default();

    // Java bean getter equivalent (`foo` -> `getFoo` / `isFoo`) and its inverse
    // (`getFoo` / `setFoo` / `isFoo` -> `foo`) for Java call sites of Kotlin properties (#102).
    let getter_name = to_java_getter(member_name);
    let is_getter_name = to_java_is_getter(member_name);
    let accessor_props = java_accessor_property_names(member_name);

    let mut best_exact: Option<(u32, u32, u32, u32, usize, DeclId)> = None;
    let mut best_getter: Option<(usize, DeclId)> = None;

    while let Some((curr, depth)) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        // Handle typealias transparently
        let cdecl = idx.decl(curr);
        if cdecl.kind == DeclKind::TypeAlias {
            if let Some(ref target) = cdecl.return_type {
                if let Some(ResolvedTarget::WorkspaceDecl(td)) =
                    resolve_type_target_with_mode(idx, curr.file, target, cdecl.parent_idx, mode)
                {
                    queue.push_front((td, depth));
                }
            }
            continue;
        }

        // On a type qualifier (`Tok.reset()`, `Tok2.create()`), non-object classes can ONLY access
        // static members, enum entries, nested types, or companion object members — NEVER instance methods!
        // The root qualifier decides: `Singleton.hello()` keeps inherited instance members.
        let filter_instance_members = static_only && !root_allows_instance_members;

        // #430: a companion object that is not visible from the caller (`private companion
        // object`) hides all of its members, even public ones.
        if cdecl.kind == DeclKind::CompanionObject
            && !is_decl_visible_from(idx, from_file, from_enclosing, curr)
        {
            continue;
        }

        // Java `Singleton.INSTANCE` refers to the Kotlin `object` itself (#102).
        if member_name == "INSTANCE"
            && matches!(cdecl.kind, DeclKind::Object | DeclKind::CompanionObject)
        {
            return Some(curr);
        }

        let mut exact_matches = Vec::new();
        let mut getter_matches = Vec::new();
        // Accessor-derived getter matches, with their priority within `accessor_props`
        // (`getActive` must prefer property `active` over the unrelated `isActive`).
        let mut accessor_rank: rustc_hash::FxHashMap<DeclId, u8> = rustc_hash::FxHashMap::default();
        let mut companions = Vec::new();
        for &m in idx.members_of(curr) {
            let md = idx.decl(m);
            if md.kind == DeclKind::CompanionObject {
                companions.push(m);
            }
            // Member extensions (`class Host { fun Target.render() }`) are NEVER regular members of `Host`!
            if md.receiver_type.is_some() {
                continue;
            }
            if !is_decl_visible_from(idx, from_file, from_enclosing, m) {
                continue;
            }
            if filter_instance_members
                && !(md.kind.is_type() || md.kind == DeclKind::EnumEntry || md.modifiers.is_static)
            {
                continue;
            }
            let is_property = matches!(md.kind, DeclKind::Property | DeclKind::Field);
            if md.name == member_name {
                exact_matches.push(m);
            } else if arg_count.is_none() && (md.name == getter_name || md.name == is_getter_name) {
                getter_matches.push(m);
            } else if is_property && arg_count.map_or(true, |a| a <= 1) {
                // `const val` / `@JvmField` are plain JVM fields: Java has no `getX()`/`setX()`
                // accessor for them, so never synthesize one (#102).
                let has_jvm_accessors = !md.modifiers.is_const && !md.modifiers.is_jvm_field;
                // A Java setter only exists for a mutable property: `setActive` is the setter of
                // both `var active` and `var isActive`, but a `val` has none.
                let is_setter_use = member_name == to_java_setter(&md.name);
                let setter_allowed = !is_setter_use || md.modifiers.is_mutable;
                if has_jvm_accessors && setter_allowed {
                    if let Some(rank) = accessor_props.iter().position(|p| p == &md.name) {
                        getter_matches.push(m);
                        accessor_rank.insert(m, rank as u8);
                    } else if jvm_names.names(idx, m).iter().any(|n| n == member_name) {
                        getter_matches.push(m);
                    }
                }
            } else if is_property
                && arg_count.map_or(true, |a| a <= 1)
                && jvm_names.names(idx, m).iter().any(|n| n == member_name)
            {
                getter_matches.push(m);
            }
        }
        // Concrete type arguments of the receiver for this BFS node, so a member of a
        // generic class (`Box<String>.put(x: T)`) is scored with `T = String` instead of
        // treating `T` as a definite mismatch (#253). Only computed when a candidate
        // parameter actually mentions one of this node's type parameters: the mapping walk
        // expands typealiases and the supertype graph, so it must stay off the hot path.
        let class_mapping: Vec<(String, String)> = match recv {
            Some(r)
                if !arg_hints.is_empty()
                    && !cdecl.type_params.is_empty()
                    && exact_matches.iter().any(|&m| {
                        let md = idx.decl(m);
                        cdecl.type_params.iter().any(|tp| {
                            md.params.iter().any(|p| {
                                p.type_ref
                                    .as_deref()
                                    .is_some_and(|t| type_mentions_param(t, tp))
                            })
                        })
                    }) =>
            {
                receiver_type_param_mapping(
                    idx,
                    from_file,
                    from_enclosing,
                    mode,
                    r,
                    curr,
                    &mut supertype_text_cache,
                )
                .unwrap_or_default()
            }
            _ => Vec::new(),
        };
        if let Some(best) =
            pick_best_decl_with_mapping(idx, from_file, &exact_matches, arg_count, arg_hints, &class_mapping)
        {
            let pen = arg_count_penalty(idx.decl(best), arg_count);
            let named_missing = named_missing_required(idx.decl(best), arg_hints);
            let type_pen =
                arg_type_penalty_with_mapping(idx, from_file, best.file, idx.decl(best), arg_hints, &class_mapping);
            // Collect exact-arity candidates across the WHOLE supertype BFS instead of
            // returning from the first class: a subclass member with matching arity must not
            // shadow an inherited overload that is the only applicable one (#230). Arity stays
            // dominant, then named-argument applicability, argument types, then BFS depth
            // (#173 keeps deeper exact arity over a nearer arity mismatch).
            let defaults = arity_default_penalty_with_hints(idx.decl(best), arg_count, arg_hints);
            let cand = (pen, named_missing, type_pen, defaults, depth, best);
            if best_exact.as_ref().is_none_or(|b| cand < *b) {
                best_exact = Some(cand);
            }
        }
        if best_getter.is_none() {
            let min_rank = accessor_rank.values().copied().min();
            let ranked: Vec<DeclId> = if let Some(min_rank) = min_rank {
                getter_matches
                    .iter()
                    .copied()
                    .filter(|m| accessor_rank.get(m).is_none_or(|r| *r == min_rank))
                    .collect()
            } else {
                getter_matches.clone()
            };
            if let Some(best) = pick_best_decl(idx, from_file, &ranked, arg_count, arg_hints) {
                best_getter = Some((depth, best));
            }
        }

        // Synthetic `data class` members used from Java: `componentN()` maps to the N-th
        // constructor property (#102).
        if let Some(n) = member_name
            .strip_prefix("component")
            .and_then(|s| s.parse::<usize>().ok())
        {
            if cdecl.modifiers.is_data && n >= 1 {
                if let Some(prop) = idx.members_of(curr).iter().copied().find(|&m| {
                    let md = idx.decl(m);
                    md.kind == DeclKind::Property
                        && cdecl.params.get(n - 1).map(|p| p.span == md.name_span).unwrap_or(false)
                }) {
                    return Some(prop);
                }
            }
        }

        // Check members of any `companion object` inside `curr`:
        // - On a type qualifier (`static_only == true`, e.g. `Sub.make()`): ONLY on `curr == type_decl`
        //   (Kotlin does NOT inherit `Base.Companion` through `Sub.make()`!).
        // - Inside an enclosing class (`static_only == false && include_companion == true`): allowed on supertypes too.
        if include_companion && (!static_only || curr == type_decl) {
            for comp in companions {
                // #430: the companion CONTAINER must be visible too - members of a
                // `private companion object` are not reachable from outside its owner.
                if !is_decl_visible_from(idx, from_file, from_enclosing, comp) {
                    continue;
                }
                let mut comp_exact = Vec::new();
                let mut comp_getter = Vec::new();
                for &cm in idx.members_of(comp) {
                    let cmd = idx.decl(cm);
                    if cmd.receiver_type.is_some() {
                        continue;
                    }
                    if !is_decl_visible_from(idx, from_file, from_enclosing, cm) {
                        continue;
                    }
                    if cmd.name == member_name {
                        comp_exact.push(cm);
                    } else if arg_count.is_none()
                        && (cmd.name == getter_name || cmd.name == is_getter_name)
                    {
                        comp_getter.push(cm);
                    }
                }
                if let Some(best) = pick_best_decl(idx, from_file, &comp_exact, arg_count, arg_hints)
                {
                    let pen = arg_count_penalty(idx.decl(best), arg_count);
                    let named_missing = named_missing_required(idx.decl(best), arg_hints);
                    let type_pen =
                        arg_type_penalty(idx, from_file, best.file, idx.decl(best), arg_hints);
                    let defaults =
                        arity_default_penalty_with_hints(idx.decl(best), arg_count, arg_hints);
                    let cand = (pen, named_missing, type_pen, defaults, depth, best);
                    if best_exact.as_ref().is_none_or(|b| cand < *b) {
                        best_exact = Some(cand);
                    }
                }
                if best_getter.is_none() {
                    if let Some(best) =
                        pick_best_decl(idx, from_file, &comp_getter, arg_count, arg_hints)
                    {
                        best_getter = Some((depth, best));
                    }
                }
                // `Host.hello()` reaches inherited instance members of `Host`'s companion
                // (`companion object : Base0()`), just like `Host.Companion.hello()`.
                if static_only && curr == type_decl {
                    if let Some(best) = lookup_member_in_workspace_type_ex_cached(
                        idx,
                        from_file,
                        from_enclosing,
                        comp,
                        member_name,
                        arg_count,
                        arg_hints,
                        recv,
                        mode,
                        false,
                        false,
                        jvm_names,
                    ) {
                        // #430: fold into `best_exact` instead of returning - an exact member
                        // of the outer class (or of the companion itself) must not be
                        // shadowed by an INHERITED companion member.
                        let pen = arg_count_penalty(idx.decl(best), arg_count);
                        let named_missing = named_missing_required(idx.decl(best), arg_hints);
                        let type_pen =
                            arg_type_penalty(idx, from_file, best.file, idx.decl(best), arg_hints);
                        let defaults =
                            arity_default_penalty_with_hints(idx.decl(best), arg_count, arg_hints);
                        let cand = (pen, named_missing, type_pen, defaults, depth + 1, best);
                        if best_exact.as_ref().is_none_or(|b| cand < *b) {
                            best_exact = Some(cand);
                        }
                    }
                }
            }
        }

        // #62: kotlinx.serialization's compiler plugin adds a companion `serializer()` (and the
        // `Companion` object itself) to every `@Serializable` class. No source declaration
        // exists, so the class is the definition target; only the annotation makes them exist,
        // and a real member/companion above always wins.
        if static_only
            && curr == type_decl
            && best_exact.is_none()
            && best_getter.is_none()
            && matches!(member_name, "serializer" | "Companion")
            && decl_has_serializable_annotation(idx, curr)
        {
            return Some(curr);
        }

        // Enum entries implicitly extend their parent `EnumClass`
        if cdecl.kind == DeclKind::EnumEntry {
            if let Some(pidx) = cdecl.parent_idx {
                let parent_enum = DeclId {
                    file: curr.file,
                    idx: pidx,
                };
                if idx.decl(parent_enum).kind == DeclKind::EnumClass {
                    queue.push_back((parent_enum, depth + 1));
                }
            }
        }

        // Enqueue supertypes using the caller's resolution mode (no cross-package leaks in Strict mode!)
        for sup in &cdecl.supertypes {
            if let Some(ResolvedTarget::WorkspaceDecl(sup_id)) =
                resolve_type_target_with_mode(idx, curr.file, sup, cdecl.parent_idx, mode)
            {
                queue.push_back((sup_id, depth + 1));
            }
        }
    }
    best_exact
        .map(|(_, _, _, _, _, d)| d)
        .or_else(|| best_getter.map(|(_, d)| d))
}

/// Collect the FQNs of binary classes/interfaces reachable through the supertype graph of a
/// workspace declaration (`class MyEx : RuntimeException()`, `class MainActivity : ComponentActivity()`).
/// Arity-aware facade member selection with argument-type tie-breaking (the binary index
/// itself stays independent of syntax hints).
fn pick_facade_member_best<'a>(
    idx: &'a WorkspaceIndex,
    pkg: &str,
    name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
) -> Option<(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)> {
    pick_facade_member_best_filtered(idx, pkg, name, arg_count, arg_hints, |_| true)
}

fn pick_facade_member_best_filtered<'a>(
    idx: &'a WorkspaceIndex,
    pkg: &str,
    name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    mut keep: impl FnMut(&knav_binary::BinaryMember) -> bool,
) -> Option<(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)> {
    let ac = arg_count.map(usize::from);
    idx.binary
        .lookup_facade_member(pkg, name)
        .into_iter()
        .filter(|(_, m)| keep(m))
        .min_by_key(|(_, m)| {
            let Some(ac) = ac else {
                return (0u8, 0u8, 0u32, 0usize);
            };
            let accepts = u8::from(!m.accepts_arg_count(ac));
            let vararg_penalty = match m.vararg_index() {
                Some(_) if ac > m.param_types().len() => 0,
                Some(_) => 1,
                None => 0,
            };
            (
                accepts,
                vararg_penalty,
                binary_arg_type_penalty_ex(idx, None, m, arg_hints, &[]),
                m.param_types().len().abs_diff(ac),
            )
        })
}

fn binary_arity_penalty(m: &knav_binary::BinaryMember, arg_count: Option<u16>) -> u32 {
    let Some(ac) = arg_count else {
        return 0;
    };
    let ac = ac as usize;
    if !m.accepts_arg_count(ac) {
        return 1;
    }
    // A vararg parameter can absorb a call that fits the fixed arity, but Kotlin prefers the
    // non-vararg overload when the argument count matches exactly (#130).
    if m.vararg_index().is_some() && ac <= m.param_types().len() {
        return 1;
    }
    0
}

/// Secondary arity score: how many parameters are filled by defaults (#231). Kotlin prefers
/// the candidate that needs no default arguments over an otherwise equal overload.
fn binary_default_penalty(m: &knav_binary::BinaryMember, arg_count: Option<u16>) -> u32 {
    let Some(ac) = arg_count else {
        return 0;
    };
    let ac = ac as usize;
    if !m.accepts_arg_count(ac) || m.vararg_index().is_some() {
        return 0;
    }
    m.param_types().len().saturating_sub(ac) as u32
}

/// Arity penalty of a resolved binary member target (`0` for non-member targets or unknown arity).
/// Resolve the exact binary member a target points at. `member_index` preserves the overload
/// identity chosen during lookup (#256); the name is only a fallback for name-only targets.
fn binary_member_for_target<'a>(
    idx: &'a WorkspaceIndex,
    fqn: &str,
    member_name: Option<&str>,
    member_index: Option<u32>,
) -> Option<&'a knav_binary::BinaryMember> {
    let cls = idx.binary.lookup_fqn(fqn)?;
    if let Some(m) = member_index.and_then(|i| cls.members.get(i as usize))
        && member_name.is_none_or(|n| m.name.as_ref() == n)
    {
        return Some(m);
    }
    let name = member_name?;
    cls.members.iter().find(|m| m.name.as_ref() == name)
}

/// Binary member behind an inference site (#262): `member_index` is the overload resolution
/// actually picked, so it must win over a name-only scan. Name-only targets keep the
/// historical property-first fallback (a Kotlin `@Metadata` property beats a same-named
/// JVM accessor method).
fn binary_member_for_inference<'a>(
    idx: &'a WorkspaceIndex,
    fqn: &str,
    member_name: &str,
    member_index: Option<u32>,
) -> Option<&'a knav_binary::BinaryMember> {
    let cls = idx.binary.lookup_fqn(fqn)?;
    if let Some(m) = member_index.and_then(|i| cls.members.get(i as usize))
        && m.name.as_ref() == member_name
    {
        return Some(m);
    }
    cls.members
        .iter()
        .find(|m| m.name.as_ref() == member_name && !m.is_method())
        .or_else(|| cls.members.iter().find(|m| m.name.as_ref() == member_name))
}

/// Build a binary member target that keeps the selected overload's identity.
fn binary_member_target(
    cls: &knav_binary::BinaryClass,
    m: &knav_binary::BinaryMember,
) -> ResolvedTarget {
    ResolvedTarget::BinarySymbol {
        fqn: cls.fqn.clone(),
        member_name: Some(m.name.to_string()),
        member_index: cls
            .members
            .iter()
            .position(|cand| std::ptr::eq(cand, m))
            .map(|i| i as u32),
    }
}

fn binary_target_arity_penalty(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    arg_count: Option<u16>,
) -> u32 {
    match target {
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => binary_member_for_target(idx, fqn, member_name.as_deref(), *member_index)
            .map(|m| binary_arity_penalty(m, arg_count))
            .unwrap_or(0),
        _ => 0,
    }
}

/// Argument-type penalty of a resolved binary member target (`0` when no hints were inferred).
fn binary_target_arg_type_penalty(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    arg_hints: &[ArgTypeHint],
) -> u32 {
    match target {
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => binary_member_for_target(idx, fqn, member_name.as_deref(), *member_index)
            .map(|m| binary_arg_type_penalty_ex(idx, None, m, arg_hints, &[]))
            .unwrap_or(0),
        _ => 0,
    }
}

fn collect_binary_supertypes(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    mode: ResolveMode,
) -> Vec<String> {
    memoized_binary_supertypes(type_decl, mode, || {
        collect_binary_supertypes_compute(idx, type_decl, mode)
    })
}

fn collect_binary_supertypes_compute(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    mode: ResolveMode,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut has_enum = false;
    let mut visited = FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([type_decl]);
    while let Some(curr) = queue.pop_front() {
        if !visited.insert(curr) {
            continue;
        }
        let cdecl = idx.decl(curr);
        if cdecl.kind == DeclKind::EnumClass {
            has_enum = true;
        }
        if cdecl.kind == DeclKind::EnumEntry {
            if let Some(pidx) = cdecl.parent_idx {
                let parent = DeclId {
                    file: curr.file,
                    idx: pidx,
                };
                if idx.decl(parent).kind == DeclKind::EnumClass {
                    queue.push_back(parent);
                }
            }
        }
        for sup in &cdecl.supertypes {
            match resolve_type_target_with_mode(idx, curr.file, sup, cdecl.parent_idx, mode) {
                Some(ResolvedTarget::WorkspaceDecl(sid)) => queue.push_back(sid),
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                    if !out.contains(&fqn) {
                        out.push(fqn);
                    }
                }
                _ => {}
            }
        }
    }
    // #428: append the implicit roots AFTER the real supertypes. The binary BFS started at a
    // real supertype already reaches them, so queuing them first only let `Any.toString`
    // shadow a nearer `Throwable.toString` / `Enum.hashCode`. They remain the fallback for
    // types with no binary supertype at all.
    if has_enum && !out.iter().any(|f| f == "java.lang.Enum") {
        out.push("java.lang.Enum".to_string());
    }
    // Every Kotlin type has the implicit `Any` supertype (`hashCode`, `toString`, `equals`).
    if !out.iter().any(|f| f == "kotlin.Any") {
        out.push("kotlin.Any".to_string());
    }
    out
}

/// Look up only companion-object members, static members, or nested types on an outer workspace class
/// (used when crossing a non-`inner` nested class or `companion object` boundary).
fn lookup_static_or_nested_member_in_workspace_type(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    outer_type: DeclId,
    member_name: &str,
    arg_count: Option<u16>,
) -> Option<DeclId> {
    let mut matches = Vec::new();
    let mut companions = Vec::new();
    for &m in idx.members_of(outer_type) {
        let md = idx.decl(m);
        if md.kind == DeclKind::CompanionObject {
            companions.push(m);
        }
        if !is_decl_visible_from(idx, from_file, from_enclosing, m) {
            continue;
        }
        if md.name == member_name && (md.kind.is_type() || md.modifiers.is_static) {
            matches.push(m);
        }
    }
    if !matches.is_empty() {
        return pick_best_decl(idx, from_file, &matches, arg_count, &[]);
    }
    for comp in companions {
        let mut comp_matches = Vec::new();
        for &cm in idx.members_of(comp) {
            if !is_decl_visible_from(idx, from_file, from_enclosing, cm) {
                continue;
            }
            if idx.decl(cm).name == member_name {
                comp_matches.push(cm);
            }
        }
        if !comp_matches.is_empty() {
            return pick_best_decl(idx, from_file, &comp_matches, arg_count, &[]);
        }
    }
    None
}

/// Companion objects of a binary class, whatever they are named. Kotlin lets the companion
/// be called anything (`Json.Default` in kotlinx.serialization), so the JVM nested-class name
/// is not necessarily `Companion`. A companion is exposed as a static field on the outer
/// class whose name matches the nested object and whose type is that object; ordinary nested
/// objects only carry their own `INSTANCE` field.
fn binary_companion_fqns(idx: &WorkspaceIndex, fqn: &str) -> Vec<String> {
    let Some(outer) = idx.binary.lookup_fqn(fqn) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for nested in idx.binary.lookup_nested_classes(fqn) {
        if nested.kind != knav_binary::BinaryClassKind::Object {
            continue;
        }
        let simple = nested.simple_name.as_str();
        let exposed = outer.members.iter().any(|m| {
            !m.is_method()
                && m.is_static()
                && &*m.name == simple
                && m.return_type.split('<').next() == Some(nested.fqn.as_str())
        });
        if exposed {
            out.push(nested.fqn.clone());
        }
    }
    out.sort();
    out
}

#[allow(clippy::too_many_arguments)]
fn lookup_member_in_binary_type(
    idx: &WorkspaceIndex,
    from_file: Option<FileId>,
    enclosing: Option<u32>,
    mode: ResolveMode,
    recv: Option<&TypeExpr>,
    start_fqn: &str,
    member_name: &str,
    allow_getters: bool,
    include_companion: bool,
    static_only: bool,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
) -> Option<ResolvedTarget> {
    let getter = to_java_getter(member_name);
    let is_getter = to_java_is_getter(member_name);
    let mut visited = FxHashSet::default();
    // Only argument-type scoring needs the receiver's class type-parameter bindings; when
    // there are no hints (or no receiver) the BFS stays exactly as before.
    let want_mapping = !arg_hints.is_empty() && recv.is_some() && from_file.is_some();
    let mut supertype_text_cache = SupertypeTextCache::default();
    let start_mapping = if want_mapping {
        binary_node_mapping(
            idx,
            from_file,
            enclosing,
            mode,
            recv,
            start_fqn,
            &mut supertype_text_cache,
        )
    } else {
        Vec::new()
    };
    let mut queue =
        std::collections::VecDeque::from([(start_fqn.to_string(), 0usize, start_mapping)]);
    // Exact arity always beats a nearer class (#173): keep the best mismatched member as a
    // fallback and keep walking `super_fqn` / interfaces until an exact-arity overload is found.
    let mut fallback_member: Option<(u32, ResolvedTarget)> = None;
    let mut fallback_getter: Option<(u32, ResolvedTarget)> = None;
    // Exact-arity candidates are ranked jointly across the whole BFS: arity, then argument
    // types, then depth. A nearer subclass member must not shadow an applicable inherited
    // overload (#230).
    let mut best_exact: Option<(u32, u32, usize, bool, String, String, u32)> = None;

    while let Some((fqn, depth, class_mapping)) = queue.pop_front() {
        if !visited.insert(fqn.clone()) {
            continue;
        }
        // Check nested binary class (`AlertDialog.Builder`, `Modifier.Element`, `ViewGroup.LayoutParams`)
        let nested_fqn = format!("{fqn}.{member_name}");
        if let Some(nested) = idx.binary.lookup_fqn(&nested_fqn) {
            return Some(ResolvedTarget::BinarySymbol {
                fqn: nested.fqn.clone(),
                member_name: None,
                member_index: None,
            });
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        let is_object_or_comp =
            cls.kind == knav_binary::BinaryClassKind::Object || fqn.ends_with(".Companion");
        let member_allowed = |m: &knav_binary::BinaryMember| -> bool {
            m.receiver_type.is_none() && (!static_only || is_object_or_comp || m.is_static())
        };
        // Pass 1: exact non-extension member match (prefer Kotlin @Metadata property over JVM getter `getFoo`,
        // and an exact-arity overload over a same-named member with a different arity!).
        // Binary member extensions (`RowScope.weight(Modifier, Float)`) have `receiver_type.is_some()`
        // and are resolved via `resolve_binary_extension` on their receiver type (`Modifier`), NOT as
        // regular members of `RowScope`!
        // #220: exit the BFS as soon as an exact-arity member is found. Only an arity mismatch
        // keeps walking the supertype/interface graph (#173: a deeper exact overload still wins).
        if let Some((mi, m)) = cls
            .members
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                &*m.name == member_name
                    && member_allowed(m)
                    && binary_arity_penalty(m, arg_count) == 0
            })
            .min_by_key(|(_, m)| {
                (
                    m.is_method(),
                    binary_arg_type_penalty_ex(idx, from_file, m, arg_hints, &class_mapping),
                    binary_default_penalty(m, arg_count),
                )
            })
        {
            let cand = (
                binary_arg_type_penalty_ex(idx, from_file, m, arg_hints, &class_mapping),
                binary_default_penalty(m, arg_count),
                depth,
                m.is_method(),
                cls.fqn.clone(),
                m.name.to_string(),
                mi as u32,
            );
            if best_exact.as_ref().is_none_or(|b| cand < *b) {
                best_exact = Some(cand);
            }
        }
        let best_member = cls
            .members
            .iter()
            .enumerate()
            .filter(|(_, m)| &*m.name == member_name && member_allowed(m))
            .min_by_key(|(_, m)| {
                (
                    binary_arity_penalty(m, arg_count),
                    binary_arg_type_penalty_ex(idx, from_file, m, arg_hints, &class_mapping),
                    binary_default_penalty(m, arg_count),
                    m.is_method(),
                )
            });
        if let Some((mi, m)) = best_member {
            let target = ResolvedTarget::BinarySymbol {
                fqn: cls.fqn.clone(),
                member_name: Some(m.name.to_string()),
                member_index: Some(mi as u32),
            };
            let penalty = binary_arity_penalty(m, arg_count);
            if penalty == 0 {
                // #269/#428: exact arity alone is not enough - keep collecting across the BFS
                // so a nearer class cannot shadow a later exact-arity overload with a better
                // argument-type match or fewer defaulted parameters. `best_exact` ranks all of
                // them jointly after the loop.
                let cand = (
                    binary_arg_type_penalty_ex(idx, from_file, m, arg_hints, &class_mapping),
                    binary_default_penalty(m, arg_count),
                    depth,
                    m.is_method(),
                    cls.fqn.clone(),
                    m.name.to_string(),
                    mi as u32,
                );
                if best_exact.as_ref().is_none_or(|b| cand < *b) {
                    best_exact = Some(cand);
                }
            } else if fallback_member.as_ref().is_none_or(|(p, _)| penalty < *p) {
                fallback_member = Some((penalty, target));
            }
        }
        // Pass 2: Java bean getter fallback (disabled on type references like `ViewGroup.LayoutParams`)
        if allow_getters {
            if let Some((mi, m)) = cls
                .members
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    (&*m.name == getter || &*m.name == is_getter) && member_allowed(m)
                })
                .min_by_key(|(_, m)| {
                    (
                        binary_arity_penalty(m, arg_count),
                        binary_default_penalty(m, arg_count),
                        m.is_method(),
                        binary_arg_type_penalty_ex(idx, from_file, m, arg_hints, &class_mapping),
                    )
                })
            {
                let target = ResolvedTarget::BinarySymbol {
                    fqn: cls.fqn.clone(),
                    member_name: Some(m.name.to_string()),
                    member_index: Some(mi as u32),
                };
                let penalty = binary_arity_penalty(m, arg_count);
                // A same-named member on an equal-or-nearer class keeps priority over the getter.
                if penalty == 0 && fallback_member.is_none() && best_exact.is_none() {
                    return Some(target);
                }
                if fallback_getter.as_ref().is_none_or(|(p, _)| penalty < *p) {
                    fallback_getter = Some((penalty, target));
                }
            }
        }
        // Check Kotlin binary Companion object (`Color.Transparent` -> `Color.Companion.Transparent`).
        // On a type qualifier (`Sub.make()`, `static_only == true`) `Base.Companion` is NOT inherited!
        if include_companion && !fqn.ends_with(".Companion") && (!static_only || fqn == start_fqn) {
            let comp_fqn = format!("{fqn}.Companion");
            if idx.binary.lookup_fqn(&comp_fqn).is_some() {
                let mapping = if want_mapping {
                    binary_child_mapping(
                        idx,
                        from_file,
                        enclosing,
                        mode,
                        recv,
                        &class_mapping,
                        &comp_fqn,
                        &mut supertype_text_cache,
                    )
                } else {
                    Vec::new()
                };
                queue.push_back((comp_fqn, depth + 1, mapping));
            }
            for comp_fqn in binary_companion_fqns(idx, &fqn) {
                let mapping = if want_mapping {
                    binary_child_mapping(
                        idx,
                        from_file,
                        enclosing,
                        mode,
                        recv,
                        &class_mapping,
                        &comp_fqn,
                        &mut supertype_text_cache,
                    )
                } else {
                    Vec::new()
                };
                queue.push_back((comp_fqn, depth + 1, mapping));
            }
        }
        if let Some(ref s) = cls.super_fqn {
            let mapping = if want_mapping {
                binary_child_mapping(
                    idx,
                    from_file,
                    enclosing,
                    mode,
                    recv,
                    &class_mapping,
                    s,
                    &mut supertype_text_cache,
                )
            } else {
                Vec::new()
            };
            queue.push_back((s.clone(), depth + 1, mapping));
        }
        for i in &cls.interfaces {
            let mapping = if want_mapping {
                binary_child_mapping(
                    idx,
                    from_file,
                    enclosing,
                    mode,
                    recv,
                    &class_mapping,
                    i,
                    &mut supertype_text_cache,
                )
            } else {
                Vec::new()
            };
            queue.push_back((i.clone(), depth + 1, mapping));
        }
    }
    best_exact
        .map(|(_, _, _, _, fqn, name, mi)| ResolvedTarget::BinarySymbol {
            fqn,
            member_name: Some(name),
            member_index: Some(mi),
        })
        .or(fallback_member.map(|(_, t)| t))
        .or_else(|| fallback_getter.map(|(_, t)| t))
}

pub(crate) fn ext_receiver_matches(
    idx: &WorkspaceIndex,
    ext_file: Option<FileId>,
    ext_recv_raw: &str,
    recv_names: &[String],
    allow_companion_ext: bool,
) -> Option<u8> {
    let er = TypeExpr::parse(ext_recv_raw);
    // An extension declared on an alias receiver (`fun Name.shout()` with
    // `typealias Name = String`) must match the underlying type (#204).
    let er = match ext_file {
        Some(efid) => expand_typealias(idx, efid, &er, None, ResolveMode::Strict, 0),
        None => er,
    };
    // #251: `((A, B) -> R).curried()` is the JVM `Function2<A, B, R>` receiver. Normalize the
    // extension's receiver to `FunctionN` so both the sugar and explicit forms compare equal.
    // Only function types carry `->`, so plain receivers skip the normalization entirely:
    // this runs once per candidate extension during completion.
    let function_simple = if er.base.contains("->") {
        function_type_simple_name(&er)
    } else {
        None
    };
    let er_simple = function_simple.as_deref().unwrap_or_else(|| er.simple_base());
    // #335: a bare type parameter is a generic wildcard receiver whatever its name is
    // (`Element`, `Item`, `K`), so decide from the extension declaration's own type
    // parameters instead of guessing from the identifier's shape.
    let er_is_wildcard = er_simple == "Any"
        || (er_simple.len() == 1 && er_simple.chars().all(|c| c.is_ascii_uppercase()))
        || extension_receiver_is_type_param(idx, ext_file, ext_recv_raw, er_simple);
    // #279: a simple name is not an identity - `A.Row` and `B.Row` are unrelated types. Only
    // suppress the simple-name match when both receivers have authoritative workspace
    // identities and those identities are genuinely unrelated. `recv_names` carries the whole
    // supertype hierarchy of the actual receiver, so applicable subtype / generic / nullable
    // receivers still find their extension there, and typealiases are expanded beforehand.
    if function_simple.is_none()
        && recv_names.iter().any(|n| n == er_simple)
        && extension_receiver_unrelated(idx, ext_file, &er, recv_names, er_is_wildcard)
    {
        return None;
    }
    // Exact match on primary receiver type (rank 0) or supertype (rank 1)
    for (i, rn) in recv_names.iter().enumerate() {
        if er_simple == rn {
            return Some(if i == 0 { 0 } else { 1 });
        }
    }
    // Companion object extension (`fun Foo.Companion.create()`, `WindowInsets.safeDrawing`, OR
    // named `companion object Factory` -> `fun Widget.Factory.extBuild()`)
    // matched when invoked on type qualifier `Foo`/`Widget` (`allow_companion_ext == true`)!
    if allow_companion_ext {
        if let Some(owner) = er
            .base
            .strip_suffix(".Companion")
            .or_else(|| er.base.strip_suffix("$Companion"))
        {
            let owner_simple = owner.rsplit('.').next().unwrap_or(owner);
            if recv_names.first().map(|s| s.as_str()) == Some(owner_simple) {
                return Some(0);
            }
        } else if let Some((owner, _comp_name)) = er.base.rsplit_once('.') {
            let owner_simple = owner.rsplit('.').next().unwrap_or(owner);
            if recv_names.first().map(|s| s.as_str()) == Some(owner_simple) {
                if let Some(efid) = ext_file {
                    if let Some(ResolvedTarget::WorkspaceDecl(comp_did)) =
                        resolve_type_target_with_mode(
                            idx,
                            efid,
                            &er.base,
                            None,
                            ResolveMode::Strict,
                        )
                    {
                        if idx.decl(comp_did).kind == DeclKind::CompanionObject {
                            return Some(0);
                        }
                    }
                }
            }
        }
    }
    // Generic / wildcard receiver (`T`, `Any`, `Element`) — lowest priority (rank 2)
    if er_is_wildcard {
        return Some(2);
    }
    None
}

/// Whether a known extension receiver and a known actual receiver are genuinely unrelated.
/// Returns false (keep the binding) whenever either identity is unknown, so the check can only
/// ever remove a provable cross-binding, never an applicable subtype/generic/nullable one.
/// `recv_names` holds the actual receiver's whole supertype hierarchy, so subtypes, generic
/// instantiations and nullability variants are already represented there; typealiases are
/// expanded before this check (`expand_typealias` here, and in `collect_receiver_simple_names`).
fn extension_receiver_unrelated(
    idx: &WorkspaceIndex,
    ext_file: Option<FileId>,
    er: &TypeExpr,
    recv_names: &[String],
    ext_is_wildcard: bool,
) -> bool {
    let resolved = ext_file.and_then(|efid| match resolve_type_target_with_mode(
        idx,
        efid,
        &er.base,
        None,
        ResolveMode::Strict,
    ) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => Some(idx.decl(did).fqn.clone()),
        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => Some(fqn),
        _ => None,
    });
    let ext_fqn = resolved.or_else(|| er.base.contains('.').then(|| er.base.clone()));
    let Some(ext_fqn) = ext_fqn else {
        return false;
    };
    if ext_is_wildcard {
        return false;
    }
    let recv_fqns: Vec<&str> = recv_names
        .iter()
        .map(String::as_str)
        .filter(|n| n.contains('.'))
        .collect();
    if recv_fqns.is_empty() {
        return false;
    }
    // Only workspace identities are authoritative. A binary FQN is a projection of source
    // (Kotlin/JVM mappings, `actual typealias`, synthetic facades), so a binary mismatch is
    // not proof of unrelatedness and must never suppress an applicable binding.
    if !idx.fqn_to_decls.contains_key(&ext_fqn)
        || !recv_fqns.iter().any(|n| idx.fqn_to_decls.contains_key(*n))
    {
        return false;
    }
    !recv_fqns.iter().any(|rn| *rn == ext_fqn)
}

/// Whether `ext_recv_raw` is a bare type parameter declared by the extension itself.
fn extension_receiver_is_type_param(
    idx: &WorkspaceIndex,
    ext_file: Option<FileId>,
    ext_recv_raw: &str,
    er_simple: &str,
) -> bool {
    let Some(efid) = ext_file else {
        return false;
    };
    idx.file(efid).summary.decls.iter().any(|d| {
        d.receiver_type.as_deref() == Some(ext_recv_raw)
            && d.type_params.iter().any(|tp| tp == er_simple)
    })
}

/// True when `t` is a bare type name that resolves to no known workspace or binary type: an
/// unbound generic from an enclosing binary declaration (`TurbineTestContext<T>`), or a type from
/// a dependency that is not indexed. It provides no receiver identity, so extension filtering
/// must treat it as unknown rather than rejecting every candidate.
fn receiver_is_unbound_type_param(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    t: &TypeExpr,
) -> bool {
    if !t.args.is_empty() || t.base.contains('.') || t.base.contains("->") {
        return false;
    }
    t.base
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_uppercase())
        && resolve_type_target_with_mode(idx, file_id, &t.base, enclosing, ResolveMode::Strict)
            .is_none()
}

pub(crate) fn collect_receiver_simple_names(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    rt: &TypeExpr,
) -> Vec<String> {
    // #251: a Kotlin function type is the JVM `FunctionN` interface. Using the normalized
    // simple name lets extensions declared on `((A, B) -> R)` match a `(Int, Int) -> Int`
    // receiver (and keeps `Function2` vs `Function3` overloads apart). Only function types
    // carry `->`, so ordinary receivers avoid formatting the normalized form.
    let primary = if rt.base.contains("->") {
        function_type_simple_name(rt).unwrap_or_else(|| rt.simple_base().to_string())
    } else {
        rt.simple_base().to_string()
    };
    let mut names = vec![primary.clone()];
    let mut push_unique = |s: &str| {
        if !s.is_empty() && s != "Object" && s != "Any" && !names.iter().any(|n| n == s) {
            names.push(s.to_string());
        }
    };
    // Common Kotlin stdlib & Coroutines / Compose receiver supertypes (fast path & when binaries disabled)
    match primary.as_str() {
        "MutableList" => {
            push_unique("List");
            push_unique("MutableCollection");
            push_unique("Collection");
            push_unique("MutableIterable");
            push_unique("Iterable");
        }
        "List" | "ArrayList" => {
            push_unique("Collection");
            push_unique("Iterable");
        }
        "MutableSet" | "HashSet" | "LinkedHashSet" => {
            push_unique("Set");
            push_unique("MutableCollection");
            push_unique("Collection");
            push_unique("MutableIterable");
            push_unique("Iterable");
        }
        "Set" => {
            push_unique("Collection");
            push_unique("Iterable");
        }
        "Collection" | "MutableCollection" => {
            push_unique("Iterable");
        }
        "MutableMap" | "HashMap" | "LinkedHashMap" => {
            push_unique("Map");
        }
        "String" | "StringBuilder" => {
            push_unique("CharSequence");
        }
        "MutableStateFlow" => {
            push_unique("StateFlow");
            push_unique("MutableSharedFlow");
            push_unique("SharedFlow");
            push_unique("Flow");
        }
        "StateFlow" | "SharedFlow" | "MutableSharedFlow" => {
            push_unique("Flow");
        }
        _ => {}
    }

    // Walk full transitive workspace AND binary supertypes/interfaces (bounded to 32 hops)!
    let mut ws_visited: FxHashSet<DeclId> = FxHashSet::default();
    let mut bin_visited: FxHashSet<String> = FxHashSet::default();
    let mut ws_queue: Vec<DeclId> = Vec::new();
    let mut bin_queue: Vec<String> = Vec::new();

    match resolve_type_target_with_mode(idx, file_id, &rt.base, enclosing, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => ws_queue.push(did),
        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push(fqn),
        _ => {}
    }

    let mut steps = 0usize;
    while steps < 32 {
        if let Some(did) = ws_queue.pop() {
            if !ws_visited.insert(did) {
                continue;
            }
            steps += 1;
            let d = idx.decl(did);
            push_unique(&d.name);
            // A typealias' own FQN is not its identity; the expanded target is queued below.
            if d.kind != DeclKind::TypeAlias {
                push_unique(&d.fqn);
            }
            if d.kind == DeclKind::TypeAlias {
                if let Some(ref rhs) = d.return_type {
                    let rhs_base = TypeExpr::parse(rhs).base;
                    match resolve_type_target_with_mode(
                        idx,
                        did.file,
                        &rhs_base,
                        d.parent_idx,
                        ResolveMode::Strict,
                    ) {
                        Some(ResolvedTarget::WorkspaceDecl(td)) => ws_queue.push(td),
                        Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push(fqn),
                        _ => {}
                    }
                }
            }
            for sup in &d.supertypes {
                let sup_base = TypeExpr::parse(sup).base;
                match resolve_type_target_with_mode(
                    idx,
                    did.file,
                    &sup_base,
                    d.parent_idx,
                    ResolveMode::Strict,
                ) {
                    Some(ResolvedTarget::WorkspaceDecl(sd)) => ws_queue.push(sd),
                    Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push(fqn),
                    _ => {
                        push_unique(sup_base.rsplit('.').next().unwrap_or(&sup_base));
                        if sup_base.contains('.') {
                            push_unique(&sup_base);
                        }
                    }
                }
            }
        } else if let Some(fqn) = bin_queue.pop() {
            if !bin_visited.insert(fqn.clone()) {
                continue;
            }
            steps += 1;
            if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
                push_unique(&cls.simple_name);
                push_unique(&cls.fqn);
                if let Some(ref sup) = cls.super_fqn {
                    push_unique(sup.rsplit('.').next().unwrap_or(sup));
                    push_unique(sup);
                    bin_queue.push(sup.clone());
                }
                for iface in &cls.interfaces {
                    push_unique(iface.rsplit('.').next().unwrap_or(iface));
                    push_unique(iface);
                    bin_queue.push(iface.clone());
                }
            }
        } else {
            break;
        }
    }
    names
}

#[allow(clippy::too_many_arguments)]
fn resolve_extension_by_name(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    recv_type: Option<&TypeExpr>,
    name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    strict_import: bool,
    allow_companion_ext: bool,
    mode: ResolveMode,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    // A receiver type that is only an unbound type parameter (`T` from an enclosing binary
    // generic lambda) carries no usable identity. Filtering extensions by it would reject the
    // very extension that binds the lambda's own receiver, so in Lenient mode treat it as the
    // unknown receiver it is (Strict mode keeps the literal name for rename safety).
    let recv_type = if mode == ResolveMode::Lenient
        && recv_type.is_some_and(|t| receiver_is_unbound_type_param(idx, file_id, from_enclosing, t))
    {
        None
    } else {
        recv_type
    };
    // #336: an aliased import (`import p1.alias as renamed`) makes the extension callable
    // under the alias, but `extension_by_name` is keyed by the declared name only.
    let mut cands: Vec<DeclId> = idx
        .extension_by_name
        .get(name)
        .map(|c| c.to_vec())
        .unwrap_or_default();
    for imp in &file.summary.imports {
        if imp.is_wildcard || imp.alias.as_deref() != Some(name) {
            continue;
        }
        let Some((_, last)) = imp.path.rsplit_once('.') else {
            continue;
        };
        let Some(decls) = idx.extension_by_name.get(last) else {
            continue;
        };
        for &cid in decls {
            if idx.decl(cid).fqn == imp.path && !cands.contains(&cid) {
                cands.push(cid);
            }
        }
    }
    if cands.is_empty() {
        return None;
    }
    // These are only needed for receiver-typed / member extensions. Compute them lazily so
    // plain top-level extension lookups do not walk the enclosing-type chain on every call.
    let mut recv_names: Option<Option<Vec<String>>> = None;
    let mut scope_chains: Option<(Vec<DeclId>, Vec<DeclId>)> = None;
    let mut implicit_dispatch: Option<Vec<DeclId>> = None;

    let mut matching: Vec<(DeclId, u8, bool)> = Vec::new();
    for cid in cands {
        if !is_decl_visible_from(idx, file_id, from_enclosing, cid) {
            continue;
        }
        let d = idx.decl(cid);
        let df = idx.file(cid.file);

        // Member extensions declared inside a class/interface (`class HostA { fun Target.fmt() }`)
        // are ONLY in scope when `HostA` (or a subclass of `HostA`) is an enclosing instance dispatch
        // receiver — NEVER leak them into unrelated classes like `HostB`!
        // Member extensions inside an `object` or `companion object` are in dispatch scope inside
        // that object (or the companion's owning class) AND importable via `import pkg.Helpers.*`!
        let mut is_in_dispatch_scope = false;
        let mut owner_fqn_for_wildcard: Option<&str> = None;
        if let Some(pidx) = d.parent_idx {
            let owner = DeclId {
                file: cid.file,
                idx: pidx,
            };
            let owner_decl = idx.decl(owner);
            if matches!(
                owner_decl.kind,
                DeclKind::Object | DeclKind::CompanionObject
            ) {
                let (_, all_enc_types) = scope_chains.get_or_insert_with(|| {
                    (
                        enclosing_instance_type_chain(idx, file_id, from_enclosing),
                        enclosing_type_chain(idx, file_id, from_enclosing),
                    )
                });
                owner_fqn_for_wildcard = Some(owner_decl.fqn.as_str());
                let comp_host = if owner_decl.kind == DeclKind::CompanionObject {
                    owner_decl.parent_idx.map(|hi| DeclId {
                        file: cid.file,
                        idx: hi,
                    })
                } else {
                    None
                };
                let in_lexical = all_enc_types.iter().any(|&enc| {
                    enc == owner || comp_host == Some(enc) || is_subtype_of(idx, enc, owner)
                });
                let in_implicit = !in_lexical
                    && implicit_dispatch
                        .get_or_insert_with(|| {
                            implicit_receiver_dispatch_owners(
                                idx, file_id, from_enclosing, at_byte, mode,
                            )
                        })
                        .iter()
                        .any(|&recv| recv == owner || is_subtype_of(idx, recv, owner));
                if in_lexical || in_implicit {
                    is_in_dispatch_scope = true;
                }
            } else if !owner_decl.kind.is_type() && owner_decl.kind != DeclKind::EnumEntry {
                // #227: a local extension (`fun use() { fun Target.fmt() {} }`) is owned by a
                // non-type lexical scope. It is in dispatch scope only inside that scope.
                if !enclosing_decl_chain_contains(idx, file_id, from_enclosing, owner) {
                    continue;
                }
                is_in_dispatch_scope = true;
            } else {
                let (inst_chain, _) = scope_chains.get_or_insert_with(|| {
                    (
                        enclosing_instance_type_chain(idx, file_id, from_enclosing),
                        enclosing_type_chain(idx, file_id, from_enclosing),
                    )
                });
                let mut in_scope = inst_chain
                    .iter()
                    .any(|&enc| enc == owner || is_subtype_of(idx, enc, owner));
                // #228: member extensions of an implicit receiver (`with(h) { ... }`,
                // `h.apply { ... }`, `Host.() -> Unit`, `fun Host.ext()`) are in dispatch scope
                // exactly like member extensions of a lexically enclosing class.
                if !in_scope {
                    in_scope = implicit_dispatch
                        .get_or_insert_with(|| {
                            implicit_receiver_dispatch_owners(
                                idx, file_id, from_enclosing, at_byte, mode,
                            )
                        })
                        .iter()
                        .any(|&recv| recv == owner || is_subtype_of(idx, recv, owner));
                }
                if !in_scope {
                    continue;
                }
                is_in_dispatch_scope = true;
            }
        }

        let mut match_rank = 0u8;
        if let Some(ext_recv) = d.receiver_type.as_ref() {
            let rnames = recv_names
                .get_or_insert_with(|| {
                    recv_type.map(|t| collect_receiver_simple_names(idx, file_id, from_enclosing, t))
                })
                .as_ref();
            if let Some(rnames) = rnames {
                let Some(rank) = ext_receiver_matches(
                    idx,
                    Some(cid.file),
                    ext_recv,
                    rnames,
                    allow_companion_ext,
                ) else {
                    continue;
                };
                match_rank = rank;
            }
        }
        if strict_import && !is_in_dispatch_scope {
            let imported = file.summary.imports.iter().any(|imp| {
                imp.path == d.fqn
                    || (imp.is_wildcard
                        && (imp.path == df.summary.package
                            || owner_fqn_for_wildcard == Some(imp.path.as_str())))
            });
            let same_pkg = df.summary.package == file.summary.package && d.parent_idx.is_none();
            if !imported && !same_pkg {
                continue;
            }
        }
        matching.push((cid, match_rank, is_in_dispatch_scope));
    }

    // When the receiver type is unknown, Strict mode must not bind an arbitrary same-name
    // extension among several distinct receiver types (would cross unrelated symbols on rename).
    // `recv_names` is `Some(None)` once a receiver-typed candidate was seen, so testing
    // `recv_names.is_none()` would never fire afterwards; the receiver's knownness is exactly
    // `recv_type.is_some()`.
    if mode == ResolveMode::Strict && recv_type.is_none() {
        let mut recv_bases: FxHashSet<String> = FxHashSet::default();
        for &(cid, _, _) in &matching {
            if let Some(ref rt) = idx.decl(cid).receiver_type {
                recv_bases.insert(TypeExpr::parse(rt).simple_base().to_string());
            }
        }
        if recv_bases.len() > 1 {
            // Arity can still make the choice unambiguous (`v.tag()` with only a 0-arg
            // `T.tag` and a 1-arg `String.tag`): keep that one instead of rejecting.
            let exact: Vec<DeclId> = matching
                .iter()
                .filter(|(d, _, _)| arg_count_penalty(idx.decl(*d), arg_count) == 0)
                .map(|(d, _, _)| *d)
                .collect();
            if exact.len() == 1 {
                matching.retain(|(d, _, _)| *d == exact[0]);
            } else {
                return None;
            }
        }
    }

    matching.sort_by_key(|&(d, match_rank, in_dispatch)| {
        let df = idx.file(d.file);
        let decl = idx.decl(d);
        let explicit_import = file
            .summary
            .imports
            .iter()
            .any(|imp| !imp.is_wildcard && imp.path == decl.fqn);
        let star_import = file
            .summary
            .imports
            .iter()
            .any(|imp| imp.is_wildcard && imp.path == df.summary.package);
        let same_pkg = df.summary.package == file.summary.package && decl.parent_idx.is_none();
        // Kotlin's scope chain for extensions: explicit import < same package < star import
        // < default import (#339). A single `imported` bit used to rank a star import above a
        // same-package declaration, inverting the two.
        let scope_rank = if explicit_import {
            0u8
        } else if same_pkg {
            1
        } else if star_import {
            2
        } else {
            3
        };
        let vis_rank = idx.project.module_rank(file.module_id, df.module_id);
        let arity_penalty = arg_count_penalty(decl, arg_count);
        let named_missing = named_missing_required(decl, arg_hints);
        let defaults_penalty = arity_default_penalty_with_hints(decl, arg_count, arg_hints);
        // A call `c.isDark()` is never satisfied by a non-callable extension property when a
        // same-named extension function is available.
        let callable_rank = if arg_count.is_some() {
            match decl.kind {
                DeclKind::Function | DeclKind::Constructor => 0u8,
                DeclKind::Property | DeclKind::Field => 2,
                _ => 1,
            }
        } else {
            0
        };
        (
            arity_penalty > 0,
            !in_dispatch,
            match_rank,
            callable_rank,
            scope_rank,
            arity_penalty,
            named_missing,
            defaults_penalty,
            arg_type_penalty(idx, file.id, d.file, decl, arg_hints),
            vis_rank,
        )
    });

    matching.first().map(|&(d, _, _)| d)
}

/// Collect binary class FQNs currently in dispatch scope at `(from_enclosing, at_byte)`:
/// 1. Enclosing extension function receiver (`fun RowScope.Demo() { Modifier.weight(1f) }`)
/// 2. Enclosing trailing-lambda receiver scopes (`Row { Modifier.weight(1f) }`, `Box { Modifier.align(...) }`,
///    or workspace functions taking `RowScope.() -> Unit`)
/// 3. Binary supertypes of enclosing workspace classes (`class MyScope : RowScope { ... }`)
pub(crate) fn enclosing_binary_dispatch_scopes(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for ty in enclosing_implicit_receiver_types(idx, file_id, from_enclosing, at_byte, mode) {
        let ty = expand_typealias(idx, file_id, &ty, from_enclosing, mode, 0);
        match resolve_type_target_with_mode(idx, file_id, &ty.base, from_enclosing, mode) {
            Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                if !scopes.contains(&fqn) {
                    scopes.push(fqn);
                }
            }
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                for bfqn in collect_binary_supertypes(idx, did, mode) {
                    if !scopes.contains(&bfqn) {
                        scopes.push(bfqn);
                    }
                }
            }
            _ => {}
        }
    }

    // Binary supertypes of enclosing instance types (`class MyScope : RowScope`)
    for enc in enclosing_instance_type_chain(idx, file_id, from_enclosing) {
        for bfqn in collect_binary_supertypes(idx, enc, mode) {
            if !scopes.contains(&bfqn) {
                scopes.push(bfqn);
            }
        }
    }
    scopes
}

/// Rank a binary context receiver type against a dispatch-scope owner FQN.
///
/// Context receivers are ordinary types (`context(Logger)`, `context(RowScope)`), so the
/// existing receiver matcher handles generics, nullability and supertypes once the owner's
/// simple-name hierarchy is supplied. Returns `None` when the context type is unrelated.
fn binary_context_receiver_rank(
    idx: &WorkspaceIndex,
    owner_fqn: &str,
    context_type: &str,
) -> Option<u8> {
    let er = TypeExpr::parse(context_type);
    if er.base == owner_fqn {
        return Some(0);
    }
    let mut names: Vec<String> = Vec::new();
    let mut queue = vec![owner_fqn.to_string()];
    let mut seen = rustc_hash::FxHashSet::default();
    while let Some(fqn) = queue.pop() {
        if !seen.insert(fqn.clone()) {
            continue;
        }
        let simple = fqn.rsplit('.').next().unwrap_or(&fqn).to_string();
        if !names.contains(&simple) {
            names.push(simple);
        }
        if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
            if let Some(sup) = &cls.super_fqn {
                queue.push(sup.clone());
            }
            queue.extend(cls.interfaces.iter().cloned());
        }
    }
    ext_receiver_matches(idx, None, context_type, &names, false)
}

/// Best binary FileFacade context-receiver function/property callable from the implicit
/// dispatch scopes at `(from_enclosing, at_byte)` (`with(logger) { log() }`, `logger.run { }`,
/// a `context(Logger)` body). Context parameters are implicit JVM parameters, so they are
/// matched against the same dispatch scopes as member extensions rather than `receiver_type`.
#[allow(clippy::too_many_arguments)]
fn binary_context_member_in_dispatch_scope<'a>(
    idx: &'a WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    mode: ResolveMode,
) -> Option<(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)> {
    let hits = idx.binary.lookup_facade_by_name(name);
    if !hits
        .iter()
        .any(|(_, m)| !m.context_receiver_types.is_empty())
    {
        return None;
    }
    let scopes = enclosing_binary_dispatch_scopes(idx, file_id, from_enclosing, at_byte, mode);
    let mut best: Option<(
        u32,
        u8,
        u32,
        bool,
        usize,
        (&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember),
    )> = None;
    for (ci, (cls, mem)) in hits.iter().copied().enumerate() {
        if mem.context_receiver_types.is_empty() {
            continue;
        }
        // A context element can match any enclosing scope; keep the strongest (exact type
        // before supertype, generic last) across all of them. EVERY element must match:
        // `context(Logger, Db) fun save()` is not callable from `with(logger) { }` alone.
        let mut matched = vec![false; mem.context_receiver_types.len()];
        let mut scope_rank: Option<u8> = None;
        for scope in &scopes {
            for (i, ctx) in mem.context_receiver_types.iter().enumerate() {
                if let Some(r) = binary_context_receiver_rank(idx, scope, ctx) {
                    matched[i] = true;
                    scope_rank = Some(scope_rank.map_or(r, |prev| prev.min(r)));
                }
            }
        }
        if matched.iter().any(|m| !m) {
            continue;
        }
        let Some(scope_rank) = scope_rank else {
            continue;
        };
        let key = (
            binary_arity_penalty(mem, arg_count),
            scope_rank,
            binary_arg_type_penalty_ex(idx, None, mem, arg_hints, &[]),
            mem.is_method(),
            ci,
        );
        if best.as_ref().map_or(true, |b| key < (b.0, b.1, b.2, b.3, b.4)) {
            best = Some((key.0, key.1, key.2, key.3, key.4, (cls, mem)));
        }
    }
    best.map(|b| b.5)
}

fn push_receiver_type(out: &mut Vec<TypeExpr>, ty: TypeExpr) {
    if ty.base.trim().is_empty() {
        return;
    }
    let formatted = ty.format();
    if !out.iter().any(|t| t.format() == formatted) {
        out.push(ty);
    }
}

thread_local! {
    /// Receivers of already-resolved enclosing DSL builders, pushed while a nested builder's
    /// callee is resolved. The re-entrant implicit-scope computation reads the innermost frame
    /// instead of aborting, so `outer { mid { inner { ... } } }` resolves each level against the
    /// receivers of the levels around it (#484).
    static EXTRA_IMPLICIT_RECEIVERS: std::cell::RefCell<Vec<Vec<TypeExpr>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

struct ExtraImplicitReceiversGuard;

impl ExtraImplicitReceiversGuard {
    fn push(extra: Vec<TypeExpr>) -> Self {
        EXTRA_IMPLICIT_RECEIVERS.with(|s| s.borrow_mut().push(extra));
        Self
    }
}

impl Drop for ExtraImplicitReceiversGuard {
    fn drop(&mut self) {
        EXTRA_IMPLICIT_RECEIVERS.with(|s| {
            s.borrow_mut().pop();
        });
    }
}

fn current_extra_implicit_receivers() -> Option<Vec<TypeExpr>> {
    EXTRA_IMPLICIT_RECEIVERS.with(|s| s.borrow().last().cloned())
}

fn has_extra_implicit_receivers() -> bool {
    EXTRA_IMPLICIT_RECEIVERS.with(|s| !s.borrow().is_empty())
}

/// Canonicalize a receiver type to its workspace/binary FQN when possible so that scopes from
/// different lexical forms (`Builder`, `probe.Builder`) deduplicate and lookup directly.
fn normalize_receiver_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    ty: TypeExpr,
    enclosing: Option<u32>,
    mode: ResolveMode,
) -> TypeExpr {
    match resolve_type_target_with_mode(idx, file_id, &ty.base, enclosing, mode) {
        Some(ResolvedTarget::WorkspaceDecl(did)) if idx.decl(did).kind.is_type() => TypeExpr {
            base: idx.decl(did).fqn.clone(),
            ..ty
        },
        Some(ResolvedTarget::BinarySymbol {
            fqn,
            member_name: None,

            ..}) => TypeExpr { base: fqn, ..ty },
        _ => ty,
    }
}

/// Innermost-first receiver types introduced by enclosing lambdas (`x.apply { }`,
/// `with(x) { }`, `build { }`, Compose builders) and by lambdas whose receiver is declared in
/// the function type of the parameter/property they are bound to.
pub(crate) fn enclosing_lambda_receiver_types(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Vec<TypeExpr> {
    enclosing_lambda_receiver_types_matching(idx, file_id, from_enclosing, at_byte, mode, None)
}

/// Receiver types of enclosing lambdas whose implicit label (the callee name) is `label`,
/// innermost first. `this@parZip` inside `parZip { ... }` is the lambda's receiver (#312).
fn enclosing_labeled_lambda_receiver_types(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: u32,
    mode: ResolveMode,
    label: &str,
) -> Vec<TypeExpr> {
    enclosing_lambda_receiver_types_matching(
        idx,
        file_id,
        from_enclosing,
        Some(at_byte),
        mode,
        Some(label),
    )
}

fn enclosing_lambda_receiver_types_matching(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
    label_filter: Option<&str>,
) -> Vec<TypeExpr> {
    let _reentrancy = ResolutionReentrancyGuard::enter();
    use std::cell::Cell;
    thread_local! {
        static IN_LAMBDA_RECEIVER_SCOPES: Cell<bool> = const { Cell::new(false) };
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            IN_LAMBDA_RECEIVER_SCOPES.with(|c| c.set(false));
        }
    }
    if IN_LAMBDA_RECEIVER_SCOPES.with(|c| c.replace(true)) {
        return Vec::new();
    }
    let _guard = Guard;
    let mut out: Vec<TypeExpr> = Vec::new();
    if let Some(byte) = at_byte {
        let file = idx.file(file_id);
        enum LambdaScope<'a> {
            Call {
                chain: &'a [String],
                arg_index: Option<usize>,
                arg_name: Option<&'a str>,
            },
            Declared(&'a str),
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum LazyScopeKind {
            List,
            Grid,
            Staggered,
        }
        fn lazy_scope_kind(scope: &LambdaScope) -> Option<LazyScopeKind> {
            let LambdaScope::Call { chain, .. } = scope else {
                return None;
            };
            match chain.last().map(|c| c.as_str()) {
                Some("LazyColumn" | "LazyRow") => Some(LazyScopeKind::List),
                Some("LazyVerticalGrid" | "LazyHorizontalGrid") => Some(LazyScopeKind::Grid),
                Some("LazyVerticalStaggeredGrid" | "LazyHorizontalStaggeredGrid") => {
                    Some(LazyScopeKind::Staggered)
                }
                _ => None,
            }
        }
        let mut lambdas: Vec<(u32, u32, LambdaScope)> = Vec::new();
        for lb in &file.summary.locals {
            if !lb.scope_span.contains_byte(byte) {
                continue;
            }
            let scope = match &lb.init_hint {
                Some(InitExprHint::LambdaParam {
                    callee_chain,
                    arg_index,
                    arg_name,
                    ..
                }) => LambdaScope::Call {
                    chain: callee_chain.as_slice(),
                    arg_index: *arg_index,
                    arg_name: arg_name.as_deref(),
                },
                Some(InitExprHint::LambdaReceiver { type_text }) => {
                    LambdaScope::Declared(type_text.as_str())
                }
                _ => continue,
            };
            if let Some(label) = label_filter {
                match &scope {
                    LambdaScope::Call { chain, .. }
                        if chain.last().map(|s| s.as_str()) == Some(label) => {}
                    _ => continue,
                }
            }
            let same = |other: &LambdaScope| match (other, &scope) {
                (
                    LambdaScope::Call {
                        chain: c1,
                        arg_index: i1,
                        arg_name: n1,
                    },
                    LambdaScope::Call {
                        chain: c2,
                        arg_index: i2,
                        arg_name: n2,
                    },
                ) => c1 == c2 && i1 == i2 && n1 == n2,
                (LambdaScope::Declared(t1), LambdaScope::Declared(t2)) => t1 == t2,
                _ => false,
            };
            if !lambdas
                .iter()
                .any(|(len, _, other)| *len == lb.scope_span.len() && same(other))
            {
                lambdas.push((lb.scope_span.len(), lb.scope_span.start_byte, scope));
            }
        }
        lambdas.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        // The nearest enclosing lazy builder decides which item scope `item { }` introduces:
        // `LazyColumn` -> LazyItemScope, `LazyVerticalGrid` -> LazyGridItemScope, staggered
        // grids -> LazyStaggeredGridItemScope. A list-only member must never leak into a grid
        // item lambda (and vice versa).
        let spans: Vec<(u32, u32)> = lambdas
            .iter()
            .map(|(len, start, _)| (*start, start.saturating_add(*len)))
            .collect();
        let lazy_kinds: Vec<Option<LazyScopeKind>> =
            lambdas.iter().map(|(_, _, scope)| lazy_scope_kind(scope)).collect();
        let enclosing_lazy: Vec<Option<LazyScopeKind>> = (0..lambdas.len())
            .map(|i| {
                let (start, end) = spans[i];
                (0..lambdas.len())
                    .filter(|&j| {
                        j != i
                            && lazy_kinds[j].is_some()
                            && spans[j].0 <= start
                            && spans[j].1 >= end
                            && lambdas[j].0 > lambdas[i].0
                    })
                    .min_by_key(|&j| lambdas[j].0)
                    .and_then(|j| lazy_kinds[j])
            })
            .collect();
        for (lambda_idx, (_, lambda_start, scope)) in lambdas.into_iter().enumerate() {
            // Outer-to-inner: every callee at this level is resolved with the receivers of the
            // already-processed enclosing builders available as implicit dispatch scopes.
            let _extra = ExtraImplicitReceiversGuard::push(out.clone());
            let mut level: Vec<TypeExpr> = Vec::new();
            'level: {
            let (cc, arg_index, arg_name) = match scope {
                LambdaScope::Declared(type_text) => {
                    push_lambda_receiver_from_type_text(
                        idx,
                        &mut level,
                        type_text,
                        file_id,
                        from_enclosing,
                        mode,
                    );
                    break 'level;
                }
                LambdaScope::Call {
                    chain,
                    arg_index,
                    arg_name,
                } => (chain, arg_index, arg_name),
            };
            let Some(callee) = cc.last().map(|s| s.as_str()) else {
                break 'level;
            };
            // 1a. Scope functions `x.apply { ... }` / `x.run { ... }` (workspace and binary receivers)
            if matches!(callee, "apply" | "run") && cc.len() >= 2 {
                if let Some(rty) = infer_chain_type_with_mode(
                    idx,
                    file_id,
                    &cc[..cc.len() - 1],
                    byte,
                    from_enclosing,
                    mode,
                    0,
                ) {
                    push_receiver_type(
                        &mut level,
                        normalize_receiver_type(idx, file_id, rty, from_enclosing, mode),
                    );
                }
                break 'level;
            }
            // 1a-bis. `with(x) { ... }`: receiver is the first argument, not the callee chain.
            if callee == "with" {
                if let Some(rty) =
                    infer_with_receiver_type(idx, file_id, lambda_start, from_enclosing, mode)
                {
                    push_receiver_type(
                        &mut level,
                        normalize_receiver_type(idx, file_id, rty, from_enclosing, mode),
                    );
                }
                break 'level;
            }
            // 1b. Workspace functions taking a receiver lambda (`fun Row(content: BoxScope.() -> Unit)`,
            // `boxHost.scoped { ... }`, `NullableRowWrapper { ... }`) — checked BEFORE hardcoded
            // Compose names so a local/workspace `Row` never gets shadowed by Compose's `RowScope`!
            let synth = IdentOccurrence {
                name: (callee.to_string()).into(),
                span: TextSpan {
                    start_byte: byte,
                    end_byte: byte,
                    ..TextSpan::default()
                },
                kind: if cc.len() > 1 {
                    OccKind::MemberCall
                } else {
                    OccKind::Call
                },
                qualifier_chain: (cc[..cc.len() - 1].to_vec()).into(),
                enclosing_decl: from_enclosing,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            };
            let mut workspace_callee = false;
            let mut binary_pushed_receiver = false;
            match resolve_occurrence_with_mode(idx, file_id, &synth, mode) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    workspace_callee = true;
                    let d = idx.decl(did);
                    let param_ty = select_lambda_param_type(d, arg_index, arg_name)
                        .or_else(|| if d.params.is_empty() { d.return_type.clone() } else { None });
                    if let Some(pty) = param_ty {
                        let pty = substitute_lambda_param_type(
                            idx,
                            file_id,
                            from_enclosing,
                            Some(byte),
                            mode,
                            out.first(),
                            did,
                            &pty,
                            lambda_start,
                        );
                        push_lambda_receiver_from_type_text(
                            idx,
                            &mut level,
                            &pty,
                            did.file,
                            d.parent_idx,
                            mode,
                        );
                    }
                }
                Some(ResolvedTarget::LocalVar {
                    file,
                    binding_idx,
                    ..
                }) => {
                    if let Some(lb) = idx.file(file).summary.locals.get(binding_idx) {
                        if let Some(dt) = lb.declared_type.as_deref() {
                            push_lambda_receiver_from_type_text(
                                idx,
                                &mut level,
                                dt,
                                file,
                                from_enclosing,
                                mode,
                            );
                        }
                    }
                }
                Some(ResolvedTarget::NamedParam {
                    decl, param_name, ..
                }) => {
                    let d = idx.decl(decl);
                    if let Some(p) = d.params.iter().find(|p| p.name == param_name) {
                        if let Some(pty) = p.type_ref.as_deref() {
                            push_lambda_receiver_from_type_text(
                                idx,
                                &mut level,
                                pty,
                                decl.file,
                                d.parent_idx,
                                mode,
                            );
                        }
                    }
                }
                Some(ResolvedTarget::BinarySymbol {
                    fqn,
                    member_name: Some(mname),

                    ..}) => {
                    // Dynamically inspect decoded `@ExtensionFunctionType` receiver on binary DSL builders
                    // (works for ALL third-party/custom AAR/JAR DSL builders, not just hardcoded Compose!)
                    if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
                        let mut cands: Vec<&knav_binary::BinaryMember> = cls
                            .members
                            .iter()
                            .filter(|m| m.is_method() && &*m.name == mname)
                            .collect();
                        if cls.kind == knav_binary::BinaryClassKind::FileFacade {
                            for (fcls, fmem) in
                                idx.binary.lookup_facade_member(&cls.package, &mname)
                            {
                                if fcls.fqn != cls.fqn && fmem.is_method() {
                                    cands.push(fmem);
                                }
                            }
                        }
                        for m in cands {
                            if let Some(ty) =
                                select_binary_lambda_param_type(m, arg_index, arg_name)
                            {
                                let expanded = expand_typealias(
                                    idx,
                                    file_id,
                                    &TypeExpr::parse(&ty),
                                    from_enclosing,
                                    mode,
                                    0,
                                );
                                for lrecv in expanded.function_receiver_types() {
                                    push_receiver_type(
                                        &mut level,
                                        normalize_receiver_type(
                                            idx,
                                            file_id,
                                            lrecv,
                                            from_enclosing,
                                            mode,
                                        ),
                                    );
                                    binary_pushed_receiver = true;
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
            if workspace_callee || binary_pushed_receiver {
                break 'level;
            }
            // 1c. Well-known Jetpack Compose layout / lazy / animation binary scope builders
            let compose_scope = match callee {
                "Row" => Some("androidx.compose.foundation.layout.RowScope"),
                "Column" => Some("androidx.compose.foundation.layout.ColumnScope"),
                "Box" | "PullToRefreshBox" => Some("androidx.compose.foundation.layout.BoxScope"),
                "BoxWithConstraints" => {
                    Some("androidx.compose.foundation.layout.BoxWithConstraintsScope")
                }
                "FlowRow" => Some("androidx.compose.foundation.layout.FlowRowScope"),
                "FlowColumn" => Some("androidx.compose.foundation.layout.FlowColumnScope"),
                "LazyColumn" | "LazyRow" => Some("androidx.compose.foundation.lazy.LazyListScope"),
                "LazyVerticalGrid" | "LazyHorizontalGrid" => {
                    Some("androidx.compose.foundation.lazy.grid.LazyGridScope")
                }
                "LazyVerticalStaggeredGrid" | "LazyHorizontalStaggeredGrid" => {
                    Some("androidx.compose.foundation.lazy.staggeredgrid.LazyStaggeredGridScope")
                }
                "item" | "items" | "itemsIndexed" => Some(match enclosing_lazy[lambda_idx] {
                    Some(LazyScopeKind::Grid) => {
                        "androidx.compose.foundation.lazy.grid.LazyGridItemScope"
                    }
                    Some(LazyScopeKind::Staggered) => {
                        "androidx.compose.foundation.lazy.staggeredgrid.LazyStaggeredGridItemScope"
                    }
                    _ => "androidx.compose.foundation.lazy.LazyItemScope",
                }),
                "stickyHeader" => Some("androidx.compose.foundation.lazy.LazyItemScope"),
                "AnimatedVisibility" => Some("androidx.compose.animation.AnimatedVisibilityScope"),
                "AnimatedContent" => Some("androidx.compose.animation.AnimatedContentScope"),
                // Only `NavigationBar`/`BottomAppBar` take a `RowScope` content lambda;
                // `TabRow`/`ScrollableTabRow` do not (#441).
                "NavigationBar" | "BottomAppBar" => {
                    Some("androidx.compose.foundation.layout.RowScope")
                }
                _ => None,
            };
            if let Some(sfqn) = compose_scope {
                push_receiver_type(&mut level, TypeExpr::parse(sfqn));
            }
            }
            // Receivers of this (inner) level precede the accumulated outer ones.
            let mut merged = level;
            for ty in out.drain(..) {
                push_receiver_type(&mut merged, ty);
            }
            out = merged;
        }
    }

    out
}

/// The ordered list of implicit receiver types in scope at `at_byte`, innermost first:
/// trailing-lambda receivers (`build { }`, `x.apply { }`, `x.run { }`, `with(x) { }`, Compose
/// layout/lazy builders), the enclosing extension receiver, and context parameters/receivers.
/// This is the single source of truth for implicit dispatch scopes (member lookup, member
/// extensions and completion).
pub(crate) fn enclosing_implicit_receiver_types(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Vec<TypeExpr> {
    let _reentrancy = ResolutionReentrancyGuard::enter();
    use std::cell::Cell;
    thread_local! {
        static IN_IMPLICIT_RECEIVER_SCOPES: Cell<bool> = const { Cell::new(false) };
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            IN_IMPLICIT_RECEIVER_SCOPES.with(|c| c.set(false));
        }
    }
    if IN_IMPLICIT_RECEIVER_SCOPES.with(|c| c.replace(true)) {
        // Re-entrant resolution from a nested DSL builder: the outer receivers were passed
        // explicitly by the enclosing frame, so return them instead of aborting (#484).
        return current_extra_implicit_receivers().unwrap_or_default();
    }
    let _guard = Guard;

    let region = implicit_scope_region(idx, file_id, from_enclosing, at_byte, mode);
    // A nested DSL resolution frame provides outer receivers explicitly; its answers depend on
    // that frame, so they must never be memoized in the request cache (#484).
    let extra = current_extra_implicit_receivers();
    let cacheable = extra.is_none();
    if cacheable {
        if let Some(hit) = RESOLVE_SESSION_CACHE.with(|c| {
            c.borrow()
                .as_ref()
                .and_then(|m| m.implicit_scopes.get(&region).cloned())
        }) {
            #[cfg(test)]
            IMPLICIT_SCOPE_HITS.with(|c| c.set(c.get() + 1));
            return hit;
        }
    }

    let mut out: Vec<TypeExpr> = extra.unwrap_or_default();

    // 1. Enclosing lambda scopes covering `at_byte` (innermost first!)
    out.extend(enclosing_lambda_receiver_types(
        idx,
        file_id,
        from_enclosing,
        at_byte,
        mode,
    ));

    // 2. Enclosing extension function receiver (`@Composable fun RowScope.Demo()`)
    if let Some(ext_recv) = enclosing_extension_receiver(idx, file_id, from_enclosing) {
        push_receiver_type(
            &mut out,
            normalize_receiver_type(
                idx,
                file_id,
                TypeExpr::parse(&ext_recv),
                from_enclosing,
                mode,
            ),
        );
    }

    // 3. Context parameters (`context(c: Ctx)`) and legacy context receivers (`context(Ctx)`)
    collect_context_receiver_types(idx, file_id, from_enclosing, at_byte, mode, &mut out);

    if cacheable {
        RESOLVE_SESSION_CACHE.with(|c| {
            if let Some(session) = c.borrow_mut().as_mut() {
                #[cfg(test)]
                IMPLICIT_SCOPE_COMPUTES.with(|n| n.set(n.get() + 1));
                session.implicit_scopes.insert(region, out.clone());
            }
        });
    }
    out
}

/// Workspace types that are implicit dispatch receivers at `at_byte`: lambda receivers
/// (`with(x)`, `x.apply/run`, `Builder.() -> Unit`), the enclosing extension receiver and context
/// receivers, resolved to their workspace declarations. Used to keep member extensions of those
/// receivers in dispatch scope (#228).
fn implicit_receiver_dispatch_owners(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Vec<DeclId> {
    let mut out: Vec<DeclId> = Vec::new();
    for ty in enclosing_implicit_receiver_types(idx, file_id, from_enclosing, at_byte, mode) {
        let ty = expand_typealias(idx, file_id, &ty, from_enclosing, mode, 0);
        if let Some(ResolvedTarget::WorkspaceDecl(did)) =
            resolve_type_target_with_mode(idx, file_id, &ty.base, from_enclosing, mode)
        {
            if idx.decl(did).kind.is_type() && !out.contains(&did) {
                out.push(did);
            }
        }
    }
    out
}

/// Simple-name sets of every implicit receiver in scope at `at_byte`, innermost first:
/// lambda / extension / context receivers plus enclosing class instance (dispatch) receivers.
fn implicit_receiver_name_sets(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut push = |names: Vec<String>| {
        if !names.is_empty() && !out.iter().any(|n| n == &names) {
            out.push(names);
        }
    };
    for rt in enclosing_implicit_receiver_types(idx, file_id, from_enclosing, at_byte, mode) {
        push(collect_receiver_simple_names(
            idx,
            file_id,
            from_enclosing,
            &rt,
        ));
    }
    for enc in enclosing_instance_type_chain(idx, file_id, from_enclosing) {
        let rt = TypeExpr::parse(&idx.decl(enc).fqn);
        push(collect_receiver_simple_names(
            idx,
            file_id,
            from_enclosing,
            &rt,
        ));
    }
    out
}

/// An unqualified call can only invoke an extension when the extension's receiver is one of the
/// implicit receivers in scope (`fun Foo.bar()` inside `Foo`, `x.apply { bar() }`,
/// `fun RowScope.Demo()`), or when the receiver is generic (`fun <T> T.bar()`).
fn unqualified_extension_receiver_in_scope(
    idx: &WorkspaceIndex,
    ext_file: FileId,
    ext_recv: &str,
    receiver_names: &[Vec<String>],
) -> bool {
    receiver_names.iter().any(|names| {
        ext_receiver_matches(idx, Some(ext_file), ext_recv, names, false).is_some()
    })
}

/// Receiver type of a binary member (`String` for `kotlin.String.trim`), if it is an extension.
fn binary_member_receiver_type(
    idx: &WorkspaceIndex,
    fqn: &str,
    member_name: &str,
    member_index: Option<u32>,
) -> Option<String> {
    binary_member_for_target(idx, fqn, Some(member_name), member_index)
        .and_then(|m| m.receiver_type.as_ref().map(|r| r.to_string()))
}

/// Whether a candidate declaration is callable unqualified at this occurrence. `ext_recv` of
/// `None` means a receiverless declaration, which is always callable.
#[allow(clippy::too_many_arguments)]
fn unqualified_extension_visible_from(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    at_byte: u32,
    mode: ResolveMode,
    ext_file: FileId,
    ext_recv: Option<&str>,
    receiver_names: &mut Option<Vec<Vec<String>>>,
) -> bool {
    let Some(ext_recv) = ext_recv else {
        return true;
    };
    let names = receiver_names.get_or_insert_with(|| {
        implicit_receiver_name_sets(idx, file_id, enclosing, Some(at_byte), mode)
    });
    unqualified_extension_receiver_in_scope(idx, ext_file, ext_recv, names)
}

/// #174: reorder unqualified-call candidates so callable ones (receiverless declarations and
/// extensions whose receiver is in scope) come first. Extensions with no visible receiver are
/// kept only when nothing callable exists: implicit-receiver inference cannot see every scope
/// (binary DSL lambdas, annotated lambda types, Gradle script receivers), so dropping them
/// outright loses real calls. This is a preference, not a filter.
fn prefer_callable_decls(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
    candidates: Vec<DeclId>,
    implicit_receivers: &mut Option<Vec<Vec<String>>>,
) -> (Vec<DeclId>, bool) {
    let mut callable: Vec<DeclId> = Vec::with_capacity(candidates.len());
    let mut deferred: Vec<DeclId> = Vec::new();
    for d in candidates {
        if unqualified_extension_visible_from(
            idx,
            file_id,
            occ.enclosing_decl,
            occ.span.start_byte,
            mode,
            d.file,
            idx.decl(d).receiver_type.as_deref(),
            implicit_receivers,
        ) {
            callable.push(d);
        } else {
            deferred.push(d);
        }
    }
    if callable.is_empty() {
        (deferred, true)
    } else {
        (callable, false)
    }
}

/// Whether the single target chosen for an import is callable unqualified at this occurrence.
fn unqualified_target_in_scope(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
    target: &ResolvedTarget,
    implicit_receivers: &mut Option<Vec<Vec<String>>>,
) -> bool {
    match target {
        ResolvedTarget::WorkspaceDecl(d) => unqualified_extension_visible_from(
            idx,
            file_id,
            occ.enclosing_decl,
            occ.span.start_byte,
            mode,
            d.file,
            idx.decl(*d).receiver_type.as_deref(),
            implicit_receivers,
        ),
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name: Some(mn),
            member_index,
        } => unqualified_extension_visible_from(
            idx,
            file_id,
            occ.enclosing_decl,
            occ.span.start_byte,
            mode,
            file_id,
            binary_member_receiver_type(idx, fqn, mn, *member_index).as_deref(),
            implicit_receivers,
        ),
        _ => true,
    }
}

/// Best callable declaration among the ones sharing `fqn` (e.g. `String.tag` and `tag` in the
/// same file facade), if any. Used when the single import target is an out-of-scope extension.
#[allow(clippy::too_many_arguments)]
fn pick_in_scope_fqn_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &IdentOccurrence,
    mode: ResolveMode,
    fqn: &str,
    arg_hints: &[ArgTypeHint],
    implicit_receivers: &mut Option<Vec<Vec<String>>>,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    let decls = idx.fqn_to_decls.get(fqn)?;
    let visible: Vec<DeclId> = decls
        .iter()
        .copied()
        .filter(|&d| is_decl_visible_from(idx, file_id, occ.enclosing_decl, d))
        .filter(|&d| {
            unqualified_extension_visible_from(
                idx,
                file_id,
                occ.enclosing_decl,
                occ.span.start_byte,
                mode,
                d.file,
                idx.decl(d).receiver_type.as_deref(),
                implicit_receivers,
            )
        })
        .collect();
    pick_best_decl(idx, file.id, &visible, occ.arg_count, arg_hints)
}

/// Argument-type hints of the closest preceding call to `callee` (the lambda's own call).
fn lambda_call_arg_hints<'a>(
    file: &'a knav_index::IndexedFile,
    callee: &str,
    at_byte: u32,
) -> &'a [ArgTypeHint] {
    let occ = file
        .summary
        .occurrences
        .iter()
        .filter(|o| {
            o.name == callee
                && o.span.start_byte < at_byte
                && matches!(o.kind, OccKind::Call | OccKind::MemberCall)
        })
        .max_by_key(|o| o.span.start_byte);
    occ.map(|o| file.summary.call_arg_hints(o.span))
        .unwrap_or(&[])
}

/// Bind a callee's own type parameters from positional/named argument hints.
#[allow(clippy::too_many_arguments)]
fn bind_type_params_from_hints(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    depth: u8,
    type_params: &[String],
    param_types: &[String],
    param_names: &[String],
    hints: &[ArgTypeHint],
    mapping: &mut Vec<(String, String)>,
) {
    let mut next = 0usize;
    for hint in hints {
        let pi = if let Some(name) = hint.name() {
            param_names.iter().position(|n| n == name)
        } else {
            let p = next;
            next += 1;
            Some(p)
        };
        let Some(pi) = pi else { continue };
        let Some(pt) = param_types.get(pi) else {
            continue;
        };
        // Navigation/chain arguments (`items = state.topics`) are resolved like any other
        // expression before binding, not just literal type hints (#351).
        let hint_ty = match hint.value() {
            ArgTypeHint::Type(h) => Some(TypeExpr::parse(h)),
            ArgTypeHint::Chain { segments, at_byte } => infer_chain_type_with_mode(
                idx, file_id, segments, *at_byte, enclosing, mode, depth,
            ),
            _ => None,
        };
        let Some(hint_ty) = hint_ty else {
            continue;
        };
        bind_type_params_from_pattern(&TypeExpr::parse(pt), &hint_ty, type_params, mapping);
    }
}

/// Structurally match a declared parameter pattern (`List<T>`, `Map<K, V>`, `T`) against an
/// argument type, binding each mentioned type parameter to the corresponding argument.
fn bind_type_params_from_pattern(
    pattern: &TypeExpr,
    actual: &TypeExpr,
    type_params: &[String],
    mapping: &mut Vec<(String, String)>,
) {
    let base = strip_variance(&pattern.base);
    if base != pattern.base {
        bind_type_params_from_pattern(&TypeExpr::parse(base), actual, type_params, mapping);
        return;
    }
    if pattern.args.is_empty() {
        if type_params.iter().any(|t| t == &pattern.base)
            && !(actual.base == pattern.base && actual.args.is_empty())
            && !mapping.iter().any(|(k, _)| k == &pattern.base)
        {
            mapping.push((pattern.base.clone(), actual.format()));
        }
        return;
    }
    if pattern.simple_base() != actual.simple_base() {
        return;
    }
    for (pa, aa) in pattern.args.iter().zip(actual.args.iter()) {
        bind_type_params_from_pattern(
            &TypeExpr::parse(pa),
            &TypeExpr::parse(aa),
            type_params,
            mapping,
        );
    }
}

/// How well a binary overload's parameter patterns match the call's argument hints: a
/// positive score for each structural match, negative for a concrete mismatch. Used to pick
/// between same-name overloads when the lambda's parameter type depends on them (#351).
fn binary_overload_match_score(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    m: &knav_binary::BinaryMember,
    hints: &[ArgTypeHint],
) -> i32 {
    let param_types: Vec<String> = m.param_types().iter().map(|t| t.to_string()).collect();
    let param_names: Vec<String> = m.param_names().iter().map(|n| n.to_string()).collect();
    let mut score = 0i32;
    let mut next = 0usize;
    for hint in hints {
        let pi = if let Some(name) = hint.name() {
            param_names.iter().position(|n| n == name)
        } else {
            let p = next;
            next += 1;
            Some(p)
        };
        let Some(pi) = pi else { continue };
        let Some(pt) = param_types.get(pi) else { continue };
        let hint_ty = match hint.value() {
            ArgTypeHint::Type(h) => Some(TypeExpr::parse(h)),
            ArgTypeHint::Chain { segments, at_byte } => infer_chain_type_with_mode(
                idx, file_id, segments, *at_byte, enclosing, mode, 0,
            ),
            _ => None,
        };
        let Some(hint_ty) = hint_ty else { continue };
        score += pattern_match_score(&TypeExpr::parse(pt), &hint_ty);
    }
    score
}

fn pattern_match_score(pattern: &TypeExpr, actual: &TypeExpr) -> i32 {
    let base = strip_variance(&pattern.base);
    if base != pattern.base {
        return pattern_match_score(&TypeExpr::parse(base), actual);
    }
    if pattern.args.is_empty() {
        // A type parameter matches anything; a concrete name must agree with the argument.
        if is_simple_type_param(&pattern.base)
            || pattern.simple_base() == actual.simple_base()
        {
            return 1;
        }
        return -1;
    }
    if pattern.simple_base() != actual.simple_base() {
        return -1;
    }
    pattern
        .args
        .iter()
        .zip(actual.args.iter())
        .map(|(p, a)| pattern_match_score(&TypeExpr::parse(p), &TypeExpr::parse(a)))
        .sum()
}

/// The type of a lambda's `param_index`-th value parameter for a resolved callee, substituting
/// the callee's class/function type parameters from the receiver and argument hints (#235).
#[allow(clippy::too_many_arguments)]
fn lambda_param_type_for_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    target: &ResolvedTarget,
    recv: Option<&TypeExpr>,
    hints: &[ArgTypeHint],
    param_index: usize,
    arg_index: Option<usize>,
    arg_name: Option<&str>,
) -> Option<TypeExpr> {
    match target {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(*did);
            // A named argument the callee cannot accept means the lambda is not being passed
            // to this declaration (`items(items = ...)` vs `items(count = ...)`): its
            // parameter types would type the lambda wrongly.
            if hints.iter().any(|h| match h.name() {
                Some(n) => !d.params.iter().any(|p| p.name == n),
                None => false,
            }) {
                return None;
            }
            let pty = select_lambda_param_type(d, arg_index, arg_name)?;
            let recv = recv
                .cloned()
                .unwrap_or_else(|| TypeExpr::parse(&d.fqn));
            let mut te =
                substitute_type_params(idx, file_id, enclosing, None, mode, &recv, *did, &pty);
            let param_types: Vec<String> = d
                .params
                .iter()
                .map(|p| p.type_ref.clone().unwrap_or_default())
                .collect();
            let param_names: Vec<String> =
                d.params.iter().map(|p| p.name.clone()).collect();
            let mut mapping = Vec::new();
            bind_type_params_from_hints(
                idx,
                file_id,
                enclosing,
                mode,
                0,
                &d.type_params,
                &param_types,
                &param_names,
                hints,
                &mut mapping,
            );
            if !mapping.is_empty() {
                te = te.substitute(&mapping);
            }
            let expanded = expand_typealias(idx, did.file, &te, d.parent_idx, mode, 0);
            if let Some(ft) = expanded.function_param_type(param_index) {
                if lambda_param_type_is_unusable(idx, &ft, &mapping, &d.type_params, Some(&recv)) {
                    // A SAM fallback would only re-derive the same useless type.
                    return None;
                }
                return Some(ft);
            }
            resolve_sam_method(idx, file_id, enclosing, mode, &expanded)
                .and_then(|sam| sam.function_param_type(param_index))
        }
        ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
            let cls = idx.binary.lookup_fqn(fqn)?;
            let mn = member_name.as_deref()?;
            let m = cls
                .members
                .iter()
                .filter(|m| &*m.name == mn && m.is_method())
                // A named argument identifies its parameter, so prefer the overload that
                // actually has it (and a parameter at the positional index): `items(items = ..., key = {})`
                // must not bind `key` to the `items(count: Int, ...)` overload (#351).
                .min_by_key(|m| {
                    (
                        // Prefer the overload that accepts every named argument at the call
                        // site: a name missing from the parameter list proves this overload
                        // is not the one being called (`items(items = ...)` vs `items(count)`).
                        named_arg_mismatch_count(m, hints),
                        // Prefer the overload whose parameter patterns actually match the
                        // argument expressions (`items = List<Element>` rules out `items(count: Int)`).
                        -binary_overload_match_score(
                            idx, file_id, enclosing, mode, m, hints,
                        ),
                        arg_name.map_or(0u8, |n| {
                            u8::from(!m.param_names().iter().any(|p| &**p == n))
                        }),
                        arg_index.map_or(0u8, |i| u8::from(i >= m.param_types().len())),
                        binary_arity_penalty(m, None),
                        m.param_types().len(),
                    )
                })?;
            // A named argument the selected overload cannot accept means this is not the
            // overload being called (`items(items = ...)` on `items(count: Int, ...)`): its
            // parameter types would type the lambda wrongly, so prefer no type at all.
            if named_arg_mismatch_count(m, hints) > 0 {
                return None;
            }
            let pty = select_binary_lambda_param_type(m, arg_index, arg_name)?;
            let mut mapping: Vec<(String, String)> = Vec::new();
            if let Some(recv) = recv {
                let mut text_cache = SupertypeTextCache::default();
                let inherited = binary_member_inherited_mapping(
                    idx,
                    file_id,
                    enclosing,
                    mode,
                    recv,
                    cls,
                    m,
                    &mut text_cache,
                );
                mapping = binary_receiver_type_mapping(
                    recv,
                    cls,
                    m,
                    inherited.as_deref().unwrap_or(&[]),
                );
            }
            let type_params: Vec<String> =
                m.type_params().iter().map(|t| t.to_string()).collect();
            let param_types: Vec<String> =
                m.param_types().iter().map(|t| t.to_string()).collect();
            let param_names: Vec<String> =
                m.param_names().iter().map(|t| t.to_string()).collect();
            bind_type_params_from_hints(
                idx,
                file_id,
                enclosing,
                mode,
                0,
                &type_params,
                &param_types,
                &param_names,
                hints,
                &mut mapping,
            );
            let te = TypeExpr::parse(&pty).substitute(&mapping);
            let expanded = expand_typealias(idx, file_id, &te, enclosing, mode, 0);
            if let Some(ft) = expanded.function_param_type(param_index) {
                if lambda_param_type_is_unusable(idx, &ft, &mapping, &type_params, recv) {
                    return None;
                }
                return Some(ft);
            }
            resolve_sam_method(idx, file_id, enclosing, mode, &expanded)
                .and_then(|sam| sam.function_param_type(param_index))
        }
        _ => None,
    }
}

/// Number of named arguments at the call site that `m`'s parameter list cannot accept.
fn named_arg_mismatch_count(m: &knav_binary::BinaryMember, hints: &[ArgTypeHint]) -> usize {
    hints
        .iter()
        .filter(|h| match h.name() {
            Some(n) => !m.param_names().iter().any(|p| &**p == n),
            None => false,
        })
        .count()
}

/// True when `ty` is a bare type parameter that survived substitution: it names no
/// concrete type and owns no members, so a lambda parameter typed with it is better left
/// unresolved and inferred from the lambda body instead.
fn lambda_param_type_is_unusable(
    idx: &WorkspaceIndex,
    ty: &TypeExpr,
    mapping: &[(String, String)],
    member_type_params: &[String],
    recv: Option<&TypeExpr>,
) -> bool {
    if !ty.args.is_empty()
        || !ty.outer_args.is_empty()
        || ty.base.is_empty()
        || ty.base.contains("->")
        || ty.base.contains('.')
    {
        return false;
    }
    // A type parameter that was substituted is a real type.
    if mapping.iter().any(|(k, _)| k == &ty.base) {
        return false;
    }
    if member_type_params.iter().any(|t| t == &ty.base) {
        return true;
    }
    // The receiver's class type parameters (`MutableStateFlow<T>.update`) belong to the
    // receiver, not to the member, so they are not in `member_type_params`.
    recv.and_then(|r| idx.binary.lookup_fqn(&r.base))
        .is_some_and(|c| c.type_params.iter().any(|t| t == &ty.base))
}

/// The function type of a SAM interface's single abstract method, so a lambda passed where a
/// `fun interface` / Java functional interface is expected gets typed parameters (#486).
/// Handles workspace `fun interface` declarations and binary Java/Kotlin interfaces with
/// exactly one abstract method.
fn resolve_sam_method(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    ty: &TypeExpr,
) -> Option<TypeExpr> {
    match resolve_type_target_with_mode(idx, file_id, &ty.base, enclosing, mode)? {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            if !d.modifiers.is_fun_interface {
                return None;
            }
            // Only abstract members define the SAM: a `fun interface` may also declare
            // concrete helpers (`fun helper() = 1`) that a lambda does not implement (#545).
            let methods: Vec<DeclId> = idx
                .members_of(did)
                .iter()
                .copied()
                .filter(|&m| idx.decl(m).kind == DeclKind::Function)
                .filter(|&m| workspace_fn_is_abstract(idx, m))
                .collect();
            if methods.len() != 1 {
                return None;
            }
            let mid = methods[0];
            let md = idx.decl(mid);
            let params: Vec<String> = md
                .params
                .iter()
                .map(|p| p.type_ref.clone().unwrap_or_else(|| "Any".to_string()))
                .collect();
            let ret = md.return_type.clone().unwrap_or_else(|| "Unit".to_string());
            let raw = format!("({}) -> {ret}", params.join(", "));
            Some(substitute_type_params(
                idx, file_id, enclosing, None, mode, ty, mid, &raw,
            ))
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name: None,
            ..
        } => {
            let cls = idx.binary.lookup_fqn(&fqn)?;
            if cls.kind != knav_binary::BinaryClassKind::Interface {
                return None;
            }
            let mut visited = rustc_hash::FxHashSet::default();
            let mut methods: Vec<(&knav_binary::BinaryClass, &knav_binary::BinaryMember)> =
                Vec::new();
            collect_binary_abstract_methods(idx, &fqn, &mut visited, &mut methods);
            // Bridge/synthetic duplicates share a name; a SAM has exactly one distinct method.
            methods.sort_by(|a, b| a.1.name.cmp(&b.1.name));
            methods.dedup_by(|a, b| a.1.name == b.1.name);
            if methods.len() != 1 {
                return None;
            }
            let (bcls, bm) = methods[0];
            // `bcls` is where the SAM method was DECLARED, which may be a superinterface with
            // its own type parameters (`BinaryOperator<T> : BiFunction<T, T, T>`). Map them
            // from the queried type through the supertype chain instead of zipping the
            // queried type's arguments against the declaring class's parameters (#545).
            let mapping = binary_sam_type_mapping(
                idx, file_id, enclosing, mode, ty, &cls, &bcls.fqn,
            );
            let params: Vec<String> = bm
                .param_types()
                .iter()
                .map(|t| TypeExpr::parse(t).substitute(&mapping).format())
                .collect();
            let ret = TypeExpr::parse(&bm.return_type)
                .substitute(&mapping)
                .format();
            Some(TypeExpr::parse(&format!("({}) -> {ret}", params.join(", "))))
        }
        _ => None,
    }
}

/// Whether a workspace function member is abstract: explicitly `abstract`, or an interface
/// member declared without a body. The syntax summary carries no body flag, so the
/// declaration text is inspected for a top-level `{`/`=` after the parameter list.
fn workspace_fn_is_abstract(idx: &WorkspaceIndex, did: DeclId) -> bool {
    let d = idx.decl(did);
    if d.modifiers.is_abstract {
        return true;
    }
    let parent_is_interface = d.parent_idx.is_some_and(|p| {
        idx.decl(DeclId {
            file: did.file,
            idx: p,
        })
        .kind
            == DeclKind::Interface
    });
    if !parent_is_interface {
        return false;
    }
    !fn_decl_text_has_body(idx, did)
}

fn fn_decl_text_has_body(idx: &WorkspaceIndex, did: DeclId) -> bool {
    let d = idx.decl(did);
    let Some(text) = idx.file_text(did.file) else {
        return true;
    };
    let start = d.full_span.start_byte as usize;
    let end = (d.full_span.end_byte as usize).min(text.len());
    if start >= end {
        return true;
    }
    let mut paren_depth = 0i32;
    for ch in text[start..end].chars() {
        match ch {
            '(' => paren_depth += 1,
            ')' => paren_depth = (paren_depth - 1).max(0),
            // A default parameter value (`x: Int = 1`) sits inside the parentheses; only a
            // block/expression body follows them at depth zero.
            '=' | '{' if paren_depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// Concrete type-parameter bindings of a binary SAM's declaring interface, mapped from the
/// queried type through the supertype chain (#545). Binary supertypes are stored erased, so a
/// hop carries a binding only when the parameter names agree; a single-argument functional
/// interface (`UnaryOperator<T>`, `BinaryOperator<T>`) additionally fixes every remaining
/// inherited parameter to that argument instead of leaking a bare `U`/`R`.
fn binary_sam_type_mapping(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    mode: ResolveMode,
    ty: &TypeExpr,
    root: &knav_binary::BinaryClass,
    target_fqn: &str,
) -> Vec<(String, String)> {
    let mut root_mapping: Vec<(String, String)> = Vec::new();
    for (tp, arg) in root.type_params.iter().zip(ty.args.iter()) {
        set_type_param_mapping(&mut root_mapping, tp, arg.clone());
    }
    if root.fqn == target_fqn {
        return root_mapping;
    }
    // The one concrete argument a single-parameter functional interface can carry.
    let mut concrete: Vec<String> = ty
        .args
        .iter()
        .filter(|a| !is_simple_type_param(&TypeExpr::parse(a).base))
        .cloned()
        .collect();
    concrete.sort();
    concrete.dedup();

    let mut text_cache = SupertypeTextCache::default();
    let mut visited: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
    let mut queue = std::collections::VecDeque::from([(root.fqn.clone(), root_mapping.clone())]);
    while let Some((fqn, parent_mapping)) = queue.pop_front() {
        if !visited.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        let mut children: Vec<String> = Vec::new();
        if let Some(sup) = &cls.super_fqn {
            children.push(sup.clone());
        }
        children.extend(cls.interfaces.iter().cloned());
        for child in children {
            let mut next = binary_child_mapping(
                idx,
                Some(file_id),
                enclosing,
                mode,
                Some(ty),
                &parent_mapping,
                &child,
                &mut text_cache,
            );
            if concrete.len() == 1 {
                if let Some(child_cls) = idx.binary.lookup_fqn(&child) {
                    for tp in &child_cls.type_params {
                        if !next.iter().any(|(k, _)| k == tp) {
                            set_type_param_mapping(&mut next, tp, concrete[0].clone());
                        }
                    }
                }
            }
            if child == target_fqn {
                return next;
            }
            queue.push_back((child, next));
        }
    }
    root_mapping
}

/// Collect abstract instance methods of a binary class/interface and its supertypes.
fn collect_binary_abstract_methods<'a>(
    idx: &'a WorkspaceIndex,
    fqn: &str,
    visited: &mut rustc_hash::FxHashSet<String>,
    out: &mut Vec<(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)>,
) {
    if !visited.insert(fqn.to_string()) {
        return;
    }
    let Some(cls) = idx.binary.lookup_fqn(fqn) else {
        return;
    };
    for m in &cls.members {
        if m.is_method()
            && !m.is_static()
            && !m.has_default_impl()
            && !m.name.ends_with("$default")
        {
            out.push((cls, m));
        }
    }
    if let Some(sup) = &cls.super_fqn {
        collect_binary_abstract_methods(idx, sup, visited, out);
    }
    for itf in &cls.interfaces {
        collect_binary_abstract_methods(idx, itf, visited, out);
    }
}

/// Pick the callee parameter a lambda argument is bound to: a named argument by label, a
/// positional argument by its index inside the parentheses, and a trailing lambda (no index)
/// by Kotlin's last-parameter convention.
fn select_lambda_param_type(
    d: &DeclSummary,
    arg_index: Option<usize>,
    arg_name: Option<&str>,
) -> Option<String> {
    if let Some(name) = arg_name {
        if let Some(p) = d.params.iter().find(|p| p.name == name) {
            return p.type_ref.clone();
        }
    }
    if let Some(i) = arg_index {
        if let Some(p) = d.params.get(i) {
            return p.type_ref.clone();
        }
    }
    d.params.last().and_then(|p| p.type_ref.clone())
}

/// Substitute the type parameters of a receiver-lambda parameter from the receiver the callee
/// was invoked on: `MyScope<String>.section(block: SubScope<T>.() -> Unit)` binds `T = String`
/// (#484). Only runs when the raw type actually mentions one of the callee's/owner's params.
#[allow(clippy::too_many_arguments)]
fn substitute_lambda_param_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    mode: ResolveMode,
    recv: Option<&TypeExpr>,
    did: DeclId,
    raw: &str,
    lambda_start: u32,
) -> String {
    let d = idx.decl(did);
    let mut candidates: Vec<&str> = d.type_params.iter().map(|s| s.as_str()).collect();
    if let Some(parent_idx) = d.parent_idx {
        candidates.extend(
            idx.decl(DeclId {
                file: did.file,
                idx: parent_idx,
            })
            .type_params
            .iter()
            .map(|s| s.as_str()),
        );
    }
    if candidates.is_empty() || !candidates.iter().any(|tp| type_mentions_param(raw, tp)) {
        return raw.to_string();
    }
    // Explicit call-site type arguments bind the callee's leading parameters before any
    // receiver-based inference (`assertChecksThreadConfinement<TransactionWithoutReturn> { ...
    // afterRollback {} }`): the lambda parameter `T.() -> Unit` is `TransactionWithoutReturn`.
    let mut substituted = raw.to_string();
    let explicit = explicit_call_type_args(idx, file_id, lambda_start);
    if !explicit.is_empty() && !d.type_params.is_empty() {
        let mapping: Vec<(String, String)> = d
            .type_params
            .iter()
            .cloned()
            .zip(explicit.into_iter())
            .collect();
        if mapping
            .iter()
            .any(|(tp, _)| type_mentions_param(&substituted, tp))
        {
            substituted = TypeExpr::parse(&substituted).substitute(&mapping).format();
        }
    }
    let Some(recv) = recv else {
        return substituted;
    };
    substitute_type_params(
        idx,
        file_id,
        from_enclosing,
        at_byte,
        mode,
        recv,
        did,
        &substituted,
    )
    .format()
}

/// Explicit type arguments of the call whose trailing lambda starts at `lambda_start`
/// (`callee<A, B> { ... }`), parsed from source. Empty for ordinary calls.
fn explicit_call_type_args(idx: &WorkspaceIndex, file_id: FileId, lambda_start: u32) -> Vec<String> {
    let text = idx.file_text(file_id);
    let Some(text) = text else {
        return Vec::new();
    };
    let bytes = text.as_bytes();
    let upto = (lambda_start as usize).min(bytes.len());
    let slice = &bytes[..upto];
    // `callee<T> { ... }` has no parentheses: the type argument list ends right before the
    // trailing lambda.
    let mut end = upto;
    while end > 0 && slice[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if end == 0 || slice[end - 1] != b'>' {
        // Otherwise find the `(` that opens the call containing the lambda, skipping nested
        // argument parentheses, and require the type argument list immediately before it.
        let mut depth = 0usize;
        let mut open = None;
        for (i, &b) in slice.iter().enumerate().rev() {
            match b {
                b')' => depth += 1,
                b'(' => {
                    if depth == 0 {
                        open = Some(i);
                        break;
                    }
                    depth -= 1;
                }
                _ => {}
            }
        }
        let Some(open) = open else {
            return Vec::new();
        };
        end = open;
        while end > 0 && slice[end - 1].is_ascii_whitespace() {
            end -= 1;
        }
        if end == 0 || slice[end - 1] != b'>' {
            return Vec::new();
        }
    }
    // Walk back to the matching `<`, ignoring arrow `->` and nested generic brackets.
    // `end - 1` is the closing `>` itself, so the scan starts just before it.
    let close = end - 1;
    let mut depth = 0usize;
    let mut start = None;
    for i in (0..close).rev() {
        match slice[i] {
            b'>' if i == 0 || slice[i - 1] != b'-' => depth += 1,
            b'<' => {
                if depth == 0 {
                    start = Some(i);
                    break;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    let Some(start) = start else {
        return Vec::new();
    };
    if start == 0
        || !(slice[start - 1].is_ascii_alphanumeric() || slice[start - 1] == b'_')
    {
        return Vec::new();
    }
    let Ok(inner) = std::str::from_utf8(&slice[start + 1..end - 1]) else {
        return Vec::new();
    };
    crate::types::split_top_level_args(inner)
}

fn select_binary_lambda_param_type(
    m: &knav_binary::BinaryMember,
    arg_index: Option<usize>,
    arg_name: Option<&str>,
) -> Option<String> {
    let types = m.param_types();
    if let Some(name) = arg_name {
        if let Some(i) = m.param_names().iter().position(|n| &**n == name) {
            if let Some(t) = types.get(i) {
                return Some(t.to_string());
            }
        }
    }
    if let Some(i) = arg_index {
        if let Some(t) = types.get(i) {
            return Some(t.to_string());
        }
    }
    types.last().map(|t| t.to_string())
}

/// Push the receiver of `type_text` when it is a receiver function type
/// (`Scope.() -> Unit`), canonicalized against the workspace/binary index.
#[allow(clippy::too_many_arguments)]
fn push_lambda_receiver_from_type_text(
    idx: &WorkspaceIndex,
    out: &mut Vec<TypeExpr>,
    type_text: &str,
    type_file: FileId,
    type_enclosing: Option<u32>,
    mode: ResolveMode,
) {
    let expanded = expand_typealias(
        idx,
        type_file,
        &TypeExpr::parse(type_text),
        type_enclosing,
        mode,
        0,
    );
    // The explicit extension receiver, then context parameters (`context(Raise<E>) () -> A`)
    // are implicit receiver scopes: the lambda body can call members of all of them.
    for lrecv in expanded.function_receiver_types() {
        // Normalize in the *declaration's* file scope, not the call site's: the receiver
        // type need not be imported where the lambda is passed (`buildMarkdown { text() }`
        // imports only `buildMarkdown`, not `Document`).
        push_receiver_type(
            out,
            normalize_receiver_type(idx, type_file, lrecv, type_enclosing, mode),
        );
    }
}

/// Infer the receiver type of `with(x) { ... }` from the expression immediately preceding the
/// lambda. The lambda's `callee_chain` only records `with`, not its argument, so use the last
/// occurrence before the lambda start as the argument expression chain.
fn infer_with_receiver_type(
    idx: &WorkspaceIndex,
    file_id: FileId,
    lambda_start: u32,
    enclosing: Option<u32>,
    mode: ResolveMode,
) -> Option<TypeExpr> {
    let file = idx.file(file_id);
    // The receiver of `with(x) { ... }` is `x`, the first argument. Bound the search to the
    // occurrences between the `with` callee and the lambda body: picking "the last occurrence
    // before the cursor" hijacked unrelated statements inside the lambda (`with(h) { val o = ...; member() }`).
    let with_end = file
        .summary
        .occurrences
        .iter()
        .filter(|occ| {
            occ.enclosing_decl == enclosing
                && occ.name == "with"
                && occ.span.end_byte <= lambda_start
        })
        .map(|occ| occ.span.end_byte)
        .max()?;
    // Prefer an exact parse of the first argument from the on-disk text: among the argument's
    // occurrences, take the outermost one (the one at parenthesis depth 0, latest in source).
    // `with(make(o))` must infer `make`'s return type, not `o`'s parameter type.
    if let Some(chain) = with_first_argument_chain(idx, file_id, with_end, lambda_start) {
        return infer_chain_type_with_mode(idx, file_id, &chain, lambda_start, enclosing, mode, 0);
    }
    // Fallback (disk copy stale/unreadable): the outermost occurrence of the argument, i.e. the
    // longest qualifier chain, earliest on ties (`make(o)` -> `make`, `a.b` -> `b`).
    let mut best: Option<&IdentOccurrence> = None;
    for occ in &file.summary.occurrences {
        if occ.enclosing_decl != enclosing
            || occ.span.start_byte < with_end
            || occ.span.end_byte > lambda_start
            || occ.span.start_byte == occ.span.end_byte
            || matches!(
                occ.kind,
                OccKind::DeclName | OccKind::ImportRef | OccKind::AnnotationRef | OccKind::NamedArg
            )
        {
            continue;
        }
        let better = match best {
            None => true,
            Some(b) => {
                occ.qualifier_chain.len() > b.qualifier_chain.len()
                    || (occ.qualifier_chain.len() == b.qualifier_chain.len()
                        && occ.span.start_byte < b.span.start_byte)
            }
        };
        if better {
            best = Some(occ);
        }
    }
    let occ = best?;
    let mut chain = occ.qualifier_chain.clone();
    chain.push(occ.name.clone());
    infer_chain_type_with_mode(idx, file_id, &chain, lambda_start, enclosing, mode, 0)
}

/// Resolve the chain of `with(<first argument>)` from the live buffer text, keeping only the
/// outermost occurrence of the argument expression. Returns `None` when the text no longer
/// matches the in-memory index (unsaved edits), so callers can fall back conservatively.
fn with_first_argument_chain(
    idx: &WorkspaceIndex,
    file_id: FileId,
    with_end: u32,
    lambda_start: u32,
) -> Option<Vec<String>> {
    let file = idx.file(file_id);
    let src = idx.file_text(file_id)?;
    let bytes = src.as_bytes();
    let we = with_end as usize;
    if we > src.len() || !src.is_char_boundary(we) || !src[..we].ends_with("with") {
        return None;
    }
    let mut i = we;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if bytes.get(i) != Some(&b'(') {
        return None;
    }
    i += 1;
    let arg_start = i;
    let mut depth = 0i32;
    let mut arg_end = None;
    while i < bytes.len() {
        match bytes[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                if depth == 0 {
                    arg_end = Some(i);
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => {
                arg_end = Some(i);
                break;
            }
            q @ (b'"' | b'\'') => {
                i += 1;
                while i < bytes.len() && bytes[i] != q {
                    if bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let arg_end = arg_end?;
    if arg_end > lambda_start as usize || arg_start >= arg_end {
        return None;
    }
    let depth_at = |pos: usize| -> i32 {
        let mut d = 0i32;
        let mut j = arg_start;
        while j < pos {
            match bytes[j] {
                b'(' | b'[' | b'{' => d += 1,
                b')' | b']' | b'}' => d -= 1,
                q @ (b'"' | b'\'') => {
                    j += 1;
                    while j < pos && bytes[j] != q {
                        if bytes[j] == b'\\' {
                            j += 1;
                        }
                        j += 1;
                    }
                }
                _ => {}
            }
            j += 1;
        }
        d
    };
    // `with((make(o)))` puts every occurrence inside at least one paren: keep the outermost
    // level that actually has an occurrence instead of requiring depth 0.
    let mut best: Option<(&IdentOccurrence, i32)> = None;
    for occ in &file.summary.occurrences {
        let (s, e) = (occ.span.start_byte as usize, occ.span.end_byte as usize);
        if s < arg_start || e > arg_end || s == e {
            continue;
        }
        if matches!(
            occ.kind,
            OccKind::DeclName | OccKind::ImportRef | OccKind::AnnotationRef | OccKind::NamedArg
        ) {
            continue;
        }
        if e > src.len() || !src.is_char_boundary(s) || !src.is_char_boundary(e) || &src[s..e] != occ.name.as_str()
        {
            continue;
        }
        let depth = depth_at(s);
        let better = match best {
            None => true,
            Some((b, bd)) => depth < bd || (depth == bd && occ.span.end_byte > b.span.end_byte),
        };
        if better {
            best = Some((occ, depth));
        }
    }
    let (occ, _) = best?;
    let mut chain = occ.qualifier_chain.clone();
    chain.push(occ.name.clone());
    Some(chain.to_vec())
}

/// Collect context parameter (`context(c: Ctx)`) and legacy context receiver (`context(Ctx)`)
/// types for every enclosing declaration, nearest first. The extractor records them on
/// `DeclSummary::context_receivers` in source order; the last one is the innermost receiver
/// (like `fun A.B.foo()`), so they are pushed in reverse.
fn collect_context_receiver_types(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    _at_byte: Option<u32>,
    mode: ResolveMode,
    out: &mut Vec<TypeExpr>,
) {
    let file = idx.file(file_id);
    let mut cur = from_enclosing;
    while let Some(didx) = cur {
        let d = &file.summary.decls[didx as usize];
        for ty in d.context_receivers.iter().rev() {
            push_receiver_type(
                out,
                normalize_receiver_type(idx, file_id, TypeExpr::parse(ty), from_enclosing, mode),
            );
        }
        cur = d.parent_idx;
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_binary_extension(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    at_byte: Option<u32>,
    recv_type: Option<&TypeExpr>,
    name: &str,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    mode: ResolveMode,
    allow_companion_ext: bool,
) -> Option<ResolvedTarget> {
    let file = idx.file(file_id);
    let recv_names =
        recv_type.map(|t| collect_receiver_simple_names(idx, file_id, from_enclosing, t));

    // 0. Non-static binary member extensions in enclosing dispatch scope
    // (e.g. `RowScope.weight`, `ColumnScope.weight`, `BoxScope.align`, `LazyItemScope.animateItem`)!
    for scope_fqn in enclosing_binary_dispatch_scopes(idx, file_id, from_enclosing, at_byte, mode) {
        let hits = idx.binary.lookup_member_extensions_on(&scope_fqn, name);
        if let Some((bcls, bmem)) = pick_binary_ext(
            idx,
            &hits,
            recv_names.as_deref(),
            allow_companion_ext,
            arg_count,
                arg_hints,
        ) {
            return Some(binary_member_target(bcls, bmem));
        }
    }
    // Context-receiver functions/properties are callable from the same dispatch scopes even
    // though their `receiver_type` is `None` (a context parameter is not an extension receiver).
    if let Some((bcls, bmem)) = binary_context_member_in_dispatch_scope(
        idx,
        file_id,
        from_enclosing,
        at_byte,
        name,
        arg_count,
        arg_hints,
        mode,
    ) {
        return Some(binary_member_target(bcls, bmem));
    }
    for imp in &file.summary.imports {
        if imp.is_wildcard {
            let hits = idx.binary.lookup_facade_member(&imp.path, name);
            if let Some((bcls, bmem)) = pick_binary_ext(
                idx,
                &hits,
                recv_names.as_deref(),
                allow_companion_ext,
                arg_count,
                        arg_hints,
            ) {
                return Some(binary_member_target(bcls, bmem));
            }
            // Wildcard import of a binary `object`/`Companion` (`import okio.ByteString.Companion.*`)
            let hits = idx.binary.lookup_member_extensions_on(&imp.path, name);
            if let Some((bcls, bmem)) = pick_binary_ext(
                idx,
                &hits,
                recv_names.as_deref(),
                allow_companion_ext,
                arg_count,
            arg_hints,
            ) {
                return Some(binary_member_target(bcls, bmem));
            }
        } else {
            let last = imp.path.rsplit('.').next();
            let local_name = imp.alias.as_deref().or(last);
            if local_name == Some(name) {
                if let Some((owner, member)) = imp.path.rsplit_once('.') {
                    let hits = idx.binary.lookup_facade_member(owner, member);
                    if let Some((bcls, bmem)) = pick_binary_ext(
                        idx,
                        &hits,
                        recv_names.as_deref(),
                        allow_companion_ext,
                        arg_count,
                arg_hints,
                    ) {
                        return Some(binary_member_target(bcls, bmem));
                    }
                    // Explicitly imported binary `object`/`Companion` member extension
                    // (`import okio.ByteString.Companion.encodeUtf8`)
                    let hits = idx.binary.lookup_member_extensions_on(owner, member);
                    if let Some((bcls, bmem)) = pick_binary_ext(
                        idx,
                        &hits,
                        recv_names.as_deref(),
                        allow_companion_ext,
                        arg_count,
                arg_hints,
                    ) {
                        return Some(binary_member_target(bcls, bmem));
                    }
                }
            }
        }
    }

    // Same-package binary facade extensions are in scope without an import (#282): ranked
    // after explicit/wildcard imports, before the implicit stdlib default imports.
    let hits = idx.binary.lookup_facade_member(&file.summary.package, name);
    if let Some((bcls, bmem)) = pick_binary_ext(
        idx,
        &hits,
        recv_names.as_deref(),
        allow_companion_ext,
        arg_count,
        arg_hints,
    ) {
        return Some(binary_member_target(bcls, bmem));
    }

    // Kotlin implicitly imports stdlib packages (`kotlin`, `kotlin.collections`, `kotlin.text`,
    // `kotlin.io`, `kotlin.ranges`, `kotlin.sequences`, ...) — check them in BOTH Strict and Lenient modes!
    if file.summary.language == knav_syntax::SourceLanguage::Kotlin {
        for &pkg in crate::imports::KOTLIN_DEFAULT_IMPORT_PACKAGES {
            let hits = idx.binary.lookup_facade_member(pkg, name);
            if let Some((bcls, bmem)) = pick_binary_ext(
                idx,
                &hits,
                recv_names.as_deref(),
                allow_companion_ext,
                arg_count,
                        arg_hints,
            ) {
                return Some(binary_member_target(bcls, bmem));
            }
        }
    }

    if mode == ResolveMode::Lenient {
        if let Some(ref rnames) = recv_names {
            let all = idx.binary.lookup_facade_by_name(name);
            if let Some((bcls, bmem)) = pick_binary_ext(
                idx,
                &all,
                Some(rnames),
                allow_companion_ext,
                arg_count,
                arg_hints,
            ) {
                return Some(binary_member_target(bcls, bmem));
            }
        }
    }
    None
}

fn pick_binary_ext<'a>(
    idx: &WorkspaceIndex,
    hits: &[(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)],
    recv_names: Option<&[String]>,
    allow_companion_ext: bool,
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
) -> Option<(&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember)> {
    // Only true extension functions/properties (with a non-None `receiver_type`) are eligible!
    let exts: Vec<_> = hits
        .iter()
        .copied()
        .filter(|(_, m)| m.receiver_type.is_some())
        .collect();
    if exts.is_empty() {
        return None;
    }
    // Exact arity ALWAYS beats subtype specificity / dispatch scope (AGENTS.md §3.3)!
    let arity_key = |m: &knav_binary::BinaryMember| binary_arity_penalty(m, arg_count) > 0;
    if let Some(rnames) = recv_names {
        let mut best: Option<(
            bool,
            u8,
            u32,
            bool,
            (&'a knav_binary::BinaryClass, &'a knav_binary::BinaryMember),
        )> = None;
        for (cls, mem) in exts {
            let Some(ref rt) = mem.receiver_type else {
                continue;
            };
            let Some(rank) = ext_receiver_matches(idx, None, rt, rnames, allow_companion_ext)
            else {
                continue;
            };
            // Prefer exact arity, then receiver rank, then argument types, then properties
            // over synthetic `getXxx`.
            let key = (
                arity_key(mem),
                rank,
                binary_arg_type_penalty_ex(idx, None, mem, arg_hints, &[]),
                mem.is_method(),
            );
            if best.as_ref().map_or(true, |b| key < (b.0, b.1, b.2, b.3)) {
                best = Some((key.0, key.1, key.2, key.3, (cls, mem)));
            }
        }
        return best.map(|(_, _, _, _, hit)| hit);
    }
    exts.into_iter().min_by_key(|(_, m)| {
        (
            arity_key(m),
            binary_arg_type_penalty_ex(idx, None, m, arg_hints, &[]),
            m.is_method(),
        )
    })
}

/// Resolve the **type definition** of the symbol under `(line, col)` (for `textDocument/typeDefinition`).
pub fn resolve_type_definition(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Option<ResolvedTarget> {
    let file = idx.file(file_id);
    let (_, occ) = file.summary.occurrence_at(line, col)?;
    let target = resolve_occurrence(idx, file_id, occ)?;
    // Respect active smart casts (`if (s is Loaded) { val x = s }`, `if (s != null) ...`)!
    if let Some(sc) = active_smart_cast(idx, file_id, occ, &target) {
        let sc_ty = if sc.cast_type == NON_NULL_SMART_CAST {
            non_null_smart_cast_type(idx, &target, occ)
        } else {
            Some(TypeExpr::parse(&sc.cast_type))
        };
        if let Some(sc_ty) = sc_ty {
            if let Some(t) = resolve_type_target(idx, file_id, &sc_ty.base, occ.enclosing_decl) {
                return Some(t);
            }
        }
    }
    match target {
        ResolvedTarget::LocalVar { binding_idx, .. } => {
            let lb = &file.summary.locals[binding_idx];
            let ty = infer_local_binding_type(idx, file_id, lb, occ.enclosing_decl, 0)?;
            resolve_type_target(idx, file_id, &ty.base, occ.enclosing_decl)
        }
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            if d.kind.is_type() {
                Some(ResolvedTarget::WorkspaceDecl(did))
            } else if let Some(ty) = infer_decl_type(idx, did, 0) {
                resolve_type_target(idx, did.file, &ty.base, d.parent_idx)
            } else {
                None
            }
        }
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            let d = idx.decl(decl);
            let p = d.params.iter().find(|p| p.name == param_name)?;
            let ty = TypeExpr::parse(p.type_ref.as_deref()?);
            resolve_type_target(idx, decl.file, &ty.base, d.parent_idx)
        }
        other => Some(other),
    }
}

pub(crate) fn local_allowed_at(lb: &LocalBinding, at_byte: u32) -> bool {
    if lb.decl_span.contains_byte(at_byte) {
        return true;
    }
    if lb.allowed_spans.is_empty() {
        return true;
    }
    lb.allowed_spans.iter().any(|sp| sp.contains_byte(at_byte))
}

pub fn find_local_in_scope<'a>(
    locals: &'a [LocalBinding],
    name: &str,
    at_byte: u32,
) -> Option<(usize, &'a LocalBinding)> {
    let mut best: Option<(usize, &'a LocalBinding)> = None;
    for (i, lb) in locals.iter().enumerate() {
        let visible_here = at_byte >= lb.visible_from_byte || lb.decl_span.contains_byte(at_byte);
        if lb.name == name
            && lb.scope_span.contains_byte(at_byte)
            && visible_here
            && local_allowed_at(lb, at_byte)
        {
            if best.map_or(true, |(_, prev)| {
                lb.scope_span.len() < prev.scope_span.len()
            }) {
                best = Some((i, lb));
            }
        }
    }
    best
}

/// Scope-aware local lookup enforcing Kotlin's primary-constructor parameter rule via
/// `LocalBinding::allowed_spans` (delegation specifiers, `init` blocks, property initializers/delegates —
/// including anonymous objects inside them — while excluding getters/setters, secondary constructors,
/// member methods, and nested classes).
fn find_local_in_scope_for<'a>(
    file: &'a knav_index::IndexedFile,
    name: &str,
    at_byte: u32,
    _enclosing: Option<u32>,
) -> Option<(usize, &'a LocalBinding)> {
    find_local_in_scope(&file.summary.locals, name, at_byte)
}

/// Find the nearest function-local `fun` declaration visible at `at_byte`, walking the lexical
/// enclosing-declaration chain outward. Later declarations with the same name win, matching
/// Kotlin's sequential local scope.
/// Span (exclusive of the braces) of the innermost `{ ... }` block containing `at_byte`,
/// scanning Kotlin source from `from_byte`. Local `fun` declarations are not recorded with a
/// block span in the summary, so recover it from the (overlay-aware) file text (#458).
fn enclosing_block_span(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_byte: u32,
    at_byte: u32,
) -> Option<(u32, u32)> {
    let text = idx.file_text(file_id)?;
    block_span_in_text(&text, from_byte as usize, at_byte as usize)
}

fn block_span_in_text(text: &str, from: usize, at: usize) -> Option<(u32, u32)> {
    let bytes = text.as_bytes();
    let mut stack: Vec<usize> = Vec::new();
    let mut target: Option<usize> = None;
    let mut i = from.min(bytes.len());
    while i < bytes.len() {
        if target.is_none() && i >= at {
            target = stack.last().copied();
            if target.is_none() {
                return None;
            }
        }
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                let mut depth = 1usize;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => i = skip_kotlin_string(bytes, i),
            b'\'' => i = skip_char_literal(bytes, i),
            b'{' => {
                stack.push(i);
                i += 1;
            }
            b'}' => {
                let opened = stack.pop();
                if let (Some(t), Some(o)) = (target, opened) {
                    if o == t {
                        return Some((o as u32 + 1, i as u32));
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_kotlin_string(bytes: &[u8], start: usize) -> usize {
    if bytes.get(start..start + 3) == Some(b"\"\"\"") {
        let mut i = start + 3;
        while i + 2 < bytes.len() {
            if &bytes[i..i + 3] == b"\"\"\"" {
                return i + 3;
            }
            i += 1;
        }
        return bytes.len();
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' | b'\n' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn skip_char_literal(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'\'' | b'\n' => return i + 1,
            _ => i += 1,
        }
    }
    bytes.len()
}

fn find_local_function_in_scope(
    idx: &WorkspaceIndex,
    file_id: FileId,
    name: &str,
    at_byte: u32,
    mut enclosing: Option<u32>,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let host = &file.summary.decls[didx as usize];
        // Class/object members are not local functions: only scan function-like scopes.
        if host.kind.is_type() || host.kind == DeclKind::EnumEntry {
            enclosing = host.parent_idx;
            continue;
        }
        let mut best: Option<u32> = None;
        for (i, d) in file.summary.decls.iter().enumerate() {
            if d.parent_idx != Some(didx)
                || d.kind != DeclKind::Function
                || d.name != name
                || d.full_span.start_byte > at_byte
            {
                continue;
            }
            // Local functions are block-scoped: a declaration in a nested block is invisible
            // after that block closes (#458). Without source text fall back to byte order.
            if let Some((start, end)) = enclosing_block_span(
                idx,
                file_id,
                host.full_span.start_byte,
                d.name_span.start_byte,
            ) {
                if at_byte < start || at_byte > end {
                    continue;
                }
            }
            if best.map_or(true, |b| {
                d.full_span.start_byte >= file.summary.decls[b as usize].full_span.start_byte
            }) {
                best = Some(i as u32);
            }
        }
        if let Some(i) = best {
            return Some(DeclId { file: file_id, idx: i });
        }
        enclosing = host.parent_idx;
    }
    None
}

pub fn enclosing_type_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.kind.is_type() || d.kind == DeclKind::EnumEntry {
            return Some(DeclId {
                file: file_id,
                idx: didx,
            });
        }
        enclosing = d.parent_idx;
    }
    None
}

/// Return enclosing types whose instance (`this`) is lexically in scope:
/// starts at the innermost enclosing type (including `EnumEntry` anonymous subclass bodies)
/// and walks outward ONLY while the current type is `inner` or an `EnumEntry`.
pub fn enclosing_instance_type_chain(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
) -> Vec<DeclId> {
    let file = idx.file(file_id);
    let mut out = Vec::new();
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.kind.is_type() || d.kind == DeclKind::EnumEntry {
            out.push(DeclId {
                file: file_id,
                idx: didx,
            });
            // A non-`inner` nested type does not capture the outer instance, but a LOCAL class
            // (parent is a function/block, not a type) does (#458).
            let parent_is_type = d.parent_idx.is_some_and(|p| {
                let pd = &file.summary.decls[p as usize];
                pd.kind.is_type() || pd.kind == DeclKind::EnumEntry
            });
            if !d.modifiers.is_inner && d.kind != DeclKind::EnumEntry && parent_is_type {
                break;
            }
        }
        enclosing = d.parent_idx;
    }
    out
}

/// Return all enclosing type declarations from innermost to outermost (for nested type lookup,
/// outer companion members, and static outer members).
pub fn enclosing_type_chain(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
) -> Vec<DeclId> {
    let file = idx.file(file_id);
    let mut out = Vec::new();
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.kind.is_type() {
            out.push(DeclId {
                file: file_id,
                idx: didx,
            });
        }
        enclosing = d.parent_idx;
    }
    out
}

fn enclosing_labeled_type_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
    label: &str,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.kind.is_type() && d.name == label {
            return Some(DeclId {
                file: file_id,
                idx: didx,
            });
        }
        enclosing = d.parent_idx;
    }
    None
}

pub(crate) fn enclosing_extension_receiver(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
) -> Option<String> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if let Some(ref rt) = d.receiver_type {
            return Some(rt.clone());
        }
        // Stop at an enclosing class/object/anonymous-object boundary (`object : Listener { ... }`):
        // unlabeled `this` inside it refers to the object itself, NOT an outer extension function!
        if d.kind.is_type() {
            break;
        }
        enclosing = d.parent_idx;
    }
    None
}

/// Extension receiver captured by a local/anonymous object expression (or an `inner` class)
/// declared inside `enclosing`. Unlike [`enclosing_extension_receiver`], this deliberately walks
/// past those boundaries: the object body can still reach the outer receiver, but only *after*
/// its own members (`object : Query<T> { ... executeQuery(...) }` inside `fun SqlDriver.f()`).
/// Returns `None` when no such boundary was crossed, so the ordinary dispatch path stays in
/// charge, and when a non-inner named type blocks the walk.
fn enclosing_captured_extension_receiver(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
) -> Option<String> {
    let file = idx.file(file_id);
    let mut crossed = false;
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if let Some(ref rt) = d.receiver_type {
            return crossed.then(|| rt.clone());
        }
        if d.kind.is_type() {
            let is_local = d
                .parent_idx
                .is_none_or(|pidx| !file.summary.decls[pidx as usize].kind.is_type());
            if !d.modifiers.is_inner && !is_local {
                return None;
            }
            crossed = true;
        }
        enclosing = d.parent_idx;
    }
    None
}

fn enclosing_labeled_extension_decl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
    label: &str,
) -> Option<DeclId> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.name == label && d.receiver_type.is_some() {
            return Some(DeclId {
                file: file_id,
                idx: didx,
            });
        }
        enclosing = d.parent_idx;
    }
    None
}

fn enclosing_labeled_extension_receiver(
    idx: &WorkspaceIndex,
    file_id: FileId,
    mut enclosing: Option<u32>,
    label: &str,
) -> Option<String> {
    let file = idx.file(file_id);
    while let Some(didx) = enclosing {
        let d = &file.summary.decls[didx as usize];
        if d.name == label {
            if let Some(ref rt) = d.receiver_type {
                return Some(rt.clone());
            }
        }
        enclosing = d.parent_idx;
    }
    None
}

/// Is `target` on the lexical declaration ancestor chain of `from_enclosing` (or equal to it)?
/// Used for local declarations, whose owner is a function/property rather than a type (#227).
fn enclosing_decl_chain_contains(
    idx: &WorkspaceIndex,
    file_id: FileId,
    from_enclosing: Option<u32>,
    target: DeclId,
) -> bool {
    if target.file != file_id {
        return false;
    }
    let file = idx.file(file_id);
    let mut cur = from_enclosing;
    while let Some(didx) = cur {
        if didx == target.idx {
            return true;
        }
        cur = file
            .summary
            .decls
            .get(didx as usize)
            .and_then(|d| d.parent_idx);
    }
    false
}

/// True when every enclosing container of `target` is itself visible from the caller. A public
/// member of a `private companion object` is only reachable through a qualifier the caller can
/// see (#430), so FQN lookups must check the containers too.
///
/// Enforced on both the FQN and the unqualified member path. It removes wrong cross-file
/// bindings into invisible containers; on Metro that is 615 occurrences and the members
/// ratchet cannot absorb it (documented in #430). Strict-mode correctness wins over the
/// metric, and no baseline is lowered.
fn enclosing_containers_visible_from(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    target: DeclId,
) -> bool {
    let mut cur = idx.decl(target).parent_idx;
    while let Some(pi) = cur {
        let parent = DeclId {
            file: target.file,
            idx: pi,
        };
        if !is_decl_visible_from(idx, from_file, from_enclosing, parent) {
            return false;
        }
        cur = idx.decl(parent).parent_idx;
    }
    true
}

pub fn is_decl_visible_from(
    idx: &WorkspaceIndex,
    from_file: FileId,
    from_enclosing: Option<u32>,
    target: DeclId,
) -> bool {
    let d = idx.decl(target);
    match d.visibility {
        Visibility::Public => true,
        Visibility::Internal => {
            let target_file = idx.file(target.file);
            let from = idx.file(from_file);
            if target_file.summary.language == knav_syntax::SourceLanguage::Java {
                // Java has no `internal`: this models package-private access, which is scoped to
                // the package (a Gradle module usually contains many packages). Package identity
                // is only trustworthy inside one Gradle module: multi-source-root/KMP layouts
                // routinely put the same logical package in several source roots, so across
                // modules we keep the historical module-scoped behaviour (catchup ratchet).
                if target_file.module_id == from.module_id {
                    target_file.summary.package.is_empty()
                        || from.summary.package.is_empty()
                        || target_file.summary.package == from.summary.package
                } else {
                    true
                }
            } else {
                target_file.module_id == from.module_id
            }
        }
        Visibility::Private => {
            if target.file != from_file {
                return false;
            }
            let Some(owner_idx) = d.parent_idx else {
                // File-private top-level declaration
                return true;
            };
            let tf = idx.file(target.file);
            let owner = &tf.summary.decls[owner_idx as usize];
            if !owner.kind.is_type() {
                return true;
            }
            // Private class member: accessible only within the owning class (and its nested/companion classes)
            let effective_owner = if owner.kind == DeclKind::CompanionObject {
                owner.parent_idx.unwrap_or(owner_idx)
            } else {
                owner_idx
            };
            let mut cur = from_enclosing;
            while let Some(ci) = cur {
                if ci == owner_idx || ci == effective_owner {
                    return true;
                }
                cur = tf
                    .summary
                    .decls
                    .get(ci as usize)
                    .and_then(|cd| cd.parent_idx);
            }
            false
        }
        Visibility::Protected => {
            // Java `protected` implies package access; Kotlin `protected` is subclass-only
            // (#430).
            let target_is_java = idx.file(target.file).summary.language
                == knav_syntax::SourceLanguage::Java;
            if target_is_java {
                if target.file == from_file {
                    return true;
                }
                if idx.file(target.file).summary.package == idx.file(from_file).summary.package {
                    return true;
                }
            }
            let Some(owner_idx) = d.parent_idx else {
                return true;
            };
            let owner_id = DeclId {
                file: target.file,
                idx: owner_idx,
            };
            // A protected member is also accessible from inside its owning class, including
            // nested and companion objects (Kotlin `protected` is `private` + subclasses).
            if enclosing_decl_chain_contains(idx, from_file, from_enclosing, owner_id) {
                return true;
            }
            let Some(from_type) = enclosing_type_decl(idx, from_file, from_enclosing) else {
                return false;
            };
            is_subtype_of(idx, from_type, owner_id)
        }
    }
}

pub(crate) fn is_subtype_of(idx: &WorkspaceIndex, sub: DeclId, ancestor: DeclId) -> bool {
    if sub == ancestor {
        return true;
    }
    let mut visited = FxHashSet::default();
    let mut queue = vec![sub];
    while let Some(cur) = queue.pop() {
        if !visited.insert(cur) {
            continue;
        }
        let d = idx.decl(cur);
        if d.kind == DeclKind::TypeAlias {
            if let Some(ref rhs) = d.return_type {
                let rhs_base = TypeExpr::parse(rhs).base;
                if let Some(ResolvedTarget::WorkspaceDecl(tid)) = resolve_type_target_with_mode(
                    idx,
                    cur.file,
                    &rhs_base,
                    d.parent_idx,
                    ResolveMode::Strict,
                ) {
                    if tid == ancestor {
                        return true;
                    }
                    queue.push(tid);
                }
            }
            continue;
        }
        for sup in &d.supertypes {
            let sup_base = TypeExpr::parse(sup).base;
            if let Some(ResolvedTarget::WorkspaceDecl(sid)) = resolve_type_target_with_mode(
                idx,
                cur.file,
                &sup_base,
                d.parent_idx,
                ResolveMode::Strict,
            ) {
                if sid == ancestor {
                    return true;
                }
                queue.push(sid);
            }
        }
    }
    false
}

fn pick_best_decl(
    idx: &WorkspaceIndex,
    from_file: FileId,
    cands: &[DeclId],
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
) -> Option<DeclId> {
    pick_best_decl_with_mapping(idx, from_file, cands, arg_count, arg_hints, &[])
}

fn pick_best_decl_with_mapping(
    idx: &WorkspaceIndex,
    from_file: FileId,
    cands: &[DeclId],
    arg_count: Option<u16>,
    arg_hints: &[ArgTypeHint],
    class_mapping: &[(String, String)],
) -> Option<DeclId> {
    if cands.is_empty() {
        return None;
    }
    if cands.len() == 1 {
        return Some(cands[0]);
    }
    let from = idx.file(from_file);
    let from_mod = from.module_id;
    // The trailing-lambda flag depends only on the call occurrence, not on the candidate:
    // compute it once per pick from the recorded hint (#298, #381).
    let trailing_lambda = trailing_lambda_hint(arg_hints);
    cands.iter().copied().min_by_key(|&did| {
        let f = idx.file(did.file);
        let d = idx.decl(did);
        let mod_rank = idx.project.module_rank(from_mod, f.module_id);
        let source_set_rank = source_set_rank(from, f);
        let gen_rank = if f.is_generated { 1 } else { 0 };
        let arity = arg_count_penalty(d, arg_count);
        let named_missing = named_missing_required(d, arg_hints);
        let defaults = arity_default_penalty_with_hints(d, arg_count, arg_hints);
        let type_penalty = arg_type_penalty_with_mapping_and_trailing(
            idx,
            from_file,
            did.file,
            d,
            arg_hints,
            class_mapping,
            trailing_lambda,
        );
        // Call syntax prefers actual callables over a same-named non-callable property
        // (`foo()` must bind `fun foo()`, never `val foo`).
        let kind_rank = if arg_count.is_some() {
            match d.kind {
                DeclKind::Function | DeclKind::Constructor => 0u8,
                k if k.is_type() => 1,
                DeclKind::Property | DeclKind::Field => 2,
                _ => 1,
            }
        } else {
            0
        };
        // Final tie-break on stable source identity so equal candidates never depend on
        // hash-map / insertion order.
        // Kotlin only prefers "uses no default arguments" among *applicable* candidates, so
        // argument-type compatibility must outrank the default-argument penalty (#239).
        (
            arity,
            named_missing,
            type_penalty,
            defaults,
            kind_rank,
            mod_rank,
            source_set_rank,
            gen_rank,
            f.path.as_path(),
            d.name_span.start_byte,
            d.name_span.end_byte,
        )
    })
}

/// KMP source-set name inferred from a source path: `<module>/src/<sourceSet>/<lang>`
/// (`jvmMain`, `commonMain`, `androidTest`, `main`, ...) or the flat KMP layout
/// `<module>/<sourceSet>/src/<lang>`.
pub(crate) fn source_set_name(path: &std::path::Path) -> Option<&str> {
    let comps: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    let looks_like_source_set = |n: &str| {
        let lower = n.to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "main" | "test" | "androidtest" | "testfixtures"
        ) || lower.starts_with("common")
            || lower.ends_with("main")
            || lower.ends_with("test")
    };
    let mut found: Option<&str> = None;
    for i in 0..comps.len().saturating_sub(1) {
        if comps[i] != "src" {
            continue;
        }
        let next = comps[i + 1];
        if looks_like_source_set(next) {
            found = Some(next);
        } else if matches!(next, "kotlin" | "java" | "resources")
            && i > 0
            && looks_like_source_set(comps[i - 1])
        {
            found = Some(comps[i - 1]);
        }
    }
    found
}

/// Rank a candidate file against the query file's KMP source set: prefer the same set,
/// then `dependsOn` ancestors (common code / the module's `main`), then other platform sets.
fn source_set_rank(from: &knav_index::IndexedFile, cand: &knav_index::IndexedFile) -> u8 {
    let (Some(q), Some(c)) = (source_set_name(&from.path), source_set_name(&cand.path)) else {
        return 0;
    };
    if q == c {
        return 0;
    }
    let is_test = |n: &str| n.to_ascii_lowercase().contains("test");
    let is_common = |n: &str| n.to_ascii_lowercase().starts_with("common");
    // Production code never sees test-only declarations.
    if is_test(c) && !is_test(q) {
        return 2;
    }
    // `commonMain` is the shared ancestor of every platform set.
    if is_common(c) {
        return 1;
    }
    // From common code every platform set is equally unrelated (do not invent an order).
    if is_common(q) {
        return 2;
    }
    // Plain Gradle `main` is the base of test/variant sets.
    if c == "main" {
        return 1;
    }
    let platform = |n: &str| {
        let lower = n.to_ascii_lowercase();
        lower
            .trim_end_matches("test")
            .trim_end_matches("main")
            .to_string()
    };
    if platform(q) == platform(c) {
        1
    } else {
        2
    }
}

/// Simple base type name: strips generics, qualifiers, nullability and JVM markers.
fn simple_type_name(t: &str) -> &str {
    let t = t.trim();
    let t = t.split('<').next().unwrap_or(t);
    let t = t.rsplit('.').next().unwrap_or(t);
    t.trim_end_matches('?').trim_end_matches('!').trim()
}

fn is_numeric_type(t: &str) -> bool {
    matches!(
        t,
        "Int" | "Long" | "Short" | "Byte" | "Float" | "Double" | "Number"
    )
}

/// Context needed to decide whether a known argument type is assignable to a parameter type
/// beyond plain name equality (workspace supertypes, binary supertypes).
struct HintCtx<'a> {
    idx: &'a WorkspaceIndex,
    /// File containing the call site (for resolving the argument's type name).
    hint_file: Option<FileId>,
    /// File containing the declaration whose parameter type is being checked.
    param_file: Option<FileId>,
    param_enclosing: Option<u32>,
}

fn resolve_type_name_in(
    idx: &WorkspaceIndex,
    file: FileId,
    enclosing: Option<u32>,
    name: &str,
) -> Option<DeclId> {
    let base = TypeExpr::parse(name).base;
    match resolve_type_target_with_mode(idx, file, &base, enclosing, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) if idx.decl(did).kind.is_type() => Some(did),
        _ => None,
    }
}

/// Walk the binary supertype graph by simple/FQN name. Used only as a tie-breaker for
/// same-arity overloads, never for correctness of the chosen member.
fn binary_hint_is_subtype(idx: &WorkspaceIndex, hint: &str, param: &str) -> bool {
    let ps = simple_type_name(param);
    if ps.is_empty() {
        return false;
    }
    let mut queue: Vec<String> = Vec::new();
    if hint.contains('.') {
        if idx.binary.lookup_fqn(hint).is_some() {
            queue.push(hint.to_string());
        }
    } else {
        for c in idx.binary.lookup_simple(simple_type_name(hint)) {
            queue.push(c.fqn.clone());
        }
    }
    let mut visited: FxHashSet<String> = FxHashSet::default();
    while let Some(fqn) = queue.pop() {
        if !visited.insert(fqn.clone()) {
            continue;
        }
        if fqn == param || simple_type_name(&fqn) == ps {
            return true;
        }
        if let Some(c) = idx.binary.lookup_fqn(&fqn) {
            if let Some(sup) = &c.super_fqn {
                queue.push(sup.clone());
            }
            queue.extend(c.interfaces.iter().cloned());
        }
    }
    false
}

fn hint_is_subtype(ctx: Option<&HintCtx<'_>>, hint_name: &str, param: &str) -> bool {
    let Some(ctx) = ctx else {
        return false;
    };
    let ps = simple_type_name(param);
    if let (Some(hf), Some(pf)) = (ctx.hint_file, ctx.param_file) {
        let hint_did = resolve_type_name_in(ctx.idx, hf, None, hint_name);
        let param_did = resolve_type_name_in(ctx.idx, pf, ctx.param_enclosing, param);
        if let (Some(h), Some(p)) = (hint_did, param_did) {
            if is_subtype_of(ctx.idx, h, p) {
                return true;
            }
        }
        // A workspace argument type can implement a binary parameter interface.
        if !ps.is_empty() {
            if let Some(h) = hint_did {
                if collect_binary_supertypes(ctx.idx, h, ResolveMode::Strict)
                    .iter()
                    .any(|f| simple_type_name(f) == ps)
                {
                    return true;
                }
            }
        }
    }
    binary_hint_is_subtype(ctx.idx, hint_name, param)
}

/// Penalty of one argument hint against one declared parameter type:
/// `0` compatible (exact or a subtype), `1` unknown/less specific, `2` definite mismatch.
fn hint_param_penalty(
    ctx: Option<&HintCtx<'_>>,
    hint: &ArgTypeHint,
    param: &str,
    type_params: &[String],
) -> u32 {
    let param = param.trim();
    if param.is_empty() {
        return 1;
    }
    let ps = simple_type_name(param);
    match hint.value() {
        ArgTypeHint::Unknown => 1,
        // `value()` strips every named wrapper; keep an arm for exhaustiveness.
        ArgTypeHint::Named(..) => 1,
        ArgTypeHint::Null => {
            if param.ends_with('?') {
                0
            } else if ps == "Any" {
                1
            } else {
                2
            }
        }
        ArgTypeHint::Type(h) => hint_type_penalty(ctx, h, param, type_params),
        ArgTypeHint::Lambda { arity, .. } => {
            lambda_param_penalty(ctx, param, *arity, type_params)
        }
        ArgTypeHint::Chain { segments, at_byte } => {
            // Navigation (`h.name`) and call results (`nameOf()`) need the index-aware chain
            // inference; `Unknown` (no context / unresolved) stays neutral (#232).
            let Some(ctx) = ctx else { return 1 };
            let Some(hf) = ctx.hint_file else { return 1 };
            let file = ctx.idx.file(hf);
            let enclosing = file
                .summary
                .decls
                .iter()
                .enumerate()
                .filter(|(_, d)| d.full_span.contains_byte(*at_byte))
                .min_by_key(|(_, d)| d.full_span.len())
                .map(|(i, _)| i as u32);
            match infer_chain_type_ex(
                ctx.idx,
                hf,
                segments,
                *at_byte,
                enclosing,
                ResolveMode::Lenient,
                0,
            ) {
                Some((t, _)) => hint_type_penalty(Some(ctx), &t.format(), param, type_params),
                None => 1,
            }
        }
    }
}

/// Java primitives are spelled lowercase (`int`, `boolean`); Kotlin/`ArgTypeHint` use the
/// boxed names. Normalize so an `int` parameter matches an `Int` hint.
fn normalize_primitive_type_name(t: &str) -> &str {
    match t {
        "int" => "Int",
        "long" => "Long",
        "short" => "Short",
        "byte" => "Byte",
        "float" => "Float",
        "double" => "Double",
        "boolean" => "Boolean",
        "char" => "Char",
        other => other,
    }
}

fn hint_type_penalty(
    ctx: Option<&HintCtx<'_>>,
    h: &str,
    param: &str,
    type_params: &[String],
) -> u32 {
    let ps = normalize_primitive_type_name(simple_type_name(param));
    // Function types / generics we cannot evaluate: stay neutral.
    if param.contains("->") || (param.starts_with('(') && param.contains(')')) {
        return 1;
    }
    if type_params.iter().any(|t| t == ps) || is_simple_type_param(ps) {
        return 1;
    }
    let hs = normalize_primitive_type_name(simple_type_name(h));
    if hs == ps {
        return 0;
    }
    // `Any` accepts everything, but is the least specific parameter: a real
    // supertype match below must outrank it.
    if ps == "Any" {
        return 1;
    }
    // Integer literals can be typed as a wider numeric type when expected.
    if hs == "Int" && matches!(ps, "Long" | "Short" | "Byte" | "Double" | "Float") {
        return 1;
    }
    if hs == "Double" && ps == "Float" {
        return 1;
    }
    if ps == "Number" && is_numeric_type(hs) {
        return 0;
    }
    if hint_is_subtype(ctx, h, param) {
        return 0;
    }
    2
}

/// Penalty of a lambda literal against a declared parameter type. A lambda is only
/// applicable to a function type; among those, an explicit parameter count must match.
/// Unknown parameter types stay neutral so an unresolved receiver never decides (#254).
fn lambda_param_penalty(
    ctx: Option<&HintCtx<'_>>,
    param: &str,
    lambda_arity: Option<usize>,
    type_params: &[String],
) -> u32 {
    // Kotlin function types always contain `->`; parsing every ordinary parameter type in
    // the candidate loop is what made completion expensive. Only parse when it can be one.
    if param.contains("->") {
        if let Some(param_arity) = TypeExpr::parse(param).function_arity() {
            return match lambda_arity {
                Some(a) if a != param_arity => 2,
                _ => 0,
            };
        }
    }
    let ps = simple_type_name(param);
    if type_params.iter().any(|t| t == ps) || is_simple_type_param(ps) {
        return 1;
    }
    if ps == "Any" {
        return 1;
    }
    // Explicit JVM function interface (`Function0<Unit>`, `Function1<Int, Unit>`).
    if let Some(n) = ps.strip_prefix("Function").and_then(|n| n.parse::<usize>().ok()) {
        return match lambda_arity {
            Some(a) if a != n => 2,
            _ => 0,
        };
    }
    // A SAM interface accepts a lambda even though the declared parameter is not a
    // function type (`View.OnClickListener`, `fun interface OnClick`).
    if let Some(ctx) = ctx {
        if let Some(param_file) = ctx.param_file {
            if let Some(sam) = resolve_sam_method(
                ctx.idx,
                param_file,
                ctx.param_enclosing,
                ResolveMode::Strict,
                &TypeExpr::parse(param),
            ) {
                return match (lambda_arity, sam.function_arity()) {
                    (Some(a), Some(sam_arity)) if a != sam_arity => 2,
                    _ => 0,
                };
            }
        }
    }
    2
}

fn arg_type_penalty(
    idx: &WorkspaceIndex,
    from_file: FileId,
    param_file: FileId,
    d: &DeclSummary,
    hints: &[ArgTypeHint],
) -> u32 {
    arg_type_penalty_with_mapping(idx, from_file, param_file, d, hints, &[])
}

/// Substitute the receiver's type arguments into a declared parameter type before scoring.
/// A member's own type parameters shadow the class mapping and stay neutral.
fn mapped_param_type(d: &DeclSummary, ptype: &str, class_mapping: &[(String, String)]) -> String {
    mapped_param_type_with(ptype, class_mapping, &d.type_params)
}

/// Shared class-mapping substitution: a member's own type parameter shadows a same-named
/// class type parameter, so it is never substituted.
fn mapped_param_type_with(
    ptype: &str,
    class_mapping: &[(String, String)],
    member_type_params: &[String],
) -> String {
    if class_mapping.is_empty() {
        return ptype.to_string();
    }
    let effective = |k: &str| !member_type_params.iter().any(|tp| tp == k);
    if !class_mapping
        .iter()
        .any(|(k, _)| effective(k) && type_mentions_param(ptype, k))
    {
        return ptype.to_string();
    }
    let mapping: Vec<(String, String)> = class_mapping
        .iter()
        .filter(|(k, _)| effective(k))
        .cloned()
        .collect();
    TypeExpr::parse(ptype).substitute(&mapping).format()
}

/// Is this declared parameter type a Kotlin/JVM function type (`() -> Unit`,
/// `RowScope.() -> Unit`, `Function1<Int, Unit>`)?
fn is_function_type_param(t: &str) -> bool {
    let t = t.trim();
    t.contains("->") || simple_type_name(t).starts_with("Function")
}

/// Whether the call these hints belong to has a syntactically trailing lambda. `None` when the
/// last hint is not an unnamed lambda.
///
/// The flag is recorded by the syntax extractor on the lambda hint itself, so scoring is O(1)
/// and never re-reads (or rescans) the caller's source text. Doing that per occurrence made
/// named-argument-heavy Compose files effectively hang (#381).
fn trailing_lambda_hint(hints: &[ArgTypeHint]) -> Option<bool> {
    let last = hints.last()?;
    if last.name().is_some() {
        return None;
    }
    match last.value() {
        ArgTypeHint::Lambda { trailing, .. } => Some(*trailing),
        _ => None,
    }
}

/// Parameter a trailing lambda (`f(a) { }`) binds to. Kotlin's trailing lambda is the LAST
/// argument, so it belongs to the last unclaimed function-typed parameter - never to the next
/// positional slot, which may be a defaulted parameter declared before the lambda (#267).
fn trailing_lambda_target(
    param_types: &[&str],
    claimed: &[bool],
    hint: &ArgTypeHint,
    is_trailing: bool,
) -> Option<usize> {
    if !is_trailing || hint.name().is_some() {
        return None;
    }
    if !matches!(hint.value(), ArgTypeHint::Lambda { .. }) {
        return None;
    }
    (0..param_types.len())
        .rev()
        .find(|&i| !claimed[i] && is_function_type_param(param_types[i]))
}

fn arg_type_penalty_with_mapping(
    idx: &WorkspaceIndex,
    from_file: FileId,
    param_file: FileId,
    d: &DeclSummary,
    hints: &[ArgTypeHint],
    class_mapping: &[(String, String)],
) -> u32 {
    let trailing_lambda = trailing_lambda_hint(hints);
    arg_type_penalty_with_mapping_and_trailing(
        idx,
        from_file,
        param_file,
        d,
        hints,
        class_mapping,
        trailing_lambda,
    )
}

/// `arg_type_penalty_with_mapping` with the call occurrence's trailing-lambda flag already
/// resolved, so a candidate loop pays for at most one caller-file read (#298).
fn arg_type_penalty_with_mapping_and_trailing(
    idx: &WorkspaceIndex,
    from_file: FileId,
    param_file: FileId,
    d: &DeclSummary,
    hints: &[ArgTypeHint],
    class_mapping: &[(String, String)],
    trailing_lambda: Option<bool>,
) -> u32 {
    if hints.is_empty() {
        return 0;
    }
    let ctx = HintCtx {
        idx,
        hint_file: Some(from_file),
        param_file: Some(param_file),
        param_enclosing: d.parent_idx,
    };
    let mut score = 0u32;
    let mut claimed = vec![false; d.params.len()];
    // Named arguments bind by parameter name, never by call order.
    for hint in hints {
        let Some(name) = hint.name() else { continue };
        match d.params.iter().position(|p| p.name == name) {
            Some(pi) => {
                claimed[pi] = true;
                let p = &d.params[pi];
                if p.is_vararg {
                    score += 1;
                } else {
                    let ptype = mapped_param_type(d, p.type_ref.as_deref().unwrap_or(""), &class_mapping);
                    score += hint_param_penalty(Some(&ctx), hint, &ptype, &d.type_params);
                }
            }
            // This overload does not accept the named argument at all.
            None => score += 2,
        }
    }
    // Positional arguments fill the remaining slots in declaration order, except a trailing
    // lambda, which binds the last function-typed parameter (#267).
    let ptypes: Vec<&str> = d
        .params
        .iter()
        .map(|p| p.type_ref.as_deref().unwrap_or(""))
        .collect();
    let mut next = 0usize;
    for (hi, hint) in hints.iter().enumerate() {
        if hint.name().is_some() {
            continue;
        }
        while next < d.params.len() && claimed[next] {
            next += 1;
        }
        let is_trailing = hi + 1 == hints.len() && trailing_lambda.unwrap_or(true);
        let pinned = trailing_lambda_target(&ptypes, &claimed, hint, is_trailing);
        let Some(pi) = pinned.or_else(|| (next < d.params.len()).then_some(next)) else {
            score += u32::from(!d.params.last().is_some_and(|p| p.is_vararg));
            continue;
        };
        let p = &d.params[pi];
        if p.is_vararg {
            score += 1;
        } else {
            claimed[pi] = true;
            if pi == next {
                next += 1;
            }
            let ptype = mapped_param_type(d, p.type_ref.as_deref().unwrap_or(""), &class_mapping);
            score += hint_param_penalty(Some(&ctx), hint, &ptype, &d.type_params);
        }
    }
    score
}

/// Argument-hint scoring without receiver context (facade/extension candidates, hover).
pub(crate) fn binary_arg_type_penalty(
    idx: &WorkspaceIndex,
    m: &knav_binary::BinaryMember,
    hints: &[ArgTypeHint],
) -> u32 {
    binary_arg_type_penalty_ex(idx, None, m, hints, &[])
}

pub(crate) fn binary_arg_type_penalty_ex(
    idx: &WorkspaceIndex,
    hint_file: Option<FileId>,
    m: &knav_binary::BinaryMember,
    hints: &[ArgTypeHint],
    class_mapping: &[(String, String)],
) -> u32 {
    if hints.is_empty() {
        return 0;
    }
    let ctx = HintCtx {
        idx,
        hint_file,
        param_file: None,
        param_enclosing: None,
    };
    let params = m.param_types();
    let names = m.param_names();
    let type_params: Vec<String> = m.type_params().iter().map(|t| t.to_string()).collect();
    // The receiver's class type arguments are substituted before scoring, exactly like the
    // workspace member path (#253). A member's own type parameters shadow the class mapping.
    let mapped_ptypes: Vec<String> = params
        .iter()
        .map(|p| mapped_param_type_with(p, class_mapping, &type_params))
        .collect();
    let mut score = 0u32;
    let mut claimed = vec![false; params.len()];
    for hint in hints {
        let Some(name) = hint.name() else { continue };
        match names.iter().position(|p| p.as_ref() == name) {
            Some(pi) => {
                claimed[pi] = true;
                if m.param_is_vararg(pi) {
                    score += 1;
                } else {
                    score += hint_param_penalty(
                        Some(&ctx),
                        hint,
                        &mapped_ptypes[pi],
                        &type_params,
                    );
                }
            }
            None => score += 2,
        }
    }
    let ptypes: Vec<&str> = mapped_ptypes.iter().map(|p| p.as_str()).collect();
    let mut next = 0usize;
    for (hi, hint) in hints.iter().enumerate() {
        if hint.name().is_some() {
            continue;
        }
        while next < params.len() && claimed[next] {
            next += 1;
        }
        let pinned = trailing_lambda_target(&ptypes, &claimed, hint, hi + 1 == hints.len());
        let Some(pi) = pinned.or_else(|| (next < params.len()).then_some(next)) else {
            score += u32::from(m.vararg_index().is_none());
            continue;
        };
        if m.param_is_vararg(pi) {
            score += 1;
        } else {
            claimed[pi] = true;
            if pi == next {
                next += 1;
            }
            score += hint_param_penalty(Some(&ctx), hint, &ptypes[pi], &type_params);
        }
    }
    score
}

/// Parameters satisfied by the call's argument hints. Named arguments claim their parameter
/// by name; positional hints fill the remaining slots in declaration order (a vararg keeps
/// consuming without advancing), exactly like `arg_type_penalty` binds hints.
fn claimed_params(d: &DeclSummary, hints: &[ArgTypeHint]) -> Vec<bool> {
    let mut claimed = vec![false; d.params.len()];
    for hint in hints {
        let Some(name) = hint.name() else { continue };
        if let Some(pi) = d.params.iter().position(|p| p.name == name) {
            claimed[pi] = true;
        }
    }
    let ptypes: Vec<&str> = d
        .params
        .iter()
        .map(|p| p.type_ref.as_deref().unwrap_or(""))
        .collect();
    let mut next = 0usize;
    for (hi, hint) in hints.iter().enumerate() {
        if hint.name().is_some() {
            continue;
        }
        while next < d.params.len() && claimed[next] {
            next += 1;
        }
        let pinned = trailing_lambda_target(&ptypes, &claimed, hint, hi + 1 == hints.len());
        let Some(pi) = pinned.or_else(|| (next < d.params.len()).then_some(next)) else {
            continue;
        };
        claimed[pi] = true;
        if !d.params[pi].is_vararg && pi == next {
            next += 1;
        }
    }
    claimed
}

/// Required (non-default, non-vararg) parameters that a named-argument call leaves
/// unclaimed: such an overload is inapplicable even when its argument count fits (#255).
fn named_missing_required(d: &DeclSummary, hints: &[ArgTypeHint]) -> u32 {
    if !hints.iter().any(|h| h.name().is_some()) {
        return 0;
    }
    let claimed = claimed_params(d, hints);
    d.params
        .iter()
        .enumerate()
        .filter(|(i, p)| !claimed[*i] && !p.has_default && !p.is_vararg)
        .count() as u32
}

thread_local! {
    /// True while resolving an occurrence written in a Java file. Java cannot omit Kotlin
    /// default arguments unless the callee is `@JvmOverloads` (which materializes real JVM
    /// overloads) (#486).
    static JAVA_CALL_SITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct JavaCallSiteGuard(bool);

impl JavaCallSiteGuard {
    fn enter(is_java: bool) -> Self {
        JavaCallSiteGuard(JAVA_CALL_SITE.with(|c| c.replace(is_java)))
    }
}

impl Drop for JavaCallSiteGuard {
    fn drop(&mut self) {
        JAVA_CALL_SITE.with(|c| c.set(self.0));
    }
}

fn arg_count_penalty(d: &DeclSummary, arg_count: Option<u16>) -> u32 {
    let Some(argc) = arg_count else { return 0 };
    if d.params.is_empty() && argc == 0 {
        return 0;
    }
    let has_vararg = d.params.iter().any(|p| p.is_vararg);
    let max_p = if has_vararg {
        u16::MAX
    } else {
        d.params.len() as u16
    };
    let java_caller = JAVA_CALL_SITE.with(|c| c.get());
    let min_p = d
        .params
        .iter()
        .filter(|p| {
            !p.is_vararg
                && (!p.has_default || (java_caller && !d.modifiers.is_jvm_overloads))
        })
        .count() as u16;
    if argc >= min_p && argc <= max_p {
        0
    } else if argc < min_p {
        (min_p - argc) as u32 + 1
    } else {
        (argc as i32 - max_p as i32).unsigned_abs() + 1
    }
}

/// Secondary arity score: how many parameters are filled by defaults (#231). Kotlin prefers
/// the candidate that needs no default arguments over an otherwise equal overload.
fn arity_default_penalty(d: &DeclSummary, arg_count: Option<u16>) -> u32 {
    let Some(argc) = arg_count else { return 0 };
    if arg_count_penalty(d, arg_count) != 0 || d.params.iter().any(|p| p.is_vararg) {
        return 0;
    }
    (d.params.len() as u16).saturating_sub(argc) as u32
}

/// Named-aware default penalty: only parameters actually omitted from a named-argument call
/// count, so an overload that fills a parameter positionally is not penalized for it (#255).
fn arity_default_penalty_with_hints(
    d: &DeclSummary,
    arg_count: Option<u16>,
    hints: &[ArgTypeHint],
) -> u32 {
    if !hints.iter().any(|h| h.name().is_some()) {
        return arity_default_penalty(d, arg_count);
    }
    if d.params.iter().any(|p| p.is_vararg) {
        return 0;
    }
    let claimed = claimed_params(d, hints);
    d.params
        .iter()
        .enumerate()
        .filter(|(i, p)| !claimed[*i] && p.has_default)
        .count() as u32
}

/// Inverse of `to_java_getter`/`to_java_is_getter` for Java call sites of Kotlin properties:
/// `getValue` -> `value`, `setMut` -> `mut`, `isActive` -> `active` (and `isActive`).
pub(crate) fn java_accessor_property_names(name: &str) -> Vec<String> {
    let decap = |s: &str| -> String {
        let mut chars = s.chars();
        match chars.next() {
            Some(c) => {
                // JavaBeans: `getURL` -> `URL`, `getValue` -> `value`.
                if s.len() >= 2 && s.as_bytes()[0].is_ascii_uppercase()
                    && s.as_bytes()[1].is_ascii_uppercase()
                {
                    s.to_string()
                } else {
                    format!("{}{}", c.to_lowercase(), chars.as_str())
                }
            }
            None => String::new(),
        }
    };
    let mut out = Vec::new();
    if let Some(rest) = name.strip_prefix("get") {
        if !rest.is_empty() {
            out.push(decap(rest));
        }
    } else if let Some(rest) = name.strip_prefix("set") {
        if !rest.is_empty() {
            out.push(decap(rest));
            // `setActive` is also the JVM setter of the Boolean property `isActive`
            // (Kotlin drops the `is` from the setter name). `getActive` is NOT its getter.
            let is_name = format!("is{rest}");
            if !out.contains(&is_name) {
                out.push(is_name);
            }
        }
    } else if let Some(rest) = name.strip_prefix("is") {
        if !rest.is_empty() {
            out.push(decap(rest));
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(test)]
thread_local! {
    /// Number of per-file `@JvmName` maps built on this thread (#429).
    static JVM_NAME_FILE_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_jvm_name_scan_count() {
    JVM_NAME_FILE_SCANS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn jvm_name_scan_count() -> usize {
    JVM_NAME_FILE_SCANS.with(|c| c.get())
}

/// Per-request memo of `@JvmName` accessor names. Member lookup asks for the names of every
/// property of a class once per BFS node; building the file's `DeclId -> names` map once turns
/// that from O(properties * occurrences) into O(occurrences + properties) (#429).
#[derive(Default)]
struct JvmNameCache {
    by_file: FxHashMap<FileId, FxHashMap<DeclId, Vec<String>>>,
}

impl JvmNameCache {
    fn names(&mut self, idx: &WorkspaceIndex, decl: DeclId) -> &[String] {
        if !self.by_file.contains_key(&decl.file) {
            let map = file_jvm_names(idx, decl.file);
            self.by_file.insert(decl.file, map);
        }
        self.by_file
            .get(&decl.file)
            .and_then(|m| m.get(&decl))
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }
}

/// Attribute every `@JvmName` annotation of `file` to its owning declaration(s) in one pass.
/// An annotation on a primary-constructor parameter is owned by the class, so it also belongs
/// to the property it immediately precedes.
fn file_jvm_names(idx: &WorkspaceIndex, file: FileId) -> FxHashMap<DeclId, Vec<String>> {
    #[cfg(test)]
    JVM_NAME_FILE_SCANS.with(|c| c.set(c.get() + 1));
    let f = idx.file(file);
    let mut out: FxHashMap<DeclId, Vec<String>> = FxHashMap::default();
    let anns = &f.summary.jvm_name_annotations;
    if anns.is_empty() {
        return out;
    }
    // DeclName occurrences sorted by position, so a constructor-owned annotation finds the
    // declaration it precedes with a binary search instead of a full occurrence scan.
    let mut decl_names: Vec<&knav_syntax::IdentOccurrence> = f
        .summary
        .occurrences
        .iter()
        .filter(|n| n.kind == OccKind::DeclName)
        .collect();
    decl_names.sort_by_key(|n| n.span.start_byte);
    for (span, name, owner) in anns {
        let Some(owner_idx) = *owner else { continue };
        let owner_id = DeclId {
            file,
            idx: owner_idx,
        };
        let push = |target: DeclId, out: &mut FxHashMap<DeclId, Vec<String>>| {
            let names = out.entry(target).or_default();
            if !names.contains(name) {
                names.push(name.clone());
            }
        };
        push(owner_id, &mut out);
        // Constructor-owned annotation: the nearest following DeclName is the property.
        let pos = decl_names.partition_point(|n| n.span.start_byte < span.end_byte);
        if let Some(n) = decl_names.get(pos) {
            if let Some(d) = f.summary.decls.iter().position(|d| d.name_span == n.span) {
                if f.summary.decls[d].parent_idx == Some(owner_idx) {
                    push(
                        DeclId {
                            file,
                            idx: d as u32,
                        },
                        &mut out,
                    );
                }
            }
        }
    }
    out
}

/// JVM accessor names pinned by `@JvmName` annotations on this property. Recorded by the
/// extractor while parsing (`ParsedFileSummary::jvm_name_annotations`), so this is O(annotations)
/// and never reads stale on-disk text.
fn jvm_name_annotations_for(idx: &WorkspaceIndex, decl: DeclId) -> Vec<String> {
    let f = idx.file(decl.file);
    let d = idx.decl(decl);
    let anns = &f.summary.jvm_name_annotations;
    if anns.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (span, name, owner) in anns {
        // Annotations on primary-constructor parameters are owned by the class: attribute them
        // to the property they immediately precede.
        let ctor_owned = *owner == d.parent_idx
            && d.parent_idx.is_some()
            && f
                .summary
                .occurrences
                .iter()
                .filter(|n| n.kind == OccKind::DeclName && n.span.start_byte >= span.end_byte)
                .min_by_key(|n| n.span.start_byte)
                .is_some_and(|n| n.span == d.name_span);
        // Ownership must match exactly: span containment would also claim annotations of
        // declarations nested inside this property's span.
        if (*owner == Some(decl.idx) || ctor_owned) && !out.iter().any(|n| n == name) {
            out.push(name.clone());
        }
    }
    out
}

/// True when a `@JvmName` pins a JVM accessor of this property. Rename refuses such properties
/// because the annotation itself is never rewritten.
pub(crate) fn property_has_jvm_name_annotation(idx: &WorkspaceIndex, decl: DeclId) -> bool {
    !jvm_name_annotations_for(idx, decl).is_empty()
}

pub(crate) fn property_jvm_names(idx: &WorkspaceIndex, decl: DeclId) -> Vec<String> {
    jvm_name_annotations_for(idx, decl)
}

/// Kotlin's `JvmAbi.startsWithIsPrefix`: the `is` getter convention applies when the third
/// character is not lowercase (`isActive`, not `issue`), independent of the property type.
pub(crate) fn starts_with_is_prefix(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('i'))
        && matches!(chars.next(), Some('s'))
        && chars.next().is_some_and(|c| !c.is_lowercase())
}

pub(crate) fn to_java_setter(prop: &str) -> String {
    let base = if starts_with_is_prefix(prop) {
        &prop[2..]
    } else {
        prop
    };
    let mut chars = base.chars();
    match chars.next() {
        Some(c) => format!("set{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub(crate) fn to_java_getter(prop: &str) -> String {
    if starts_with_is_prefix(prop) {
        return prop.to_string();
    }
    let mut chars = prop.chars();
    match chars.next() {
        Some(c) => format!("get{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

pub(crate) fn to_java_is_getter(prop: &str) -> String {
    if starts_with_is_prefix(prop) {
        prop.to_string()
    } else {
        let mut chars = prop.chars();
        match chars.next() {
            Some(c) => format!("is{}{}", c.to_uppercase(), chars.as_str()),
            None => String::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #486: a Java call site may only omit Kotlin default arguments when the callee is
    /// `@JvmOverloads` (the JVM overloads actually exist).
    #[test]
    fn java_call_site_requires_jvm_overloads_for_default_arguments() {
        let parsed =
            knav_syntax::kotlin::parse_kotlin("package p\nfun foo(a: Int = 1) {}\n");
        let mut d = parsed
            .decls
            .iter()
            .find(|d| d.name == "foo")
            .expect("foo")
            .clone();
        assert_eq!(arg_count_penalty(&d, Some(0)), 0, "Kotlin callers use defaults");
        {
            let _java = JavaCallSiteGuard::enter(true);
            assert_eq!(
                arg_count_penalty(&d, Some(0)),
                2,
                "Java callers cannot omit a default without @JvmOverloads"
            );
            d.modifiers.is_jvm_overloads = true;
            assert_eq!(
                arg_count_penalty(&d, Some(0)),
                0,
                "@JvmOverloads materializes the overload Java calls"
            );
        }
        assert_eq!(arg_count_penalty(&d, Some(0)), 0);
    }
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryTypeAlias, BinaryMember, BUILTIN_JAR_ID};
    use knav_index::BuildOptions;
    use tempfile::tempdir;

    fn build_single_file(files: &[(&str, &str)]) -> (tempfile::TempDir, WorkspaceIndex) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        for (rel, content) in files {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        (tmp, idx)
    }

    fn mk_binary_class(
        fqn: &str,
        kind: BinaryClassKind,
        members: Vec<BinaryMember>,
    ) -> BinaryClass {
        let (package, simple) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        BinaryClass {
            fqn: fqn.to_string(),
            simple_name: simple.to_string(),
            package: package.to_string(),
            kind,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    fn mk_binary_member(
        name: &str,
        is_method: bool,
        receiver: Option<&str>,
        params: &[(&str, &str)],
        defaults: &[bool],
        ret: &str,
    ) -> BinaryMember {
        BinaryMember::new(
            name,
            is_method,
            false,
            false,
            false,
            false,
            false,
            receiver.map(str::to_string),
            params.iter().map(|(_, t)| t.to_string()).collect(),
            params.iter().map(|(n, _)| n.to_string()).collect(),
            defaults,
            ret,
        )
    }

    fn add_binary_classes(idx: &mut WorkspaceIndex, classes: Vec<BinaryClass>) {
        idx.binary.classes.extend(classes);
        idx.binary.rebuild_maps();
    }

    fn resolve_first_occ(
        idx: &WorkspaceIndex,
        fid: FileId,
        name: &str,
        kind: OccKind,
    ) -> Option<ResolvedTarget> {
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == name && o.kind == kind)?
            .clone();
        resolve_occurrence(idx, fid, &occ)
    }

    /// Same as [`resolve_first_occ`], but in Strict mode: no global same-name fallback, so the
    /// test only passes when the receiver's type was actually inferred.
    fn resolve_first_occ_strict(
        idx: &WorkspaceIndex,
        fid: FileId,
        name: &str,
        kind: OccKind,
    ) -> Option<ResolvedTarget> {
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == name && o.kind == kind)?
            .clone();
        resolve_occurrence_with_mode(idx, fid, &occ, ResolveMode::Strict)
    }

    fn resolve_nth(
        idx: &WorkspaceIndex,
        fid: FileId,
        name: &str,
        nth: usize,
    ) -> Option<ResolvedTarget> {
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == name)
            .nth(nth)?
            .clone();
        resolve_occurrence(idx, fid, &occ)
    }

    /// #547: an explicit-but-empty lambda parameter list (`{ -> ... }`) must keep the
    /// lambda's receiver scope, exactly like `{ ... }`.
    #[test]
    fn empty_explicit_lambda_params_keep_receiver_scope() {
        let src = r#"package p
class Out { fun append(s: String) {} }
fun buildString(block: Out.() -> Unit): String = ""
fun f() = buildString { append("x") }
fun g() = buildString { -> append("x") }
fun run(block: () -> Unit) {}
fun h() {
    val it = 1
    run { -> println(it) }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let resolved: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "append" && o.kind == OccKind::Call)
            .map(|o| resolve_occurrence(&idx, fid, o))
            .collect();
        assert_eq!(resolved.len(), 2, "both `append` calls must be indexed");
        for (i, r) in resolved.iter().enumerate() {
            match r {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(*did).name, "append", "call {i}")
                }
                other => panic!("append call {i} must resolve to Out.append, got {other:?}"),
            }
        }
        // `{ -> }` declares ZERO parameters: `it` inside it must resolve to the outer `val it`,
        // never to a synthetic lambda parameter.
        match resolve_first_occ(&idx, fid, "it", OccKind::SimpleRef) {
            Some(ResolvedTarget::LocalVar {
                file, binding_idx, ..
            }) => {
                let lb = &idx.file(file).summary.locals[binding_idx];
                assert!(
                    matches!(lb.init_hint, Some(InitExprHint::KnownType(_))),
                    "`it` inside `{{ -> }}` must resolve to the outer `val it`, got {lb:?}"
                );
            }
            other => panic!("expected the outer `val it`, got {other:?}"),
        }
    }

    /// #485: a binary generic lambda receiver (`TurbineTestContext<T>`) leaves `T` unbound.
    /// Extension filtering must treat that bare parameter as unknown, otherwise the extension
    /// that declares the next lambda receiver (`Query<T>.assert { QueryAssert.() -> Unit }`)
    /// is rejected and every member of `QueryAssert` is lost.
    #[test]
    fn unbound_generic_lambda_receiver_keeps_extension_lambda_scope() {
        let src = r#"package p

class Ctx { fun hasRow() {} }
class Query<T>
fun <T> Query<T>.assert(block: Ctx.() -> Unit) {}
class TurbineTestContext<T> { fun awaitItem(): T = TODO() }
class Flow<T>
fun <T> Flow<T>.test(block: TurbineTestContext<T>.() -> Unit) {}
fun makeFlow(): Flow<Query<Int>> = TODO()
fun main() {
    makeFlow().test {
        awaitItem().assert {
            hasRow()
        }
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "hasRow", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "hasRow")
            }
            other => panic!("expected Ctx.hasRow, got {other:?}"),
        }
    }

    /// #485: a local/anonymous object expression captures the extension receiver of the function
    /// it is declared in. Stopping the receiver walk at that boundary lost every unqualified
    /// member call in the object body (`executeQuery(...)` inside `fun SqlDriver.f()`).
    #[test]
    fn anonymous_object_body_keeps_enclosing_extension_receiver() {
        let src = r#"package p

class Driver { fun executeQuery(x: Int) {} }

fun Driver.run() {
    val o = object {
        fun probe() {
            executeQuery(1)
        }
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "executeQuery", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "executeQuery")
            }
            other => panic!("expected Driver.executeQuery, got {other:?}"),
        }
    }

    /// #485: explicit call-site type arguments bind the trailing-lambda receiver's type
    /// parameters (`check<TxImpl> { afterRollback() }` where `block: T.() -> Unit`).
    #[test]
    fn explicit_call_type_args_bind_lambda_receiver() {
        let src = r#"package p

interface Tx { fun afterRollback() {} }
class TxImpl : Tx

inline fun <T> check(block: T.() -> Unit) {}

fun probe() {
    check<TxImpl> {
        afterRollback()
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "afterRollback", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "afterRollback")
            }
            other => panic!("expected Tx.afterRollback, got {other:?}"),
        }
    }

    /// #313: a `val` initialized with an `object : Super { ... }` literal has the anonymous
    /// object type, so body-only members resolve through the variable. A body-only object gets
    /// a real receiver too.
    #[test]
    fn anonymous_object_members_resolve_through_variable() {
        let src = r#"package probe

interface Animal { fun name(): String }

val ao = object : Animal {
    override fun name(): String = "a"
    fun extra(): Int = 1
}

val bodyOnly = object { fun f(): Int = 2 }

fun useAo(): Int = ao.extra() + bodyOnly.f()
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        for (name, kind) in [("extra", OccKind::MemberCall), ("f", OccKind::MemberCall)] {
            match resolve_first_occ_strict(&idx, fid, name, kind) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, name);
                    assert_eq!(
                        idx.decl(DeclId {
                            file: did.file,
                            idx: idx.decl(did).parent_idx.unwrap(),
                        })
                        .name,
                        "AnonymousObject",
                        "{name} must resolve to the anonymous object body, not the supertype"
                    );
                }
                other => panic!("{name}: expected the anonymous object member, got {other:?}"),
            }
        }
    }

    /// #484: a lambda parameter typed with a still-unbound type parameter (`T`) is useless -
    /// it names no concrete type and owns no members - so it must not be reported as the
    /// parameter type. A substituted parameter, an arrow function type and a generic type are
    /// all real types and stay usable.
    #[test]
    fn unbound_type_param_is_not_a_usable_lambda_param_type() {
        let (_tmp, mut idx) = build_single_file(&[]);
        let mut flow = mk_binary_class("bin.Flow", BinaryClassKind::Class, Vec::new());
        flow.type_params = vec!["T".to_string()];
        add_binary_classes(&mut idx, vec![flow]);
        let recv = TypeExpr::parse("bin.Flow");

        let t = TypeExpr::parse("T");
        assert!(
            lambda_param_type_is_unusable(&idx, &t, &[], &["T".to_string()], None),
            "the member's own unbound T is unusable"
        );
        assert!(
            lambda_param_type_is_unusable(&idx, &t, &[], &[], Some(&recv)),
            "the receiver's unbound T is unusable"
        );
        assert!(
            !lambda_param_type_is_unusable(
                &idx,
                &t,
                &[("T".to_string(), "String".to_string())],
                &["T".to_string()],
                Some(&recv),
            ),
            "a substituted T is a real type"
        );
        for usable in ["(T) -> Unit", "List<T>", "kotlin.String"] {
            assert!(
                !lambda_param_type_is_unusable(&idx, &TypeExpr::parse(usable), &[], &["T".to_string()], None),
                "{usable} is not a bare type parameter"
            );
        }
        assert!(
            lambda_param_type_is_unusable(&idx, &TypeExpr::parse("T?"), &[], &["T".to_string()], None),
            "nullability does not make a bare type parameter usable"
        );
    }

    /// #484: an overload that cannot accept a named argument at the call site is not the
    /// overload being called (`items(items = ...)` vs `items(count = ...)`).
    #[test]
    fn named_arg_mismatch_counts_foreign_named_arguments() {
        let m = mk_binary_member(
            "items",
            true,
            None,
            &[("count", "kotlin.Int"), ("key", "kotlin.Function1<kotlin.Int, kotlin.Any>?")],
            &[],
            "kotlin.Unit",
        );
        let named = |n: &str| ArgTypeHint::Named(n.to_string(), Box::new(ArgTypeHint::Unknown));
        assert_eq!(named_arg_mismatch_count(&m, &[named("key")]), 0);
        assert_eq!(named_arg_mismatch_count(&m, &[named("items"), named("key")]), 1);
        assert_eq!(
            named_arg_mismatch_count(
                &m,
                &[ArgTypeHint::Lambda { arity: Some(1), trailing: true, return_hint: None }],
            ),
            0,
            "positional and trailing arguments never count as a named mismatch"
        );
    }

    /// #484: a lambda whose argument list carries a name the selected overload does not
    /// declare must not be typed from that overload - the element member then still
    /// resolves through the real element type.
    #[test]
    fn lambda_param_ignores_overload_missing_a_named_argument() {
        let src = r#"package probe

class Element { fun reveal(): Int = 1 }

class Registry {
    fun add(count: Int, key: (Int) -> Any) {}
}

fun Registry.add(items: List<Element>, key: (Element) -> Any) {}

fun use(r: Registry) {
    r.add(items = listOf(Element()), key = { it.reveal() })
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "reveal", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "reveal");
                let parent = idx.decl(did).parent_idx.unwrap();
                assert_eq!(
                    idx.decl(DeclId { file: fid, idx: parent }).name,
                    "Element",
                    "`it` must be the element type, never the `count: Int` overload's Int"
                );
            }
            other => panic!("it.reveal must resolve on Element, got {other:?}"),
        }
    }

    /// #312: `this@label` inside a lambda resolves to the lambda's receiver when the label is
    /// the callee name (the lambda's implicit label).
    #[test]
    fn labeled_this_resolves_to_lambda_receiver() {
        let src = r#"package probe

interface CoroutineScope { fun launch(): Int }

inline fun parZip(block: CoroutineScope.() -> Int): Int = block()

fun use(): Int = parZip { this@parZip.launch() }
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "launch", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "launch");
                let parent = idx.decl(did).parent_idx.unwrap();
                assert_eq!(idx.decl(DeclId { file: fid, idx: parent }).name, "CoroutineScope");
            }
            other => panic!("this@parZip.launch must resolve on CoroutineScope, got {other:?}"),
        }
    }

    /// #314: `if` / `when` / `try` initializers keep their type when every branch agrees.
    #[test]
    fn branch_expression_initializers_infer_local_type() {
        let src = r#"package probe

class Loaded(val payload: String)

fun use(flag: Boolean) {
    val x = if (flag) Loaded("a") else Loaded("b")
    x.payload.length

    val y = when (flag) {
        true -> Loaded("a")
        false -> Loaded("b")
    }
    y.payload.length

    val z = try { Loaded("a") } catch (e: Exception) { Loaded("b") }
    z.payload.length
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        let uses: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "payload" && o.kind == OccKind::MemberAccess)
            .cloned()
            .collect();
        assert_eq!(uses.len(), 3, "expected x/y/z payload accesses, got {uses:?}");
        for occ in uses {
            match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, "payload");
                }
                other => panic!("payload at {:?}: expected Loaded.payload, got {other:?}", occ.span),
            }
        }
    }

    /// Safety counterpart of #314: agreeing *literal* branches stay untyped, so Strict mode
    /// never binds an arbitrary same-name extension on the receiver
    /// (`pkg_strict_extension_lookup_guards_when_receiver_inference_fails`).
    #[test]
    fn literal_branch_initializers_stay_unknown_for_strict_extensions() {
        let src = r#"package probe

fun Int.only(): Int = this
fun String.only(): Int = length

fun useOnly(cond: Boolean) {
    val x = if (cond) "a" else "b"
    x.only()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        assert!(
            resolve_first_occ_strict(&idx, fid, "only", OccKind::MemberCall).is_none(),
            "literal branch receiver must stay unknown in Strict mode"
        );
    }

    /// #283: a non-public `@Metadata` constructor is not offered for display, but its named
    /// parameters must still resolve at call sites that legally reach it (friend paths,
    /// same-module `internal`, `super(...)`).
    #[test]
    fn named_arg_resolves_to_hidden_non_public_constructor() {
        let src = r#"package p
import com.example.Foo
fun probe() { Foo(secret = 1) }
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let hidden = mk_binary_member(
            knav_binary::HIDDEN_CTOR_MEMBER,
            true,
            Some("com.example.Foo"),
            &[("secret", "Int")],
            &[],
            "Unit",
        );
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "com.example.Foo",
                BinaryClassKind::Class,
                vec![hidden],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "secret", OccKind::NamedArg) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, ..}) => {
                assert_eq!(fqn, "com.example.Foo");
                assert_eq!(member_name, None);
            }
            other => panic!("expected the hidden constructor, got {other:?}"),
        }
    }

    /// #373: a secondary-constructor parameter is a distinct symbol from the primary
    /// constructor property that happens to share its name.
    #[test]
    fn named_arg_binds_to_secondary_constructor_param_not_primary_property() {
        let src = r#"package p

class Person(val name: String, val age: Int) {
    constructor(name: Int) : this(name.toString(), 0)
}

fun probe() { Person(name = 5) }
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "name", OccKind::NamedArg) {
            Some(ResolvedTarget::NamedParam { decl, param_name, .. }) => {
                let d = idx.decl(decl);
                assert_eq!(
                    d.kind,
                    DeclKind::Constructor,
                    "named arg must bind the secondary constructor param, got {:?} ({})",
                    d.kind,
                    d.fqn
                );
                assert_eq!(param_name.as_str(), "name");
            }
            other => panic!("expected named param on secondary ctor, got {other:?}"),
        }
    }

    /// #267: a trailing lambda binds the LAST parameter (or the last function-typed one), not
    /// the next positional slot - a defaulted parameter before it must not make the
    /// inapplicable overload win.
    #[test]
    fn trailing_lambda_binds_function_type_param_after_defaulted_param() {
        let src = r#"package p

fun render(text: String) {}
fun render(prefix: Int = 0, content: () -> Unit) {}

fun probe() {
    render { }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "render", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).params.last().and_then(|p| p.type_ref.as_deref()),
                Some("() -> Unit"),
                "render {{ }} must bind render(prefix: Int = 0, content: () -> Unit)"
            ),
            other => panic!("expected the lambda overload, got {other:?}"),
        }
    }

    /// #267: named arguments claim their slots first; the trailing lambda must still bind the
    /// last function-typed parameter rather than the next defaulted one.
    #[test]
    fn trailing_lambda_after_named_arg_binds_function_type_param() {
        let src = r#"package p

fun render(prefix: Int = 0, suffix: Int = 0, content: () -> Unit) {}
fun render(prefix: Int = 0, suffix: Int = 0, text: String) {}

fun probe() {
    render(prefix = 1) { }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_nth(&idx, fid, "render", 2) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).params.last().and_then(|p| p.type_ref.as_deref()),
                Some("() -> Unit"),
                "render(prefix = 1) {{ }} must bind the lambda overload"
            ),
            other => panic!("expected the lambda overload, got {other:?}"),
        }
    }

    /// #298/#381: overload scoring takes the trailing-lambda flag from the recorded hint
    /// (once per pick, and with no caller-file read at all) and still chooses the same
    /// overload.
    #[test]
    fn overload_scoring_uses_recorded_trailing_lambda() {
        let src = r#"package p

fun run(callback: () -> Unit) {}
fun run(callback: String) {}
fun run(callback: Int) {}
fun run(callback: Long) {}

fun probe() {
    run { }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let file = idx.file(fid);
        let occ = file
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "run" && o.kind == OccKind::Call)
            .expect("call occurrence");
        let hints = file
            .summary
            .call_arg_type_hints
            .iter()
            .find(|(span, _)| *span == occ.span)
            .map(|(_, hs)| hs.as_slice())
            .expect("arg hints for the call");
        assert!(
            matches!(
                hints.last().map(|h| h.value()),
                Some(ArgTypeHint::Lambda {
                    trailing: true,
                    ..
                })
            ),
            "the call must end in a trailing lambda hint: {hints:?}"
        );
        let cands = idx.name_to_decls.get("run").cloned().expect("overloads");
        assert!(cands.len() > 1, "need more than one overload candidate");

        let best = pick_best_decl(&idx, fid, &cands, occ.arg_count, hints)
            .expect("an overload must be chosen");

        assert_eq!(
            idx.decl(best).params.last().and_then(|p| p.type_ref.as_deref()),
            Some("() -> Unit"),
            "the trailing lambda must still bind the lambda overload"
        );
    }

    /// #381: resolving named-argument calls must never re-read the caller's source text to
    /// decide whether a lambda is trailing. That per-occurrence file read made `knav stats`
    /// hang on Compose-heavy projects.
    ///
    /// The source file is removed after indexing, so the trailing-vs-positional distinction
    /// can only come from the parsed summary. A resolver that re-reads the source loses it
    /// and treats every lambda as trailing, which is observed on the parenthesized calls
    /// below (`render(title = "t", { })` must fill the first positional slot, not the last
    /// function parameter). No timing is involved, and the fixture has hundreds of calls.
    #[test]
    fn named_arg_lambda_scoring_never_rereads_caller_source() {
        const CALLS: usize = 100;
        let mut src = String::from(
            "package p\n\n\
             fun render(prefix: Int = 0, title: String = \"\", content: () -> Unit) {}\n\
             fun render(content: () -> Unit, prefix: Int = 0, title: String = \"\") {}\n\n\
             fun probe() {\n",
        );
        for i in 0..CALLS {
            src.push_str(&format!("    render(title = \"t{i}\") {{ }}\n"));
        }
        for i in 0..CALLS {
            src.push_str(&format!("    render(title = \"p{i}\", {{ }})\n"));
        }
        src.push_str("}\n");

        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", &src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        // No source text is available from here on: every lambda decision must come from the
        // parsed summary.
        std::fs::remove_file(&path).unwrap();

        let file = idx.file(fid);
        let calls: Vec<_> = file
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "render" && o.kind == OccKind::Call)
            .collect();
        let named: Vec<_> = file
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "title" && o.kind == OccKind::NamedArg)
            .collect();
        assert_eq!(calls.len(), 2 * CALLS, "one call occurrence per call");
        assert_eq!(named.len(), 2 * CALLS, "one named-argument occurrence per call");

        // `render(title = ...) { }`: the trailing lambda binds the last function parameter,
        // so the overload whose first parameter is `Int` (title/prefix/content) wins.
        for occ in &calls[..CALLS] {
            match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("Int"),
                    "the trailing lambda must bind the last function parameter"
                ),
                other => panic!("expected the trailing-lambda overload, got {other:?}"),
            }
        }
        // `render(title = ..., { })`: the lambda is inside the parentheses, so it is the first
        // positional argument and the overload whose first parameter is the function type
        // (content/prefix/title) wins.
        for occ in &calls[CALLS..] {
            match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                    idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some("() -> Unit"),
                    "a parenthesized lambda is positional, not trailing"
                ),
                other => panic!("expected the positional-lambda overload, got {other:?}"),
            }
        }
        for (i, occ) in named.iter().enumerate() {
            let expected = if i < CALLS { "Int" } else { "() -> Unit" };
            match resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::NamedParam { decl, .. }) => assert_eq!(
                    idx.decl(decl).params.first().and_then(|p| p.type_ref.as_deref()),
                    Some(expected),
                    "named argument {} must bind the same overload as its call",
                    i
                ),
                other => panic!("expected a named parameter, got {other:?}"),
            }
        }
    }

    /// #264: an arity-mismatched workspace member must not suppress an exact-arity binary
    /// member extension that is in dispatch scope.
    #[test]
    fn arity_mismatched_workspace_member_does_not_suppress_binary_member_extension() {
        let src = r#"package p
import com.lib.Wrapper

class Widget {
    fun weight(): Int = 0
}

fun use(w: Widget) {
    Wrapper {
        w.weight(1f)
    }
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut wrapper_facade = mk_binary_class(
            "com.lib.WrapperKt",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member(
                "Wrapper",
                true,
                None,
                &[("content", "RowContent")],
                &[],
                "Unit",
            )],
        );
        wrapper_facade.typealiases = vec![BinaryTypeAlias {
            name: "RowContent".to_string(),
            target: "androidx.compose.foundation.layout.RowScope.() -> Unit".to_string(),
            type_params: Vec::new(),
        }];
        add_binary_classes(
            &mut idx,
            vec![
                wrapper_facade,
                mk_binary_class(
                    "androidx.compose.foundation.layout.RowScope",
                    BinaryClassKind::Interface,
                    vec![mk_binary_member(
                        "weight",
                        true,
                        Some("Widget"),
                        &[("weight", "Float")],
                        &[],
                        "Unit",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "weight", OccKind::MemberCall) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, .. }) => {
                assert_eq!(fqn, "androidx.compose.foundation.layout.RowScope");
                assert_eq!(member_name.as_deref(), Some("weight"));
            }
            other => panic!("exact-arity binary member extension lost to {other:?}"),
        }
    }

    /// #269: exact-arity binary members must be ranked jointly across the whole supertype
    /// BFS by argument-type match, not by class distance.
    #[test]
    fn binary_exact_arity_member_ranks_across_bfs_by_argument_type() {
        let src = r#"package p

fun use(b: B) {
    b.f("s")
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let a = mk_binary_class(
            "p.A",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "f",
                true,
                None,
                &[("x", "kotlin.String")],
                &[],
                "Unit",
            )],
        );
        let mut b = mk_binary_class(
            "p.B",
            BinaryClassKind::Class,
            vec![mk_binary_member(
                "f",
                true,
                None,
                &[("x", "kotlin.Int")],
                &[],
                "Unit",
            )],
        );
        b.super_fqn = Some("p.A".to_string());
        add_binary_classes(&mut idx, vec![a, b]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "f", OccKind::MemberCall) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, .. }) => {
                assert_eq!(fqn, "p.A", "B.f(Int) must not shadow applicable A.f(String)");
                assert_eq!(member_name.as_deref(), Some("f"));
            }
            other => panic!("expected A.f(String), got {other:?}"),
        }
    }

    /// #277: `Json.parseToJsonElement` reaches the companion object of `Json` even when the
    /// companion is named `Default` (kotlinx.serialization) rather than `Companion`.
    #[test]
    fn binary_member_lookup_follows_a_named_companion() {
        let src = r#"package p
import com.lib.Json

fun use() {
    Json.parseToJsonElement("{}")
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let outer = mk_binary_class(
            "com.lib.Json",
            BinaryClassKind::Class,
            vec![BinaryMember::new(
                "Default",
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
                "com.lib.Json.Default",
            )],
        );
        let mut companion = mk_binary_class(
            "com.lib.Json.Default",
            BinaryClassKind::Object,
            vec![mk_binary_member(
                "parseToJsonElement",
                true,
                None,
                &[("s", "String")],
                &[],
                "JsonElement",
            )],
        );
        // A nested class keeps the package of its outermost class, not its outer FQN.
        companion.package = "com.lib".to_string();
        add_binary_classes(&mut idx, vec![outer, companion]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "parseToJsonElement", OccKind::MemberCall) {
            Some(ResolvedTarget::BinarySymbol {
                fqn, member_name, ..
            }) => {
                assert_eq!(fqn, "com.lib.Json.Default");
                assert_eq!(member_name.as_deref(), Some("parseToJsonElement"));
            }
            other => panic!("named companion member lost: {other:?}"),
        }
    }

    /// #279: an extension declared on `A.Row` must not bind a call on the unrelated `B.Row`
    /// just because both simple names are `Row`.
    #[test]
    fn extension_receiver_does_not_cross_bind_unrelated_same_named_types() {
        let src = r#"package p

class A { class Row }
class B { class Row }

fun A.Row.highlight(): Int = 1

fun probe(r: B.Row) {
    r.highlight()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        assert!(
            resolve_first_occ(&idx, fid, "highlight", OccKind::MemberCall).is_none(),
            "A.Row.highlight must not bind on B.Row"
        );
    }

    /// #279 positive guard: the same extension still binds on its own receiver type.
    #[test]
    fn extension_receiver_still_binds_its_own_same_named_type() {
        let src = r#"package p

class A { class Row }
class B { class Row }

fun A.Row.highlight(): Int = 1

fun probe(r: A.Row) {
    r.highlight()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "highlight", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "highlight");
            }
            other => panic!("A.Row.highlight lost on A.Row: {other:?}"),
        }
    }

    /// #265: `kotlin.collections.ArrayList` is a JVM `typealias`, not a class: the
    /// default-import loop must expand it in type positions in both modes.
    #[test]
    fn default_imported_stdlib_typealias_resolves_in_type_positions() {
        let src = r#"package p
class C {
    val xs: ArrayList<String> = ArrayList()
    val m: HashMap<String, Int> = HashMap()
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut facade = mk_binary_class(
            "kotlin.collections.CollectionsKt",
            BinaryClassKind::FileFacade,
            Vec::new(),
        );
        facade.typealiases = vec![
            BinaryTypeAlias {
                name: "ArrayList".to_string(),
                target: "java.util.ArrayList".to_string(),
                type_params: vec!["E".to_string()],
            },
            BinaryTypeAlias {
                name: "HashMap".to_string(),
                target: "java.util.HashMap".to_string(),
                type_params: vec!["K".to_string(), "V".to_string()],
            },
        ];
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("java.util.ArrayList", BinaryClassKind::Class, Vec::new()),
                mk_binary_class("java.util.HashMap", BinaryClassKind::Class, Vec::new()),
                facade,
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            for (name, expected) in [
                ("ArrayList", "java.util.ArrayList"),
                ("HashMap", "java.util.HashMap"),
            ] {
                let occ = idx
                    .file(fid)
                    .summary
                    .occurrences
                    .iter()
                    .find(|o| o.name == name && o.kind == OccKind::TypeRef)
                    .unwrap()
                    .clone();
                match resolve_occurrence_with_mode(&idx, fid, &occ, mode) {
                    Some(ResolvedTarget::BinarySymbol { fqn, .. }) => assert_eq!(
                        fqn, expected,
                        "{name} type position, mode {mode:?}"
                    ),
                    other => panic!("{name}: expected {expected}, got {other:?} (mode {mode:?})"),
                }
            }
        }
    }

    /// #265: even when the JDK target class is not indexed, the default-imported alias still
    /// resolves (to its stub, whose supertype is the JVM target) instead of nothing.
    #[test]
    fn default_imported_stdlib_typealias_resolves_without_target_class() {
        let src = r#"package p
class C {
    val xs: ArrayList<String> = ArrayList()
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut facade = mk_binary_class(
            "kotlin.collections.CollectionsKt",
            BinaryClassKind::FileFacade,
            Vec::new(),
        );
        facade.typealiases = vec![BinaryTypeAlias {
            name: "ArrayList".to_string(),
            target: "java.util.ArrayList".to_string(),
            type_params: vec!["E".to_string()],
        }];
        add_binary_classes(&mut idx, vec![facade]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for mode in [ResolveMode::Lenient, ResolveMode::Strict] {
            let occ = idx
                .file(fid)
                .summary
                .occurrences
                .iter()
                .find(|o| o.name == "ArrayList" && o.kind == OccKind::TypeRef)
                .unwrap()
                .clone();
            match resolve_occurrence_with_mode(&idx, fid, &occ, mode) {
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                    let super_fqn = idx
                        .binary
                        .lookup_fqn(&fqn)
                        .and_then(|c| c.super_fqn.as_deref());
                    assert_eq!(
                        super_fqn,
                        Some("java.util.ArrayList"),
                        "{fqn} must stand for java.util.ArrayList (mode {mode:?})"
                    );
                }
                other => panic!("expected the ArrayList alias stub, got {other:?}"),
            }
        }
    }

    /// #278: a Java call into a workspace Kotlin file facade must keep its argument type
    /// hints, so same-arity facade overloads bind by argument type, not declaration order.
    #[test]
    fn java_file_facade_call_uses_argument_type_hints() {
        let kotlin = r#"package p
fun overload(x: Int) = x
fun overload(x: String) = x.length
"#;
        let java = r#"package p;
public class Bar {
    int n = FooKt.overload("hello");
}
"#;
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/Foo.kt", kotlin),
            ("app/src/main/java/p/Bar.java", java),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Bar.java"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "overload")
            .expect("Java call occurrence")
            .clone();
        match resolve_occurrence(&idx, fid, &occ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                Some("String"),
                "FooKt.overload(\"hello\") must bind overload(x: String)"
            ),
            other => panic!("expected the String overload, got {other:?}"),
        }
    }

    /// #280: a binary member parameter spelled as a type parameter is generic, not a
    /// definite mismatch, so it must not lose to a concrete same-arity overload.
    #[test]
    fn binary_type_parameter_parameter_is_not_a_mismatch() {
        let src = r#"package p

fun use(b: Box) {
    b.get("s")
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let concrete = mk_binary_member("get", true, None, &[("x", "Int")], &[], "Unit");
        let generic = mk_binary_member("get", true, None, &[("x", "T")], &[], "Unit")
            .with_type_params(&["T".to_string()]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Box",
                BinaryClassKind::Class,
                vec![concrete, generic],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "get", OccKind::MemberCall) {
            Some(ResolvedTarget::BinarySymbol { member_index, .. }) => assert_eq!(
                member_index,
                Some(1),
                "get(x: T) must outrank get(x: Int) for a String argument"
            ),
            other => panic!("expected the generic binary member, got {other:?}"),
        }
    }

    /// #281: a parenthesized lambda is positional; it must not be pinned to the last
    /// function-typed parameter like a trailing lambda.
    #[test]
    fn parenthesized_lambda_binds_first_positional_function_param() {
        let src = r#"package p

fun pick(cb: (String) -> Unit, extra: (Int, Int) -> Unit) {}
fun pick(cb: (Int, Int) -> Unit, extra: (String) -> Unit) {}

fun probe() {
    pick({ s: String -> })
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ(&idx, fid, "pick", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(
                idx.decl(did).params.first().and_then(|p| p.type_ref.as_deref()),
                Some("(String) -> Unit"),
                "a parenthesized lambda must bind cb positionally"
            ),
            other => panic!("expected pick(cb: (String) -> Unit, ...), got {other:?}"),
        }
    }

    /// #282: a binary facade extension from the caller's own package is in scope without an
    /// import, so Strict resolution (references/rename) must find it.
    #[test]
    fn same_package_binary_facade_extension_resolves_in_strict_mode() {
        let src = r#"package com.ex

fun use(w: Widget) {
    w.ext()
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/com/ex/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class("com.ex.Widget", BinaryClassKind::Class, Vec::new()),
                mk_binary_class(
                    "com.ex.HelpersKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "ext",
                        true,
                        Some("Widget"),
                        &[],
                        &[],
                        "Int",
                    )],
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/com/ex/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "ext" && o.kind == OccKind::MemberCall)
            .unwrap()
            .clone();
        match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, .. }) => {
                assert_eq!(fqn, "com.ex.HelpersKt");
                assert_eq!(member_name.as_deref(), Some("ext"));
            }
            other => panic!("same-package binary extension lost in Strict mode: {other:?}"),
        }
    }

    /// #282: same-package binary facade top-level functions are in unqualified scope.
    #[test]
    fn same_package_binary_facade_function_resolves_in_strict_mode() {
        let src = r#"package com.ex

fun use() {
    helper()
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/com/ex/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "com.ex.HelpersKt",
                BinaryClassKind::FileFacade,
                vec![mk_binary_member("helper", true, None, &[], &[], "Int")],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/com/ex/A.kt"))
            .unwrap();
        let occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "helper" && o.kind == OccKind::Call)
            .unwrap()
            .clone();
        match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
            Some(ResolvedTarget::BinarySymbol { fqn, member_name, .. }) => {
                assert_eq!(fqn, "com.ex.HelpersKt");
                assert_eq!(member_name.as_deref(), Some("helper"));
            }
            other => panic!("same-package binary function lost in Strict mode: {other:?}"),
        }
    }

    /// #293: a class extending a generic typealias supertype must still map the alias target's
    /// type parameters (`Impl : StringBox`, `typealias StringBox = Box<String>` -> `Box.T = String`),
    /// while an unrelated hierarchy keeps its own arguments and an unrelated type maps to nothing.
    #[test]
    fn generic_typealias_supertype_maps_target_type_params() {
        let src = r#"package p

open class Box<T>(val item: T) {
    fun get(): T = item
}

typealias StringBox = Box<String>

class Impl : StringBox("s")

class IntImpl : Box<Int>(1)

class Plain

fun use(i: Impl) {
    val s = i.get()
    s.length
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let box_did = idx.fqn_to_decls["p.Box"][0];
        let mut text_cache = SupertypeTextCache::default();
        let mut mapping = |recv: &str| {
            receiver_type_param_mapping(
                &idx,
                fid,
                None,
                ResolveMode::Lenient,
                &TypeExpr::parse(recv),
                box_did,
                &mut text_cache,
            )
        };
        assert_eq!(
            mapping("Impl"),
            Some(vec![("T".to_string(), "String".to_string())]),
            "generic arguments must be substituted through the typealias supertype"
        );
        assert_eq!(
            mapping("IntImpl"),
            Some(vec![("T".to_string(), "Int".to_string())]),
            "an unrelated hierarchy must keep its own argument"
        );
        assert_eq!(
            mapping("Plain"),
            None,
            "unrelated types must not cross-bind"
        );

        // The member return type must substitute to the concrete argument, not leak `T`.
        let s = idx
            .file(fid)
            .summary
            .locals
            .iter()
            .find(|lb| lb.name == "s")
            .expect("local `s` binding");
        let s_ty = infer_local_binding_type(&idx, fid, s, None, 0).expect("inferred type of `s`");
        assert_eq!(s_ty.simple_base(), "String");
    }

    /// #358: a typealias chain longer than five must expand fully (the old fixed depth cap
    /// silently returned a partially expanded alias, hiding the function-type labels), and a
    /// cyclic alias must terminate instead of recursing forever.
    #[test]
    fn long_typealias_chain_expands_fully_and_cycles_terminate() {
        let src = r#"package p

typealias A = B
typealias B = C
typealias C = D
typealias D = E
typealias E = F
typealias F = Handler
typealias Handler = (value: Int) -> Unit

typealias LoopA = LoopB
typealias LoopB = LoopA

fun use(h: A) {
    h(value = 1)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        let expanded = expand_typealias(
            &idx,
            fid,
            &TypeExpr::parse("A"),
            None,
            ResolveMode::Lenient,
            0,
        );
        assert_eq!(expanded.format(), "(value: Int) -> Unit");
        assert_eq!(expanded.function_arity(), Some(1));
        assert_eq!(expanded.function_param_name(0).as_deref(), Some("value"));

        // The named argument sees the fully expanded function type, not the alias name.
        match resolve_first_occ(&idx, fid, "value", OccKind::NamedArg) {
            Some(ResolvedTarget::NamedParam { param_name, .. }) => {
                assert_eq!(param_name.as_str(), "value")
            }
            other => panic!("expected named parameter `value`, got {other:?}"),
        }

        // A cycle must break deterministically rather than hang or overflow the stack.
        let cyclic = expand_typealias(
            &idx,
            fid,
            &TypeExpr::parse("LoopA"),
            None,
            ResolveMode::Lenient,
            0,
        );
        assert_eq!(cyclic.format(), "LoopA");
    }

    /// #297: null checks narrow exactly like `is` checks. `x` in `if (x != null)` and the
    /// parameter of `x?.let` are known non-null, so they carry the `smartCast` modifier and
    /// their type lookup drops `?`; the `else` branch, a shadowing local, and
    /// `x?.forEach { it }` (whose parameter is an element) must not be narrowed.
    #[test]
    fn null_check_smart_cast_modifier_and_narrowed_type() {
        use crate::semantic_tokens::{MOD_SMART_CAST, collect_semantic_tokens};

        let src = r#"package p
class Widget(val name: String) { fun draw() {} }
fun render(x: Widget?) {
    if (x != null) {
        x.draw()
        x.name
    } else {
        x.hashCode()
    }
    if (x != null) {
        val x = "shadow"
        x.length
    }
    x?.let { it.draw(); it.name }
    x?.forEach { it.hashCode() }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let path = tmp.path().join("app/src/main/kotlin/p/A.kt");
        let fid = idx.file_id_for_path(&path).unwrap();
        let file = idx.file(fid);
        let toks = collect_semantic_tokens(&idx, fid);
        let at = |needle: &str| src.find(needle).unwrap() as u32;
        let has_smart_cast = |needle: &str| {
            let byte = at(needle);
            toks.iter()
                .any(|t| t.span.start_byte == byte && t.modifiers & MOD_SMART_CAST != 0)
        };

        assert!(has_smart_cast("x.draw()"), "x inside `if (x != null)`");
        assert!(has_smart_cast("x.name"), "x.name inside `if (x != null)`");
        assert!(
            !has_smart_cast("x.hashCode()"),
            "the else of `x != null` is the null branch"
        );
        assert!(
            !has_smart_cast("x.length"),
            "inner `val x` shadows the narrowed parameter"
        );
        assert!(
            has_smart_cast("it.draw()"),
            "?.let narrows its implicit parameter"
        );
        assert!(
            has_smart_cast("it.name"),
            "?.let narrows its implicit parameter"
        );
        assert!(
            !has_smart_cast("it.hashCode()"),
            "?.forEach's parameter is an element, not the receiver"
        );

        // The narrowed type drops nullability for member/type lookup.
        let occ = |needle: &str| {
            let byte = at(needle);
            file.summary
                .occurrences
                .iter()
                .find(|o| o.span.start_byte == byte)
                .unwrap()
        };
        let target = resolve_occurrence(&idx, fid, occ("x.name")).expect("x.name target");
        let ty = non_null_smart_cast_type(&idx, &target, occ("x.name")).expect("non-null type");
        assert_eq!(ty.format(), "Widget");
        assert!(!ty.nullable);
        let target = resolve_occurrence(&idx, fid, occ("it.name")).expect("it.name target");
        let ty = non_null_smart_cast_type(&idx, &target, occ("it.name")).expect("non-null it");
        assert_eq!(ty.format(), "Widget");
        assert!(!ty.nullable);
    }

    /// #333: a generic extension's return type must substitute through the receiver's
    /// supertype graph and into nested type arguments, not only for a base-equal receiver
    /// with a bare type parameter at the same position.
    #[test]
    fn generic_extension_return_type_substitutes_through_supertypes_and_nested_args() {
        let src = r#"package probe
class Payload { fun marker(): Int = 1 }

interface Source<T>
class Impl : Source<Payload>
fun <T> Source<T>.value(): T = null as T
fun useSubtype(i: Impl) { i.value().marker() }
fun useSameBase(s: Source<Payload>) { s.value().marker() }

class Box<T>(val item: T)
fun <T> Box<List<T>>.flat(): T = null as T
fun useNested(b: Box<List<Payload>>) { b.flat().marker() }
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        let markers: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "marker" && o.kind == OccKind::MemberCall)
            .cloned()
            .collect();
        assert_eq!(markers.len(), 3, "three `.marker()` call sites");
        for occ in markers {
            match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, "marker");
                }
                other => panic!(
                    "marker at byte {} must resolve through the generic extension return type, got {other:?}",
                    occ.span.start_byte
                ),
            }
        }
    }

    /// #334: a member extension of a generic dispatch receiver must bind the owner's type
    /// parameter from the implicit receiver (`with(h: Host<Payload>)`), not leave it raw.
    #[test]
    fn member_extension_of_generic_dispatch_receiver_binds_owner_type_param() {
        let src = r#"package probe
class Target
class Payload { fun marker(): Int = 1 }

class Host<T> { fun Target.wrap(): T = null as T }
fun use(h: Host<Payload>, t: Target) { with(h) { t.wrap().marker() } }

class HostOk { fun Target.wrapOk(): Payload = Payload() }
fun useOk(h: HostOk, t: Target) { with(h) { t.wrapOk().marker() } }
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        let markers: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "marker" && o.kind == OccKind::MemberCall)
            .cloned()
            .collect();
        assert_eq!(markers.len(), 2, "two `.marker()` call sites");
        for occ in markers {
            match resolve_occurrence_with_mode(&idx, fid, &occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    assert_eq!(idx.decl(did).name, "marker");
                }
                other => panic!(
                    "marker at byte {} must resolve through the dispatch receiver's type argument, got {other:?}",
                    occ.span.start_byte
                ),
            }
        }
    }

    /// #335: an extension on a bare type parameter is a generic wildcard receiver for any
    /// identifier name (`Element`, `Item`), not only single uppercase letters (`T`).
    #[test]
    fn extension_on_bare_type_param_matches_any_param_name() {
        let src = r#"package probe
class Leaf { fun only(): Int = 1 }

fun <Element> Element.wrap(): Element = this
fun <T> T.wrapOk(): T = this
fun use(l: Leaf) {
    l.wrap()
    l.wrapOk()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/probe/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/probe/A.kt"))
            .unwrap();
        for name in ["wrap", "wrapOk"] {
            match resolve_first_occ_strict(&idx, fid, name, OccKind::MemberCall) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, name),
                other => panic!("{name}: expected the generic extension, got {other:?}"),
            }
        }
    }

    /// #336: an extension imported under an alias is callable under that alias with a
    /// receiver (`import p1.alias as renamed; r.renamed()`).
    #[test]
    fn aliased_extension_import_resolves_at_qualified_call_site() {
        let files = [
            (
                "app/src/main/kotlin/p1/Alias.kt",
                "package p1\nclass Recv\nfun Recv.alias(): Recv = this\n",
            ),
            (
                "app/src/main/kotlin/p2/UseAlias.kt",
                "package p2\nimport p1.Recv\nimport p1.alias as renamed\nfun use(r: Recv) { r.renamed() }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p2/UseAlias.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "renamed", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "alias"),
            other => panic!("renamed: expected the aliased extension `alias`, got {other:?}"),
        }
    }

    /// Resolve the `tag` member call in `Use.kt` and return the package of the declaration it
    /// bound to, so extension-precedence tests can assert which scope won.
    fn resolved_extension_package(
        idx: &WorkspaceIndex,
        fid: FileId,
    ) -> String {
        match resolve_first_occ_strict(idx, fid, "tag", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                idx.file(did.file).summary.package.clone()
            }
            other => panic!("tag: expected a workspace extension declaration, got {other:?}"),
        }
    }

    /// #339: a same-package extension beats a star-imported one (Kotlin scope order is
    /// explicit import < same package < star import).
    #[test]
    fn same_package_extension_outranks_star_import() {
        let files = [
            (
                "app/src/main/kotlin/p/Tag.kt",
                "package p\nfun String.tag(): Int = 1\n",
            ),
            (
                "app/src/main/kotlin/q/Tag.kt",
                "package q\nfun String.tag(): Int = 2\n",
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                "package p\nimport q.*\nfun use(s: String) = s.tag()\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        assert_eq!(resolved_extension_package(&idx, fid), "p");
    }

    /// #339: an explicit import still outranks a same-package extension.
    #[test]
    fn explicit_import_extension_outranks_same_package() {
        let files = [
            (
                "app/src/main/kotlin/p/Tag.kt",
                "package p\nfun String.tag(): Int = 1\n",
            ),
            (
                "app/src/main/kotlin/q/Tag.kt",
                "package q\nfun String.tag(): Int = 2\n",
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                "package p\nimport q.tag\nfun use(s: String) = s.tag()\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Use.kt"))
            .unwrap();
        assert_eq!(resolved_extension_package(&idx, fid), "q");
    }
    /// #340: a Java class extending a generic supertype with concrete arguments must
    /// substitute them into inherited member return types (`IntBox extends Box<Integer>`
    /// makes `value()` return `Integer`, not the unsubstituted `T`).
    #[test]
    fn java_generic_supertype_arguments_substitute_inherited_members() {
        let files = [
            (
                "app/src/main/java/p/Box.java",
                "package p;\npublic class Box<T> { public T value() { return null; } }\n",
            ),
            (
                "app/src/main/java/p/Integer.java",
                "package p;\npublic class Integer { public int intValue() { return 0; } }\n",
            ),
            (
                "app/src/main/java/p/IntBox.java",
                "package p;\npublic class IntBox extends Box<Integer> {}\n",
            ),
            (
                "app/src/main/java/p/Use.java",
                "package p;\nclass Use { void f(IntBox b) { b.value().intValue(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Use.java"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "intValue", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "intValue"),
            other => panic!("b.value().intValue() must resolve through Box<Integer>: {other:?}"),
        }
    }

    /// #341: a Java multi-catch variable carries every alternative type, so a member
    /// declared on a non-first alternative still resolves (`IOException | SQLException`).
    #[test]
    fn java_multi_catch_variable_sees_every_alternative_type() {
        let files = [
            (
                "app/src/main/java/p/IOException.java",
                "package p;\npublic class IOException {}\n",
            ),
            (
                "app/src/main/java/p/SQLException.java",
                "package p;\npublic class SQLException { public int getErrorCode() { return 0; } }\n",
            ),
            (
                "app/src/main/java/p/Use.java",
                "package p;\nclass Use { void f() { try { } catch (IOException | SQLException e) { e.getErrorCode(); } } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Use.java"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "getErrorCode", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).name, "getErrorCode")
            }
            other => panic!(
                "e.getErrorCode() must resolve through SQLException in a multi-catch: {other:?}"
            ),
        }
    }

    /// #342: a Java package-private type is still visible from the same package.
    #[test]
    fn java_package_private_type_visible_from_same_package() {
        let files = [
            (
                "app/src/main/java/a/Helper.java",
                "package a;\nclass Helper { void secret() {} }\n",
            ),
            (
                "app/src/main/java/a/Use.java",
                "package a;\nclass Use { void f() { new Helper(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/a/Use.java"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "Helper", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "Helper"),
            other => panic!("same-package package-private type lost: {other:?}"),
        }
    }

    /// #342: a Java package-private type must not resolve from an unrelated package.
    #[test]
    fn java_package_private_type_hidden_from_other_package() {
        let files = [
            (
                "app/src/main/java/a/Helper.java",
                "package a;\nclass Helper { void secret() {} }\n",
            ),
            (
                "app/src/main/java/b/Use.java",
                "package b;\nclass Use { void f() { new a.Helper(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/b/Use.java"))
            .unwrap();
        if let Some(ResolvedTarget::WorkspaceDecl(did)) =
            resolve_first_occ_strict(&idx, fid, "Helper", OccKind::MemberCall)
        {
            assert_ne!(
                idx.decl(did).name,
                "Helper",
                "package-private type leaked across packages"
            );
        }
    }

    /// #342: a Java package-private member is visible from the same package.
    #[test]
    fn java_package_private_member_visible_from_same_package() {
        let files = [
            (
                "app/src/main/java/a/Helper.java",
                "package a;\nclass Helper { void secret() {} }\n",
            ),
            (
                "app/src/main/java/a/Use.java",
                "package a;\nclass Use { void f(Helper h) { h.secret(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/a/Use.java"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "secret", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "secret"),
            other => panic!("same-package package-private member lost: {other:?}"),
        }
    }

    /// #342: a Java package-private member must not resolve from an unrelated package.
    #[test]
    fn java_package_private_member_hidden_from_other_package() {
        let files = [
            (
                "app/src/main/java/a/Helper.java",
                "package a;\npublic class Helper { void secret() {} }\n",
            ),
            (
                "app/src/main/java/b/Use.java",
                "package b;\nclass Use { void f(a.Helper h) { h.secret(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/b/Use.java"))
            .unwrap();
        if let Some(ResolvedTarget::WorkspaceDecl(did)) =
            resolve_first_occ_strict(&idx, fid, "secret", OccKind::MemberCall)
        {
            assert_ne!(
                idx.decl(did).name,
                "secret",
                "package-private member leaked across packages"
            );
        }
    }

    /// #342 guard: Kotlin `internal` is module-scoped, so a cross-package caller in the same
    /// module must keep seeing it (the Java package-private handling must not change this).
    #[test]
    fn kotlin_internal_stays_module_visible_across_packages() {
        let files = [
            (
                "app/src/main/kotlin/p1/Internal.kt",
                "package p1\ninternal fun greet(): Int = 1\n",
            ),
            (
                "app/src/main/kotlin/p2/Use.kt",
                "package p2\nimport p1.greet\nfun use() = greet()\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p2/Use.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "greet", OccKind::Call) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).name, "greet"),
            other => panic!("Kotlin internal lost across packages: {other:?}"),
        }
    }

    /// #352: an element type inferred from a declaration in another file must keep its resolved
    /// identity, so member lookup does not depend on the use-site file importing the type.
    #[test]
    fn inferred_element_type_resolves_members_without_use_site_import() {
        let model = r#"package core.model

class Topic(val name: String)
class FollowableTopic(val topic: Topic, val isFollowed: Boolean)
val followableTopicTestData: List<FollowableTopic> = emptyList()
"#;
        let screen = r#"package feature

import core.model.followableTopicTestData

fun render() {
    for (followableTopic in followableTopicTestData) {
        val topicName = followableTopic.topic.name
    }
}
"#;
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/core/model/Model.kt", model),
            ("app/src/main/kotlin/feature/Screen.kt", screen),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/feature/Screen.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "topic", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "core.model.FollowableTopic.topic")
            }
            other => panic!("expected FollowableTopic.topic, got {other:?}"),
        }
    }

    /// #353: a generic call result is refined from each argument's outermost expression, even
    /// when a constructor argument contributes several nested occurrences.
    #[test]
    fn generic_call_result_refined_from_constructor_arguments() {
        let src = r#"package p

class Topic(val id: String)
class FollowableTopic(val topic: Topic)

fun <T> wrap(item: T): List<T> = listOf(item)

fun probe() {
    val topics = wrap(FollowableTopic(Topic("a")))
    val t = topics.first().topic
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "topic", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                assert_eq!(idx.decl(did).fqn, "p.FollowableTopic.topic")
            }
            other => panic!("expected p.FollowableTopic.topic, got {other:?}"),
        }
    }

    /// #354: a Java wildcard type argument must be normalized so the element type is
    /// lookup-able and a chained member call on it resolves.
    #[test]
    fn java_wildcard_element_type_resolves_members() {
        let files = [
            (
                "app/src/main/java/p/Box.java",
                "package p;\npublic class Box<E> { public E get() { return null; } }\n",
            ),
            (
                "app/src/main/java/p/Foo.java",
                "package p;\npublic class Foo { public void bar() {} }\n",
            ),
            (
                "app/src/main/java/p/Use.java",
                "package p;\nclass Use { void f(Box<? extends Foo> b) { b.get().bar(); } }\n",
            ),
        ];
        let (tmp, idx) = build_single_file(&files);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Use.java"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "bar", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Foo.bar"),
            other => panic!("expected p.Foo.bar through a wildcard element, got {other:?}"),
        }
    }

    /// #355: a variance projection in an extension receiver (`Box<out T>`) must still bind the
    /// type parameter, so the return type is the concrete argument and the chain keeps resolving.
    #[test]
    fn variance_projected_extension_receiver_binds_type_param() {
        let src = r#"package p

class Element(val size: Int)
class Box<out T, U>(val v: T)

fun <T, U> Box<out T, U>.first(): T = v

fun probe(b: Box<Element, String>) {
    val x = b.first()
    val n = x.size
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "size", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Element.size"),
            other => panic!("expected p.Element.size through a projected receiver, got {other:?}"),
        }
    }

    /// #355 (binary path): `Box<out T, U>.first(): T` must bind `T` from the projected
    /// receiver argument, not leave the raw type variable in the result.
    #[test]
    fn variance_projected_binary_extension_receiver_binds_type_param() {
        let src = r#"package p

class Element(val size: Int)
class Box<out T, U>(val v: T)

fun probe(b: Box<Element, String>) {
    val x = b.first()
    val n = x.size
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Extensions",
                BinaryClassKind::FileFacade,
                vec![mk_binary_member(
                    "first",
                    true,
                    Some("Box<out T, U>"),
                    &[],
                    &[],
                    "T",
                )],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "size", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Element.size"),
            other => panic!("expected p.Element.size through a projected binary receiver, got {other:?}"),
        }
    }

    /// #356: an upper bound keeps its type arguments (`T : Box<Num>` is one bound `Box<Num>`),
    /// so a member call on the bound substitutes its type parameter and the chain continues.
    #[test]
    fn type_param_upper_bound_keeps_type_arguments() {
        let src = r#"package p

class Num(val n: Int) { fun inc(): Num = this }
class Box<E>(val e: E) { fun get(): E = e }

fun <T : Box<Num>> f(x: T) {
    val y = x.get().inc()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "inc", OccKind::MemberCall) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Num.inc"),
            other => panic!("expected p.Num.inc through the upper bound, got {other:?}"),
        }
    }

    /// #351: a named lambda argument binds its generic parameter from a navigation/chain
    /// argument hint (`items = makeItems()`), structurally against the declared parameter
    /// pattern (`List<T>`), so the lambda's `it` is the element type.
    #[test]
    fn named_lambda_arg_binds_generic_from_chain_hint() {
        let src = r#"package p

class Element(val size: Int)

fun makeItems(): List<Element> = emptyList()

fun <T> consume(items: List<T>, key: (T) -> Unit) {}

fun probe() {
    consume(items = makeItems(), key = { it.size })
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "size", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Element.size"),
            other => panic!("expected p.Element.size through the lambda parameter, got {other:?}"),
        }
    }

    /// #351 (binary): the overload for a named lambda argument is chosen by parameter name,
    /// so `key` binds to the `items` overload whose `T` is the list element, not `Int`.
    #[test]
    fn named_lambda_arg_selects_binary_overload_by_parameter_name() {
        let src = r#"package p

class Element(val size: Int)

fun makeItems(): List<Element> = emptyList()

fun probe() {
    items(items = makeItems(), key = { it.size })
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let int_overload = mk_binary_member(
            "items",
            true,
            None,
            &[("count", "Int"), ("key", "(Int) -> Any?")],
            &[false, false],
            "Unit",
        );
        let mut generic = mk_binary_member(
            "items",
            true,
            None,
            &[("items", "List<T>"), ("key", "(T) -> Any?")],
            &[false, false],
            "Unit",
        );
        generic.type_params = Some(vec!["T".into()].into());
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "p.Widgets",
                BinaryClassKind::FileFacade,
                vec![int_overload, generic],
            )],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        match resolve_first_occ_strict(&idx, fid, "size", OccKind::MemberAccess) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => assert_eq!(idx.decl(did).fqn, "p.Element.size"),
            other => panic!("expected p.Element.size from the named overload, got {other:?}"),
        }
    }

    /// #345: resolving a member inherited through a deep generic hierarchy must read each
    /// source file at most once per request, not once per supertype hop.
    #[test]
    fn supertype_source_read_once_per_request() {
        let src = r#"package p

open class Box<T>(val item: T) {
    fun get(): T = item
}

open class Mid<T>(item: T) : Box<T>(item)

open class Leaf<T>(item: T) : Mid<T>(item)

class Impl : Leaf<String>("s")

fun use(i: Impl) {
    val s = i.get()
    s.length
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let s = idx
            .file(fid)
            .summary
            .locals
            .iter()
            .find(|lb| lb.name == "s")
            .expect("local `s` binding")
            .clone();
        reset_supertype_source_reads();
        let s_ty =
            infer_local_binding_type(&idx, fid, &s, None, 0).expect("inferred type of `s`");
        assert_eq!(
            s_ty.simple_base(),
            "String",
            "the inherited generic return type must substitute to the concrete argument"
        );
        let reads = supertype_source_reads();
        assert_eq!(
            reads, 1,
            "one request over one file must read it once, got {reads}"
        );
    }
    /// #442.3: `by` on a user delegate yields `getValue`'s return type, with the delegate's
    /// type arguments substituted.
    #[test]
    fn user_delegate_by_yields_get_value_return_type() {
        let src = r#"package p

interface ReadOnlyProperty<in T, out V> {
    fun getValue(thisRef: T, property: Any?): V
}

class ZD<T> : ReadOnlyProperty<Any?, T> {
    override fun getValue(thisRef: Any?, property: Any?): T = TODO()
}

fun probe() {
    val x by ZD<Int>()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        assert_eq!(infer_local(&idx, fid, "x").format(), "Int");
    }

    /// #442.4: `Flow<T>.map { }` keeps the element type instead of collapsing to the
    /// unbound lambda result parameter, so a following `collectAsStateWithLifecycle()` and
    /// `by` unwrap still produce the value type.
    #[test]
    fn flow_map_keeps_element_type_through_state_unwrap() {
        let src = r#"package p

interface Flow<T>

class State<T>(val value: T)

fun <T> Flow<T>.collectAsStateWithLifecycle(): State<T> = TODO()

fun <T, R> Flow<T>.map(transform: (T) -> R): Flow<R> = TODO()

fun probe(f: Flow<Boolean>) {
    val s by f.map { it }.collectAsStateWithLifecycle()
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        assert_eq!(infer_local(&idx, fid, "s").format(), "Boolean");
    }
    #[test]
    fn mutable_state_delegate_keeps_container_types() {
        let src = r#"package p

class Settings
class State<T>(val value: T)
operator fun <T> State<T>.getValue(thisRef: Any?, property: Any?): T = value
fun <T> mutableStateOf(value: T): State<T> = State(value)
fun settingsList(): List<Settings> = emptyList()

fun probe() {
    val s by mutableStateOf(settingsList())
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let ty = infer_local(&idx, fid, "s").format();
        assert_eq!(
            ty, "kotlin.collections.List<p.Settings>",
            "state must keep the container type: {ty}"
        );
    }

    #[test]
    fn delegated_property_infers_get_value_return_type() {
        let src = r#"package p

class Box<T>(val value: T) {
    operator fun getValue(thisRef: Any?, property: Any?) = value
}
class Settings(val darkTheme: Boolean)

fun probe() {
    val s by Box(Settings(true))
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let ty = infer_local(&idx, fid, "s").format();
        assert_eq!(
            TypeExpr::parse(&ty).simple_base(),
            "Settings",
            "delegate value type lost: {ty}"
        );
    }

    fn infer_local(idx: &WorkspaceIndex, fid: FileId, name: &str) -> TypeExpr {
        let lb = idx
            .file(fid)
            .summary
            .locals
            .iter()
            .find(|lb| lb.name == name)
            .unwrap_or_else(|| panic!("local `{name}` binding"))
            .clone();
        infer_local_binding_type(idx, fid, &lb, None, 0)
            .unwrap_or_else(|| panic!("inferred type of `{name}`"))
    }

    /// #441.1: `TabRow`/`ScrollableTabRow` do not take a `RowScope` content lambda.
    #[test]
    fn tabrow_does_not_introduce_row_scope() {
        let src = r#"package p

fun probe() {
    TabRow(selectedTabIndex = 0) {
        val inside = 1
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let byte = src.find("val inside").unwrap() as u32;
        let receivers =
            enclosing_implicit_receiver_types(&idx, fid, None, Some(byte), ResolveMode::Lenient);
        assert!(
            !receivers.iter().any(|t| t.simple_base() == "RowScope"),
            "TabRow must not enter RowScope, got {receivers:?}"
        );
    }

    /// #441.1: once the binary `@ExtensionFunctionType` inspection pushes a receiver, the
    /// hardcoded Compose table must not add a second, wrong scope.
    #[test]
    fn binary_lambda_receiver_wins_over_static_compose_table() {
        let src = r#"package p

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.layout.ColumnScope

fun probe() {
    AnimatedVisibility {
        val inside = 1
    }
}
"#;
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        add_binary_classes(
            &mut idx,
            vec![
                mk_binary_class(
                    "androidx.compose.animation.AnimatedVisibilityKt",
                    BinaryClassKind::FileFacade,
                    vec![mk_binary_member(
                        "AnimatedVisibility",
                        true,
                        None,
                        &[(
                            "content",
                            "androidx.compose.foundation.layout.ColumnScope.() -> Unit",
                        )],
                        &[],
                        "Unit",
                    )],
                ),
                mk_binary_class(
                    "androidx.compose.foundation.layout.ColumnScope",
                    BinaryClassKind::Interface,
                    Vec::new(),
                ),
            ],
        );
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let byte = src.find("val inside").unwrap() as u32;
        let receivers =
            enclosing_implicit_receiver_types(&idx, fid, None, Some(byte), ResolveMode::Lenient);
        assert!(
            receivers
                .iter()
                .any(|t| t.simple_base() == "ColumnScope"),
            "the binary lambda receiver must be in scope, got {receivers:?}"
        );
        assert!(
            !receivers
                .iter()
                .any(|t| t.simple_base() == "AnimatedVisibilityScope"),
            "the static table must not add AnimatedVisibilityScope after the binary path, got {receivers:?}"
        );
    }

    /// #441.2: `forEachIndexed`'s first lambda parameter is the element index (`Int`), not
    /// the element type.
    #[test]
    fn for_each_indexed_first_parameter_is_int() {
        let src = r#"package p

fun probe(xs: List<String>) {
    xs.forEachIndexed { index, value ->
        val a = index
        val b = value
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        assert_eq!(infer_local(&idx, fid, "a").format(), "Int");
        assert_eq!(infer_local(&idx, fid, "b").format(), "String");
    }

    /// #489: the old detector scanned the declaration's source text (reading from disk when no
    /// overlay existed). It must agree exactly with the indexed `DeclModifiers::has_custom_getter`.
    fn textual_has_custom_getter(text: &str, d: &DeclSummary) -> bool {
        let start = d.full_span.start_byte as usize;
        let end = (d.full_span.end_byte as usize).min(text.len());
        if start >= end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return true;
        }
        let snippet = &text[start..end];
        let bytes = snippet.as_bytes();
        let mut angle = 0i32;
        let mut paren = 0i32;
        let mut i = 0usize;
        while i < bytes.len() {
            match bytes[i] {
                b'<' => angle += 1,
                b'>' if angle > 0 && (i == 0 || bytes[i - 1] != b'-') => angle -= 1,
                b'(' => paren += 1,
                b')' => paren -= 1,
                b'=' if angle == 0 && paren == 0 => return false,
                b'g' if angle == 0
                    && paren == 0
                    && bytes[i..].starts_with(b"get")
                    && bytes
                        .get(i + 3)
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_')) =>
                {
                    if snippet[i + 3..].trim_start().starts_with('(') {
                        return true;
                    }
                }
                b'b' if angle == 0
                    && paren == 0
                    && bytes[i..].starts_with(b"by")
                    && bytes
                        .get(i + 2)
                        .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_')) =>
                {
                    return false;
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// #489: the indexed modifier must reproduce the old textual detector on every accessor shape.
    #[test]
    fn custom_getter_modifier_matches_textual_detection() {
        let src = r#"package p
class A {
    val plain: String = "p"
    val computed: String get() = "c"
    val delegated: String by lazy { "d" }
    var mutable: String = "m"
    val generic: Map<String, Int> = emptyMap()
}
"#;
        let parsed = knav_syntax::kotlin::parse_kotlin(src);
        let mut checked = 0;
        for d in &parsed.decls {
            if d.kind != DeclKind::Property {
                continue;
            }
            checked += 1;
            assert_eq!(
                d.modifiers.has_custom_getter,
                textual_has_custom_getter(src, d),
                "custom-getter detection disagreed for `{}`",
                d.name
            );
        }
        assert_eq!(checked, 5, "expected every property to be checked");
        let computed = parsed
            .decls
            .iter()
            .find(|d| d.name == "computed")
            .expect("computed property");
        assert!(computed.modifiers.has_custom_getter);
    }

    /// #489: smart-cast admissibility must not depend on the current disk contents. The old
    /// implementation re-read (or cloned the overlay of) the source file at query time.
    #[test]
    fn custom_getter_detection_never_reads_from_disk() {
        let rel = "app/src/main/kotlin/p/Holder.kt";
        let original = r#"package p
class Holder {
    val state: String? = "x"
    fun use() {
        if (state != null) {
            state.length
        }
    }
}
"#;
        let (tmp, idx) = build_single_file(&[(rel, original)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let file = idx.file(fid);
        let prop = file
            .summary
            .decls
            .iter()
            .find(|d| d.name == "state")
            .expect("state property");
        assert!(!prop.modifiers.has_custom_getter);
        assert!(!textual_has_custom_getter(original, prop));
        let sc = file
            .summary
            .smart_casts
            .iter()
            .find(|sc| sc.var_name == "state")
            .expect("null-check smart cast on state");
        let occ = file
            .summary
            .occurrences
            .iter()
            .find(|o| {
                o.name == "state"
                    && o.kind == OccKind::SimpleRef
                    && sc.scope_span.contains_byte(o.span.start_byte)
            })
            .expect("state use inside the smart-cast branch");
        let target = resolve_occurrence(&idx, fid, occ).expect("resolve state");
        assert!(
            active_smart_cast(&idx, fid, occ, &target).is_some(),
            "a plain nullable val must be smart-castable"
        );

        // Rewrite the file on disk with a custom getter. A source-reading detector would now
        // flip to `true`; the indexed modifier must keep the resolver's answer stable.
        let rewritten = r#"package p
class Holder {
    val state: String? get() = "x"
    fun use() {
        if (state != null) {
            state.length
        }
    }
}
"#;
        std::fs::write(tmp.path().join(rel), rewritten).unwrap();
        let disk_text = std::fs::read_to_string(tmp.path().join(rel)).unwrap();
        assert!(
            textual_has_custom_getter(&disk_text, prop),
            "sanity: the old detector would now see a custom getter on disk"
        );
        assert!(
            active_smart_cast(&idx, fid, occ, &target).is_some(),
            "active_smart_cast must use the indexed summary, never the disk contents"
        );
    }

    /// #489: repeated inference of the same declaration inside one request computes once.
    #[test]
    fn resolve_session_guard_memoizes_decl_type() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = "package p\nclass Box { val value: String = \"x\" }\n";
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let did = DeclId {
            file: fid,
            idx: idx
                .file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.name == "value")
                .expect("value decl") as u32,
        };
        let _guard = ResolveSessionGuard::enter();
        reset_session_cache_stats();
        let first = infer_decl_type(&idx, did, 0);
        let second = infer_decl_type(&idx, did, 0);
        assert_eq!(first, second);
        let stats = session_cache_stats();
        assert_eq!(
            (stats.decl_computes, stats.decl_hits),
            (1, 1),
            "second inference of the same decl must hit the request memo"
        );
    }

    /// #489: Strict must never be served a Lenient-cached answer (mode is part of the key).
    #[test]
    fn resolve_session_guard_keys_by_mode() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = "package p\nclass Box { val value: String = \"x\" }\n";
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let did = DeclId {
            file: fid,
            idx: idx
                .file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.name == "value")
                .expect("value decl") as u32,
        };
        let _guard = ResolveSessionGuard::enter();
        reset_session_cache_stats();
        let lenient = infer_decl_type_with_mode(&idx, did, ResolveMode::Lenient, 0);
        assert_eq!(session_cache_stats().decl_computes, 1);
        let strict = infer_decl_type_with_mode(&idx, did, ResolveMode::Strict, 0);
        assert_eq!(
            session_cache_stats().decl_computes,
            2,
            "Strict must recompute instead of consuming the Lenient entry"
        );
        assert_eq!(session_cache_stats().decl_hits, 0);
        let lenient_again = infer_decl_type_with_mode(&idx, did, ResolveMode::Lenient, 0);
        assert_eq!(lenient_again, lenient);
        assert_eq!(session_cache_stats().decl_hits, 1);
        let _ = strict;
    }

    /// #489: local binding inference is memoized by file + byte offset.
    #[test]
    fn resolve_session_guard_memoizes_local_type() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = "package p\nfun use() {\n    val x = \"hello\"\n}\n";
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let lb = idx
            .file(fid)
            .summary
            .locals
            .iter()
            .find(|lb| lb.name == "x")
            .expect("local x")
            .clone();
        let _guard = ResolveSessionGuard::enter();
        reset_session_cache_stats();
        let first = infer_local_binding_type(&idx, fid, &lb, None, 0);
        let second = infer_local_binding_type(&idx, fid, &lb, None, 0);
        assert_eq!(first, second);
        let stats = session_cache_stats();
        assert_eq!((stats.local_computes, stats.local_hits), (1, 1));
    }

    /// #489: binary supertype collection is memoized per declaration + mode.
    #[test]
    fn resolve_session_guard_memoizes_binary_supertypes() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = "package p\nclass Box\n";
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let did = DeclId {
            file: fid,
            idx: idx
                .file(fid)
                .summary
                .decls
                .iter()
                .position(|d| d.name == "Box")
                .expect("Box decl") as u32,
        };
        let _guard = ResolveSessionGuard::enter();
        reset_session_cache_stats();
        let first = collect_binary_supertypes(&idx, did, ResolveMode::Strict);
        let second = collect_binary_supertypes(&idx, did, ResolveMode::Strict);
        assert_eq!(first, second);
        assert!(first.iter().any(|f| f == "kotlin.Any"));
        let stats = session_cache_stats();
        assert_eq!((stats.binary_computes, stats.binary_hits), (1, 1));
        // A different mode must not reuse the Strict entry.
        let _ = collect_binary_supertypes(&idx, did, ResolveMode::Lenient);
        assert_eq!(session_cache_stats().binary_computes, 2);
    }

    /// #489: enabling the request memo must never change what any public entry point returns.
    #[test]
    fn resolve_session_cache_does_not_change_entry_point_results() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = r#"package p
class Target {
    val value: String = "x"
    fun run() {}
}
fun use() {
    val t = Target()
    t.run()
    val s = t.value
    s.length
}
"#;
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let run_occ = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .find(|o| o.name == "run")
            .expect("run occurrence");
        let (line, col) = (run_occ.span.start_line, run_occ.span.start_col);
        let completion_line = src
            .lines()
            .position(|l| l.contains("t.run()"))
            .expect("call line") as u32;
        let completion_col = src
            .lines()
            .nth(completion_line as usize)
            .unwrap()
            .find("run")
            .unwrap() as u32;

        let run_all = || {
            (
                format!("{:?}", crate::semantic_tokens::collect_semantic_tokens(&idx, fid)),
                format!("{:?}", crate::hover::inlay_hints(&idx, fid, 0, u32::MAX)),
                format!(
                    "{:?}",
                    crate::completion::complete_at(
                        &idx,
                        fid,
                        src,
                        completion_line,
                        completion_col
                    )
                ),
                format!(
                    "{:?}",
                    crate::references::find_references(&idx, fid, line, col, true)
                ),
                format!("{:?}", crate::hover::hover_at(&idx, fid, line, col)),
            )
        };
        let cached = run_all();
        let uncached = with_session_cache_bypassed(run_all);
        assert_eq!(
            cached, uncached,
            "memoization changed an entry point result (semantic tokens, inlay hints, completion, references, hover)"
        );
    }

    /// #545: an inherited SAM method must map the declaring interface's type parameters from
    /// the queried type through the supertype chain (`BinaryOperator<T> : BiFunction<T, T, T>`),
    /// not zip them against the queried type's arguments.
    #[test]
    fn inherited_binary_sam_type_parameters_are_substituted() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = "package p\n\nfun setOperator(op: java.util.function.BinaryOperator<String>) {}\n";
        let (tmp, mut idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let mut bifunction = mk_binary_class(
            "java.util.function.BiFunction",
            BinaryClassKind::Interface,
            vec![mk_binary_member(
                "apply",
                true,
                None,
                &[("t", "T"), ("u", "U")],
                &[false, false],
                "R",
            )],
        );
        bifunction.type_params = vec!["T".to_string(), "U".to_string(), "R".to_string()];
        let mut binary_operator = mk_binary_class(
            "java.util.function.BinaryOperator",
            BinaryClassKind::Interface,
            Vec::new(),
        );
        binary_operator.type_params = vec!["T".to_string()];
        binary_operator.interfaces = vec!["java.util.function.BiFunction".to_string()];
        add_binary_classes(&mut idx, vec![bifunction, binary_operator]);

        let sam = resolve_sam_method(
            &idx,
            fid,
            None,
            ResolveMode::Lenient,
            &TypeExpr::parse("java.util.function.BinaryOperator<String>"),
        )
        .expect("BinaryOperator<String> is a SAM");
        assert_eq!(
            sam.function_param_type(0).map(|t| t.format()),
            Some("String".to_string()),
            "first lambda parameter must be String"
        );
        assert_eq!(
            sam.function_param_type(1).map(|t| t.format()),
            Some("String".to_string()),
            "second lambda parameter must be String, not the bare `U`"
        );
        assert_eq!(
            sam.function_return_type().map(|t| t.format()),
            Some("String".to_string()),
            "the lambda return type must be String, not the bare `R`"
        );
    }

    /// #545: a `fun interface` with a concrete helper method still has exactly one abstract
    /// member, so it remains a SAM.
    #[test]
    fn workspace_fun_interface_with_concrete_helper_is_still_a_sam() {
        let rel = "app/src/main/kotlin/p/A.kt";
        let src = r#"package p

fun interface OnClick {
    fun onClick(v: View)
    fun helper() = 1
}

class View
"#;
        let (tmp, idx) = build_single_file(&[(rel, src)]);
        let fid = idx.file_id_for_path(&tmp.path().join(rel)).unwrap();
        let sam = resolve_sam_method(
            &idx,
            fid,
            None,
            ResolveMode::Lenient,
            &TypeExpr::parse("OnClick"),
        )
        .expect("a fun interface with a concrete helper is still a SAM");
        assert_eq!(
            sam.function_param_type(0).map(|t| t.format()),
            Some("View".to_string())
        );
    }

}

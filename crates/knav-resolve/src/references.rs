use crate::resolve::{
    expand_typealias, resolve_at, resolve_at_with_mode, resolve_occurrence_with_mode,
    resolve_type_target_with_mode, ResolveMode, ResolvedTarget, TargetIdentity,
};
use crate::types::TypeExpr;
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, OccKind, ParamSummary, TextSpan, Visibility};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceLocation {
    pub file_id: FileId,
    pub path: PathBuf,
    pub span: TextSpan,
    pub is_declaration: bool,
}

#[derive(Debug, Clone)]
pub struct CallHierarchyEdge {
    pub caller_or_callee: DeclId,
    pub call_sites: Vec<TextSpan>,
}

#[derive(Debug, Clone)]
pub struct RenameEdit {
    pub path: PathBuf,
    pub span: TextSpan,
    pub new_text: String,
}

/// Semantically verified `findReferences` across the entire multi-module workspace.
/// Uses the inverted identifier index (`ident_to_files`) to skip 99% of files in O(1),
/// then semantically verifies every candidate occurrence so colliding names (like `id` or `copy`)
/// never pollute results!
pub fn find_references(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let Some(target) = resolve_at(idx, file_id, line, col) else {
        return Vec::new();
    };

    match target {
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span: decl_span,
        } => find_references_for_local(idx, file, binding_idx, &name, decl_span, include_declaration),

        ResolvedTarget::AndroidResource {
            namespace,
            kind,
            name,
            ..
        } => {
            let candidate_files: Vec<FileId> = idx
                .ident_to_files
                .get(&name)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default();

            let mut out: Vec<ReferenceLocation> = candidate_files
                .par_iter()
                .flat_map(|&fid| {
                    let f = idx.file(fid);
                    let mut local = Vec::new();
                    for occ in &f.summary.occurrences {
                        if occ.name != name {
                            continue;
                        }
                        if matches!(
                            resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                            Some(ResolvedTarget::AndroidResource {
                                namespace: ref ns,
                                kind: k,
                                name: ref n,
                                ..
                            }) if k == kind
                                && n == &name
                                && (namespace.is_none() || ns.is_none() || ns == &namespace)
                        ) {
                            local.push(ReferenceLocation {
                                file_id: fid,
                                path: f.path.clone(),
                                span: occ.span,
                                is_declaration: false,
                            });
                        }
                    }
                    local
                })
                .collect();
            out.sort_by(|a, b| a.path.cmp(&b.path).then(a.span.start_byte.cmp(&b.span.start_byte)));
            out
        }

        ResolvedTarget::WorkspaceDecl(target_decl) => {
            find_references_for_decl(idx, target_decl, include_declaration)
        }

        ResolvedTarget::BinarySymbol { fqn, member_name } => {
            let search_name = member_name
                .as_deref()
                .or_else(|| fqn.rsplit('.').next())
                .unwrap_or(&fqn)
                .to_string();
            let candidate_files: Vec<FileId> = idx
                .ident_to_files
                .get(&search_name)
                .map(|s| s.iter().copied().collect())
                .unwrap_or_default();

            let expected = TargetIdentity::BinarySymbol(fqn, member_name);
            let mut out: Vec<ReferenceLocation> = candidate_files
                .par_iter()
                .flat_map(|&fid| {
                    let f = idx.file(fid);
                    let mut local = Vec::new();
                    for occ in &f.summary.occurrences {
                        if occ.name != search_name {
                            continue;
                        }
                        if resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
                            .and_then(|t| t.identity())
                            == Some(expected.clone())
                        {
                            local.push(ReferenceLocation {
                                file_id: fid,
                                path: f.path.clone(),
                                span: occ.span,
                                is_declaration: false,
                            });
                        }
                    }
                    local
                })
                .collect();
            out.sort_by(|a, b| a.path.cmp(&b.path).then(a.span.start_byte.cmp(&b.span.start_byte)));
            out
        }

        ResolvedTarget::NamedParam {
            decl,
            param_name,
            span,
        } => {
            let f = idx.file(decl.file);
            if let Some((bi, _)) = f
                .summary
                .locals
                .iter()
                .enumerate()
                .find(|(_, l)| l.decl_span == span)
            {
                find_references_for_local(idx, decl.file, bi, &param_name, span, include_declaration)
            } else {
                Vec::new()
            }
        }
    }
}

fn find_references_for_local(
    idx: &WorkspaceIndex,
    file: FileId,
    binding_idx: usize,
    name: &str,
    decl_span: TextSpan,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let f = idx.file(file);
    let lb = &f.summary.locals[binding_idx];
    let mut out = Vec::new();
    for occ in &f.summary.occurrences {
        if occ.name != name || !lb.scope_span.contains_byte(occ.span.start_byte) {
            continue;
        }
        let is_decl = occ.span == decl_span;
        if is_decl && !include_declaration {
            continue;
        }
        if is_decl
            || matches!(
                resolve_occurrence_with_mode(idx, file, occ, ResolveMode::Strict),
                Some(ResolvedTarget::LocalVar { span, .. }) if span == decl_span
            )
        {
            out.push(ReferenceLocation {
                file_id: file,
                path: f.path.clone(),
                span: occ.span,
                is_declaration: is_decl,
            });
        }
    }

    // Also include verified cross-file Kotlin `NamedArg` call sites (`greet(msg = "hi")`) for parameters!
    if lb.is_param && !lb.is_implicit {
        if let Some((didx, _)) = f
            .summary
            .decls
            .iter()
            .enumerate()
            .find(|(_, d)| d.params.iter().any(|p| p.span == decl_span))
        {
            let owner_did = DeclId {
                file,
                idx: didx as u32,
            };
            if let Some(files) = idx.ident_to_files.get(name) {
                let cand_files: Vec<FileId> = files.iter().copied().collect();
                let named_refs: Vec<ReferenceLocation> = cand_files
                    .par_iter()
                    .flat_map(|&fid| {
                        let cf = idx.file(fid);
                        let mut local = Vec::new();
                        for occ in &cf.summary.occurrences {
                            if occ.kind != OccKind::NamedArg || occ.name != name {
                                continue;
                            }
                            if matches!(
                                resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                                Some(ResolvedTarget::NamedParam { decl, span, .. })
                                    if decl == owner_did && span == decl_span
                            ) {
                                local.push(ReferenceLocation {
                                    file_id: fid,
                                    path: cf.path.clone(),
                                    span: occ.span,
                                    is_declaration: false,
                                });
                            }
                        }
                        local
                    })
                    .collect();
                out.extend(named_refs);
            }
        }
    }

    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.span.start_byte.cmp(&b.span.start_byte)));
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

pub fn find_references_for_decl(
    idx: &WorkspaceIndex,
    target_decl: DeclId,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let decl = idx.decl(target_decl);
    let target_name = decl.name.clone();
    let target_file = idx.file(target_decl.file);

    // Collect equivalent declarations across override chains (interface method <-> overrides)
    let equivalent_decls = collect_override_family(idx, target_decl);

    // Gather candidate files via O(1) inverted index (+ any import aliases!)
    let mut candidate_set: FxHashSet<FileId> = FxHashSet::default();
    if let Some(files) = idx.ident_to_files.get(&target_name) {
        for &fid in files {
            candidate_set.insert(fid);
        }
    }
    if let Some(alias_files) = idx.alias_to_files.get(&target_name) {
        for &fid in alias_files {
            candidate_set.insert(fid);
        }
    }
    candidate_set.insert(target_decl.file);

    // Scope candidate files by the BROADEST visibility across the entire override family
    // (so `internal class Impl(override val title: String) : PublicNamed` still searches `:api` and `:app`!).
    // For primary constructor `private val`/`var` properties, also include the owning class's visibility
    // so cross-file `NamedArg` call sites (`MyVm(repo = ...)`) are found.
    let vis_breadth = |v: Visibility| -> u8 {
        match v {
            Visibility::Private => 0,
            Visibility::Internal => 1,
            Visibility::Protected => 2,
            Visibility::Public => 3,
        }
    };
    let mut effective_vis = decl.visibility;
    let mut family_files: FxHashSet<FileId> = FxHashSet::default();
    let mut family_modules: FxHashSet<knav_project::ModuleId> = FxHashSet::default();
    for &eq_id in &equivalent_decls {
        let eq = idx.decl(eq_id);
        let eq_file = idx.file(eq_id.file);
        family_files.insert(eq_id.file);
        family_modules.insert(eq_file.module_id);
        if vis_breadth(eq.visibility) > vis_breadth(effective_vis) {
            effective_vis = eq.visibility;
        }
        if let Some(pidx) = eq.parent_idx {
            let parent = idx.decl(DeclId {
                file: eq_id.file,
                idx: pidx,
            });
            if parent.kind.is_type() && parent.params.iter().any(|p| p.span == eq.name_span) {
                // Primary-ctor `val`/`var`: if it's an override, family_vis already captured the base;
                // if it's a private ctor prop on a public class, expose up to parent.visibility for NamedArgs.
                if vis_breadth(parent.visibility) > vis_breadth(effective_vis) {
                    effective_vis = parent.visibility;
                }
            }
        }
    }
    let _ = target_file;
    let candidate_files: Vec<FileId> = candidate_set
        .into_iter()
        .filter(|&fid| match effective_vis {
            Visibility::Private => family_files.contains(&fid),
            Visibility::Internal => family_modules.contains(&idx.file(fid).module_id),
            Visibility::Public | Visibility::Protected => true,
        })
        .collect();

    let mut out: Vec<ReferenceLocation> = candidate_files
        .par_iter()
        .flat_map(|&fid| {
            let f = idx.file(fid);
            // Check if this file aliases `target_decl.fqn` under another name
            let local_alias: Option<&str> = f
                .summary
                .imports
                .iter()
                .find(|imp| imp.path == decl.fqn && imp.alias.is_some())
                .and_then(|imp| imp.alias.as_deref());

            let mut local = Vec::new();
            for occ in &f.summary.occurrences {
                let name_matches =
                    occ.name == target_name || local_alias == Some(occ.name.as_str());
                if !name_matches {
                    continue;
                }
                let is_decl = occ.kind == OccKind::DeclName
                    && equivalent_decls
                        .iter()
                        .any(|&eq| eq.file == fid && idx.decl(eq).name_span == occ.span);
                if is_decl {
                    if include_declaration {
                        local.push(ReferenceLocation {
                            file_id: fid,
                            path: f.path.clone(),
                            span: occ.span,
                            is_declaration: true,
                        });
                    }
                    continue;
                }
                if let Some(ResolvedTarget::WorkspaceDecl(resolved_id)) =
                    resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
                {
                    if equivalent_decls.contains(&resolved_id) {
                        local.push(ReferenceLocation {
                            file_id: fid,
                            path: f.path.clone(),
                            span: occ.span,
                            is_declaration: false,
                        });
                    }
                }
            }
            local
        })
        .collect();

    out.sort_by(|a, b| a.path.cmp(&b.path).then(a.span.start_byte.cmp(&b.span.start_byte)));
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

/// Find all concrete implementations of an interface/abstract/sealed class or overridden method across modules.
pub fn find_implementations(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Vec<DeclId> {
    let Some(ResolvedTarget::WorkspaceDecl(target_decl)) = resolve_at(idx, file_id, line, col)
    else {
        return Vec::new();
    };
    find_implementations_for_decl(idx, target_decl)
}

pub fn find_implementations_for_decl(idx: &WorkspaceIndex, target_decl: DeclId) -> Vec<DeclId> {
    let d = idx.decl(target_decl);

    if d.kind.is_type() {
        return collect_all_subtypes(idx, target_decl);
    }

    // Method/property override implementations across all subtypes of the containing type
    if d.visibility == Visibility::Private {
        return Vec::new();
    }
    if let Some(parent_idx) = d.parent_idx {
        let parent_id = DeclId {
            file: target_decl.file,
            idx: parent_idx,
        };
        let subtypes = collect_all_subtypes(idx, parent_id);
        let mut impls = Vec::new();
        for st in subtypes {
            for &m in idx.members_of(st) {
                let md = idx.decl(m);
                if md.name == d.name
                    && md.kind == d.kind
                    && md.visibility != Visibility::Private
                    && params_signature_compatible(
                        idx,
                        m.file,
                        md.parent_idx,
                        &md.params,
                        target_decl.file,
                        d.parent_idx,
                        &d.params,
                    )
                {
                    impls.push(m);
                }
            }
        }
        impls.sort();
        impls.dedup();
        return impls;
    }

    Vec::new()
}

pub fn type_hierarchy_supertypes(idx: &WorkspaceIndex, type_decl: DeclId) -> Vec<DeclId> {
    type_hierarchy_supertypes_with_mode(idx, type_decl, ResolveMode::Strict)
}

fn type_hierarchy_supertypes_with_mode(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    mode: ResolveMode,
) -> Vec<DeclId> {
    let d = idx.decl(type_decl);
    let mut out = Vec::new();
    // Enum entries with overriding member bodies (`FAST { override fun run() {} }`) implicitly extend their EnumClass!
    if d.kind == DeclKind::EnumEntry {
        if let Some(pidx) = d.parent_idx {
            let parent = DeclId {
                file: type_decl.file,
                idx: pidx,
            };
            if idx.decl(parent).kind == DeclKind::EnumClass {
                out.push(parent);
            }
        }
    }
    for sup in &d.supertypes {
        if let Some(ResolvedTarget::WorkspaceDecl(sid)) =
            resolve_type_target_with_mode(idx, type_decl.file, sup, d.parent_idx, mode)
        {
            out.push(sid);
        }
    }
    out
}

pub fn type_hierarchy_subtypes(idx: &WorkspaceIndex, type_decl: DeclId) -> Vec<DeclId> {
    type_hierarchy_subtypes_with_mode(idx, type_decl, ResolveMode::Strict)
}

fn type_hierarchy_subtypes_with_mode(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    mode: ResolveMode,
) -> Vec<DeclId> {
    let d = idx.decl(type_decl);
    let mut subs: Vec<DeclId> = idx
        .direct_subtypes_of(&d.name)
        .iter()
        .copied()
        .filter(|&sub| {
            sub != type_decl
                && type_hierarchy_supertypes_with_mode(idx, sub, mode).contains(&type_decl)
        })
        .collect();
    // Include enum entries that declare overriding member bodies as subtypes of their EnumClass
    if d.kind == DeclKind::EnumClass {
        for &m in idx.members_of(type_decl) {
            if idx.decl(m).kind == DeclKind::EnumEntry && !idx.members_of(m).is_empty() {
                subs.push(m);
            }
        }
    }
    subs
}

fn collect_all_subtypes(idx: &WorkspaceIndex, root_type: DeclId) -> Vec<DeclId> {
    collect_all_subtypes_with_mode(idx, root_type, ResolveMode::Strict)
}

fn collect_all_subtypes_with_mode(
    idx: &WorkspaceIndex,
    root_type: DeclId,
    mode: ResolveMode,
) -> Vec<DeclId> {
    let mut visited = FxHashSet::default();
    let mut queue = vec![root_type];
    let mut out = Vec::new();
    visited.insert(root_type);

    while let Some(curr) = queue.pop() {
        for sub in type_hierarchy_subtypes_with_mode(idx, curr, mode) {
            if visited.insert(sub) {
                out.push(sub);
                queue.push(sub);
            }
        }
    }
    out.sort();
    out
}

fn normalize_param_simple_type(simple: &str) -> &str {
    match simple {
        "int" | "Int" | "Integer" => "Int",
        "long" | "Long" => "Long",
        "short" | "Short" => "Short",
        "byte" | "Byte" => "Byte",
        "boolean" | "Boolean" => "Boolean",
        "double" | "Double" => "Double",
        "float" | "Float" => "Float",
        "char" | "Char" | "Character" => "Char",
        other => other,
    }
}

#[allow(clippy::too_many_arguments)]
fn params_signature_compatible(
    idx: &WorkspaceIndex,
    file_a: FileId,
    enc_a: Option<u32>,
    a: &[ParamSummary],
    file_b: FileId,
    enc_b: Option<u32>,
    b: &[ParamSummary],
) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (pa, pb) in a.iter().zip(b.iter()) {
        if let (Some(ta), Some(tb)) = (pa.type_ref.as_deref(), pb.type_ref.as_deref()) {
            let ea = expand_typealias(idx, file_a, &TypeExpr::parse(ta), enc_a, ResolveMode::Strict, 0);
            let eb = expand_typealias(idx, file_b, &TypeExpr::parse(tb), enc_b, ResolveMode::Strict, 0);
            let sa = normalize_param_simple_type(ea.simple_base());
            let sb = normalize_param_simple_type(eb.simple_base());
            let a_is_tp = sa.len() == 1 && sa.chars().all(|c| c.is_ascii_uppercase());
            let b_is_tp = sb.len() == 1 && sb.chars().all(|c| c.is_ascii_uppercase());
            if sa != sb && !a_is_tp && !b_is_tp {
                return false;
            }
        }
    }
    true
}

fn collect_override_family(idx: &WorkspaceIndex, target: DeclId) -> FxHashSet<DeclId> {
    let mut family = FxHashSet::default();
    family.insert(target);

    let d = idx.decl(target);
    // Private members can never override or be overridden — never merge with superclass/subclass members!
    if d.visibility == Visibility::Private {
        return family;
    }
    let Some(parent_idx) = d.parent_idx else {
        return family;
    };
    let parent_id = DeclId {
        file: target.file,
        idx: parent_idx,
    };

    let matches_override_sig = |m: DeclId| -> bool {
        let md = idx.decl(m);
        md.name == d.name
            && md.kind == d.kind
            && md.visibility != Visibility::Private
            && params_signature_compatible(
                idx,
                m.file,
                md.parent_idx,
                &md.params,
                target.file,
                d.parent_idx,
                &d.params,
            )
    };

    // Walk up ONLY strict supertypes (never merge sibling overloads on `parent_id` itself!)
    // Collect every ancestor declaring the overridden member as a root so sibling subclasses
    // (`RepoA` -> `Repo` -> `RepoB`) are all included when renaming or finding references from `RepoA`!
    let mut roots: Vec<DeclId> = vec![parent_id];
    let mut up_queue: Vec<DeclId> =
        type_hierarchy_supertypes_with_mode(idx, parent_id, ResolveMode::Strict);
    let mut seen_types = FxHashSet::default();
    seen_types.insert(parent_id);
    while let Some(cur) = up_queue.pop() {
        if !seen_types.insert(cur) {
            continue;
        }
        let mut matched_here = false;
        for &m in idx.members_of(cur) {
            if matches_override_sig(m) {
                family.insert(m);
                matched_here = true;
            }
        }
        if matched_here {
            roots.push(cur);
        }
        for sup in type_hierarchy_supertypes_with_mode(idx, cur, ResolveMode::Strict) {
            up_queue.push(sup);
        }
    }

    // Walk down strict subtypes from EVERY root (including ancestor interfaces/classes)
    let mut visited_subs = FxHashSet::default();
    visited_subs.insert(parent_id);
    for root in roots {
        for sub in collect_all_subtypes_with_mode(idx, root, ResolveMode::Strict) {
            if !visited_subs.insert(sub) {
                continue;
            }
            for &m in idx.members_of(sub) {
                if matches_override_sig(m) {
                    family.insert(m);
                }
            }
        }
    }

    family
}

/// Call hierarchy: find all functions/classes that call `target_decl` across all modules.
pub fn call_hierarchy_incoming(idx: &WorkspaceIndex, target_decl: DeclId) -> Vec<CallHierarchyEdge> {
    let refs = find_references_for_decl(idx, target_decl, false);
    let mut grouped: FxHashMap<DeclId, Vec<TextSpan>> = FxHashMap::default();

    for r in refs {
        let f = idx.file(r.file_id);
        if let Some((_, occ)) = f
            .summary
            .occurrences
            .iter()
            .enumerate()
            .find(|(_, o)| o.span == r.span)
        {
            if !matches!(
                occ.kind,
                OccKind::Call
                    | OccKind::MemberCall
                    | OccKind::SimpleRef
                    | OccKind::MemberAccess
                    | OccKind::CallableRef
            ) {
                continue;
            }
            if let Some(enc_idx) = occ.enclosing_decl {
                let caller = DeclId {
                    file: r.file_id,
                    idx: enc_idx,
                };
                if caller != target_decl {
                    grouped.entry(caller).or_default().push(r.span);
                }
            }
        }
    }

    let mut edges: Vec<CallHierarchyEdge> = grouped
        .into_iter()
        .map(|(caller_or_callee, call_sites)| CallHierarchyEdge {
            caller_or_callee,
            call_sites,
        })
        .collect();
    edges.sort_by_key(|e| e.caller_or_callee);
    edges
}

/// Call hierarchy: find all workspace functions/constructors called from inside `source_decl`.
pub fn call_hierarchy_outgoing(idx: &WorkspaceIndex, source_decl: DeclId) -> Vec<CallHierarchyEdge> {
    let f = idx.file(source_decl.file);
    let mut grouped: FxHashMap<DeclId, Vec<TextSpan>> = FxHashMap::default();

    for occ in &f.summary.occurrences {
        if occ.enclosing_decl != Some(source_decl.idx) {
            continue;
        }
        if !matches!(occ.kind, OccKind::Call | OccKind::MemberCall) {
            continue;
        }
        if let Some(ResolvedTarget::WorkspaceDecl(callee)) =
            resolve_occurrence_with_mode(idx, source_decl.file, occ, ResolveMode::Strict)
        {
            if callee != source_decl {
                grouped.entry(callee).or_default().push(occ.span);
            }
        }
    }

    let mut edges: Vec<CallHierarchyEdge> = grouped
        .into_iter()
        .map(|(caller_or_callee, call_sites)| CallHierarchyEdge {
            caller_or_callee,
            call_sites,
        })
        .collect();
    edges.sort_by_key(|e| e.caller_or_callee);
    edges
}

/// Shared admissibility check used by BOTH `textDocument/prepareRename` and `plan_rename`
/// so prepareRename and rename never disagree.
pub fn can_rename_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Result<(ResolvedTarget, TextSpan, String), String> {
    let f = idx
        .get_file(file_id)
        .ok_or_else(|| "File not indexed".to_string())?;
    if f.is_external {
        return Err("Cannot rename symbol inside external library file".to_string());
    }
    let (_, occ) = f
        .summary
        .occurrence_at(line, col)
        .ok_or_else(|| "No renameable symbol at cursor".to_string())?;
    let target = resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict)
        .ok_or_else(|| "No renameable symbol at cursor".to_string())?;

    let target_orig_name = match &target {
        ResolvedTarget::BinarySymbol { fqn, .. } => {
            return Err(format!("Cannot rename external library symbol `{fqn}`"));
        }
        ResolvedTarget::WorkspaceDecl(did) => {
            if idx.file(did.file).is_external {
                return Err(format!(
                    "Cannot rename external library symbol `{}`",
                    idx.decl(*did).fqn
                ));
            }
            let d = idx.decl(*did);
            if occ.kind == OccKind::MemberCall
                && occ.name == "copy"
                && d.modifiers.is_data
                && d.kind.is_type()
            {
                return Err("Cannot rename synthesized data class method `copy`".to_string());
            }
            if d.kind == DeclKind::Function && has_same_arity_sibling_overload(idx, *did) {
                return Err(format!(
                    "Cannot safely rename `{}` because another overload with {} parameter(s) exists on the same owner",
                    d.name,
                    d.params.len()
                ));
            }
            let has_sibling_overload = idx
                .fqn_to_decls
                .get(&d.fqn)
                .map_or(false, |v| v.len() > 1);
            if has_sibling_overload && occ.kind == OccKind::ImportRef {
                return Err(
                    "Cannot rename an overloaded symbol from a shared import line".to_string(),
                );
            }
            d.name.clone()
        }
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            ..
        } => {
            if idx.file(*file).is_external {
                return Err("Cannot rename symbol inside external library file".to_string());
            }
            if idx.file(*file).summary.locals[*binding_idx].is_implicit {
                return Err("Cannot rename implicit lambda parameter `it`".to_string());
            }
            name.clone()
        }
        ResolvedTarget::AndroidResource { kind, name, .. } => {
            return Err(format!(
                "XML resource rename for R.{}.{name} is not enabled yet",
                kind.as_r_class_name()
            ));
        }
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            if idx.file(decl.file).is_external {
                return Err("Cannot rename external library parameter".to_string());
            }
            param_name.clone()
        }
    };

    // Reject import-alias usages (`import pkg.Foo as Bar` when cursor is on `Bar`)
    if occ.name != target_orig_name {
        return Err(format!(
            "Cannot rename `{}` through an import alias `{}`; rename at the original declaration",
            target_orig_name, occ.name
        ));
    }

    Ok((target, occ.span, occ.name.clone()))
}

/// Plan a semantically verified rename across the workspace (rejecting invalid identifiers,
/// import-alias usages, implicit `it`, or read-only binary library symbols).
pub fn plan_rename(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
    new_name: &str,
) -> Result<Vec<RenameEdit>, String> {
    if !is_valid_identifier(new_name) {
        return Err(format!("`{new_name}` is not a valid Kotlin/Java identifier"));
    }

    let (target, _occ_span, target_orig_name) = can_rename_at(idx, file_id, line, col)?;

    let refs = match &target {
        ResolvedTarget::WorkspaceDecl(did) => find_references_for_decl(idx, *did, true),
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span,
        } => find_references_for_local(idx, *file, *binding_idx, name, *span, true),
        ResolvedTarget::NamedParam {
            decl,
            param_name,
            span,
        } => {
            let f = idx.file(decl.file);
            if let Some((bi, _)) = f
                .summary
                .locals
                .iter()
                .enumerate()
                .find(|(_, l)| l.decl_span == *span)
            {
                find_references_for_local(idx, decl.file, bi, param_name, *span, true)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };

    if refs.is_empty() {
        return Err("No references found to rename".to_string());
    }

    // Check if renaming a top-level function that shares its FQN with other overloads
    let has_sibling_overload = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(*did);
            idx.fqn_to_decls
                .get(&d.fqn)
                .map_or(false, |v| v.len() > 1)
        }
        _ => false,
    };

    // Do not overwrite aliased usages (`import Foo as Bar`), external library files,
    // or shared `import` lines when other overloads of the same FQN still exist.
    let mut raw_edits: Vec<RenameEdit> = refs
        .into_iter()
        .filter(|r| {
            let f = idx.file(r.file_id);
            if f.is_external {
                return false;
            }
            if let Some(occ) = f.summary.occurrences.iter().find(|o| o.span == r.span) {
                if occ.name != target_orig_name {
                    return false;
                }
                if has_sibling_overload && occ.kind == OccKind::ImportRef {
                    return false;
                }
            }
            true
        })
        .map(|r| RenameEdit {
            path: r.path,
            span: r.span,
            new_text: new_name.to_string(),
        })
        .collect();

    // Sort, dedup, and guarantee strictly non-overlapping edits per file!
    raw_edits.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
            .then(a.span.end_byte.cmp(&b.span.end_byte))
    });
    let mut edits: Vec<RenameEdit> = Vec::with_capacity(raw_edits.len());
    for e in raw_edits {
        if let Some(prev) = edits.last() {
            if prev.path == e.path && e.span.start_byte < prev.span.end_byte {
                continue;
            }
        }
        edits.push(e);
    }

    if edits.is_empty() {
        return Err("No references found to rename".to_string());
    }
    Ok(edits)
}

fn arity_range(params: &[ParamSummary]) -> (usize, usize) {
    let min_req = params.iter().filter(|p| !p.has_default && !p.is_vararg).count();
    let max_p = if params.iter().any(|p| p.is_vararg) {
        usize::MAX
    } else {
        params.len()
    };
    (min_req, max_p)
}

fn arity_ranges_overlap(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

/// Checks whether two receiver annotations could match the same erased call site
/// (e.g. `List<Int>` vs `List<String>`, `String` vs `String?`, `com.a.Foo` vs `Foo`, `T` vs `Any`).
fn receivers_may_collide(
    idx: &WorkspaceIndex,
    file_a: FileId,
    enc_a: Option<u32>,
    recv_a: Option<&str>,
    file_b: FileId,
    enc_b: Option<u32>,
    recv_b: Option<&str>,
) -> bool {
    match (recv_a, recv_b) {
        (None, None) => true,
        (Some(_), None) | (None, Some(_)) => false,
        (Some(ra), Some(rb)) => {
            let ea = expand_typealias(idx, file_a, &TypeExpr::parse(ra), enc_a, ResolveMode::Strict, 0);
            let eb = expand_typealias(idx, file_b, &TypeExpr::parse(rb), enc_b, ResolveMode::Strict, 0);
            let sa = normalize_param_simple_type(ea.simple_base());
            let sb = normalize_param_simple_type(eb.simple_base());
            if sa == sb {
                return true;
            }
            let is_wild = |s: &str| {
                s == "Any" || (s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase()))
            };
            is_wild(sa) || is_wild(sb)
        }
    }
}

/// Checks whether ANY member in `did`'s override family shares its owner, supertype/subtype
/// hierarchy, or package with another distinct overload whose erased receiver and accepted
/// `[min_required, max_params]` arity range (accounting for default args & `vararg`) overlap `did`'s.
/// Refusing rename here prevents silently corrupting calls to sibling, inherited, or generic-erased overloads!
fn has_same_arity_sibling_overload(idx: &WorkspaceIndex, did: DeclId) -> bool {
    let d = idx.decl(did);
    if d.kind != DeclKind::Function {
        return false;
    }
    let family = collect_override_family(idx, did);
    for &member_id in &family {
        let md = idx.decl(member_id);
        let range = arity_range(&md.params);
        let mut candidates: Vec<DeclId> = Vec::new();
        if let Some(pidx) = md.parent_idx {
            let owner = DeclId {
                file: member_id.file,
                idx: pidx,
            };
            // Check owner itself, ALL supertypes, AND ALL subtypes so non-overriding inherited
            // overloads (`Base.process(Int)` vs `Sub.process(String)`) are caught symmetrically!
            let mut hierarchy_types = FxHashSet::default();
            hierarchy_types.insert(owner);
            let mut up_q = type_hierarchy_supertypes_with_mode(idx, owner, ResolveMode::Strict);
            while let Some(sup) = up_q.pop() {
                if hierarchy_types.insert(sup) {
                    up_q.extend(type_hierarchy_supertypes_with_mode(idx, sup, ResolveMode::Strict));
                }
            }
            for sub in collect_all_subtypes_with_mode(idx, owner, ResolveMode::Strict) {
                hierarchy_types.insert(sub);
            }
            for htype in hierarchy_types {
                for &m in idx.members_of(htype) {
                    if htype != owner && idx.decl(m).visibility == Visibility::Private {
                        continue;
                    }
                    candidates.push(m);
                }
            }
        } else {
            let pkg = idx.file(member_id.file).summary.package.clone();
            if let Some(decls) = idx.pkg_to_decls.get(&(pkg, md.name.clone())) {
                candidates.extend(decls.iter().copied());
            }
        }
        for sib in candidates {
            if sib == member_id || family.contains(&sib) {
                continue;
            }
            let sd = idx.decl(sib);
            if sd.kind == DeclKind::Function
                && sd.name == md.name
                && receivers_may_collide(
                    idx,
                    member_id.file,
                    md.parent_idx,
                    md.receiver_type.as_deref(),
                    sib.file,
                    sd.parent_idx,
                    sd.receiver_type.as_deref(),
                )
                && arity_ranges_overlap(range, arity_range(&sd.params))
            {
                return true;
            }
        }
    }
    false
}

fn is_valid_identifier(s: &str) -> bool {
    if is_hard_keyword(s) {
        return false;
    }
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn is_hard_keyword(s: &str) -> bool {
    matches!(
        s,
        "as" | "break"
            | "class"
            | "continue"
            | "do"
            | "else"
            | "false"
            | "for"
            | "fun"
            | "if"
            | "in"
            | "interface"
            | "is"
            | "null"
            | "object"
            | "package"
            | "return"
            | "super"
            | "this"
            | "throw"
            | "true"
            | "try"
            | "typealias"
            | "typeof"
            | "val"
            | "var"
            | "when"
            | "while"
            // Java-specific hard keywords
            | "abstract"
            | "boolean"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "const"
            | "default"
            | "double"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "float"
            | "goto"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "long"
            | "native"
            | "new"
            | "private"
            | "protected"
            | "public"
            | "short"
            | "static"
            | "strictfp"
            | "switch"
            | "synchronized"
            | "throws"
            | "transient"
            | "void"
            | "volatile"
    )
}

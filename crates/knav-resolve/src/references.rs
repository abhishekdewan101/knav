use crate::resolve::{
    ResolveMode, ResolveSessionGuard, ResolvedTarget, TargetIdentity,
    collect_receiver_simple_names, enclosing_instance_type_chain, expand_typealias, is_subtype_of, java_accessor_property_names,
    property_jvm_names, resolve_at, resolve_at_with_mode, resolve_occurrence_with_mode,
    resolve_type_target_with_mode, to_java_getter, to_java_is_getter, to_java_setter,
};
use crate::types::TypeExpr;
use knav_android::{ResourceEntry, ResourceKind, ResourceReference};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{
    ArgTypeHint, DeclKind, DeclSummary, IdentOccurrence, InitExprHint, OccKind, ParamSummary,
    SourceLanguage, Symbol, TextSpan, Visibility,
};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceLocation {
    /// `None` for locations in files that are not part of the workspace index (Android XML).
    pub file_id: Option<FileId>,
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
    /// When set, this entry is a file operation (`from` -> `to`), not a text edit. The LSP
    /// layer emits it as a `RenameFile` document change before applying text edits (#274).
    pub file_rename: Option<(PathBuf, PathBuf)>,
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
    let _resolve_session = ResolveSessionGuard::enter();
    let target = match resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict) {
        Some(target) => target,
        // #252: a function-type parameter label (`(input: String) -> Unit`) has no binding,
        // so strict resolution yields nothing. Only then pay for the label check.
        None => match function_type_param_label_target_at(idx, file_id, line, col) {
            Some(target) => target,
            None => return Vec::new(),
        },
    };

    let mut ctx = RenameCtx::default();
    match target {
        ResolvedTarget::FileFacade { file } => {
            find_references_for_file_facade(idx, file, file_id, line, col)
        }
        ResolvedTarget::TypeParam { decl, name, span } => {
            find_references_for_type_param(idx, decl.file, &name, span, include_declaration)
        }
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span: decl_span,
        } => find_references_for_local(
            &mut ctx,
            idx,
            file,
            binding_idx,
            &name,
            decl_span,
            include_declaration,
        ),

        ResolvedTarget::AndroidNamespace { .. } => Vec::new(),

        ResolvedTarget::AndroidResource {
            kind,
            name,
            is_kind,
            ..
        } => find_references_for_android_resource(idx, kind, &name, is_kind, include_declaration),

        ResolvedTarget::WorkspaceDecl(target_decl) => {
            find_references_for_decl_cached(&mut ctx, idx, target_decl, include_declaration)
        }

        ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
            // A binary member can be reached under several spellings: a Java accessor
            // (`getName`) is a Kotlin synthetic property (`name`) and vice versa; a binary
            // type can be imported under an alias (#224). Gather every spelling, but verify
            // each candidate against the exact `BinarySymbol` identity below so unrelated
            // same-named members never leak in.
            let search_names = binary_reference_search_names(&fqn, member_name.as_deref());
            let primary_name = search_names.first().cloned().unwrap_or_default();
            let mut candidate_set: FxHashSet<FileId> = FxHashSet::default();
            for name in &search_names {
                if let Some(files) = idx.ident_to_files.get(name.as_str()) {
                    candidate_set.extend(files.iter().copied());
                }
            }
            if let Some(files) = idx.alias_to_files.get(primary_name.as_str()) {
                candidate_set.extend(files.iter().copied());
            }
            let mut candidate_files: Vec<FileId> = candidate_set.into_iter().collect();

            // Cheap necessary-condition prefilter (see `binary_type_reachable_from_file`):
            // for a binary *type* target, an unqualified occurrence can only refer to it when
            // the file can actually name that type. Import-qualified occurrences are kept as-is.
            let filter_unqualified = member_name.is_none()
                && !idx
                    .name_to_decls
                    .get(primary_name.as_str())
                    .is_some_and(|decls| {
                        decls
                            .iter()
                            .any(|&d| idx.decl(d).kind == DeclKind::TypeAlias)
                    });
            if filter_unqualified {
                candidate_files.retain(|&fid| {
                    binary_type_reachable_from_file(idx, fid, &fqn)
                        || idx.file(fid).summary.occurrences.iter().any(|occ| {
                            search_names.iter().any(|n| n == &occ.name)
                                && (!occ.qualifier_chain.is_empty()
                                    || matches!(occ.kind, OccKind::ImportRef | OccKind::DeclName))
                        })
                });
            }

            let expected = TargetIdentity::BinarySymbol(fqn.clone(), member_name.clone());
            let is_type_target = member_name.is_none();
            let mut out: Vec<ReferenceLocation> = candidate_files
                .par_iter()
                .flat_map(|&fid| {
                    let _scope = idx.binary_scope_guard(fid);
                    let f = idx.file(fid);
                    let local_aliases: Vec<String> = if is_type_target {
                        local_alias_for(idx, fid, &fqn).into_iter().collect()
                    } else {
                        local_member_aliases_for(idx, fid, &primary_name)
                    };
                    let mut local = Vec::new();
                    for occ in &f.summary.occurrences {
                        if !search_names.iter().any(|n| n == &occ.name)
                            && !local_aliases.iter().any(|a| a == &occ.name)
                        {
                            continue;
                        }
                        if resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
                            .and_then(|t| t.identity())
                            == Some(expected.clone())
                        {
                            local.push(ReferenceLocation {
                                file_id: Some(fid),
                                path: f.path.clone(),
                                span: occ.span,
                                is_declaration: false,
                            });
                        }
                    }
                    local
                })
                .collect();
            out.sort_by(|a, b| {
                a.path
                    .cmp(&b.path)
                    .then(a.span.start_byte.cmp(&b.span.start_byte))
            });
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
                find_references_for_local(
                    &mut ctx,
                    idx,
                    decl.file,
                    bi,
                    &param_name,
                    span,
                    include_declaration,
                )
            } else if is_function_type_param_label_span(idx, decl, &param_name, span) {
                if idx.decl(decl).kind == DeclKind::TypeAlias {
                    find_references_for_typealias_label(
                        idx,
                        decl,
                        &param_name,
                        span,
                        include_declaration,
                    )
                } else {
                    find_references_for_function_type_param(
                        idx,
                        decl.file,
                        &param_name,
                        span,
                        include_declaration,
                    )
                }
            } else {
                // #261: the label is declared inside a typealias, so the resolver records the
                // call-site owner with a fallback span. Map the named argument back to every
                // typealias that can claim it and union their families.
                let owners = idx
                    .file(file_id)
                    .summary
                    .occurrence_at(line, col)
                    .map(|(_, occ)| typealias_label_owners_for_named_arg(idx, file_id, occ))
                    .unwrap_or_default();
                let mut refs = Vec::new();
                for (alias, label_span) in owners {
                    refs.extend(find_references_for_typealias_label(
                        idx,
                        alias,
                        &param_name,
                        label_span,
                        include_declaration,
                    ));
                }
                refs.sort_by(|a, b| {
                    a.path
                        .cmp(&b.path)
                        .then(a.span.start_byte.cmp(&b.span.start_byte))
                });
                refs.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
                refs
            }
        }
    }
}

/// #259: references for a Kotlin file facade class (`FooKt`, `@file:JvmName("Utils")`).
/// The facade is a synthetic Java-visible class, not a renameable declaration, but Java (and
/// aliased imports) still reference it, so return every occurrence that Strict-resolves to the
/// same `FileFacade` identity, plus the cursor occurrence itself.
fn find_references_for_file_facade(
    idx: &WorkspaceIndex,
    facade_file: FileId,
    cursor_file: FileId,
    line: u32,
    col: u32,
) -> Vec<ReferenceLocation> {
    let Some(fqn) = knav_index::file_facade_fqn(idx.file(facade_file)) else {
        return Vec::new();
    };
    let simple = fqn.rsplit('.').next().unwrap_or(fqn.as_str()).to_string();
    let mut candidate_set: FxHashSet<FileId> = FxHashSet::default();
    if let Some(files) = idx.ident_to_files.get(simple.as_str()) {
        candidate_set.extend(files.iter().copied());
    }
    if let Some(files) = idx.alias_to_files.get(simple.as_str()) {
        candidate_set.extend(files.iter().copied());
    }
    // The cursor file always participates: the cursor occurrence must be returned even when
    // the inverted index has no posting for the facade's spelling.
    candidate_set.insert(cursor_file);
    let candidate_files: Vec<FileId> = candidate_set.into_iter().collect();
    let expected = TargetIdentity::FileFacade(facade_file);
    let mut out: Vec<ReferenceLocation> = candidate_files
        .par_iter()
        .flat_map(|&fid| {
            let _scope = idx.binary_scope_guard(fid);
            let f = idx.file(fid);
            let local_alias = local_alias_for(idx, fid, &fqn);
            let mut local = Vec::new();
            for occ in &f.summary.occurrences {
                if occ.name != simple && local_alias.as_deref() != Some(occ.name.as_str()) {
                    continue;
                }
                if resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
                    .and_then(|t| t.identity())
                    == Some(expected.clone())
                {
                    local.push(ReferenceLocation {
                        file_id: Some(fid),
                        path: f.path.clone(),
                        span: occ.span,
                        is_declaration: false,
                    });
                }
            }
            local
        })
        .collect();
    // Never drop the cursor occurrence, even if the occurrence under the cursor is not a
    // `SimpleRef`/`ImportRef` the inverted index recorded.
    if let Some((_, cursor_occ)) = idx.file(cursor_file).summary.occurrence_at(line, col)
        && !out.iter().any(|r| r.span == cursor_occ.span)
    {
        out.push(ReferenceLocation {
            file_id: Some(cursor_file),
            path: idx.file(cursor_file).path.clone(),
            span: cursor_occ.span,
            is_declaration: false,
        });
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

/// #252: identify the cursor occurrence as a function-type parameter label. The in-memory
/// summaries are checked first, so ordinary cursors never touch file text: only a name that
/// really appears as a parameter label of some function type in `owner` reads the file once to
/// verify the exact span.
fn function_type_param_label_target_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Option<ResolvedTarget> {
    let f = idx.file(file_id);
    let (_, occ) = f.summary.occurrence_at(line, col)?;
    if occ.kind != OccKind::SimpleRef || !occ.qualifier_chain.is_empty() {
        return None;
    }
    let owner = DeclId {
        file: file_id,
        idx: occ.enclosing_decl?,
    };
    if !owner_mentions_function_type_label(idx, owner, &occ.name) {
        return None;
    }
    if !is_function_type_param_label_span(idx, owner, &occ.name, occ.span) {
        return None;
    }
    Some(ResolvedTarget::NamedParam {
        decl: owner,
        param_name: occ.name.to_string(),
        span: occ.span,
    })
}

/// Cheap in-memory prefilter: does any function type owned by `owner` declare a parameter named
/// `name`? Uses only indexed summaries (no file text, no disk I/O).
fn owner_mentions_function_type_label(idx: &WorkspaceIndex, owner: DeclId, name: &str) -> bool {
    let d = idx.decl(owner);
    let has_label = |text: &str| -> bool {
        if !text.contains("->") || !text.contains(name) {
            return false;
        }
        let ty = TypeExpr::parse(text);
        let Some(arity) = ty.function_arity() else {
            return false;
        };
        (0..arity).any(|i| ty.function_param_name(i).as_deref() == Some(name))
    };
    d.params
        .iter()
        .filter_map(|p| p.type_ref.as_deref())
        .any(has_label)
        || d.return_type.as_deref().is_some_and(has_label)
        || idx
            .file(owner.file)
            .summary
            .locals
            .iter()
            .filter_map(|l| l.declared_type.as_deref())
            .any(has_label)
}

/// Is `at` inside the parameter list of a function type, i.e. a `(`...`)` group followed by
/// `->`? Ordinary declarations (`fun f(input: String)`) and constructor parameters have no
/// trailing arrow, so their `name:` tokens are never mistaken for function-type labels.
fn is_function_type_param_position(region: &str, at: usize) -> bool {
    let bytes = region.as_bytes();
    let mut depth = 0usize;
    let mut open = None;
    for i in (0..at).rev() {
        match bytes[i] {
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
    let Some(open) = open else { return false };
    let mut depth = 0usize;
    for i in open..bytes.len() {
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return region[i + 1..].trim_start().starts_with("->");
                }
            }
            _ => {}
        }
    }
    false
}

/// Verify that `span` is exactly the `name:` label of a function-type parameter list inside
/// `owner`'s source range. Reads the file only when the cheap prefilter already matched.
fn is_function_type_param_label_span(
    idx: &WorkspaceIndex,
    owner: DeclId,
    name: &str,
    span: TextSpan,
) -> bool {
    let d = idx.decl(owner);
    if span.start_byte < d.full_span.start_byte || span.end_byte > d.full_span.end_byte {
        return false;
    }
    let Some(text) = idx.file_text(owner.file) else {
        return false;
    };
    let (s, e) = (span.start_byte as usize, span.end_byte as usize);
    if e > text.len()
        || !text.is_char_boundary(s)
        || !text.is_char_boundary(e)
        || &text[s..e] != name
    {
        return false;
    }
    let start = d.full_span.start_byte as usize;
    let end = (d.full_span.end_byte as usize).min(text.len());
    let Some(region) = text.get(start..end) else {
        return false;
    };
    let abs = s - start;
    if !region[abs + name.len()..].trim_start().starts_with(':') {
        return false;
    }
    is_function_type_param_position(region, abs)
}

/// Locate the `name:` label of the `ordinal`-th function-type parameter inside a typealias RHS.
fn typealias_function_label_span(
    idx: &WorkspaceIndex,
    alias: DeclId,
    name: &str,
    ordinal: usize,
) -> Option<TextSpan> {
    let d = idx.decl(alias);
    let text = idx.file_text(alias.file)?;
    let start = d.full_span.start_byte as usize;
    let end = (d.full_span.end_byte as usize).min(text.len());
    let region = text.get(start..end)?;
    let mut hits = Vec::new();
    let mut from = 0usize;
    while let Some(rel) = region[from..].find(name) {
        let abs = from + rel;
        let before = region[..abs].chars().next_back();
        let after = region[abs + name.len()..].trim_start();
        if after.starts_with(':')
            && !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
            && is_function_type_param_position(region, abs)
        {
            hits.push(abs);
        }
        from = abs + name.len();
    }
    let rel = *hits.get(ordinal).or_else(|| hits.first())?;
    let byte = start + rel;
    let prefix = &text[..byte];
    let line = prefix.bytes().filter(|&b| b == b'\n').count() as u32;
    let line_start = prefix.rfind('\n').map(|i| i + 1).unwrap_or(0);
    let col = (byte - line_start) as u32;
    Some(TextSpan {
        start_byte: byte as u32,
        end_byte: (byte + name.len()) as u32,
        start_line: line,
        start_col: col,
        end_line: line,
        end_col: col + name.len() as u32,
    })
}

/// Every typealias reachable from `ty` whose RHS declares function-type parameter `name`.
/// Used to map a named argument back to the alias that actually owns its label.
fn collect_typealias_label_owners(
    idx: &WorkspaceIndex,
    file_id: FileId,
    ty: &TypeExpr,
    enclosing: Option<u32>,
    name: &str,
    out: &mut Vec<(DeclId, TextSpan)>,
    depth: u8,
) {
    if depth > 4 {
        return;
    }
    let Some(ResolvedTarget::WorkspaceDecl(did)) =
        resolve_type_target_with_mode(idx, file_id, &ty.base, enclosing, ResolveMode::Strict)
    else {
        return;
    };
    if idx.decl(did).kind != DeclKind::TypeAlias {
        return;
    }
    let d = idx.decl(did);
    let Some(rhs) = d.return_type.as_deref() else {
        return;
    };
    let mapping: Vec<(String, String)> = d
        .type_params
        .iter()
        .zip(ty.args.iter())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let expanded = TypeExpr::parse(rhs).substitute(&mapping);
    if let Some(arity) = expanded.function_arity()
        && let Some(ordinal) =
            (0..arity).find(|&i| expanded.function_param_name(i).as_deref() == Some(name))
        && let Some(span) = typealias_function_label_span(idx, did, name, ordinal)
        && !out.iter().any(|(a, s)| *a == did && *s == span)
    {
        out.push((did, span));
    }
    collect_typealias_label_owners(
        idx,
        did.file,
        &expanded,
        d.parent_idx,
        name,
        out,
        depth + 1,
    );
}

/// The declared type of the callee of a named argument (`cb(input = ...)` -> type of `cb`).
fn named_arg_callee_type(
    idx: &WorkspaceIndex,
    fid: FileId,
    occ: &IdentOccurrence,
) -> Option<TypeExpr> {
    let callee = occ.callee_hint.as_deref()?;
    let f = idx.file(fid);
    let callee_occ = f
        .summary
        .occurrences
        .iter()
        .filter(|o| {
            o.name == callee
                && o.span.end_byte <= occ.span.start_byte
                && o.enclosing_decl == occ.enclosing_decl
        })
        .max_by_key(|o| o.span.start_byte)?;
    match resolve_occurrence_with_mode(idx, fid, callee_occ, ResolveMode::Strict)? {
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            ..
        } => idx.file(file).summary.locals[binding_idx]
            .declared_type
            .as_deref()
            .map(TypeExpr::parse),
        ResolvedTarget::WorkspaceDecl(did) => idx.decl(did).return_type.as_deref().map(TypeExpr::parse),
        _ => None,
    }
}

/// Map a named argument to the typealias labels that can claim it (#261).
fn typealias_label_owners_for_named_arg(
    idx: &WorkspaceIndex,
    fid: FileId,
    occ: &IdentOccurrence,
) -> Vec<(DeclId, TextSpan)> {
    let Some(ty) = named_arg_callee_type(idx, fid, occ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    collect_typealias_label_owners(
        idx,
        fid,
        &ty,
        occ.enclosing_decl,
        &occ.name,
        &mut out,
        0,
    );
    out
}

/// Reference family for a function-type parameter label declared inside a typealias (#261):
/// the label declaration plus every named argument whose callee type expands through the alias.
fn find_references_for_typealias_label(
    idx: &WorkspaceIndex,
    alias: DeclId,
    name: &str,
    decl_span: TextSpan,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let f = idx.file(alias.file);
    let mut out = Vec::new();
    if include_declaration {
        out.push(ReferenceLocation {
            file_id: Some(alias.file),
            path: f.path.clone(),
            span: decl_span,
            is_declaration: true,
        });
    }
    if let Some(files) = idx.ident_to_files.get(name) {
        let cand_files: Vec<FileId> = files.iter().copied().collect();
        let mut named: Vec<ReferenceLocation> = cand_files
            .par_iter()
            .flat_map(|&fid| {
                let _scope = idx.binary_scope_guard(fid);
                let cf = idx.file(fid);
                let mut local = Vec::new();
                for occ in &cf.summary.occurrences {
                    if occ.kind != OccKind::NamedArg || occ.name != name {
                        continue;
                    }
                    let resolves_to_label = matches!(
                        resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                        Some(ResolvedTarget::NamedParam { param_name, .. }) if param_name == name
                    );
                    if resolves_to_label
                        && typealias_label_owners_for_named_arg(idx, fid, occ)
                            .iter()
                            .any(|(a, s)| *a == alias && *s == decl_span)
                    {
                        local.push(ReferenceLocation {
                            file_id: Some(fid),
                            path: cf.path.clone(),
                            span: occ.span,
                            is_declaration: false,
                        });
                    }
                }
                local
            })
            .collect();
        out.append(&mut named);
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

/// Reference family for a function-type parameter label: the label declaration plus every
/// named-argument occurrence resolving to the same `(owner, label span)` identity. Candidate
/// files come from the inverted posting list, and only named arguments of that name are
/// verified, so no per-file full resolution scan happens (#252).
fn find_references_for_function_type_param(
    idx: &WorkspaceIndex,
    owner_file: FileId,
    name: &str,
    decl_span: TextSpan,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let f = idx.file(owner_file);
    let mut out = Vec::new();
    if include_declaration {
        out.push(ReferenceLocation {
            file_id: Some(owner_file),
            path: f.path.clone(),
            span: decl_span,
            is_declaration: true,
        });
    }
    if let Some(files) = idx.ident_to_files.get(name) {
        let cand_files: Vec<FileId> = files.iter().copied().collect();
        let mut named: Vec<ReferenceLocation> = cand_files
            .par_iter()
            .flat_map(|&fid| {
                let _scope = idx.binary_scope_guard(fid);
                let cf = idx.file(fid);
                let mut local = Vec::new();
                for occ in &cf.summary.occurrences {
                    if occ.kind != OccKind::NamedArg || occ.name != name {
                        continue;
                    }
                    if matches!(
                        resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                        Some(ResolvedTarget::NamedParam { decl, span, .. })
                            if decl.file == owner_file && span == decl_span
                    ) {
                        local.push(ReferenceLocation {
                            file_id: Some(fid),
                            path: cf.path.clone(),
                            span: occ.span,
                            is_declaration: false,
                        });
                    }
                }
                local
            })
            .collect();
        out.append(&mut named);
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

fn line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn offset_line_col(starts: &[usize], offset: usize) -> (u32, u32) {
    let line = match starts.binary_search(&offset) {
        Ok(i) => i,
        Err(i) => i.saturating_sub(1),
    };
    (line as u32, (offset - starts[line]) as u32)
}

fn span_from_bytes(_text: &str, starts: &[usize], start: usize, end: usize) -> TextSpan {
    let (start_line, start_col) = offset_line_col(starts, start);
    let (end_line, end_col) = offset_line_col(starts, end);
    TextSpan {
        start_byte: start as u32,
        end_byte: end as u32,
        start_line,
        start_col,
        end_line,
        end_col,
    }
}

fn xml_reference_location(r: &ResourceReference) -> ReferenceLocation {
    let len = r.end_byte.saturating_sub(r.start_byte) as u32;
    ReferenceLocation {
        file_id: None,
        path: r.file.clone(),
        span: TextSpan {
            start_byte: r.start_byte as u32,
            end_byte: r.end_byte as u32,
            start_line: r.line,
            start_col: r.col,
            end_line: r.line,
            end_col: r.col + len,
        },
        is_declaration: r.is_declaration,
    }
}

/// Best-effort span of the `name="..."` (values) or `@+id/...` (layout) token that declares
/// `entry`, so the declaration location lands on the resource name rather than the tag start.
fn resource_entry_span(idx: &WorkspaceIndex, entry: &ResourceEntry) -> Option<TextSpan> {
    // The Android resource index is built from the open-buffer overlay when one exists, so the
    // entry's byte offsets must be interpreted against that same text, never stale disk text
    // (#375).
    let text = idx.path_text(&entry.file)?;
    let text = text.as_ref();
    let starts = line_starts(text);
    // Clamp any offset to a char boundary: offsets from an index built against different text
    // (or a UTF-16 column) can land inside a multi-byte character and panic on slicing.
    let clamp = |i: usize| -> usize {
        let mut i = i.min(text.len());
        while i > 0 && !text.is_char_boundary(i) {
            i -= 1;
        }
        i
    };
    if let Some(ns) = entry.name_span {
        let end = clamp(ns.end_byte as usize);
        let mut start = clamp(ns.start_byte as usize);
        if start <= end {
            // `@+id/foo` declarations are also recorded as references spanning the whole
            // token; keep the entry location identical so references dedup instead of
            // reporting the same declaration twice.
            if entry.kind == ResourceKind::Id {
                let prefix = "@+id/";
                if start >= prefix.len()
                    && text.get(start - prefix.len()..start) == Some(prefix)
                {
                    start -= prefix.len();
                }
            }
            return Some(span_from_bytes(text, &starts, start, end));
        }
    }
    let line_start = *starts.get(entry.line as usize)?;
    let offset = clamp(line_start + entry.col as usize);
    let window_end = text
        .get(offset..)
        .and_then(|rest| rest.find('>').map(|p| offset + p + 1))
        .unwrap_or_else(|| clamp(offset + 512));
    let window = text.get(offset..window_end)?;

    if entry.kind == ResourceKind::Id {
        let needle = format!("@+id/{}", entry.name);
        if let Some(rel) = window.find(&needle) {
            let start = offset + rel;
            return Some(span_from_bytes(text, &starts, start, start + needle.len()));
        }
    }

    let mut search = 0usize;
    while let Some(rel) = window.get(search..).and_then(|w| w.find("name=")) {
        let attr = search + rel;
        let mut value_start = clamp(offset + attr + "name=".len());
        while text
            .as_bytes()
            .get(value_start)
            .is_some_and(|b| *b == b' ' || *b == b'\t')
        {
            value_start += 1;
        }
        let Some(quote) = text.as_bytes().get(value_start).copied() else {
            break;
        };
        if quote == b'"' || quote == b'\'' {
            let value_start = value_start + 1;
            if let Some(vend) = text.get(value_start..).and_then(|v| v.find(quote as char)) {
                let value_end = value_start + vend;
                if let Some(value) = text.get(value_start..value_end) {
                    if value.replace('.', "_") == entry.name {
                        return Some(span_from_bytes(text, &starts, value_start, value_end));
                    }
                }
            }
        }
        search = attr + "name=".len();
    }

    // Fallback: the element tag name (`<string`, `<item`, ...).
    let tag_start = offset + window.find(|c: char| c.is_ascii_alphabetic())?;
    let tag_len = text
        .get(tag_start..)
        .and_then(|t| t.find(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-'))
        .unwrap_or(1);
    Some(span_from_bytes(text, &starts, tag_start, tag_start + tag_len))
}

fn resource_entry_location(idx: &WorkspaceIndex, entry: &ResourceEntry) -> ReferenceLocation {
    let span = resource_entry_span(idx, entry).unwrap_or(TextSpan {
        start_byte: 0,
        end_byte: 0,
        start_line: entry.line,
        start_col: entry.col,
        end_line: entry.line,
        end_col: entry.col,
    });
    ReferenceLocation {
        file_id: None,
        path: entry.file.clone(),
        span,
        is_declaration: true,
    }
}

/// Necessary-condition check for references to a binary *type*: can a file name `fqn` at all?
///
/// Mirrors the resolver's unqualified binary lookup order (explicit/wildcard imports, same
/// package, then default imports). A `false` answer therefore proves that no unqualified
/// occurrence in the file can resolve to `fqn`, so prefiltering on it cannot lose references.
fn binary_type_reachable_from_file(idx: &WorkspaceIndex, fid: FileId, fqn: &str) -> bool {
    let file = idx.file(fid);
    let Some((pkg, simple)) = fqn.rsplit_once('.') else {
        return true;
    };
    if file.summary.package == pkg {
        return true;
    }
    // `import pkg.Name`, `import pkg.*`, `import pkg.Outer` (then `Outer.Name`) all bring the
    // type into scope: the import path is a dot-boundary prefix of the FQN.
    if file.summary.imports.iter().any(|imp| {
        imp.path == fqn
            || (fqn.starts_with(imp.path.as_str())
                && fqn.as_bytes().get(imp.path.len()) == Some(&b'.'))
    }) {
        return true;
    }
    // Default imports are first-match: only the first default package that actually declares
    // `simple` can be what an unqualified occurrence resolves to (`kotlin.String` before
    // `java.lang.String` in Kotlin).
    for &p in crate::imports::default_import_packages(file.summary.language) {
        if idx.binary.lookup_fqn(&format!("{p}.{simple}")).is_some() {
            return p == pkg;
        }
    }
    false
}

fn push_unique_name(names: &mut Vec<String>, name: String) {
    if !name.is_empty() && !names.iter().any(|n| n == &name) {
        names.push(name);
    }
}

/// Every source-level spelling that can name the binary symbol `(fqn, member_name)`.
/// Java accessors and Kotlin synthetic properties are two views of the same JVM member, so
/// both directions are included: `getName` -> `name` and `name` -> `getName`/`isName`/`setName`.
/// A type target is additionally reachable through an import alias (handled per file).
fn binary_reference_search_names(fqn: &str, member_name: Option<&str>) -> Vec<String> {
    let mut names = Vec::new();
    match member_name {
        Some(m) => {
            push_unique_name(&mut names, m.to_string());
            for n in java_accessor_property_names(m) {
                push_unique_name(&mut names, n);
            }
            push_unique_name(&mut names, to_java_getter(m));
            push_unique_name(&mut names, to_java_is_getter(m));
            push_unique_name(&mut names, to_java_setter(m));
            // Boolean `isFoo` properties expose `setFoo`, not `setIsFoo`.
            if m.starts_with("is") && m.len() > 2 {
                push_unique_name(&mut names, to_java_setter(&m[2..]));
            }
        }
        None => push_unique_name(
            &mut names,
            fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
        ),
    }
    names
}

fn find_references_for_type_param(
    idx: &WorkspaceIndex,
    file: FileId,
    name: &str,
    decl_span: TextSpan,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let f = idx.file(file);
    let mut out = Vec::new();
    for occ in &f.summary.occurrences {
        if occ.name != name {
            continue;
        }
        let is_decl = occ.span == decl_span;
        if is_decl && !include_declaration {
            continue;
        }
        if is_decl
            || matches!(
                resolve_occurrence_with_mode(idx, file, occ, ResolveMode::Strict),
                Some(ResolvedTarget::TypeParam { span, .. }) if span == decl_span
            )
        {
            out.push(ReferenceLocation {
                file_id: Some(file),
                path: f.path.clone(),
                span: occ.span,
                is_declaration: is_decl,
            });
        }
    }
    out
}

fn find_references_for_local(
    ctx: &mut RenameCtx,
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
                file_id: Some(file),
                path: f.path.clone(),
                span: occ.span,
                is_declaration: is_decl,
            });
        }
    }

    // Also include overridden/overriding method parameters (and their body usages) + verified
    // cross-file Kotlin `NamedArg` call sites (`fetch(query = "a")`) across the entire override family!
    if lb.is_param && !lb.is_implicit {
        if let Some((didx, owner_decl)) = f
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
            let param_idx = owner_decl.params.iter().position(|p| p.span == decl_span);
            let family = collect_override_family_cached(ctx, idx, owner_did);
            let mut fam_param_spans: FxHashSet<(DeclId, TextSpan)> = FxHashSet::default();
            fam_param_spans.insert((owner_did, decl_span));

            for &fam_did in &family {
                if fam_did == owner_did {
                    continue;
                }
                let fd = idx.decl(fam_did);
                // A constructor and its owning type are one symbol for class rename, but their
                // parameters are NOT the same symbol: a secondary-constructor parameter must
                // never unify with the primary-constructor parameter of the same name/index
                // (#373).
                if fd.kind.is_type() != owner_decl.kind.is_type() {
                    continue;
                }
                let matching_param = param_idx
                    .and_then(|pi| fd.params.get(pi))
                    .filter(|p| p.name == name);
                if let Some(mp) = matching_param {
                    fam_param_spans.insert((fam_did, mp.span));
                    let ff = idx.file(fam_did.file);
                    if let Some(flb) = ff.summary.locals.iter().find(|l| l.decl_span == mp.span) {
                        for occ in &ff.summary.occurrences {
                            if occ.name != name
                                || !flb.scope_span.contains_byte(occ.span.start_byte)
                            {
                                continue;
                            }
                            let is_decl = occ.span == mp.span;
                            if is_decl && !include_declaration {
                                continue;
                            }
                            if is_decl
                                || matches!(
                                    resolve_occurrence_with_mode(idx, fam_did.file, occ, ResolveMode::Strict),
                                    Some(ResolvedTarget::LocalVar { span, .. }) if span == mp.span
                                )
                            {
                                out.push(ReferenceLocation {
                                    file_id: Some(fam_did.file),
                                    path: ff.path.clone(),
                                    span: occ.span,
                                    is_declaration: is_decl,
                                });
                            }
                        }
                    }
                }
            }

            if let Some(files) = idx.ident_to_files.get(name) {
                let mut cand_files: Vec<FileId> = files.iter().copied().collect();
                // A named argument can only be written by code that can name the parameter's
                // owner, i.e. from the owner family's module or a module depending on it.
                // Prune the inverted-index posting list before the Strict verification scan
                // (#489); an incomplete static Gradle graph falls back to package/import match.
                let mut fam_modules: FxHashSet<knav_project::ModuleId> = FxHashSet::default();
                fam_modules.insert(f.module_id);
                for &fam_did in &family {
                    fam_modules.insert(idx.file(fam_did.file).module_id);
                }
                if let Some(cone) = module_reference_cone(idx, &fam_modules) {
                    let packages = family_packages(idx, &family);
                    cand_files.retain(|&fid| reference_file_may_name(idx, fid, &cone, &packages));
                }
                let named_refs: Vec<ReferenceLocation> = cand_files
                    .par_iter()
                    .flat_map(|&fid| {
                        let _scope = idx.binary_scope_guard(fid);
                        let cf = idx.file(fid);
                        let mut local = Vec::new();
                        for occ in &cf.summary.occurrences {
                            if occ.kind != OccKind::NamedArg || occ.name != name {
                                continue;
                            }
                            if matches!(
                                resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                                Some(ResolvedTarget::NamedParam { decl, span, .. })
                                    if fam_param_spans.contains(&(decl, span))
                            ) {
                                local.push(ReferenceLocation {
                                    file_id: Some(fid),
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

    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

/// Does an occurrence name refer to `target_name`? Ordinary identifiers match exactly (or via
/// an import alias / JVM accessor search name). A labeled `this@Label` matches when its label
/// does, so `this@Outer` belongs to the references of `Outer` (#165).
fn occurrence_name_matches(
    occ_name: &str,
    target_name: &str,
    local_alias: Option<&str>,
    search_names: &[String],
) -> bool {
    if occ_name == target_name
        || local_alias == Some(occ_name)
        || search_names.iter().any(|n| n == occ_name)
    {
        return true;
    }
    match occ_name.strip_prefix("this@") {
        Some(label) => label == target_name || search_names.iter().any(|n| n == label),
        None => false,
    }
}

/// Candidate files, equivalent declarations, and search names for a declaration's reference
/// search. Shared by `find_references_for_decl` and rename's accessor-conflict check so both use
/// exactly the same scoping rules.
struct ReferenceSearch {
    equivalent_decls: FxHashSet<DeclId>,
    search_names: Vec<String>,
    candidate_files: Vec<FileId>,
    /// Target data-class parameters when `copy` is one of the search names.
    copy_params: Option<FxHashSet<String>>,
}

fn reference_search(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    target_decl: DeclId,
) -> ReferenceSearch {
    let decl = idx.decl(target_decl);
    let target_name = &decl.name;

    // Collect equivalent declarations across override chains (interface method <-> overrides)
    let equivalent_decls = collect_override_family_cached(ctx, idx, target_decl);

    // Gather candidate files via O(1) inverted index (+ any import aliases and Java
    // accessor/synthetic names for Kotlin properties: `getValue`, `setValue`, `isActive`, ...).
    let mut search_names: Vec<String> = vec![target_name.clone()];
    // Java reaches a Kotlin `object` (and a companion) through its JVM `INSTANCE` field:
    // `Singleton.INSTANCE.hello()`. The occurrence is semantically a reference to the object
    // declaration even though its name differs (#225). Strict resolution below discards
    // unrelated `INSTANCE` fields, so this cannot leak across types.
    if matches!(decl.kind, DeclKind::Object | DeclKind::CompanionObject) {
        search_names.push("INSTANCE".to_string());
    }
    if matches!(decl.kind, DeclKind::Property | DeclKind::Field) {
        for n in [
            to_java_getter(target_name),
            to_java_is_getter(target_name),
            to_java_setter(target_name),
        ] {
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
        // Java bean name of a Kotlin property (`isActive` is also reachable as `active`).
        for n in java_accessor_property_names(target_name) {
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
        // Boolean `isFoo` properties expose the setter `setFoo`, not `setIsFoo`.
        if target_name.starts_with("is") && target_name.len() > 2 {
            let n = to_java_setter(&target_name[2..]);
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
        for n in property_jvm_names(idx, target_decl) {
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
    } else if decl.kind.is_callable() {
        // Inverse direction (#166): a Java accessor (`getBadge`/`isActive`/`setBadge`) is used in
        // Kotlin as a synthetic property (`helper.badge`). Strict resolution below still verifies
        // each candidate against the exact declaration, so unrelated same-named accessors on
        // other types never leak in.
        for n in java_accessor_property_names(target_name) {
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
        // #292: Java calls a `@JvmName`-pinned function under the annotation's name.
        for n in property_jvm_names(idx, target_decl) {
            if !search_names.contains(&n) {
                search_names.push(n);
            }
        }
    }
    // `super(...)` / `this(...)` constructor delegation keywords are references to the
    // delegated type: `super` resolves to a supertype and `this` to the enclosing type. They
    // are emitted as `Call` occurrences named `super`/`this`, so a type or constructor search
    // must consider those names. Strict verification in `classify_reference_occurrence`
    // discards delegation sites whose resolved family is unrelated, and rename never rewrites
    // the keyword itself (its occurrence name never equals the target name).
    if decl.kind.is_type() || decl.kind == DeclKind::Constructor {
        for n in ["super", "this"] {
            if !search_names.iter().any(|s| s == n) {
                search_names.push(n.to_string());
            }
        }
    }
    // A synthesized `data class` `.copy(...)` occurrence Strict-resolves to the data class itself
    // (so `copy(field = ...)` named arguments unify with the class's properties). The class's
    // reference set must therefore include those call sites, otherwise Strict definition
    // round-trips (`I1`) and find-references from a `copy` call disagree. Strict verification in
    // `classify_reference_occurrence` keeps `copy` calls on unrelated types out, and rename never
    // rewrites the `copy` name itself (its occurrence name differs from the target's).
    // Only a real `data class` synthesizes `copy`; a `data object` does not.
    let copy_params: Option<FxHashSet<String>> = if decl.kind == DeclKind::Class
        && decl.modifiers.is_data
        && !search_names.iter().any(|s| s == "copy")
    {
        search_names.push("copy".to_string());
        Some(decl.params.iter().map(|p| p.name.clone()).collect())
    } else {
        None
    };
    let mut candidate_set: FxHashSet<FileId> = FxHashSet::default();
    for name in &search_names {
        if let Some(files) = idx.ident_to_files.get(name.as_str()) {
            for &fid in files {
                candidate_set.insert(fid);
            }
        }
        // Labeled `this@Label` occurrences are indexed under the full `this@Label` name (#165).
        if let Some(files) = idx.ident_to_files.get(format!("this@{name}").as_str()) {
            for &fid in files {
                candidate_set.insert(fid);
            }
        }
    }
    if let Some(alias_files) = idx.alias_to_files.get(target_name) {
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
    // Public/protected symbols can only be named by the declaring modules and the modules that
    // transitively depend on them (test source-set edges included). Prune the inverted-index
    // candidates to that cone (#489). `None` means the graph was never finalized: do not prune.
    let cone = module_reference_cone(idx, &family_modules);
    let fallback_packages = family_packages(idx, &equivalent_decls);
    let candidate_files: Vec<FileId> = candidate_set
        .into_iter()
        .filter(|&fid| match effective_vis {
            Visibility::Private => family_files.contains(&fid),
            Visibility::Internal => family_modules.contains(&idx.file(fid).module_id),
            Visibility::Public | Visibility::Protected => match cone.as_ref() {
                None => true,
                Some(cone) => reference_file_may_name(idx, fid, cone, &fallback_packages),
            },
        })
        .collect();

    ReferenceSearch {
        equivalent_decls,
        search_names,
        candidate_files,
        copy_params,
    }
}

/// The modules that may legally name a declaration declared in `family_modules`: the family's
/// own modules plus every module that transitively depends on them (test source-set edges
/// included). Returns `None` when `finalize_graphs` has not run, so callers keep every candidate
/// instead of silently losing references.
fn module_reference_cone(
    idx: &WorkspaceIndex,
    family_modules: &FxHashSet<knav_project::ModuleId>,
) -> Option<FxHashSet<knav_project::ModuleId>> {
    if idx.project.all_reverse_dependents.len() < idx.project.modules.len() {
        return None;
    }
    let mut cone = family_modules.clone();
    for &m in family_modules {
        if let Some(rev) = idx.project.all_reverse_dependents.get(m.0 as usize) {
            cone.extend(rev.iter().copied());
        }
    }
    Some(cone)
}

/// Packages of a declaration family, used by the `StaticZeroGradle` recall fallback.
fn family_packages(idx: &WorkspaceIndex, family: &FxHashSet<DeclId>) -> FxHashSet<String> {
    family
        .iter()
        .map(|&d| idx.file(d.file).summary.package.clone())
        .filter(|p| !p.is_empty())
        .collect()
}

/// Whether `fid` may contain a reference to a public/protected family symbol: it is inside the
/// module cone, or (only for `StaticZeroGradle`, whose dynamic Gradle scripts can leave the graph
/// incomplete) it mentions one of the family's packages in its `package` or `import`s. Build
/// scripts always participate: their module attribution is a fallback, not a real dependency.
fn reference_file_may_name(
    idx: &WorkspaceIndex,
    fid: FileId,
    cone: &FxHashSet<knav_project::ModuleId>,
    family_packages: &FxHashSet<String>,
) -> bool {
    let f = idx.file(fid);
    if f.source_set == knav_project::SourceSetKind::BuildScript {
        return true;
    }
    if cone.contains(&f.module_id) {
        return true;
    }
    idx.project.tier == knav_project::ModelTier::StaticZeroGradle
        && file_mentions_packages(f, family_packages)
}

/// Cheap textual package/import check over an already-parsed summary (no disk read).
fn file_mentions_packages(f: &knav_index::IndexedFile, packages: &FxHashSet<String>) -> bool {
    if !f.summary.package.is_empty() && packages.contains(&f.summary.package) {
        return true;
    }
    f.summary.imports.iter().any(|imp| {
        packages.iter().any(|p| {
            imp.path == *p
                || imp
                    .path
                    .strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    })
}

/// Classify one occurrence as a reference to the searched declaration, or `None`.
/// Kept separate from the parallel scan so rename's accessor-conflict check applies the exact
/// same name/label/declaration/visibility rules as `findReferences`.
#[allow(clippy::too_many_arguments)]
fn classify_reference_occurrence(
    idx: &WorkspaceIndex,
    fid: FileId,
    f: &knav_index::IndexedFile,
    target_name: &str,
    local_alias: Option<&str>,
    search_names: &[String],
    equivalent_decls: &FxHashSet<DeclId>,
    include_declaration: bool,
    write_ctx: Option<&AccessorWriteCtx<'_>>,
    copy_params: Option<&FxHashSet<String>>,
    copy_args: Option<&FxHashMap<u32, Vec<Symbol>>>,
    #[cfg(test)] copy_scans: &std::sync::atomic::AtomicUsize,
    #[cfg(test)] strict_scans: &std::sync::atomic::AtomicUsize,
    occ: &IdentOccurrence,
) -> Option<ReferenceLocation> {
    if !occurrence_name_matches(&occ.name, target_name, local_alias, search_names) {
        return None;
    }
    // The synthesized `copy` of the target data class takes exactly its primary-constructor
    // parameters, so a copy call passing a named argument the class does not have can never be
    // a reference to it. A call with no named arguments cannot be ruled out and is kept.
    if occ.name.as_str() == "copy"
        && let Some(params) = copy_params
        && let Some(arg_names) = copy_args.and_then(|m| m.get(&occ.span.start_byte))
        && arg_names.iter().any(|n| !params.contains(n.as_str()))
    {
        return None;
    }
    #[cfg(test)]
    if occ.name.as_str() == "copy" {
        copy_scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    // A lambda / loop label with the same name shadows the declaration label:
    // `this@Label` then refers to the lambda, not to our declaration. Only a declaring
    // label whose own construct contains this occurrence can shadow it: a same-named label
    // in a sibling function or an earlier unrelated lambda is out of scope (#226).
    if let Some(label) = occ.name.strip_prefix("this@")
        && f.summary.labels.iter().any(|l| {
            l.is_declaration && l.name == label && l.scope_span.contains_byte(occ.span.start_byte)
        })
    {
        return None;
    }
    let is_decl = occ.kind == OccKind::DeclName
        && equivalent_decls
            .iter()
            .any(|&eq| eq.file == fid && idx.decl(eq).name_span == occ.span);
    if is_decl {
        return include_declaration.then(|| ReferenceLocation {
            file_id: Some(fid),
            path: f.path.clone(),
            span: occ.span,
            is_declaration: true,
        });
    }
    #[cfg(test)]
    strict_scans.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if let Some(ResolvedTarget::WorkspaceDecl(resolved_id)) =
        resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
    {
        if let Some(write) = write_ctx
            && let Some(attribution) =
                write.attribute(idx, fid, occ, resolved_id, equivalent_decls)
        {
            return match attribution {
                WriteAttribution::Include => Some(ReferenceLocation {
                    file_id: Some(fid),
                    path: f.path.clone(),
                    span: occ.span,
                    is_declaration: false,
                }),
                WriteAttribution::Exclude => None,
            };
        }
        if equivalent_decls.contains(&resolved_id) {
            return Some(ReferenceLocation {
                file_id: Some(fid),
                path: f.path.clone(),
                span: occ.span,
                is_declaration: false,
            });
        }
    }
    // #337: a static import can name the member through a JVM owner that differs from the
    // declaration's FQN (`@JvmStatic` companion member, inherited Java static). Both the import
    // segment and the unqualified uses it introduces belong to the declaration.
    if equivalent_decls.iter().any(|&eq| {
        import_segment_names_member(idx, occ, eq) || static_import_brings_member(idx, fid, occ, eq)
    }) {
        return Some(ReferenceLocation {
            file_id: Some(fid),
            path: f.path.clone(),
            span: occ.span,
            is_declaration: false,
        });
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    None,
    /// Pure assignment target (`b.v = 3`): only the setter is used.
    Write,
    /// `b.v += 3`, `b.v++`, `++b.v`: the getter and the setter are both used.
    ReadWrite,
}

enum WriteAttribution {
    Include,
    Exclude,
}

/// Read/write attribution for a Java bean accessor search (#338). The source text is loaded at
/// most once per file and only when an occurrence actually needs the read/write distinction, so
/// ordinary (non-accessor) reference searches never touch the filesystem here.
struct AccessorWriteCtx<'a> {
    target_name: &'a str,
    is_setter: bool,
    text: OnceLock<Option<String>>,
}

impl AccessorWriteCtx<'_> {
    fn write_kind(&self, idx: &WorkspaceIndex, fid: FileId, occ: &IdentOccurrence) -> WriteKind {
        let text = self
            .text
            .get_or_init(|| idx.file_text(fid).map(|t| t.into_owned()));
        match text.as_deref() {
            Some(text) => occurrence_write_kind(text, occ),
            None => WriteKind::None,
        }
    }

    /// Decide whether a synthetic-property occurrence belongs to the searched accessor.
    /// `None` means "no opinion": the ordinary reference rules apply.
    fn attribute(
        &self,
        idx: &WorkspaceIndex,
        fid: FileId,
        occ: &IdentOccurrence,
        resolved_id: DeclId,
        equivalent_decls: &FxHashSet<DeclId>,
    ) -> Option<WriteAttribution> {
        if occ.name.as_str() == self.target_name
            || !matches!(
                occ.kind,
                OccKind::MemberAccess | OccKind::SimpleRef | OccKind::Call | OccKind::MemberCall
            )
        {
            return None;
        }
        let resolved_name = idx.decl(resolved_id).name.as_str();
        if self.is_setter {
            // `b.v = 3` / `b.v += 1` resolve to the getter, but the setter owns the write.
            if is_java_getter_name(resolved_name)
                && is_getter_counterpart_of_setter(resolved_name, self.target_name)
                && self.write_kind(idx, fid, occ) != WriteKind::None
            {
                return Some(WriteAttribution::Include);
            }
        } else if equivalent_decls.contains(&resolved_id)
            && is_java_getter_name(resolved_name)
            && self.write_kind(idx, fid, occ) == WriteKind::Write
        {
            // A pure write never reads the getter. Compound assignments still do.
            return Some(WriteAttribution::Exclude);
        }
        None
    }
}

/// Classify how an occurrence is written through from a bounded window of source text around
/// it. Only assignment-target occurrences of a member/property can be writes; named arguments
/// (`f(v = 3)`) and declarations are excluded by kind.
fn occurrence_write_kind(text: &str, occ: &IdentOccurrence) -> WriteKind {
    if !matches!(
        occ.kind,
        OccKind::MemberAccess | OccKind::SimpleRef | OccKind::Call | OccKind::MemberCall
    ) {
        return WriteKind::None;
    }
    let start = occ.span.start_byte as usize;
    let end = occ.span.end_byte as usize;
    if start > end || end > text.len() || !text.is_char_boundary(start) || !text.is_char_boundary(end)
    {
        return WriteKind::None;
    }
    // Prefix/postfix increment look back at most two bytes.
    if start >= 2
        && text.is_char_boundary(start - 2)
        && matches!(&text[start - 2..start], "++" | "--")
    {
        return WriteKind::ReadWrite;
    }
    let rest = text[end..].trim_start();
    let bytes = rest.as_bytes();
    if bytes.starts_with(b"==") || bytes.starts_with(b"=>") {
        return WriteKind::None;
    }
    if bytes.starts_with(b"=") {
        return WriteKind::Write;
    }
    const COMPOUND: [&str; 9] = ["+=", "-=", "*=", "/=", "%=", "&=", "|=", "^=", "++"];
    if COMPOUND.iter().any(|op| bytes.starts_with(op.as_bytes())) || bytes.starts_with(b"--") {
        return WriteKind::ReadWrite;
    }
    WriteKind::None
}

fn is_java_getter_name(name: &str) -> bool {
    (name.starts_with("get") && name.len() > 3) || (name.starts_with("is") && name.len() > 2)
}

/// Does `getter` read the same Java bean property that `setter` writes? (`getV`/`setV`,
/// `isActive`/`setActive`).
fn is_getter_counterpart_of_setter(getter: &str, setter: &str) -> bool {
    java_accessor_property_names(getter)
        .iter()
        .any(|prop| to_java_setter(prop) == setter)
}

/// `Some(is_setter)` when `name` is exactly a Java bean accessor spelling (`getV`, `isActive`,
/// `setV`), `None` otherwise. This gates the read/write attribution so ordinary searches never
/// pay for it.
fn accessor_kind(name: &str) -> Option<bool> {
    for prop in java_accessor_property_names(name) {
        if to_java_setter(&prop) == name {
            return Some(true);
        }
        if to_java_getter(&prop) == name || to_java_is_getter(&prop) == name {
            return Some(false);
        }
    }
    None
}

/// Is `member` declared on `owner`, on a supertype of `owner`, or on a companion object of
/// `owner`/its supertypes? `owner` is the JVM class named by an import, which need not be the
/// declaration's own FQN (`@JvmStatic` companion member, inherited static method).
fn member_reachable_from_type(idx: &WorkspaceIndex, owner: DeclId, member: DeclId) -> bool {
    let Some(parent_idx) = idx.decl(member).parent_idx else {
        return false;
    };
    let parent = DeclId {
        file: member.file,
        idx: parent_idx,
    };
    let pd = idx.decl(parent);
    // Members live directly under a type (or its companion); a local declaration nested in a
    // function must never be attributed to the enclosing class.
    if !pd.kind.is_type() {
        return false;
    }
    if is_subtype_of(idx, owner, parent) {
        return true;
    }
    if pd.kind == DeclKind::CompanionObject
        && let Some(pp) = pd.parent_idx
    {
        let owner_type = DeclId {
            file: parent.file,
            idx: pp,
        };
        if idx.decl(owner_type).kind.is_type() && is_subtype_of(idx, owner, owner_type) {
            return true;
        }
    }
    false
}

fn workspace_type_decls(idx: &WorkspaceIndex, fqn: &str) -> Vec<DeclId> {
    idx.fqn_to_decls
        .get(fqn)
        .map(|decls| {
            decls
                .iter()
                .copied()
                .filter(|&d| idx.decl(d).kind.is_type())
                .collect()
        })
        .unwrap_or_default()
}

/// `import static com.ex.Foo.bar` / `import com.ex.Foo.bar`: the import segment `bar` belongs to
/// `member` when the owner type can reach it (companion `@JvmStatic`, inherited static).
fn import_segment_names_member(
    idx: &WorkspaceIndex,
    occ: &IdentOccurrence,
    member: DeclId,
) -> bool {
    if occ.kind != OccKind::ImportRef || occ.name != idx.decl(member).name {
        return false;
    }
    let segments = occ.qualifier_chain.as_slice();
    if segments.is_empty() {
        return false;
    }
    let owner_fqn = segments
        .iter()
        .map(|s| s.as_str())
        .collect::<Vec<_>>()
        .join(".");
    workspace_type_decls(idx, &owner_fqn)
        .iter()
        .any(|&owner| member_reachable_from_type(idx, owner, member))
}

/// An unqualified occurrence whose name is bound by a static import of `member` through a JVM
/// owner that differs from the declaration's FQN. Strict resolution alone misses these because
/// `resolve_fqn_target` only looks up the owner as a binary type.
pub(crate) fn static_import_brings_member(
    idx: &WorkspaceIndex,
    fid: FileId,
    occ: &IdentOccurrence,
    member: DeclId,
) -> bool {
    if !occ.qualifier_chain.is_empty()
        || !matches!(
            occ.kind,
            OccKind::Call | OccKind::SimpleRef | OccKind::MemberAccess | OccKind::CallableRef
        )
    {
        return false;
    }
    let f = idx.file(fid);
    let member_name = idx.decl(member).name.as_str();
    for imp in &f.summary.imports {
        if imp.is_wildcard {
            // `import static p.UtilKt.*` / `import p.UtilKt.*` names the owner, not the member:
            // the facade token itself is never a reference to every member it re-exports.
            if occ.kind == OccKind::ImportRef || occ.name != member_name {
                continue;
            }
            let owner_fqn = imp.path.as_str();
            if workspace_type_decls(idx, owner_fqn)
                .iter()
                .any(|&owner| member_reachable_from_type(idx, owner, member))
            {
                return true;
            }
            // Kotlin top-level members are re-exported through their JVM file facade, which is
            // indexed as a source file rather than a type declaration. Stay strictly scoped to
            // the wildcard-imported owner: never fall back to a global name lookup.
            let md = idx.decl(member);
            if md.parent_idx.is_none()
                && idx
                    .facade_to_files
                    .get(owner_fqn)
                    .is_some_and(|files| files.contains(&member.file))
            {
                return true;
            }
            continue;
        }
        let local = imp
            .alias
            .as_deref()
            .or_else(|| imp.path.rsplit('.').next());
        if local != Some(occ.name.as_str()) {
            continue;
        }
        let Some((owner_fqn, _)) = imp.path.rsplit_once('.') else {
            continue;
        };
        if workspace_type_decls(idx, owner_fqn)
            .iter()
            .any(|&owner| member_reachable_from_type(idx, owner, member))
        {
            return true;
        }
        // A Kotlin top-level member is imported through its JVM file facade
        // (`import static p.ContextKt.navigateTo`), which the workspace indexes as the
        // source file rather than a type declaration.
        let md = idx.decl(member);
        if md.parent_idx.is_none()
            && idx
                .facade_to_files
                .get(owner_fqn)
                .is_some_and(|files| files.contains(&member.file))
        {
            return true;
        }
    }
    false
}

/// The import alias under which `fqn` is visible in this file, if any.
fn local_alias_for(idx: &WorkspaceIndex, fid: FileId, fqn: &str) -> Option<String> {
    idx.file(fid)
        .summary
        .imports
        .iter()
        .find(|imp| imp.path == fqn && imp.alias.is_some())
        .and_then(|imp| imp.alias.clone())
}

/// Import aliases under which the binary member `member_name` is visible in this file
/// (`import kotlin.io.println as say` -> `say`). Strict identity verification below keeps
/// unrelated same-named aliases out (#260).
fn local_member_aliases_for(
    idx: &WorkspaceIndex,
    fid: FileId,
    member_name: &str,
) -> Vec<String> {
    idx.file(fid)
        .summary
        .imports
        .iter()
        .filter(|imp| {
            imp.alias.is_some() && imp.path.rsplit('.').next() == Some(member_name)
        })
        .filter_map(|imp| imp.alias.clone())
        .collect()
}

/// Named-argument names of each `copy(...)` call, keyed by the call occurrence's start byte.
/// A named argument belongs to the innermost call occurrence that precedes it; when that call
/// is a `copy`, the argument is recorded for it. Calls without named arguments are absent and
/// are always kept: this filter must never drop a real reference.
fn copy_named_args_by_call(f: &knav_index::IndexedFile) -> FxHashMap<u32, Vec<Symbol>> {
    let mut calls: Vec<(u32, &Symbol)> = f
        .summary
        .occurrences
        .iter()
        .filter(|o| matches!(o.kind, OccKind::Call | OccKind::MemberCall))
        .map(|o| (o.span.start_byte, &o.name))
        .collect();
    calls.sort_unstable_by_key(|c| c.0);
    let mut map: FxHashMap<u32, Vec<Symbol>> = FxHashMap::default();
    for occ in &f.summary.occurrences {
        if occ.kind != OccKind::NamedArg {
            continue;
        }
        let pos = calls.partition_point(|c| c.0 < occ.span.start_byte);
        if pos == 0 {
            continue;
        }
        // Attribute the named argument to its innermost ENCLOSING call. The named-argument
        // occurrence carries the callee hint of that call, so match the nearest preceding call
        // with the same callee instead of blindly taking the nearest preceding call (#449).
        let call = match occ.callee_hint.as_ref().map(|s| s.as_str()) {
            Some(hint) => calls[..pos].iter().rev().find(|c| c.1.as_str() == hint),
            None => Some(&calls[pos - 1]),
        };
        if let Some((start, name)) = call
            && name.as_str() == "copy"
        {
            map.entry(*start).or_default().push(occ.name.clone());
        }
    }
    map
}

pub fn find_references_for_decl(
    idx: &WorkspaceIndex,
    target_decl: DeclId,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let _resolve_session = ResolveSessionGuard::enter();
    let mut ctx = RenameCtx::default();
    find_references_for_decl_cached(&mut ctx, idx, target_decl, include_declaration)
}

/// Test-only variant returning how many `copy` occurrences reached Strict resolution.
#[cfg(test)]
pub(crate) fn find_references_for_decl_counting(
    idx: &WorkspaceIndex,
    target_decl: DeclId,
    include_declaration: bool,
) -> (Vec<ReferenceLocation>, usize) {
    let _resolve_session = ResolveSessionGuard::enter();
    let mut ctx = RenameCtx::default();
    let refs = find_references_for_decl_cached(&mut ctx, idx, target_decl, include_declaration);
    (
        refs,
        ctx.copy_scans
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Test-only variant returning how many occurrences reached Strict resolution.
#[cfg(test)]
pub(crate) fn find_references_for_decl_counting_strict(
    idx: &WorkspaceIndex,
    target_decl: DeclId,
    include_declaration: bool,
) -> (Vec<ReferenceLocation>, usize) {
    let _resolve_session = ResolveSessionGuard::enter();
    let mut ctx = RenameCtx::default();
    let refs = find_references_for_decl_cached(&mut ctx, idx, target_decl, include_declaration);
    (
        refs,
        ctx.strict_scans
            .load(std::sync::atomic::Ordering::Relaxed),
    )
}

fn find_references_for_decl_cached(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    target_decl: DeclId,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let target_name = idx.decl(target_decl).name.clone();
    let target_fqn = idx.decl(target_decl).fqn.clone();
    let scope = reference_search(ctx, idx, target_decl);
    // #338: read/write attribution is only meaningful for Java bean accessor searches. For any
    // other target `accessor` is `None` and the scan below is exactly the old hot path.
    let accessor = accessor_kind(&target_name);

    let mut out: Vec<ReferenceLocation> = scope
        .candidate_files
        .par_iter()
        .flat_map(|&fid| {
            // Memoize implicit receiver scopes for every occurrence scanned in this file.
            let _resolve_session = ResolveSessionGuard::enter();
            // The file's classpath owns every lookup in this scan (including nested rayon
            // tasks): accessors must not switch it to another module's scope (#533).
            let _scope = idx.binary_scope_guard(fid);
            let f = idx.file(fid);
            let local_alias = local_alias_for(idx, fid, &target_fqn);
            let write_ctx = accessor.map(|is_setter| AccessorWriteCtx {
                target_name: &target_name,
                is_setter,
                text: OnceLock::new(),
            });
            // A `copy` named-argument map is only useful in files that actually call `copy`.
            // Building it scans and sorts every call occurrence in the file, which is pure
            // overhead for the many candidate files that only contain the class name.
            let copy_args = scope
                .copy_params
                .as_ref()
                .filter(|_| {
                    f.summary
                        .occurrences
                        .iter()
                        .any(|o| o.name.as_str() == "copy")
                })
                .map(|_| copy_named_args_by_call(f));
            #[cfg(test)]
            let copy_scans = &ctx.copy_scans;
            #[cfg(test)]
            let strict_scans = &ctx.strict_scans;
            let scan = |occ: &IdentOccurrence| -> Option<ReferenceLocation> {
                classify_reference_occurrence(
                    idx,
                    fid,
                    f,
                    &target_name,
                    local_alias.as_deref(),
                    &scope.search_names,
                    &scope.equivalent_decls,
                    include_declaration,
                    write_ctx.as_ref(),
                    scope.copy_params.as_ref(),
                    copy_args.as_ref(),
                    #[cfg(test)]
                    copy_scans,
                    #[cfg(test)]
                    strict_scans,
                    occ,
                )
            };
            // Large generated files concentrate hundreds of same-named occurrences in a single
            // file; split those across rayon tasks instead of leaving them all on one thread.
            if f.summary.occurrences.len() >= 128 {
                f.summary
                    .occurrences
                    .par_chunks(64)
                    .flat_map(|chunk| {
                        // A stolen nested task runs on a worker that may still carry another
                        // file's scope; re-install this file's scope for the chunk (#533).
                        let _scope = idx.binary_scope_guard(fid);
                        chunk.iter().filter_map(scan).collect::<Vec<_>>()
                    })
                    .collect()
            } else {
                f.summary
                    .occurrences
                    .iter()
                    .filter_map(scan)
                    .collect::<Vec<_>>()
            }
        })
        .collect();

    // The declaration itself is known directly, not discovered by scanning occurrences:
    // synthesized declarations (e.g. the virtual version-catalog accessor tree) have no
    // `DeclName` occurrence, so always include the target declaration when requested.
    if include_declaration {
        let d = idx.decl(target_decl);
        if !out.iter().any(|r| {
            r.is_declaration && r.file_id == Some(target_decl.file) && r.span == d.name_span
        }) {
            out.push(ReferenceLocation {
                file_id: Some(target_decl.file),
                path: idx.file(target_decl.file).path.clone(),
                span: d.name_span,
                is_declaration: true,
            });
        }
    }

    // Implicit lambda labels (`return@myForEach`) are not occurrences: bind them to the
    // callable that owns the implicit label, unless an explicit label of the same name is in
    // scope (then the jump belongs to that label, not to the function). #276
    if idx.decl(target_decl).kind.is_callable() {
        let mut files: FxHashSet<FileId> = out.iter().filter_map(|r| r.file_id).collect();
        files.insert(target_decl.file);
        for fid in files {
            let f = idx.file(fid);
            for label in &f.summary.labels {
                if label.is_declaration || label.name != target_name {
                    continue;
                }
                if f.summary.labels.iter().any(|d| {
                    d.is_declaration
                        && d.name == target_name
                        && d.scope_span.contains_byte(label.span.start_byte)
                }) {
                    continue;
                }
                // The label belongs to one specific callable: the nearest enclosing
                // trailing-lambda call (or the enclosing function of that name). Only
                // attribute it when that callable is in the target's family (#374).
                if !implicit_label_owner(idx, fid, label)
                    .is_some_and(|owner| scope.equivalent_decls.contains(&owner))
                {
                    continue;
                }
                out.push(ReferenceLocation {
                    file_id: Some(fid),
                    path: f.path.clone(),
                    span: label.span,
                    is_declaration: false,
                });
            }
        }
    }

    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.file_id == b.file_id && a.span == b.span);
    out
}

/// The callable that owns an implicit lambda label (`return@foo`): the innermost enclosing
/// lambda's callee, resolved in Strict mode, or the nearest enclosing declaration named like
/// the label (#374).
fn implicit_label_owner(
    idx: &WorkspaceIndex,
    fid: FileId,
    label: &knav_syntax::LabelSummary,
) -> Option<DeclId> {
    let f = idx.file(fid);
    let at = label.span.start_byte;
    if let Some((_, chain)) = f
        .summary
        .locals
        .iter()
        .filter_map(|lb| match &lb.init_hint {
            Some(InitExprHint::LambdaParam { callee_chain, .. })
                if lb.scope_span.contains_byte(at)
                    && callee_chain
                        .last()
                        .is_some_and(|n| n.as_str() == label.name) =>
            {
                Some((lb.scope_span.len(), callee_chain))
            }
            _ => None,
        })
        .min_by_key(|(len, _)| *len)
    {
        if let Some((name, quals)) = chain.split_last() {
            let enclosing_decl = f
                .summary
                .decls
                .iter()
                .enumerate()
                .filter(|(_, d)| d.full_span.contains_byte(at))
                .min_by_key(|(_, d)| d.full_span.len())
                .map(|(i, _)| i as u32);
            let synth = IdentOccurrence {
                name: (name.clone()).into(),
                span: label.span,
                kind: if quals.is_empty() {
                    OccKind::Call
                } else {
                    OccKind::MemberCall
                },
                qualifier_chain: (quals.to_vec()).into(),
                enclosing_decl,
                arg_count: None,
                callee_hint: None,
                qualifier_segment: false,
            };
            if let Some(ResolvedTarget::WorkspaceDecl(did)) =
                resolve_occurrence_with_mode(idx, fid, &synth, ResolveMode::Strict)
            {
                return Some(did);
            }
        }
    }
    f.summary
        .decls
        .iter()
        .enumerate()
        .filter(|(_, d)| d.name == label.name && d.full_span.contains_byte(at))
        .min_by_key(|(_, d)| d.full_span.len())
        .map(|(i, _)| DeclId {
            file: fid,
            idx: i as u32,
        })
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
        let mut out = collect_all_subtypes(idx, target_decl);
        // A typealias delegates to its target: implementations of the alias are the target's
        // subtypes, and (for `knav verify`/LSP) the overrides of the target's members.
        if d.kind == DeclKind::TypeAlias {
            for target in typealias_targets(idx, target_decl, ResolveMode::Strict) {
                for sub in collect_all_subtypes(idx, target) {
                    if !out.contains(&sub) {
                        out.push(sub);
                    }
                }
                for &m in idx.members_of(target) {
                    out.extend(find_implementations_for_decl(idx, m));
                }
            }
        }
        out.sort();
        out.dedup();
        return out;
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
                // A Java accessor and the Kotlin property it implements are the same JVM member
                // even though their source names/kinds differ (`title` vs `getTitle()`).
                let accessor = jvm_accessor_for_property(idx, m, md, target_decl, d)
                    .or_else(|| jvm_accessor_for_property(idx, target_decl, d, m, md));
                if (accessor.is_some() || (md.name == d.name && md.kind == d.kind))
                    && md.visibility != Visibility::Private
                    && receiver_types_override_compatible(
                        idx,
                        m.file,
                        md.parent_idx,
                        md.receiver_type.as_deref(),
                        target_decl.file,
                        d.parent_idx,
                        d.receiver_type.as_deref(),
                    )
                    && (accessor == Some(JvmAccessor::Setter)
                        || params_signature_compatible(
                            idx,
                            m.file,
                            md.parent_idx,
                            &md.params,
                            target_decl.file,
                            d.parent_idx,
                            &d.params,
                        ))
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

fn is_valid_decl_id(idx: &WorkspaceIndex, did: DeclId) -> bool {
    idx.get_file(did.file).map_or(false, |f| {
        !f.is_deleted && (did.idx as usize) < f.summary.decls.len()
    })
}

/// KMP equivalence class for a type: same-FQN `expect`/`actual` peers plus the RHS of
/// `actual typealias X = Y` (in both directions, so `Y`'s members unify with `X`'s).
fn kmp_equivalent_types(idx: &WorkspaceIndex, type_decl: DeclId) -> FxHashSet<DeclId> {
    let mut out: FxHashSet<DeclId> = FxHashSet::default();
    let mut queue = vec![type_decl];
    let resolve_alias_rhs = |cur: DeclId| -> Option<DeclId> {
        let d = idx.decl(cur);
        let rhs = d.return_type.as_ref()?;
        match resolve_type_target_with_mode(
            idx,
            cur.file,
            &TypeExpr::parse(rhs).base,
            d.parent_idx,
            ResolveMode::Strict,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(target)) => Some(target),
            _ => None,
        }
    };
    while let Some(cur) = queue.pop() {
        if !is_valid_decl_id(idx, cur) || !out.insert(cur) {
            continue;
        }
        let d = idx.decl(cur);
        if !d.kind.is_type() {
            continue;
        }
        // Same-FQN expect/actual type peers.
        if let Some(peers) = idx.fqn_to_decls.get(&d.fqn) {
            for &peer in peers {
                if peer == cur {
                    continue;
                }
                let pd = idx.decl(peer);
                if pd.kind.is_type()
                    && (d.modifiers.is_expect
                        || d.modifiers.is_actual
                        || pd.modifiers.is_expect
                        || pd.modifiers.is_actual)
                {
                    queue.push(peer);
                }
            }
        }
        // Forward: `actual typealias X = Y` -> Y.
        if d.kind == DeclKind::TypeAlias && d.modifiers.is_actual {
            if let Some(target) = resolve_alias_rhs(cur) {
                queue.push(target);
            }
        }
        // Reverse: find `actual typealias A = cur` declarations. `subtypes_by_super` posts a
        // typealias under its RHS simple name, so this finds the alias from the actual side
        // (`RealClock` -> `actual typealias Clock = RealClock`) as well as the forward walk
        // finds the RHS from the alias (#449).
        if let Some(cands) = idx.subtypes_by_super.get(&d.name) {
            for &cand in cands {
                let cd = idx.decl(cand);
                if cd.kind == DeclKind::TypeAlias
                    && cd.modifiers.is_actual
                    && resolve_alias_rhs(cand) == Some(cur)
                {
                    queue.push(cand);
                }
            }
        }
    }
    out
}

/// Targets that a `typealias` stands for (following alias chains).
fn typealias_targets(idx: &WorkspaceIndex, type_decl: DeclId, mode: ResolveMode) -> Vec<DeclId> {
    let mut out = Vec::new();
    let mut seen: FxHashSet<DeclId> = FxHashSet::default();
    let mut queue = vec![type_decl];
    while let Some(cur) = queue.pop() {
        if !is_valid_decl_id(idx, cur) {
            continue;
        }
        let d = idx.decl(cur);
        if d.kind != DeclKind::TypeAlias {
            continue;
        }
        let Some(ref rhs) = d.return_type else {
            continue;
        };
        let expanded =
            expand_typealias(idx, cur.file, &TypeExpr::parse(rhs), d.parent_idx, mode, 0);
        if let Some(ResolvedTarget::WorkspaceDecl(target)) =
            resolve_type_target_with_mode(idx, cur.file, &expanded.base, d.parent_idx, mode)
        {
            if seen.insert(target) {
                out.push(target);
                queue.push(target);
            }
        }
    }
    out
}

fn type_hierarchy_supertypes_with_mode(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    mode: ResolveMode,
) -> Vec<DeclId> {
    if !is_valid_decl_id(idx, type_decl) {
        return Vec::new();
    }
    let d = idx.decl(type_decl);
    let mut out = Vec::new();
    // Enum entries with overriding member bodies (`FAST { override fun run() {} }`) implicitly extend their EnumClass!
    if d.kind == DeclKind::EnumEntry {
        if let Some(pidx) = d.parent_idx {
            let parent = DeclId {
                file: type_decl.file,
                idx: pidx,
            };
            if is_valid_decl_id(idx, parent) && idx.decl(parent).kind == DeclKind::EnumClass {
                out.push(parent);
            }
        }
    }
    for sup in &d.supertypes {
        if let Some(ResolvedTarget::WorkspaceDecl(mut sid)) =
            resolve_type_target_with_mode(idx, type_decl.file, sup, d.parent_idx, mode)
        {
            // Expand `typealias BaseAlias = RealBase` transparently!
            if idx.decl(sid).kind == DeclKind::TypeAlias {
                let expanded = expand_typealias(
                    idx,
                    type_decl.file,
                    &TypeExpr::parse(sup),
                    d.parent_idx,
                    mode,
                    0,
                );
                if let Some(ResolvedTarget::WorkspaceDecl(real_sid)) = resolve_type_target_with_mode(
                    idx,
                    sid.file,
                    &expanded.base,
                    idx.decl(sid).parent_idx,
                    mode,
                ) {
                    sid = real_sid;
                }
            }
            if !out.contains(&sid) {
                out.push(sid);
            }
        }
    }
    // A typealias has no `supertypes`: its RHS is the real supertype.
    for target in typealias_targets(idx, type_decl, mode) {
        if !out.contains(&target) {
            out.push(target);
        }
    }
    // KMP peers are the same type across source sets (`expect class Foo` / `actual class Foo`,
    // `actual typealias Foo = RealFoo`).
    for peer in kmp_equivalent_types(idx, type_decl) {
        if peer != type_decl && !out.contains(&peer) && is_valid_decl_id(idx, peer) {
            out.push(peer);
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
    if !is_valid_decl_id(idx, type_decl) {
        return Vec::new();
    }
    let d = idx.decl(type_decl);
    let mut subs: Vec<DeclId> = Vec::new();
    let mut visited_aliases = FxHashSet::default();
    // A typealias root is equivalent to its expanded target, and KMP peers are the same type.
    let mut root_types: FxHashSet<DeclId> = FxHashSet::default();
    root_types.insert(type_decl);
    for target in typealias_targets(idx, type_decl, mode) {
        root_types.insert(target);
    }
    for peer in kmp_equivalent_types(idx, type_decl) {
        root_types.insert(peer);
    }
    let mut name_queue: Vec<String> = root_types
        .iter()
        .map(|&did| idx.decl(did).name.clone())
        .collect();

    while let Some(super_name) = name_queue.pop() {
        for &cand in idx.direct_subtypes_of(&super_name) {
            if !is_valid_decl_id(idx, cand) || root_types.contains(&cand) {
                continue;
            }
            let cd = idx.decl(cand);
            if cd.kind == DeclKind::TypeAlias {
                // Follow typealias chains (`typealias BaseAlias = RealBase; class Impl : BaseAlias`)
                if visited_aliases.insert(cand) {
                    if let Some(ref rhs) = cd.return_type {
                        let expanded = expand_typealias(
                            idx,
                            cand.file,
                            &TypeExpr::parse(rhs),
                            cd.parent_idx,
                            mode,
                            0,
                        );
                        if matches!(
                            resolve_type_target_with_mode(idx, cand.file, &expanded.base, cd.parent_idx, mode),
                            Some(ResolvedTarget::WorkspaceDecl(tid)) if root_types.contains(&tid)
                        ) {
                            name_queue.push(cd.name.clone());
                        }
                    }
                }
                continue;
            }
            if type_hierarchy_supertypes_with_mode(idx, cand, mode)
                .iter()
                .any(|s| root_types.contains(s))
                && !subs.contains(&cand)
            {
                subs.push(cand);
            }
        }
    }
    // KMP peers (`expect class Foo` / `actual class Foo`, `actual typealias Foo = RealFoo`)
    // are implementations of each other.
    for peer in kmp_equivalent_types(idx, type_decl) {
        if peer != type_decl && is_valid_decl_id(idx, peer) && !subs.contains(&peer) {
            subs.push(peer);
        }
    }
    // Include enum entries that declare overriding member bodies as subtypes of their EnumClass
    if d.kind == DeclKind::EnumClass {
        for &m in idx.members_of(type_decl) {
            if is_valid_decl_id(idx, m)
                && idx.decl(m).kind == DeclKind::EnumEntry
                && !idx.members_of(m).is_empty()
                && !subs.contains(&m)
            {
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
fn receiver_types_override_compatible(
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
            let ea = expand_typealias(
                idx,
                file_a,
                &TypeExpr::parse(ra),
                enc_a,
                ResolveMode::Strict,
                0,
            );
            let eb = expand_typealias(
                idx,
                file_b,
                &TypeExpr::parse(rb),
                enc_b,
                ResolveMode::Strict,
                0,
            );
            if let (
                Some(ResolvedTarget::WorkspaceDecl(da)),
                Some(ResolvedTarget::WorkspaceDecl(db)),
            ) = (
                resolve_type_target_with_mode(idx, file_a, &ea.base, enc_a, ResolveMode::Strict),
                resolve_type_target_with_mode(idx, file_b, &eb.base, enc_b, ResolveMode::Strict),
            ) {
                return da == db;
            }
            // Distinct companion objects (`BaseComp.Companion` vs `SubComp.Companion`) both have
            // `simple_base() == "Companion"` but do NOT inherit from each other — compare their owners!
            fn comp_owner(base: &str) -> Option<&str> {
                base.strip_suffix(".Companion")
                    .or_else(|| base.strip_suffix("$Companion"))
                    .map(|o| o.rsplit('.').next().unwrap_or(o))
            }
            match (comp_owner(&ea.base), comp_owner(&eb.base)) {
                (Some(oa), Some(ob)) => return oa == ob,
                (Some(_), None) | (None, Some(_)) => return false,
                (None, None) => {}
            }
            let sa = normalize_param_simple_type(ea.simple_base());
            let sb = normalize_param_simple_type(eb.simple_base());
            let is_tp = |s: &str| s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase());
            sa == sb || is_tp(sa) || is_tp(sb)
        }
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
        if pa.is_vararg != pb.is_vararg {
            return false;
        }
        if let (Some(ta), Some(tb)) = (pa.type_ref.as_deref(), pb.type_ref.as_deref()) {
            let ea = expand_typealias(
                idx,
                file_a,
                &TypeExpr::parse(ta),
                enc_a,
                ResolveMode::Strict,
                0,
            );
            let eb = expand_typealias(
                idx,
                file_b,
                &TypeExpr::parse(tb),
                enc_b,
                ResolveMode::Strict,
                0,
            );
            // Kotlin function types erase to `FunctionN` (ignoring optional parameter labels like
            // `(value: Int) -> Unit` vs `(Int) -> Unit`)!
            if ea.base.contains("->") && eb.base.contains("->") {
                let arity_a = ea.function_arity().unwrap_or(0)
                    + usize::from(ea.function_receiver_type().is_some());
                let arity_b = eb.function_arity().unwrap_or(0)
                    + usize::from(eb.function_receiver_type().is_some());
                if arity_a != arity_b {
                    return false;
                }
                continue;
            }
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum JvmAccessor {
    Getter,
    Setter,
}

/// JVM accessor implemented by a Java method for a Kotlin property, if any: `getTitle()` is the
/// getter of `val title`, `isActive()` of `val isActive`, and `setTitle(String)` the setter of
/// `var title`. Both halves are the same JVM member, so the override family must unify them -
/// otherwise references and rename silently skip the Java override (#238). Only a non-static
/// Java method without a receiver can be an accessor, and `@JvmField`/`const val` properties have
/// no accessors. The setter additionally requires the parameter type to match the property type,
/// so a same-named method with a different signature never joins the family.
fn jvm_accessor_for_property(
    idx: &WorkspaceIndex,
    prop: DeclId,
    pd: &knav_syntax::DeclSummary,
    fun: DeclId,
    fd: &knav_syntax::DeclSummary,
) -> Option<JvmAccessor> {
    if pd.kind != DeclKind::Property || fd.kind != DeclKind::Function {
        return None;
    }
    if idx.file(prop.file).summary.language != knav_syntax::SourceLanguage::Kotlin
        || idx.file(fun.file).summary.language != knav_syntax::SourceLanguage::Java
    {
        return None;
    }
    if pd.modifiers.is_const
        || pd.modifiers.is_jvm_field
        || fd.modifiers.is_static
        || fd.receiver_type.is_some()
    {
        return None;
    }
    let pinned = property_jvm_names(idx, prop).iter().any(|n| n == &fd.name);
    if fd.params.is_empty() && (pinned || fd.name == to_java_getter(&pd.name)) {
        return Some(JvmAccessor::Getter);
    }
    if fd.params.len() == 1
        && pd.modifiers.is_mutable
        && (pinned || fd.name == to_java_setter(&pd.name))
    {
        if let (Some(pt), Some(st)) = (pd.return_type.as_deref(), fd.params[0].type_ref.as_deref())
        {
            let pe = TypeExpr::parse(pt);
            let se = TypeExpr::parse(st);
            let ps = normalize_param_simple_type(pe.simple_base()).to_string();
            let ss = normalize_param_simple_type(se.simple_base()).to_string();
            let is_tp = |s: &str| s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase());
            if ps != ss && !is_tp(&ps) && !is_tp(&ss) {
                return None;
            }
        }
        return Some(JvmAccessor::Setter);
    }
    None
}

/// Per-request memo for rename/reference queries. An override family is a bidirectional BFS
/// over the type hierarchy and is consulted many times for the same declaration during one
/// rename/reference request (#299), so compute it once and reuse it.
#[derive(Default)]
struct RenameCtx {
    families: FxHashMap<DeclId, FxHashSet<DeclId>>,
    /// Supertype source text cache shared by every family walk in this request so each file is
    /// read at most once (open-document overlays are always preferred, #139).
    text_cache: FxHashMap<FileId, Option<String>>,
    /// Test-only: how many `copy` occurrences survived the named-argument filter.
    #[cfg(test)]
    copy_scans: std::sync::atomic::AtomicUsize,
    /// Test-only: how many occurrences reached Strict resolution after the name filter.
    #[cfg(test)]
    strict_scans: std::sync::atomic::AtomicUsize,
}

#[cfg(test)]
thread_local! {
    /// Number of real override-family BFS walks performed on this thread (memo misses).
    static FAMILY_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn reset_family_walks() {
    FAMILY_WALKS.with(|c| c.set(0));
}

#[cfg(test)]
fn family_walks() -> usize {
    FAMILY_WALKS.with(|c| c.get())
}

fn collect_override_family_cached(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    target: DeclId,
) -> FxHashSet<DeclId> {
    if let Some(family) = ctx.families.get(&target) {
        return family.clone();
    }
    #[cfg(test)]
    FAMILY_WALKS.with(|c| c.set(c.get() + 1));
    let family = compute_override_family(ctx, idx, target);
    ctx.families.insert(target, family.clone());
    family
}

fn compute_override_family(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    target: DeclId,
) -> FxHashSet<DeclId> {
    let mut family = FxHashSet::default();
    family.insert(target);

    let d = idx.decl(target);

    // Constructors share their owner's FQN/name: unify them with the type so class rename and
    // references treat constructor call sites as part of the same symbol.
    if d.kind.is_type() {
        for &m in idx.members_of(target) {
            if idx.decl(m).kind == DeclKind::Constructor {
                family.insert(m);
            }
        }
    } else if d.kind == DeclKind::Constructor {
        if let Some(pidx) = d.parent_idx {
            family.insert(DeclId {
                file: target.file,
                idx: pidx,
            });
        }
    }

    // KMP `expect` / `actual` unification: link same-FQN `expect`/`actual` peers across source sets
    // (`commonMain`, `jvmMain`, `androidMain`, `iosMain`, etc.) for types, top-level functions/properties,
    // AND members of `expect`/`actual` classes!
    let owner_is_kmp = |did: DeclId| -> bool {
        let decl = idx.decl(did);
        if decl.modifiers.is_expect || decl.modifiers.is_actual {
            return true;
        }
        if let Some(pidx) = decl.parent_idx {
            let pd = idx.decl(DeclId {
                file: did.file,
                idx: pidx,
            });
            return pd.modifiers.is_expect || pd.modifiers.is_actual;
        }
        false
    };
    if let Some(same_fqn) = idx.fqn_to_decls.get(&d.fqn) {
        let target_kmp = owner_is_kmp(target);
        for &peer in same_fqn {
            if peer == target {
                continue;
            }
            let pd = idx.decl(peer);
            if !(target_kmp || owner_is_kmp(peer)) {
                continue;
            }
            if d.kind.is_type() && pd.kind.is_type() {
                family.insert(peer);
            } else if d.kind == pd.kind
                && receiver_types_override_compatible(
                    idx,
                    peer.file,
                    pd.parent_idx,
                    pd.receiver_type.as_deref(),
                    target.file,
                    d.parent_idx,
                    d.receiver_type.as_deref(),
                )
                && params_signature_compatible(
                    idx,
                    peer.file,
                    pd.parent_idx,
                    &pd.params,
                    target.file,
                    d.parent_idx,
                    &d.params,
                )
            {
                family.insert(peer);
            }
        }
    }

    // Private members can never override or be overridden — never merge with superclass/subclass members!
    if d.visibility == Visibility::Private {
        return family;
    }
    // Nested types have no override relationship with a same-named nested type of a
    // supertype/subtype: walking the outer type's member hierarchy would merge `Outer.Result`
    // with `Base.Result` and corrupt rename/references (#451).
    if d.kind.is_type() {
        return family;
    }
    let Some(parent_idx) = d.parent_idx else {
        return family;
    };
    let parent_id = DeclId {
        file: target.file,
        idx: parent_idx,
    };

    let matches_override_sig_with_subst = |m: DeclId,
                                           ref_m: DeclId,
                                           subst: Option<&[(String, String)]>,
                                           require_kt_override: bool|
     -> bool {
        let md = idx.decl(m);
        let rd = idx.decl(ref_m);
        if md.visibility == Visibility::Private {
            return false;
        }
        // A Java accessor and the Kotlin property it implements are the same JVM member even
        // though their source names/kinds differ (`title` vs `getTitle()`).
        let accessor = jvm_accessor_for_property(idx, m, md, ref_m, rd)
            .or_else(|| jvm_accessor_for_property(idx, ref_m, rd, m, md));
        if accessor.is_none() && (md.name != rd.name || md.kind != rd.kind) {
            return false;
        }
        if require_kt_override
            && idx.file(m.file).summary.language == knav_syntax::SourceLanguage::Kotlin
            && matches!(md.kind, DeclKind::Function | DeclKind::Property)
            && !md.modifiers.is_override
        {
            return false;
        }
        if !receiver_types_override_compatible(
            idx,
            m.file,
            md.parent_idx,
            md.receiver_type.as_deref(),
            ref_m.file,
            rd.parent_idx,
            rd.receiver_type.as_deref(),
        ) {
            return false;
        }
        // A setter's single parameter is the property type, already checked against the
        // property's declared type by `jvm_accessor_for_property`; the property itself has no
        // parameters, so the regular signature comparison cannot apply.
        if accessor == Some(JvmAccessor::Setter) {
            return true;
        }
        if let Some(map) = subst.filter(|s| !s.is_empty()) {
            let substituted_ref_params: Vec<knav_syntax::ParamSummary> = rd
                .params
                .iter()
                .map(|p| {
                    let mut cloned = p.clone();
                    if let Some(ref tr) = cloned.type_ref {
                        cloned.type_ref = Some(TypeExpr::parse(tr).substitute(map).format());
                    }
                    cloned
                })
                .collect();
            params_signature_compatible(
                idx,
                m.file,
                md.parent_idx,
                &md.params,
                ref_m.file,
                rd.parent_idx,
                &substituted_ref_params,
            )
        } else {
            params_signature_compatible(
                idx,
                m.file,
                md.parent_idx,
                &md.params,
                ref_m.file,
                rd.parent_idx,
                &rd.params,
            )
        }
    };

    // Track which member in `family` represents each visited type so supertype/subtype generic
    // substitution always compares against the actual member on `origin`!
    let mut member_on_type: FxHashMap<DeclId, DeclId> = FxHashMap::default();
    member_on_type.insert(parent_id, target);

    // Bidirectional fixed-point BFS over supertypes & subtypes (seeded with `parent_id` AND any
    // KMP `expect`/`actual` peers of `parent_id`) so diamond / multi-interface hierarchies,
    // sibling subclasses, and KMP expect/actual classes are completely unified without merging
    // sibling overloads on `parent_id` itself!
    let mut type_queue: Vec<DeclId> = vec![parent_id];
    let mut expanded_types: FxHashSet<DeclId> = FxHashSet::default();
    expanded_types.insert(parent_id);

    for pp in kmp_equivalent_types(idx, parent_id) {
        if pp != parent_id && expanded_types.insert(pp) {
            type_queue.push(pp);
        }
    }

    while let Some(origin) = type_queue.pop() {
        let origin_member = member_on_type.get(&origin).copied().unwrap_or(target);
        let origin_md = idx.decl(origin_member);
        let origin_kmp_peers = kmp_equivalent_types(idx, origin);
        let origin_is_kt_non_override = idx.file(origin.file).summary.language
            == knav_syntax::SourceLanguage::Kotlin
            && matches!(origin_md.kind, DeclKind::Function | DeclKind::Property)
            && !origin_md.modifiers.is_override;

        // Walk up transitive supertypes of `origin` (skip when `origin_member` is a Kotlin member
        // without `override`, which can never override a supertype member!).
        if !origin_is_kt_non_override {
            let mut up_q: Vec<(DeclId, Vec<(String, String)>)> =
                direct_supertypes_with_subst(idx, origin, &mut ctx.text_cache);
            let mut up_seen = FxHashSet::default();
            up_seen.insert(origin);
            while let Some((sup, subst)) = up_q.pop() {
                if !up_seen.insert(sup) {
                    continue;
                }
                let mut matched_here = false;
                for &m in idx.members_of(sup) {
                    // Compare `origin_member` against `sup`'s member `m` with `sup`'s type params substituted!
                    if matches_override_sig_with_subst(origin_member, m, Some(&subst), false) {
                        family.insert(m);
                        member_on_type.entry(sup).or_insert(m);
                        matched_here = true;
                    }
                }
                if matched_here && expanded_types.insert(sup) {
                    type_queue.push(sup);
                }
                for (next_sup, next_subst) in direct_supertypes_with_subst(idx, sup, &mut ctx.text_cache) {
                    let composed = compose_type_subst(&next_subst, &subst);
                    up_q.push((next_sup, composed));
                }
            }
        }

        // Walk down transitive subtypes of `origin`
        for sub in collect_all_subtypes_with_mode(idx, origin, ResolveMode::Strict) {
            if sub == parent_id {
                continue;
            }
            let subst = compute_supertype_subst(idx, sub, origin, &mut ctx.text_cache);
            let mut matched_here = false;
            for &m in idx.members_of(sub) {
                let require_kt_override = !origin_kmp_peers.contains(&sub);
                if matches_override_sig_with_subst(m, origin_member, Some(&subst), require_kt_override) {
                    family.insert(m);
                    member_on_type.entry(sub).or_insert(m);
                    matched_here = true;
                }
            }
            if matched_here && expanded_types.insert(sub) {
                type_queue.push(sub);
            }
        }
    }

    family
}

fn direct_supertypes_with_subst(
    idx: &WorkspaceIndex,
    sub_id: DeclId,
    text_cache: &mut FxHashMap<FileId, Option<String>>,
) -> Vec<(DeclId, Vec<(String, String)>)> {
    let sub_d = idx.decl(sub_id);
    let mut out = Vec::new();
    for sup_str in crate::code_actions::supertype_exprs_with_args(idx, sub_id, text_cache) {
        let sup_ty = TypeExpr::parse(&sup_str);
        if let Some(ResolvedTarget::WorkspaceDecl(mut sup_did)) = resolve_type_target_with_mode(
            idx,
            sub_id.file,
            &sup_ty.base,
            sub_d.parent_idx,
            ResolveMode::Strict,
        ) {
            let mut eff_ty = sup_ty;
            if idx.decl(sup_did).kind == DeclKind::TypeAlias {
                let exp = crate::resolve::expand_typealias(
                    idx,
                    sub_id.file,
                    &eff_ty,
                    sub_d.parent_idx,
                    ResolveMode::Strict,
                    0,
                );
                if let Some(ResolvedTarget::WorkspaceDecl(td)) = resolve_type_target_with_mode(
                    idx,
                    sub_id.file,
                    &exp.base,
                    sub_d.parent_idx,
                    ResolveMode::Strict,
                ) {
                    sup_did = td;
                    eff_ty = exp;
                }
            }
            let sup_d = idx.decl(sup_did);
            let mut map = Vec::new();
            for (tp, arg) in sup_d.type_params.iter().zip(eff_ty.args.iter()) {
                let tp_name = tp.split(':').next().unwrap_or(tp).trim();
                if !tp_name.is_empty() {
                    map.push((tp_name.to_string(), arg.clone()));
                }
            }
            out.push((sup_did, map));
        }
    }
    out
}

fn compose_type_subst(
    upper: &[(String, String)],
    lower: &[(String, String)],
) -> Vec<(String, String)> {
    if lower.is_empty() {
        return upper.to_vec();
    }
    upper
        .iter()
        .map(|(k, v)| (k.clone(), TypeExpr::parse(v).substitute(lower).format()))
        .collect()
}

fn compute_supertype_subst(
    idx: &WorkspaceIndex,
    sub_id: DeclId,
    target_super: DeclId,
    text_cache: &mut FxHashMap<FileId, Option<String>>,
) -> Vec<(String, String)> {
    let mut q: Vec<(DeclId, Vec<(String, String)>)> =
        direct_supertypes_with_subst(idx, sub_id, text_cache);
    let mut seen = FxHashSet::default();
    seen.insert(sub_id);
    while let Some((curr, subst)) = q.pop() {
        if curr == target_super {
            return subst;
        }
        if !seen.insert(curr) {
            continue;
        }
        for (next_sup, next_subst) in direct_supertypes_with_subst(idx, curr, text_cache) {
            q.push((next_sup, compose_type_subst(&next_subst, &subst)));
        }
    }
    Vec::new()
}

/// Returns the binary supertype FQN if `owner_did` (or any of its workspace supertypes) inherits a
/// binary class/interface declaring a non-static member matching `d.name` and `d.kind`.
fn overrides_binary_supertype_member(
    idx: &WorkspaceIndex,
    owner_did: DeclId,
    d: &knav_syntax::DeclSummary,
) -> Option<String> {
    let want_method = d.kind == DeclKind::Function;
    let mut ws_q = vec![owner_did];
    let mut ws_seen = FxHashSet::default();
    let mut bin_q: Vec<String> = Vec::new();
    let mut bin_seen = FxHashSet::default();

    while let Some(curr) = ws_q.pop() {
        if !ws_seen.insert(curr) {
            continue;
        }
        let cd = idx.decl(curr);
        for sup_str in &cd.supertypes {
            let sup_ty = TypeExpr::parse(sup_str);
            match resolve_type_target_with_mode(
                idx,
                curr.file,
                &sup_ty.base,
                cd.parent_idx,
                ResolveMode::Strict,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(sdid)) => ws_q.push(sdid),
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_q.push(fqn),
                _ => {}
            }
        }
    }

    while let Some(fqn) = bin_q.pop() {
        if !bin_seen.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        if cls.members.iter().any(|m| {
            !m.is_static()
                && m.receiver_type.is_none()
                && m.is_method() == want_method
                && &*m.name == d.name
        }) {
            return Some(cls.fqn.clone());
        }
        if let Some(ref sup) = cls.super_fqn {
            bin_q.push(sup.clone());
        }
        for iface in &cls.interfaces {
            bin_q.push(iface.clone());
        }
    }
    None
}

/// Call hierarchy: find all functions/classes that call `target_decl` across all modules.
pub fn call_hierarchy_incoming(
    idx: &WorkspaceIndex,
    target_decl: DeclId,
) -> Vec<CallHierarchyEdge> {
    let refs = find_references_for_decl(idx, target_decl, false);
    let mut grouped: FxHashMap<DeclId, Vec<TextSpan>> = FxHashMap::default();

    for r in refs {
        let Some(fid) = r.file_id else { continue };
        let f = idx.file(fid);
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
                    file: fid,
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
pub fn call_hierarchy_outgoing(
    idx: &WorkspaceIndex,
    source_decl: DeclId,
) -> Vec<CallHierarchyEdge> {
    let f = idx.file(source_decl.file);
    let mut grouped: FxHashMap<DeclId, Vec<TextSpan>> = FxHashMap::default();

    for occ in &f.summary.occurrences {
        if occ.enclosing_decl != Some(source_decl.idx) {
            continue;
        }
        if !matches!(
            occ.kind,
            OccKind::Call | OccKind::MemberCall | OccKind::CallableRef
        ) {
            continue;
        }
        if let Some(ResolvedTarget::WorkspaceDecl(callee)) =
            resolve_occurrence_with_mode(idx, source_decl.file, occ, ResolveMode::Strict)
        {
            if occ.kind == OccKind::CallableRef {
                let cd = idx.decl(callee);
                if !cd.kind.is_callable() && !cd.kind.is_type() {
                    continue;
                }
            }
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

/// Java call sites of Kotlin declarations sometimes use a JVM-synthetic name that a Kotlin-level
/// rename cannot update (`data class` properties are also `componentN()`, Kotlin `object`s are
/// `INSTANCE` from Java, `@get:JvmName` accessors). If such a site resolves to this declaration,
/// renaming only the Kotlin name would silently break Java callers, so rename must be refused.
fn java_synthetic_call_site_left_behind(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    did: DeclId,
) -> Option<String> {
    let d = idx.decl(did);
    let family = collect_override_family_cached(ctx, idx, did);
    let mut names: Vec<String> = Vec::new();
    let jvm_names = property_jvm_names(idx, did);
    match d.kind {
        DeclKind::Object | DeclKind::CompanionObject => names.push("INSTANCE".to_string()),
        DeclKind::Property | DeclKind::Field => {
            for n in 1..=9 {
                names.push(format!("component{n}"));
            }
            names.extend(jvm_names.iter().cloned());
        }
        // #292: a function-level `@JvmName` pins the name Java calls; a Kotlin-level rename
        // never rewrites the annotation, so any Java site under that name blocks rename.
        DeclKind::Function if !jvm_names.is_empty() => {
            names.extend(jvm_names.iter().cloned());
        }
        _ => return None,
    }
    let renameable = |name: &str| -> bool {
        matches!(d.kind, DeclKind::Property | DeclKind::Field)
            && (name == to_java_getter(&d.name)
                || name == to_java_is_getter(&d.name)
                || name == to_java_setter(&d.name))
    };
    for name in names {
        // An explicit `@JvmName` pins the JVM accessor name even when it happens to equal the
        // default one: renaming the property would leave the annotation (and its callers) stale.
        if renameable(&name) && !jvm_names.contains(&name) {
            continue;
        }
        let Some(files) = idx.ident_to_files.get(name.as_str()) else {
            continue;
        };
        for &fid in files {
            let f = idx.file(fid);
            if f.summary.language != knav_syntax::SourceLanguage::Java {
                continue;
            }
            for occ in &f.summary.occurrences {
                if occ.name != name {
                    continue;
                }
                if matches!(
                    resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                    Some(ResolvedTarget::WorkspaceDecl(rd)) if family.contains(&rd)
                ) {
                    return Some(name);
                }
            }
        }
    }
    None
}

/// Shared admissibility check used by BOTH `textDocument/prepareRename` and `plan_rename`
/// so prepareRename and rename never disagree.
pub fn can_rename_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Result<(ResolvedTarget, TextSpan, String), String> {
    let mut ctx = RenameCtx::default();
    can_rename_at_cached(&mut ctx, idx, file_id, line, col)
}

fn can_rename_at_cached(
    ctx: &mut RenameCtx,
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
    let target = match function_type_param_label_target_at(idx, file_id, line, col) {
        Some(target) => target,
        None => resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict)
            .ok_or_else(|| "No renameable symbol at cursor".to_string())?,
    };
    // A constructor shares its owner's name; renaming at a constructor call must rename the type.
    let target = match target {
        ResolvedTarget::WorkspaceDecl(did) if idx.decl(did).kind == DeclKind::Constructor => {
            match idx.decl(did).parent_idx {
                Some(pidx) => ResolvedTarget::WorkspaceDecl(DeclId {
                    file: did.file,
                    idx: pidx,
                }),
                None => ResolvedTarget::WorkspaceDecl(did),
            }
        }
        // #261: a named argument whose label lives in a typealias resolves to the call-site
        // owner with a fallback span. Normalize to the alias label so prepareRename and rename
        // agree, and refuse when several aliases can claim it.
        ResolvedTarget::NamedParam {
            decl,
            param_name,
            span,
        } if !idx
            .file(decl.file)
            .summary
            .locals
            .iter()
            .any(|l| l.decl_span == span)
            && !is_function_type_param_label_span(idx, decl, &param_name, span) =>
        {
            let owners = typealias_label_owners_for_named_arg(idx, file_id, occ);
            match owners.as_slice() {
                [(alias, label_span)] => ResolvedTarget::NamedParam {
                    decl: *alias,
                    param_name,
                    span: *label_span,
                },
                [] => ResolvedTarget::NamedParam {
                    decl,
                    param_name,
                    span,
                },
                _ => {
                    return Err(format!(
                        "Cannot rename `{param_name}`: several typealiases can claim this label"
                    ));
                }
            }
        }
        other => other,
    };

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
            if idx.file(did.file).path.extension().and_then(|e| e.to_str()) == Some("toml") {
                return Err("Cannot rename version-catalog accessors".to_string());
            }
            let d = idx.decl(*did);
            if occ.kind == OccKind::MemberCall
                && occ.name == "copy"
                && d.modifiers.is_data
                && d.kind.is_type()
            {
                return Err("Cannot rename synthesized data class method `copy`".to_string());
            }
            // #62: `serializer()` / `Companion` on an `@Serializable` class are compiler-plugin
            // members with no source declaration: renaming them would rename the class instead.
            if matches!(occ.name.as_str(), "serializer" | "Companion")
                && d.kind.is_type()
                && crate::resolve::decl_has_serializable_annotation(idx, *did)
                && !idx.members_of(*did).iter().any(|&m| idx.decl(m).name == occ.name)
            {
                return Err(format!(
                    "Cannot rename synthesized kotlinx.serialization member `{}`",
                    occ.name
                ));
            }
            // Guard primary-constructor `val`/`var` properties when their owning class shares an FQN
            // with an overlapping-arity factory function that also defines a same-named parameter!
            if d.kind == DeclKind::Property {
                if let Some(pidx) = d.parent_idx {
                    let owner_did = DeclId {
                        file: did.file,
                        idx: pidx,
                    };
                    if idx
                        .decl(owner_did)
                        .params
                        .iter()
                        .any(|p| p.span == d.name_span)
                    {
                        check_param_overload_collision(ctx, idx, owner_did, &d.name, None)?;
                    }
                }
            }
            // Guard same-FQN type + factory function pairs (`class Person(val full: String)` + `fun Person(first, last)`):
            // renaming one without the other breaks shared imports or collides on overlapping constructor/factory arity.
            if d.kind.is_type() || d.kind == DeclKind::Function {
                if let Some(same_fqn) = idx.fqn_to_decls.get(&d.fqn) {
                    let opposing: Vec<DeclId> = same_fqn
                        .iter()
                        .copied()
                        .filter(|&other| {
                            other != *did
                                && ((d.kind.is_type()
                                    && idx.decl(other).kind == DeclKind::Function)
                                    || (d.kind == DeclKind::Function
                                        && idx.decl(other).kind.is_type()))
                        })
                        .collect();
                    if !opposing.is_empty() {
                        if occ.kind == OccKind::ImportRef {
                            return Err(format!(
                                "Cannot rename `{}` from a shared import line while a same-named factory/type exists",
                                d.name
                            ));
                        }
                        for &opp in &opposing {
                            if arity_ranges_overlap(
                                arity_range(&d.params),
                                arity_range(&idx.decl(opp).params),
                            ) {
                                return Err(format!(
                                    "Cannot safely rename `{}` because a same-named factory/type with overlapping arity exists",
                                    d.name
                                ));
                            }
                        }
                        let refs = find_references_for_decl_cached(ctx, idx, *did, false);
                        let decl_pkg = &idx.file(did.file).summary.package;
                        for r in &refs {
                            let Some(rfid) = r.file_id else { continue };
                            let rf = idx.file(rfid);
                            if let Some(rocc) =
                                rf.summary.occurrences.iter().find(|o| o.span == r.span)
                            {
                                if rocc.kind != OccKind::ImportRef
                                    && &rf.summary.package != decl_pkg
                                    && rf
                                        .summary
                                        .imports
                                        .iter()
                                        .any(|imp| !imp.is_wildcard && imp.path == d.fqn)
                                {
                                    return Err(format!(
                                        "Cannot safely rename `{}` while another declaration shares `import {}`",
                                        d.name, d.fqn
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            if matches!(d.kind, DeclKind::Function | DeclKind::Property) && d.modifiers.is_override
            {
                if let Some(pidx) = d.parent_idx {
                    let owner_did = DeclId {
                        file: did.file,
                        idx: pidx,
                    };
                    if let Some(bin_fqn) = overrides_binary_supertype_member(idx, owner_did, d) {
                        return Err(format!(
                            "Cannot rename `{}` because it overrides external library member `{bin_fqn}.{}`",
                            d.name, d.name
                        ));
                    }
                }
            }
            // Operator/convention functions are also referenced by syntax that carries no
            // identifier occurrence (`a + b`, `a[0]`, destructuring, `for (x in y)`), so a
            // rename can never be complete. Reject instead of silently breaking call sites.
            // Check the whole override family: Kotlin overrides need not repeat `operator`.
            if d.kind == DeclKind::Function && is_operator_convention_name(&d.name) {
                let operator_family = collect_override_family_cached(ctx, idx, *did);
                if operator_family
                    .iter()
                    .any(|m| idx.decl(*m).modifiers.is_operator)
                {
                    return Err(format!(
                        "Cannot safely rename operator/convention function `{}` because convention call sites are not tracked",
                        d.name
                    ));
                }
            }
            if d.kind == DeclKind::Function && has_same_arity_sibling_overload(ctx, idx, *did) {
                return Err(format!(
                    "Cannot safely rename `{}` because another overload with overlapping arity exists",
                    d.name
                ));
            }
            let potential_overloads = if d.kind == DeclKind::Function {
                collect_potential_overloads(ctx, idx, *did)
            } else {
                Vec::new()
            };
            let family_for_overload = if d.kind == DeclKind::Function {
                collect_override_family_cached(ctx, idx, *did)
            } else {
                FxHashSet::default()
            };
            let has_non_family_same_fqn = idx.fqn_to_decls.get(&d.fqn).map_or(false, |v| {
                v.iter().any(|sib| !family_for_overload.contains(sib))
            });
            let has_any_overload = d.kind == DeclKind::Function
                && (has_non_family_same_fqn || !potential_overloads.is_empty());
            if has_any_overload {
                if occ.kind == OccKind::ImportRef {
                    return Err(
                        "Cannot rename an overloaded symbol from a shared import line".to_string(),
                    );
                }
                if occ.kind == OccKind::CallableRef {
                    return Err(format!(
                        "Cannot safely rename overloaded function `{}` from an ambiguous callable reference",
                        d.name
                    ));
                }
                // Check for ambiguous `::fn` / `Cls::fn` callable references resolving to ANY
                // overload in the overload set (not just `*did`, since `::bar` has `arg_count = None`
                // and resolves to the 1st overload even when renaming the 2nd overload!).
                let mut overload_set = family_for_overload;
                if let Some(same_fqn) = idx.fqn_to_decls.get(&d.fqn) {
                    overload_set.extend(same_fqn.iter().copied());
                }
                for (m, sib) in &potential_overloads {
                    overload_set.insert(*m);
                    overload_set.insert(*sib);
                }
                if let Some(cfiles) = idx.ident_to_files.get(d.name.as_str()) {
                    for &cfid in cfiles {
                        let cf = idx.file(cfid);
                        for co in &cf.summary.occurrences {
                            if co.name == d.name && co.kind == OccKind::CallableRef {
                                if let Some(ResolvedTarget::WorkspaceDecl(rd)) =
                                    resolve_occurrence_with_mode(idx, cfid, co, ResolveMode::Strict)
                                {
                                    if overload_set.contains(&rd) {
                                        return Err(format!(
                                            "Cannot safely rename overloaded function `{}` while ambiguous callable references exist",
                                            d.name
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                // Check if any caller relies on a shared explicit `import pkg.fn` (aliased or unaliased)
                // or `import pkg.Obj.fn`!
                let refs = find_references_for_decl_cached(ctx, idx, *did, false);
                let decl_pkg = &idx.file(did.file).summary.package;
                for r in &refs {
                    let Some(rfid) = r.file_id else { continue };
                    let rf = idx.file(rfid);
                    if let Some(rocc) = rf.summary.occurrences.iter().find(|o| o.span == r.span) {
                        let relies_on_explicit_import = rocc.kind != OccKind::ImportRef
                            && (rocc.qualifier_chain.is_empty() || d.receiver_type.is_some())
                            && (d.parent_idx.is_some() || &rf.summary.package != decl_pkg)
                            && rf
                                .summary
                                .imports
                                .iter()
                                .any(|imp| !imp.is_wildcard && imp.path == d.fqn);
                        if relies_on_explicit_import {
                            return Err(format!(
                                "Cannot safely rename one overload of imported function `{}` without breaking shared imports",
                                d.name
                            ));
                        }
                    }
                }
            }
            if let Some(left) = java_synthetic_call_site_left_behind(ctx, idx, *did) {
                return Err(format!(
                    "Cannot safely rename `{}`: Java call site uses @JvmName-pinned name `{left}` which rename cannot update",
                    d.name
                ));
            }
            // A `@JvmName` pins a JVM accessor that rename never rewrites, and its literal may be
            // unreadable under unsaved edits: always refuse.
            if matches!(d.kind, DeclKind::Property | DeclKind::Field)
                && crate::resolve::property_has_jvm_name_annotation(idx, *did)
            {
                return Err(format!(
                    "Cannot safely rename `{}`: a @JvmName annotation pins a JVM accessor name",
                    d.name
                ));
            }
            d.name.clone()
        }
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span,
        } => {
            if idx.file(*file).is_external {
                return Err("Cannot rename symbol inside external library file".to_string());
            }
            let lb = &idx.file(*file).summary.locals[*binding_idx];
            if lb.is_implicit {
                return Err("Cannot rename implicit lambda parameter `it`".to_string());
            }
            if lb.is_param {
                let lf = idx.file(*file);
                if let Some((didx, _)) = lf
                    .summary
                    .decls
                    .iter()
                    .enumerate()
                    .find(|(_, d)| d.params.iter().any(|p| p.span == *span))
                {
                    let owner_did = DeclId {
                        file: *file,
                        idx: didx as u32,
                    };
                    check_param_overload_collision(ctx, idx, owner_did, name, None)?;
                }
            }
            name.clone()
        }
        ResolvedTarget::AndroidNamespace { namespace } => {
            return Err(format!("Cannot rename Android R namespace `{namespace}`"));
        }
        ResolvedTarget::AndroidResource {
            namespace,
            kind,
            name,
            is_kind,
            ..
        } => {
            if *is_kind {
                return Err(format!(
                    "Cannot rename the Android resource kind `R.{}`; rename a concrete resource",
                    kind.as_r_class_name()
                ));
            }
            if *kind == ResourceKind::Id {
                return Err(
                    "Cannot rename `@+id` resources yet: view-binding generated ids are not tracked"
                        .to_string(),
                );
            }
            let entries = collect_android_rename_entries(idx, *kind, name, namespace.as_deref())?;
            if entries.is_empty() {
                return Err(format!(
                    "No XML declaration found for `{}.{name}`",
                    kind.as_r_class_name()
                ));
            }
            if !is_stage1_android_rename_kind(*kind) {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: only values-backed scalar resources are supported",
                    kind.as_r_class_name()
                ));
            }
            if let Some(path) = android_dynamic_name_usage(idx, name) {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: it is referenced dynamically by getIdentifier in {}",
                    kind.as_r_class_name(),
                    path.display()
                ));
            }
            name.clone()
        }
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            if idx.file(decl.file).is_external {
                return Err("Cannot rename external library parameter".to_string());
            }
            check_param_overload_collision(ctx, idx, *decl, param_name, None)?;
            param_name.clone()
        }
        ResolvedTarget::TypeParam { decl, name, span } => {
            if idx.file(decl.file).is_external {
                return Err("Cannot rename type parameter inside external library file".to_string());
            }
            if is_hard_keyword(name) {
                return Err(format!(
                    "Cannot rename type parameter `{name}`: it is a hard keyword"
                ));
            }
            let _ = span;
            name.clone()
        }
        ResolvedTarget::FileFacade { file } => {
            let facade = knav_index::file_facade_fqn(idx.file(*file))
                .unwrap_or_else(|| "file facade".to_string());
            return Err(format!(
                "Cannot rename Kotlin file facade class `{facade}`: rename the declarations or the file instead"
            ));
        }
    };

    // `this@Label` is a reference to the labeled declaration, not an import alias. Rename it
    // by rewriting only the label suffix, so report the declaration name (which `plan_rename`
    // matches references against) and the label's own span for `prepareRename`.
    if let Some(label) = occ.name.strip_prefix("this@") {
        if matches!(target, ResolvedTarget::WorkspaceDecl(_))
            && label == target_orig_name
            && !f.summary.labels.iter().any(|l| {
                l.is_declaration
                    && l.name == label
                    && l.scope_span.contains_byte(occ.span.start_byte)
            })
        {
            let mut label_span = occ.span;
            label_span.start_byte = label_span.end_byte - label.len() as u32;
            label_span.start_col = label_span.end_col - label.len() as u32;
            label_span.start_line = label_span.end_line;
            return Ok((target, label_span, target_orig_name));
        }
        return Err(format!(
            "Cannot rename `{target_orig_name}` from the labeled reference `{}`; rename at the declaration",
            occ.name
        ));
    }

    // Reject import-alias usages (`import pkg.Foo as Bar` when cursor is on `Bar`)
    if occ.name != target_orig_name {
        // A Kotlin synthetic-property access (`helper.badge`) names the property, not the Java
        // accessor (`getBadge`) it resolves to. Renaming only one half would break the other.
        let accessor_alias = match &target {
            ResolvedTarget::WorkspaceDecl(did) if idx.decl(*did).kind.is_callable() => {
                java_accessor_property_names(target_orig_name.as_str())
                    .into_iter()
                    .any(|p| p == occ.name)
            }
            _ => false,
        };
        if accessor_alias {
            return Err(format!(
                "Cannot rename `{target_orig_name}` from its Kotlin synthetic-property access `{}`; rename the Java accessor declaration instead",
                occ.name
            ));
        }
        return Err(format!(
            "Cannot rename `{}` through an import alias `{}`; rename at the original declaration",
            target_orig_name, occ.name
        ));
    }

    // Renaming a Java accessor (`getBadge`) would leave every Kotlin synthetic-property access
    // (`helper.badge`) pointing at the old name, and renaming it to a non-accessor would remove
    // the property entirely. Refuse instead of silently breaking Kotlin callers.
    if let ResolvedTarget::WorkspaceDecl(did) = &target
        && let Some(prop) = java_accessor_property_conflict(ctx, idx, *did)
    {
        return Err(format!(
            "Cannot rename `{target_orig_name}`: it is a Java accessor used as Kotlin synthetic property `{prop}`"
        ));
    }

    // #275: AndroidManifest.xml / navigation graphs refer to component classes by name.
    // Renaming the Kotlin/Java declaration without updating that XML silently breaks the app,
    // so refuse until XML class-name rename is supported (Android resource rename already
    // refuses unsupported kinds rather than corrupting them).
    if let ResolvedTarget::WorkspaceDecl(did) = &target
        && let Some(path) = android_xml_class_reference(idx, *did)
    {
        return Err(format!(
            "Cannot rename `{target_orig_name}`: it is referenced by Android XML ({}); update that reference first",
            path.display()
        ));
    }

    Ok((target, occ.span, occ.name.to_string()))
}

/// Find an Android XML class-name reference to `did` in an `AndroidManifest.xml` or a
/// `res/navigation/**` graph. Scanned on demand (rename is rare) so the serialized Android
/// resource cache layout stays untouched (#275).
fn android_xml_class_reference(idx: &WorkspaceIndex, did: DeclId) -> Option<PathBuf> {
    let d = idx.decl(did);
    if !d.kind.is_type() {
        return None;
    }
    let simple = d.name.as_str();
    let fqn = d.fqn.as_str();
    for module in &idx.project.modules {
        for source_set in &module.source_sets {
            for res_dir in &source_set.resource_dirs {
                if let Some(manifest) = res_dir.parent().map(|p| p.join("AndroidManifest.xml")) {
                    if manifest.is_file()
                        && xml_has_matching_class_name(
                            idx,
                            &manifest,
                            module.namespace.as_deref(),
                            simple,
                            fqn,
                        )
                    {
                        return Some(manifest);
                    }
                }
                let nav_dir = res_dir.join("navigation");
                let Ok(entries) = std::fs::read_dir(&nav_dir) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("xml") {
                        continue;
                    }
                    if xml_has_matching_class_name(
                        idx,
                        &path,
                        module.namespace.as_deref(),
                        simple,
                        fqn,
                    ) {
                        return Some(path);
                    }
                }
            }
        }
    }
    None
}

fn xml_has_matching_class_name(
    idx: &WorkspaceIndex,
    path: &Path,
    namespace: Option<&str>,
    simple: &str,
    fqn: &str,
) -> bool {
    let Some(text) = idx.path_text(path) else {
        return false;
    };
    for attr in ["android:name=\"", "tools:context=\""] {
        let mut rest = text.as_ref();
        while let Some(pos) = rest.find(attr) {
            let value_start = pos + attr.len();
            let value = &rest[value_start..];
            let Some(end) = value.find('"') else { break };
            if xml_class_name_matches(&value[..end], namespace, simple, fqn) {
                return true;
            }
            rest = &value[end + 1..];
        }
    }
    false
}

fn xml_class_name_matches(value: &str, namespace: Option<&str>, simple: &str, fqn: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if let Some(relative) = value.strip_prefix('.') {
        return match namespace {
            Some(ns) => format!("{ns}.{relative}") == fqn || relative == simple,
            None => relative == simple,
        };
    }
    // Manifest inner classes use `$`; compare in the source-level `Outer.Inner` spelling.
    let normalized = value.replace('$', ".");
    normalized == fqn || normalized == simple
}

/// The Kotlin synthetic-property name (`badge` for `getBadge`) through which a Java accessor is
/// also used, if any. Rename must refuse in that case: a JVM accessor rename cannot rename the
/// Kotlin property consistently.
fn java_accessor_property_conflict(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    did: DeclId,
) -> Option<String> {
    let d = idx.decl(did);
    if !d.kind.is_callable() {
        return None;
    }
    // `isEmpty` derives `["empty", "isEmpty"]`; its own name is an ordinary method call, never a
    // synthetic-property access, so it must not count as a conflict with itself.
    let props: Vec<String> = java_accessor_property_names(&d.name)
        .into_iter()
        .filter(|p| p != &d.name)
        .collect();
    if props.is_empty() {
        return None;
    }
    // O(1) prefilter: a synthetic-property access is an occurrence named like one of `props`,
    // so the inverted index tells us immediately when no file can contain one.
    if !props.iter().any(|p| {
        idx.ident_to_files
            .get(p.as_str())
            .is_some_and(|files| !files.is_empty())
    }) {
        return None;
    }
    // Kotlin resolves `helper.badge = x` to the property's getter (or setter), so the accessor's
    // own references alone are not enough: include sibling accessors of the same Java property.
    let mut family = vec![did];
    if let Some(pidx) = d.parent_idx {
        for &m in idx.members_of(DeclId {
            file: did.file,
            idx: pidx,
        }) {
            if m == did {
                continue;
            }
            let md = idx.decl(m);
            if md.kind.is_callable()
                && java_accessor_property_names(&md.name)
                    .iter()
                    .any(|p| props.contains(p))
            {
                family.push(m);
            }
        }
    }
    // Instead of materializing every reference of every accessor, scan only occurrences that are
    // actually named like the synthetic property, using the same candidate scoping and occurrence
    // classification as `findReferences`, and stop at the first verified hit.
    let mut seen: FxHashSet<DeclId> = FxHashSet::default();
    for member in family {
        if !seen.insert(member) {
            continue;
        }
        let md = idx.decl(member);
        let scope = reference_search(ctx, idx, member);
        for &fid in &scope.candidate_files {
            // Only files that contain an occurrence with a synthetic-property name can hold a hit.
            if !props.iter().any(|p| {
                idx.ident_to_files
                    .get(p.as_str())
                    .is_some_and(|files| files.contains(&fid))
            }) {
                continue;
            }
            let f = idx.file(fid);
            let local_alias = local_alias_for(idx, fid, &md.fqn);
            for occ in &f.summary.occurrences {
                if !props.iter().any(|p| p == &occ.name) {
                    continue;
                }
                if classify_reference_occurrence(
                    idx,
                    fid,
                    f,
                    &md.name,
                    local_alias.as_deref(),
                    &scope.search_names,
                    &scope.equivalent_decls,
                    false,
                    None,
                    None,
                    None,
                    #[cfg(test)]
                    &std::sync::atomic::AtomicUsize::new(0),
                    #[cfg(test)]
                    &std::sync::atomic::AtomicUsize::new(0),
                    occ,
                )
                .is_some()
                {
                    return Some(occ.name.to_string());
                }
            }
        }
    }
    None
}

/// Values-backed resource kinds Stage 1 can rename atomically. File-backed kinds
/// (`layout`, `drawable`, `mipmap`, `raw`, ...) need `RenameFile` edits and are refused.
fn is_stage1_android_rename_kind(kind: ResourceKind) -> bool {
    matches!(
        kind,
        ResourceKind::String
            | ResourceKind::Color
            | ResourceKind::Dimen
            | ResourceKind::Bool
            | ResourceKind::Integer
            | ResourceKind::Plurals
            | ResourceKind::Array
            | ResourceKind::Fraction
            | ResourceKind::Style
    )
}

fn is_values_resource_file(path: &std::path::Path) -> bool {
    path.parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().starts_with("values"))
        .unwrap_or(false)
}

fn normalize_android_name(name: &str) -> String {
    name.replace('.', "_")
}

/// Android maps `.` to `_` in R names: `@style/Theme.Nia` and `Theme_Nia` are one identity.
fn android_reference_name_matches(raw: &str, name: &str) -> bool {
    raw == name || normalize_android_name(raw) == normalize_android_name(name)
}

/// All values declarations for one Android resource identity, rejecting ambiguous ownership.
/// File-backed declarations are rejected explicitly: Stage 1 only emits text edits.
fn collect_android_rename_entries<'a>(
    idx: &'a WorkspaceIndex,
    kind: ResourceKind,
    name: &str,
    namespace: Option<&str>,
) -> Result<Vec<&'a ResourceEntry>, String> {
    let candidates: Vec<&ResourceEntry> = idx
        .android_res
        .entries
        .iter()
        .filter(|e| e.kind == kind && android_reference_name_matches(&e.name, name))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let exact: Vec<&ResourceEntry> = match namespace {
        Some(ns) => {
            if candidates.iter().any(|e| e.namespace.is_none()) {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: some declarations have no known Android namespace",
                    kind.as_r_class_name()
                ));
            }
            candidates
                .into_iter()
                .filter(|e| e.namespace.as_deref() == Some(ns))
                .collect()
        }
        None => {
            let namespaces: FxHashSet<Option<String>> =
                candidates.iter().map(|e| e.namespace.clone()).collect();
            if namespaces.len() > 1 {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: it is declared under multiple namespaces",
                    kind.as_r_class_name()
                ));
            }
            candidates
        }
    };
    if let Some(e) = exact.iter().find(|e| !is_values_resource_file(&e.file)) {
        return Err(format!(
            "Cannot rename file-backed Android resource `{}.{name}` ({}): only values-backed resources are supported",
            kind.as_r_class_name(),
            e.file.display()
        ));
    }
    Ok(exact)
}

/// XML references (`@string/foo`, `AndroidManifest.xml`, localized values, ...) belonging to
/// the same resource identity. Unknown namespaces are treated as ambiguous, never guessed.
fn collect_android_rename_references<'a>(
    idx: &'a WorkspaceIndex,
    kind: ResourceKind,
    name: &str,
    namespace: Option<&str>,
) -> Result<Vec<&'a ResourceReference>, String> {
    let candidates: Vec<&ResourceReference> = idx
        .android_res
        .references
        .iter()
        .filter(|r| r.kind == kind && android_reference_name_matches(&r.name, name))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    match namespace {
        Some(ns) => {
            if candidates.iter().any(|r| r.namespace.is_none()) {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: some XML references have no known Android namespace",
                    kind.as_r_class_name()
                ));
            }
            Ok(candidates
                .into_iter()
                .filter(|r| {
                    r.namespace.as_deref() == Some(ns)
                        || xml_reference_targets_namespace(idx, r, kind, name, ns)
                })
                .collect())
        }
        None => {
            let namespaces: FxHashSet<Option<String>> =
                candidates.iter().map(|r| r.namespace.clone()).collect();
            if namespaces.len() > 1 {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: XML references disagree on the owning namespace",
                    kind.as_r_class_name()
                ));
            }
            Ok(candidates)
        }
    }
}

/// Whether an XML reference ultimately targets the resource namespace `namespace`.
/// Explicit `@pkg:...` references are authoritative. Implicit ones link through the merged
/// resource table: the caller's namespace is tried first, then the rest of the workspace.
fn xml_reference_targets_namespace(
    idx: &WorkspaceIndex,
    r: &ResourceReference,
    kind: ResourceKind,
    name: &str,
    namespace: &str,
) -> bool {
    let caller_ns = idx
        .project
        .module(knav_project::ModuleId(r.module_id))
        .and_then(|m| m.namespace.as_deref());
    if r.namespace.as_deref() != caller_ns {
        // Explicit package (or a reference whose owner is unknown): trust what was written.
        return r.namespace.as_deref() == Some(namespace);
    }
    let preferred: Vec<u32> = idx
        .project
        .module_search_order(knav_project::ModuleId(r.module_id))
        .into_iter()
        .map(|m| m.0)
        .collect();
    idx.android_res
        .lookup_with_mode(
            caller_ns,
            kind,
            &normalize_android_name(name),
            &preferred,
            false,
        )
        .first()
        .and_then(|e| e.namespace.as_deref())
        == Some(namespace)
}

/// `getIdentifier("foo", ...)` cannot be updated by rename: find a file that mentions both
/// the call and the resource name and refuse rather than leaving a dynamic lookup stale.
fn android_dynamic_name_usage(idx: &WorkspaceIndex, name: &str) -> Option<PathBuf> {
    let files = idx.ident_to_files.get("getIdentifier")?;
    for &fid in files {
        let f = idx.file(fid);
        if f.is_external {
            continue;
        }
        let Some(text) = idx.file_text(fid) else {
            continue;
        };
        // Look inside each call's argument window: a file-level "mentions both" check would
        // reject a rename just because the same file has an unrelated resource name.
        let mut search = 0usize;
        while let Some(rel) = text[search..].find("getIdentifier") {
            let start = search + rel;
            let end = text[start..]
                .find(')')
                .map(|p| start + p)
                .unwrap_or_else(|| {
                    // Clamp the fallback window to a char boundary: a long CJK line with no
                    // closing `)` used to slice mid-UTF-8 and panic (#375).
                    let mut end = (start + 300).min(text.len());
                    while end > start && !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    end
                });
            if text.get(start..end).is_some_and(|w| w.contains(name)) {
                return Some(f.path.clone());
            }
            search = start + "getIdentifier".len();
        }
    }
    None
}

fn check_android_rename_collision(
    idx: &WorkspaceIndex,
    kind: ResourceKind,
    namespace: Option<&str>,
    new_name: &str,
) -> Result<(), String> {
    let entry_exists = idx.android_res.entries.iter().any(|e| {
        e.kind == kind
            && android_reference_name_matches(&e.name, new_name)
            && e.namespace.as_deref() == namespace
    });
    if entry_exists {
        return Err(format!(
            "Cannot rename Android resource to `{}.{new_name}`: it already exists",
            kind.as_r_class_name()
        ));
    }
    let reference_exists = idx.android_res.references.iter().any(|r| {
        r.kind == kind
            && android_reference_name_matches(&r.name, new_name)
            && r.namespace.as_deref() == namespace
    });
    if reference_exists {
        return Err(format!(
            "Cannot rename Android resource to `{}.{new_name}`: that name is already referenced",
            kind.as_r_class_name()
        ));
    }
    Ok(())
}

fn is_valid_android_resource_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// A style can inherit its parent implicitly through its dotted name (`Theme.Nia`), or
/// explicitly through `parent="Theme"`. Renaming the parent without rewriting every child
/// would leave dangling parents, so refuse and let the caller rename the child first.
fn android_style_parent_conflict(
    idx: &WorkspaceIndex,
    canonical_name: &str,
    namespace: Option<&str>,
) -> Option<PathBuf> {
    let child_prefix = format!("{canonical_name}_");
    let mut scanned: FxHashSet<PathBuf> = FxHashSet::default();
    for e in idx
        .android_res
        .entries
        .iter()
        .filter(|e| e.kind == ResourceKind::Style)
    {
        if let Some(ns) = namespace {
            if e.namespace.as_deref().is_some_and(|ens| ens != ns) {
                continue;
            }
        }
        let Some(text) = idx.path_text(&e.file) else {
            continue;
        };
        if let Some(span) = e.name_span {
            if let Some(raw) = text.get(span.start_byte..span.end_byte) {
                let raw = raw.trim();
                if raw.contains('.') && normalize_android_name(raw).starts_with(&child_prefix) {
                    return Some(e.file.clone());
                }
            }
        }
        if scanned.insert(e.file.clone()) && text_mentions_style_parent(&text, canonical_name) {
            return Some(e.file.clone());
        }
    }
    None
}

fn text_mentions_style_parent(text: &str, canonical_name: &str) -> bool {
    let mut search = 0usize;
    while let Some(rel) = text[search..].find("parent") {
        let i = search + rel;
        let after = &text[i + "parent".len()..];
        let after = after.trim_start();
        if let Some(rest) = after.strip_prefix('=') {
            let rest = rest.trim_start();
            if let Some(q) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
                let value = &rest[q.len_utf8()..];
                if let Some(end) = value.find(q) {
                    let value = value[..end].trim();
                    let value = value.strip_prefix("@style/").unwrap_or(value);
                    if normalize_android_name(value) == canonical_name {
                        return true;
                    }
                }
            }
        }
        search = i + "parent".len();
    }
    false
}

pub fn plan_android_resource_rename(
    idx: &WorkspaceIndex,
    kind: ResourceKind,
    name: &str,
    namespace: Option<&str>,
    new_name: &str,
) -> Result<Vec<RenameEdit>, String> {
    if !is_valid_android_resource_name(new_name) || is_hard_keyword(new_name) {
        return Err(format!(
            "`{new_name}` is not a valid Android resource name (expected lowercase letters, digits and `_`)"
        ));
    }
    if new_name == name {
        return Err(format!("Android resource is already named `{name}`"));
    }
    let canonical_name = normalize_android_name(name);
    if kind == ResourceKind::Style {
        if let Some(path) = android_style_parent_conflict(idx, &canonical_name, namespace) {
            return Err(format!(
                "Cannot rename Android style `{name}`: it is a parent of a style in {} (rename the child first or update its parent explicitly)",
                path.display()
            ));
        }
    }
    let entries = collect_android_rename_entries(idx, kind, name, namespace)?;
    if entries.is_empty() {
        return Err(format!(
            "No XML declaration found for `{}.{name}`",
            kind.as_r_class_name()
        ));
    }
    if !is_stage1_android_rename_kind(kind) {
        return Err(format!(
            "Cannot rename Android resource `{}.{name}`: only values-backed scalar resources are supported",
            kind.as_r_class_name()
        ));
    }
    check_android_rename_collision(idx, kind, namespace, new_name)?;
    if let Some(path) = android_dynamic_name_usage(idx, &canonical_name) {
        return Err(format!(
            "Cannot rename Android resource `{}.{name}`: it is referenced dynamically by getIdentifier in {}",
            kind.as_r_class_name(),
            path.display()
        ));
    }

    let mut raw_edits: Vec<RenameEdit> = Vec::new();
    for entry in entries {
        let Some(span) = resource_entry_span(idx, entry) else {
            return Err(format!(
                "Cannot rename Android resource `{}.{name}`: declaration span is unavailable in {}",
                kind.as_r_class_name(),
                entry.file.display()
            ));
        };
        raw_edits.push(RenameEdit {
            path: entry.file.clone(),
            span,
            new_text: new_name.to_string(),
            file_rename: None,
        });
    }
    for reference in collect_android_rename_references(idx, kind, name, namespace)? {
        let start = reference.end_byte.saturating_sub(reference.name.len());
        if start < reference.start_byte {
            return Err(format!(
                "Cannot rename Android resource `{}.{name}`: malformed XML reference in {}",
                kind.as_r_class_name(),
                reference.file.display()
            ));
        }
        raw_edits.push(RenameEdit {
            path: reference.file.clone(),
            span: TextSpan {
                start_byte: start as u32,
                end_byte: reference.end_byte as u32,
                start_line: reference.line,
                start_col: reference.col + (start - reference.start_byte) as u32,
                end_line: reference.line,
                end_col: reference.col + (reference.end_byte - reference.start_byte) as u32,
            },
            new_text: new_name.to_string(),
            file_rename: None,
        });
    }

    // Kotlin/Java occurrences resolving to the same (kind, name, namespace): `R.string.foo`,
    // `import pkg.R.string.foo`, `string.foo`, `findViewById(R.id.foo)` style references.
    if let Some(files) = idx.ident_to_files.get(canonical_name.as_str()) {
        for &fid in files {
            let f = idx.file(fid);
            for occ in &f.summary.occurrences {
                if occ.name != canonical_name {
                    continue;
                }
                let Some(ResolvedTarget::AndroidResource {
                    namespace: ref_ns,
                    kind: ref_kind,
                    name: ref_name,
                    is_kind,
                    ..
                }) = resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict)
                else {
                    continue;
                };
                if is_kind || ref_kind != kind || ref_name != canonical_name {
                    continue;
                }
                match (ref_ns.as_deref(), namespace) {
                    (a, b) if a == b => raw_edits.push(RenameEdit {
                        path: f.path.clone(),
                        span: occ.span,
                        new_text: new_name.to_string(),
                        file_rename: None,
                    }),
                    (None, Some(_)) => {
                        return Err(format!(
                            "Cannot rename Android resource `{}.{name}`: a Kotlin/Java usage has no known Android namespace",
                            kind.as_r_class_name()
                        ));
                    }
                    // A different (or unknown-target) namespace is a separate resource.
                    _ => {}
                }
            }
        }
    }

    raw_edits.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
            .then(a.span.end_byte.cmp(&b.span.end_byte))
    });
    let mut edits: Vec<RenameEdit> = Vec::with_capacity(raw_edits.len());
    for e in raw_edits {
        if let Some(prev) = edits.last() {
            if prev.path == e.path && prev.span == e.span && prev.new_text == e.new_text {
                continue;
            }
            if prev.path == e.path && e.span.start_byte < prev.span.end_byte {
                return Err(format!(
                    "Cannot rename Android resource `{}.{name}`: overlapping edits in {}",
                    kind.as_r_class_name(),
                    e.path.display()
                ));
            }
        }
        edits.push(e);
    }
    if edits.is_empty() {
        return Err("No references found to rename".to_string());
    }
    Ok(edits)
}

/// References to one Android resource: Kotlin/Java occurrences resolving to the same
/// `(kind, name)` plus XML usages and, on request, the XML declarations.
fn find_references_for_android_resource(
    idx: &WorkspaceIndex,
    kind: ResourceKind,
    name: &str,
    is_kind: bool,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    let candidate_files: Vec<FileId> = idx
        .ident_to_files
        .get(name)
        .map(|s| s.iter().copied().collect())
        .unwrap_or_default();

    let mut out: Vec<ReferenceLocation> = candidate_files
        .par_iter()
        .flat_map(|&fid| {
            let _scope = idx.binary_scope_guard(fid);
            let f = idx.file(fid);
            let mut local = Vec::new();
            for occ in &f.summary.occurrences {
                if occ.name != name {
                    continue;
                }
                if matches!(
                    resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict),
                    Some(ResolvedTarget::AndroidResource {
                        namespace: _,
                        kind: k,
                        name: ref n,
                        ..
                    }) if k == kind && n == name
                ) {
                    local.push(ReferenceLocation {
                        file_id: Some(fid),
                        path: f.path.clone(),
                        span: occ.span,
                        is_declaration: false,
                    });
                }
            }
            local
        })
        .collect();

    // XML usages (`@string/foo` in layouts, menus, manifests, ...) are not part of the
    // Kotlin/Java occurrence index, so merge them from the Android resource index.
    // #124 keeps R references global per `(kind, name)` rather than per caller module.
    if !is_kind {
        out.extend(
            idx.android_res
                .references_to(None, kind, name, false)
                .into_iter()
                .map(xml_reference_location),
        );
        if include_declaration {
            out.extend(
                idx.android_res
                    .entries
                    .iter()
                    .filter(|e| e.kind == kind && e.name == name)
                    .map(|e| resource_entry_location(idx, e)),
            );
        }
    }
    out.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then(a.span.start_byte.cmp(&b.span.start_byte))
    });
    out.dedup_by(|a, b| a.path == b.path && a.span == b.span);
    out
}

/// Resolve an Android XML cursor (`@string/foo`, `?attr/bar`, or a `name="..."`
/// declaration) to the workspace resource it denotes. XML files are not part of the
/// Kotlin/Java file index, so definition/references need this entry point.
pub fn resolve_android_xml_at(
    idx: &WorkspaceIndex,
    path: &std::path::Path,
    byte: usize,
) -> Option<ResolvedTarget> {
    let canon = knav_index::canonicalize_best_effort(path);
    let (kind, name, namespace, module_id) =
        if let Some(r) = idx.android_res.reference_at(&canon, byte) {
            (r.kind, r.name.clone(), r.namespace.clone(), r.module_id)
        } else {
            let e = idx.android_res.entries.iter().find(|e| {
                (e.file == canon || e.file == path)
                    && e.name_span
                        .is_some_and(|ns| ns.start_byte <= byte && byte <= ns.end_byte)
            })?;
            (e.kind, e.name.clone(), e.namespace.clone(), e.module_id)
        };
    // XML references link through the merged resource table, not the generated R classes:
    // try the caller's namespace first, then the global table. Stay strict only when the
    // reference wrote an explicit package (`@pkg:type/name`), which is authoritative. An
    // implicit reference carries its calling module's namespace, so strict lookup there
    // would hide cross-module resources (#380).
    let caller_ns = idx
        .project
        .module(knav_project::ModuleId(module_id))
        .and_then(|m| m.namespace.as_deref());
    let explicit_ns = namespace.as_deref().filter(|ns| Some(*ns) != caller_ns);
    let strict = explicit_ns.is_some_and(|ns| idx.android_res.has_namespace(ns));
    let preferred: Vec<u32> = idx
        .project
        .module_search_order(knav_project::ModuleId(module_id))
        .into_iter()
        .map(|m| m.0)
        .collect();
    let lookup_name = normalize_android_name(&name);
    let entries = idx.android_res.lookup_with_mode(
        namespace.as_deref(),
        kind,
        &lookup_name,
        &preferred,
        strict,
    );
    if entries.is_empty() {
        return None;
    }
    let resolved_ns = entries
        .first()
        .and_then(|e| e.namespace.clone())
        .or(namespace);
    // Report the canonical R name (`Theme_Nia`) so R.* and XML reference lookups agree.
    let canonical_name = entries
        .first()
        .map(|e| e.name.clone())
        .unwrap_or(lookup_name);
    Some(ResolvedTarget::AndroidResource {
        namespace: resolved_ns,
        kind,
        name: canonical_name,
        entries: entries.into_iter().cloned().collect(),
        is_kind: false,
    })
}

/// References to the Android resource under `byte` in an XML file (manifest, layout, menu,
/// values, ...), including Kotlin/Java `R.*` usages and other XML usages.
pub fn find_android_xml_references(
    idx: &WorkspaceIndex,
    path: &std::path::Path,
    byte: usize,
    include_declaration: bool,
) -> Vec<ReferenceLocation> {
    match resolve_android_xml_at(idx, path, byte) {
        Some(ResolvedTarget::AndroidResource {
            kind,
            name,
            is_kind,
            ..
        }) => find_references_for_android_resource(idx, kind, &name, is_kind, include_declaration),
        _ => Vec::new(),
    }
}

/// The Android resource identity at `byte` in an XML file: either a `@kind/name` reference
/// token or a `name="..."` declaration. Used to start rename from XML, which is not part of
/// the Kotlin/Java workspace file index.
pub fn android_resource_at_xml(
    idx: &WorkspaceIndex,
    path: &std::path::Path,
    byte: usize,
) -> Option<(ResourceKind, String, Option<String>)> {
    // Resolve through the merged resource table so rename started from a cross-module XML
    // reference names the declaring resource (its namespace), not the caller (#380).
    match resolve_android_xml_at(idx, path, byte)? {
        ResolvedTarget::AndroidResource {
            namespace,
            kind,
            name,
            is_kind: false,
            ..
        } => Some((kind, name, namespace)),
        _ => None,
    }
}

/// The LSP rename range + placeholder for an Android resource at `byte` in XML: the name
/// suffix of a reference token (`app_name` inside `@string/app_name`) or the declaration's
/// `name` attribute value.
pub fn android_xml_rename_span(
    idx: &WorkspaceIndex,
    path: &std::path::Path,
    byte: usize,
) -> Option<(TextSpan, String)> {
    let canon = knav_index::canonicalize_best_effort(path);
    let text = idx.path_text(&canon)?;
    let starts = line_starts(&text);
    // Keep `prepareRename` in lockstep with `rename`: both refuse a cursor that does not
    // resolve to a concrete resource in the merged table.
    if !matches!(
        resolve_android_xml_at(idx, path, byte),
        Some(ResolvedTarget::AndroidResource { is_kind: false, .. })
    ) {
        return None;
    }
    if let Some(r) = idx.android_res.reference_at(&canon, byte) {
        // Keep `prepareRename` in lockstep with `plan_android_resource_rename`: never offer
        // a rename that the planner categorically rejects (file-backed kinds, ids, ...).
        if !is_stage1_android_rename_kind(r.kind) {
            return None;
        }
        let start = r.end_byte.checked_sub(r.name.len())?;
        if start < r.start_byte || byte < r.start_byte || byte > r.end_byte {
            return None;
        }
        return Some((
            TextSpan {
                start_byte: start as u32,
                end_byte: r.end_byte as u32,
                start_line: r.line,
                start_col: r.col + (start - r.start_byte) as u32,
                end_line: r.line,
                end_col: r.col + (r.end_byte - r.start_byte) as u32,
            },
            r.name.clone(),
        ));
    }
    for e in idx.android_res.entries.iter() {
        if e.file != canon && e.file != path {
            continue;
        }
        if !is_stage1_android_rename_kind(e.kind) || !is_values_resource_file(&e.file) {
            continue;
        }
        let Some(ns) = e.name_span else {
            continue;
        };
        if ns.start_byte <= byte && byte <= ns.end_byte && ns.end_byte <= text.len() {
            return Some((
                span_from_bytes(&text, &starts, ns.start_byte, ns.end_byte),
                text[ns.start_byte..ns.end_byte].to_string(),
            ));
        }
    }
    None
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
        return Err(format!(
            "`{new_name}` is not a valid Kotlin/Java identifier"
        ));
    }

    let mut ctx = RenameCtx::default();
    let (target, _occ_span, target_orig_name) =
        can_rename_at_cached(&mut ctx, idx, file_id, line, col)?;

    if let ResolvedTarget::AndroidResource {
        namespace,
        kind,
        name,
        ..
    } = &target
    {
        return plan_android_resource_rename(
            idx,
            *kind,
            name,
            namespace.as_deref(),
            new_name,
        );
    }

    let refs = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            find_references_for_decl_cached(&mut ctx, idx, *did, true)
        }
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span,
        } => find_references_for_local(&mut ctx, idx, *file, *binding_idx, name, *span, true),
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
                find_references_for_local(&mut ctx, idx, decl.file, bi, param_name, *span, true)
            } else if is_function_type_param_label_span(idx, *decl, param_name, *span) {
                if idx.decl(*decl).kind == DeclKind::TypeAlias {
                    find_references_for_typealias_label(idx, *decl, param_name, *span, true)
                } else {
                    find_references_for_function_type_param(idx, decl.file, param_name, *span, true)
                }
            } else {
                Vec::new()
            }
        }
        ResolvedTarget::TypeParam { decl, name, span } => {
            find_references_for_type_param(idx, decl.file, name, *span, true)
        }
        _ => Vec::new(),
    };

    if refs.is_empty() {
        return Err("No references found to rename".to_string());
    }

    // #449: `can_rename_at` only knows the OLD parameter name. Renaming onto an
    // overlapping-arity sibling's parameter name can silently rebind named-argument call sites,
    // so re-run the overload guard with the new spelling too.
    match &target {
        ResolvedTarget::NamedParam {
            decl,
            param_name,
            span,
        } => {
            if idx
                .file(decl.file)
                .summary
                .locals
                .iter()
                .any(|l| l.decl_span == *span)
            {
                check_param_overload_collision(
                    &mut ctx,
                    idx,
                    *decl,
                    param_name,
                    Some(new_name),
                )?;
            }
        }
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            name,
            span,
        } => {
            if idx.file(*file).summary.locals[*binding_idx].is_param {
                let lf = idx.file(*file);
                if let Some((didx, _)) = lf
                    .summary
                    .decls
                    .iter()
                    .enumerate()
                    .find(|(_, d)| d.params.iter().any(|p| p.span == *span))
                {
                    check_param_overload_collision(
                        &mut ctx,
                        idx,
                        DeclId {
                            file: *file,
                            idx: didx as u32,
                        },
                        name,
                        Some(new_name),
                    )?;
                }
            }
        }
        ResolvedTarget::WorkspaceDecl(did) if idx.decl(*did).kind == DeclKind::Property => {
            let d = idx.decl(*did);
            if let Some(pidx) = d.parent_idx {
                let owner = DeclId {
                    file: did.file,
                    idx: pidx,
                };
                if idx.decl(owner).params.iter().any(|p| p.span == d.name_span) {
                    check_param_overload_collision(
                        &mut ctx,
                        idx,
                        owner,
                        &d.name,
                        Some(new_name),
                    )?;
                }
            }
        }
        _ => {}
    }

    // Renaming must never capture an existing symbol at the declaration or at any reference site
    // (e.g. `val a` -> `b` when `b` already exists in the same scope, or a property renamed to a
    // local that shadows it at a use site). Prefer rejecting over producing silently rebinding code.
    check_new_name_capture(&mut ctx, idx, &target, &target_orig_name, new_name, &refs)?;
    let implicit_label_owner = matches!(&target,
        ResolvedTarget::WorkspaceDecl(did) if idx.decl(*did).kind.is_callable());
    check_label_capture(idx, &target_orig_name, new_name, &refs, implicit_label_owner)?;

    // Renaming a type parameter must not capture an existing type in scope at the cursor OR at
    // any reference site (e.g. `T` -> `State` while `State` is imported, or an inner `<State>`).
    if let ResolvedTarget::TypeParam { name, .. } = &target {
        if new_name != name {
            let cursor_enclosing = idx
                .file(file_id)
                .summary
                .occurrence_at(line, col)
                .and_then(|(_, o)| o.enclosing_decl);
            let mut scopes: Vec<Option<u32>> = vec![cursor_enclosing];
            for r in &refs {
                let Some(rfid) = r.file_id else { continue };
                if let Some(o) = idx
                    .file(rfid)
                    .summary
                    .occurrences
                    .iter()
                    .find(|o| o.span == r.span)
                {
                    scopes.push(o.enclosing_decl);
                }
            }
            for enc in scopes {
                if let Some(t) =
                    resolve_type_target_with_mode(idx, file_id, new_name, enc, ResolveMode::Strict)
                {
                    if !matches!(&t, ResolvedTarget::TypeParam { name: n, .. } if n == name) {
                        return Err(format!(
                            "Cannot rename type parameter `{name}` to `{new_name}`: the name is already in scope"
                        ));
                    }
                }
            }
        }
    }

    // Check if renaming a declaration that shares its FQN with other NON-family declarations
    // (e.g. sibling overloads or factory functions — NOT KMP `expect`/`actual` peers in `family`!)
    let has_sibling_overload = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(*did);
            let family = collect_override_family_cached(&mut ctx, idx, *did);
            idx.fqn_to_decls
                .get(&d.fqn)
                .map_or(false, |v| v.iter().any(|sib| !family.contains(sib)))
        }
        _ => false,
    };

    // Never silently drop a shared `import` edit: if a sibling declaration shares this FQN,
    // renaming the import would break the sibling, so reject the whole rename instead.
    if has_sibling_overload {
        for r in &refs {
            let Some(fid) = r.file_id else { continue };
            let f = idx.file(fid);
            if f.summary
                .occurrences
                .iter()
                .any(|o| o.span == r.span && o.kind == OccKind::ImportRef)
            {
                return Err(
                    "Cannot safely rename a declaration sharing an import with a same-named sibling"
                        .to_string(),
                );
            }
        }
    }

    // Do not overwrite aliased usages (`import Foo as Bar`), external library files,
    // or shared `import` lines when other overloads of the same FQN still exist.
    // Java call sites of Kotlin properties are accessor-named (`getValue`), so map them to the
    // renamed accessor (`getAmount`) instead of dropping them (which would break Java callers).
    let target_is_property = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            matches!(idx.decl(*did).kind, DeclKind::Property | DeclKind::Field)
        }
        _ => false,
    };
    let mut raw_edits: Vec<RenameEdit> = Vec::new();
    for r in refs {
        let Some(fid) = r.file_id else { continue };
        let f = idx.file(fid);
        if f.is_external {
            continue;
        }
        let occ_name = f
            .summary
            .occurrences
            .iter()
            .find(|o| o.span == r.span)
            .map(|o| o.name.clone());
        let mut edit_span = r.span;
        let new_text = match occ_name.as_deref() {
            // `this@Label`: rename ONLY the label suffix so the `this@` prefix is preserved (#165).
            // The label is the suffix of the occurrence span (whitespace-tolerant `this @Label`),
            // so derive its start from the end instead of assuming a fixed `this@` prefix. A
            // labeled occurrence whose label is not the rename target is skipped, never replaced
            // wholesale (which would drop the `this@`).
            Some(n) if n.starts_with("this@") => {
                let label = n.strip_prefix("this@").unwrap_or("");
                let target_label = target_orig_name
                    .strip_prefix("this@")
                    .unwrap_or(target_orig_name.as_str());
                if label != target_label {
                    continue;
                }
                let label_len = label.len() as u32;
                edit_span.start_byte = edit_span.end_byte - label_len;
                edit_span.start_line = edit_span.end_line;
                edit_span.start_col = edit_span.end_col - label_len;
                new_name.to_string()
            }
            // Java call sites name the JVM accessor (`getValue`, `isActive`, `setActive`), not the
            // Kotlin property, so map them to the renamed accessor instead of the bare new name.
            // A `@JvmName` accessor is pinned by its annotation, which is not renamed: reject.
            Some(n) if target_is_property && f.summary.language == SourceLanguage::Java => {
                let ResolvedTarget::WorkspaceDecl(did) = target else {
                    continue;
                };
                if property_jvm_names(idx, did).iter().any(|j| j == n) {
                    return Err(format!(
                        "Cannot safely rename `{target_orig_name}`: a Java call site uses @JvmName accessor `{n}`"
                    ));
                }
                match java_accessor_rename(idx, did, &target_orig_name, new_name, n) {
                    Some(t) => t,
                    // Not an accessor name: fall through to plain identifier handling.
                    None if n == target_orig_name => new_name.to_string(),
                    None => continue,
                }
            }
            Some(n) if n == target_orig_name => new_name.to_string(),
            Some(n) if target_is_property && n == to_java_getter(&target_orig_name) => {
                to_java_getter(new_name)
            }
            Some(n) if target_is_property && n == to_java_is_getter(&target_orig_name) => {
                to_java_is_getter(new_name)
            }
            Some(n) if target_is_property && n == to_java_setter(&target_orig_name) => {
                to_java_setter(new_name)
            }
            Some(n)
                if target_is_property
                    && matches!(&target, ResolvedTarget::WorkspaceDecl(did)
                        if property_jvm_names(idx, *did).iter().any(|j| j == n)) =>
            {
                return Err(format!(
                    "Cannot safely rename `{target_orig_name}`: a Java call site uses @JvmName accessor `{n}`"
                ));
            }
            // Implicit lambda jump (`return@foo`): rewrite only the label name. #276
            None if f.summary.labels.iter().any(|l| {
                !l.is_declaration && l.span == r.span && l.name == target_orig_name
            }) => new_name.to_string(),
            _ => continue,
        };
        raw_edits.push(RenameEdit {
            path: r.path,
            span: edit_span,
            new_text,
            file_rename: None,
        });
    }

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

    // A public top-level Java type must live in a file named after it. Emit the file rename
    // as a separate non-text entry (appended after the sorted, non-overlapping text edits) so
    // the LSP layer can send `RenameFile` before the edits (#274). Kotlin is file-name
    // independent and never gets one.
    let file_rename = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            java_public_type_file_rename(idx, *did, &target_orig_name, new_name)?
        }
        _ => None,
    };
    if let Some((from, to)) = file_rename {
        edits.push(RenameEdit {
            path: from.clone(),
            span: TextSpan::default(),
            new_text: new_name.to_string(),
            file_rename: Some((from, to)),
        });
    }

    if edits.is_empty() {
        return Err("No references found to rename".to_string());
    }
    Ok(edits)
}

/// A public top-level Java type must be declared in a file with the same name. Returns the
/// `(old, new)` file operation for `plan_rename`, or an error when the target file already
/// exists (#274).
fn java_public_type_file_rename(
    idx: &WorkspaceIndex,
    did: DeclId,
    orig_name: &str,
    new_name: &str,
) -> Result<Option<(PathBuf, PathBuf)>, String> {
    let d = idx.decl(did);
    if d.parent_idx.is_some() || !d.kind.is_type() || d.name != orig_name {
        return Ok(None);
    }
    let f = idx.file(did.file);
    if f.is_external || f.summary.language != SourceLanguage::Java {
        return Ok(None);
    }
    if f.path.file_stem().and_then(|s| s.to_str()) != Some(orig_name) {
        return Ok(None);
    }
    // The Java extractor defaults a missing modifier to `Public`, so verify the source really
    // says `public` before assuming the file-name constraint applies.
    let Some(text) = idx.file_text(did.file) else {
        return Ok(None);
    };
    let line_start = (d.name_span.start_byte as usize).saturating_sub(d.name_span.start_col as usize);
    let prefix = &text[line_start..d.name_span.start_byte as usize];
    if !prefix.split(|c: char| !c.is_alphanumeric() && c != '_').any(|w| w == "public") {
        return Ok(None);
    }
    let new_path = f.path.with_file_name(format!("{new_name}.java"));
    if new_path == f.path {
        return Ok(None);
    }
    if new_path.exists() || idx.path_to_file.contains_key(&new_path) {
        return Err(format!(
            "Cannot rename `{orig_name}` to `{new_name}`: {} already exists",
            new_path.display()
        ));
    }
    Ok(Some((f.path.clone(), new_path)))
}

/// Reject renaming a label (`this@Label`) to a name that is already a label in a referencing
/// file: the rewritten `this@New` would silently retarget the other label.
fn check_label_capture(
    idx: &WorkspaceIndex,
    orig_name: &str,
    new_name: &str,
    refs: &[ReferenceLocation],
    implicit_label_owner: bool,
) -> Result<(), String> {
    if new_name == orig_name {
        return Ok(());
    }
    let target_label = orig_name.strip_prefix("this@").unwrap_or(orig_name);
    let mut referencing_files: FxHashSet<FileId> = FxHashSet::default();
    for r in refs {
        let Some(fid) = r.file_id else { continue };
        let f = idx.file(fid);
        let named_target = f
            .summary
            .occurrences
            .iter()
            .find(|o| o.span == r.span)
            .is_some_and(|occ| {
                (implicit_label_owner && occ.name == target_label)
                    || occ.name.strip_prefix("this@") == Some(target_label)
            });
        let jump_target = implicit_label_owner
            && f.summary
                .labels
                .iter()
                .any(|l| !l.is_declaration && l.span == r.span && l.name == target_label);
        if named_target || jump_target {
            referencing_files.insert(fid);
        }
    }
    for fid in referencing_files {
        let f = idx.file(fid);
        if f.summary.labels.iter().any(|l| l.name == new_name) {
            return Err(format!(
                "Cannot rename `{orig_name}` to `{new_name}`: a label `{new_name}@` already exists in scope"
            ));
        }
        if f
            .summary
            .occurrences
            .iter()
            .any(|o| o.name.strip_prefix("this@") == Some(new_name))
        {
            return Err(format!(
                "Cannot rename `{orig_name}` to `{new_name}`: `this@{new_name}` already exists"
            ));
        }
    }
    Ok(())
}

/// Reject a rename when the requested new name is already bound to a different symbol at the
/// declaration or at any reference site (or would conflict with an existing import).
fn check_new_name_capture(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    orig_name: &str,
    new_name: &str,
    refs: &[ReferenceLocation],
) -> Result<(), String> {
    if new_name == orig_name {
        return Ok(());
    }

    let family: FxHashSet<DeclId> = match target {
        ResolvedTarget::WorkspaceDecl(did) => collect_override_family_cached(ctx, idx, *did),
        _ => FxHashSet::default(),
    };

    // Same-scope local conflict: a local declared *after* the renamed one is not visible at the
    // declaration byte, but Kotlin/Java still reject the duplicate (`val a = 1; val b = 2` -> `b`).
    if let ResolvedTarget::LocalVar { file, span, .. } = target {
        let f = idx.file(*file);
        let Some(lb) = f.summary.locals.iter().find(|l| l.decl_span == *span) else {
            return Ok(());
        };
        for other in &f.summary.locals {
            if other.name != new_name || other.decl_span == *span {
                continue;
            }
            if other.scope_span.contains_byte(span.start_byte)
                || lb.scope_span.contains_byte(other.decl_span.start_byte)
            {
                return Err(format!(
                    "Cannot rename `{orig_name}` to `{new_name}`: `{new_name}` is already declared in the same scope"
                ));
            }
        }
    }

    let mut capture_checked_files: FxHashSet<FileId> = FxHashSet::default();
    for r in refs {
        let Some(fid) = r.file_id else { continue };
        let f = idx.file(fid);

        // A referencing file already importing a *different* symbol under `new_name` would gain a
        // conflicting import once the renamed declaration is updated.
        if let ResolvedTarget::WorkspaceDecl(did) = target {
            let d = idx.decl(*did);
            for imp in &f.summary.imports {
                let local = imp
                    .alias
                    .as_deref()
                    .or_else(|| imp.path.rsplit('.').next());
                if local == Some(new_name) && imp.path != d.fqn {
                    return Err(format!(
                        "Cannot rename `{orig_name}` to `{new_name}`: `{}` already imports `{}`",
                        f.path.display(),
                        imp.path
                    ));
                }
            }

            // The file will see the renamed declaration unqualified (explicit import or same
            // package). If it already binds `new_name` to something else - directly or through a
            // wildcard import - the rename would silently shadow those references. Refuse unless
            // every existing `new_name` occurrence already belongs to the rename target.
            if capture_checked_files.insert(fid) {
                let sees_unqualified = f
                    .summary
                    .imports
                    .iter()
                    .any(|imp| !imp.is_wildcard && imp.path == d.fqn)
                    || (d.parent_idx.is_none()
                        && f.summary.package == idx.file(did.file).summary.package);
                if sees_unqualified {
                    for other in &f.summary.occurrences {
                        if other.name != new_name || other.kind == OccKind::ImportRef {
                            continue;
                        }
                        if refs
                            .iter()
                            .any(|rr| rr.file_id == Some(fid) && rr.span == other.span)
                        {
                            continue;
                        }
                        match resolve_occurrence_with_mode(
                            idx,
                            fid,
                            other,
                            ResolveMode::Strict,
                        ) {
                            Some(res) => {
                                if !resolved_matches_rename_target(idx, target, &family, &res) {
                                    return Err(format!(
                                        "Cannot rename `{orig_name}` to `{new_name}`: `{}` already binds `{new_name}` to another symbol",
                                        f.path.display()
                                    ));
                                }
                            }
                            // An existing reference that would start resolving to the renamed
                            // declaration once the new binding appears.
                            None if other.kind != OccKind::DeclName => {
                                return Err(format!(
                                    "Cannot rename `{orig_name}` to `{new_name}`: `{}` already uses `{new_name}`",
                                    f.path.display()
                                ));
                            }
                            None => {}
                        }
                    }
                }
            }
        }

        let Some(occ) = f.summary.occurrences.iter().find(|o| o.span == r.span) else {
            continue;
        };
        if occ.kind == OccKind::ImportRef {
            continue;
        }
        let probe = IdentOccurrence {
            name: (new_name.to_string()).into(),
            span: occ.span,
            // At the declaration itself, probe ordinary name lookup rather than the DeclName
            // fast path (which matches purely by span and would ignore the new name).
            kind: if occ.kind == OccKind::DeclName {
                OccKind::SimpleRef
            } else {
                occ.kind
            },
            qualifier_chain: occ.qualifier_chain,
            enclosing_decl: occ.enclosing_decl,
            arg_count: occ.arg_count,
            callee_hint: occ.callee_hint,
            qualifier_segment: false,
        };
        if let Some(res) = resolve_occurrence_with_mode(idx, fid, &probe, ResolveMode::Strict) {
            if !resolved_matches_rename_target(idx, target, &family, &res) {
                return Err(format!(
                    "Cannot rename `{orig_name}` to `{new_name}`: the new name is already bound to another symbol"
                ));
            }
        }
    }
    Ok(())
}

fn resolved_matches_rename_target(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    family: &FxHashSet<DeclId>,
    resolved: &ResolvedTarget,
) -> bool {
    match (target, resolved) {
        (ResolvedTarget::WorkspaceDecl(_), ResolvedTarget::WorkspaceDecl(r)) => {
            family.contains(r)
        }
        (
            ResolvedTarget::LocalVar { file, span, .. },
            ResolvedTarget::LocalVar {
                file: rf, span: rs, ..
            },
        ) => file == rf && span == rs,
        (
            ResolvedTarget::NamedParam { decl, span, .. },
            ResolvedTarget::NamedParam {
                decl: rd,
                span: rs,
                ..
            },
        ) => decl == rd && span == rs,
        (ResolvedTarget::NamedParam { span, .. }, ResolvedTarget::WorkspaceDecl(r)) => {
            idx.decl(*r).name_span == *span
        }
        (
            ResolvedTarget::TypeParam { span, .. },
            ResolvedTarget::TypeParam { span: rs, .. },
        ) => span == rs,
        _ => false,
    }
}

fn arity_range(params: &[ParamSummary]) -> (usize, usize) {
    let min_req = params
        .iter()
        .filter(|p| !p.has_default && !p.is_vararg)
        .count();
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
/// (including `List<Int>` vs `List<String>`, `String` vs `String?`, `com.a.Foo` vs `Foo`,
/// `T` vs `Any`, AND subtype/supertype receivers like `Base` vs `Sub : Base`).
#[allow(clippy::too_many_arguments)]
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
            let ea = expand_typealias(
                idx,
                file_a,
                &TypeExpr::parse(ra),
                enc_a,
                ResolveMode::Strict,
                0,
            );
            let eb = expand_typealias(
                idx,
                file_b,
                &TypeExpr::parse(rb),
                enc_b,
                ResolveMode::Strict,
                0,
            );
            // Resolve workspace receiver types by DeclId first so distinct named companion objects
            // (`Alpha.Factory` vs `Beta.Factory`) or same-named unrelated classes never falsely collide!
            if let (
                Some(ResolvedTarget::WorkspaceDecl(da)),
                Some(ResolvedTarget::WorkspaceDecl(db)),
            ) = (
                resolve_type_target_with_mode(idx, file_a, &ea.base, enc_a, ResolveMode::Strict),
                resolve_type_target_with_mode(idx, file_b, &eb.base, enc_b, ResolveMode::Strict),
            ) {
                return da == db || is_subtype_of(idx, da, db) || is_subtype_of(idx, db, da);
            }
            // Distinct companion objects (`BaseComp.Companion` vs `SubComp.Companion`) both have
            // `simple_base() == "Companion"` but do NOT inherit from each other — compare their owners!
            fn comp_owner(base: &str) -> Option<&str> {
                base.strip_suffix(".Companion")
                    .or_else(|| base.strip_suffix("$Companion"))
                    .map(|o| o.rsplit('.').next().unwrap_or(o))
            }
            match (comp_owner(&ea.base), comp_owner(&eb.base)) {
                (Some(oa), Some(ob)) => return oa == ob,
                (Some(_), None) | (None, Some(_)) => return false,
                (None, None) => {}
            }
            let sa = normalize_param_simple_type(ea.simple_base());
            let sb = normalize_param_simple_type(eb.simple_base());
            if sa == sb {
                return true;
            }
            let is_wild =
                |s: &str| s == "Any" || (s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase()));
            if is_wild(sa) || is_wild(sb) {
                return true;
            }
            let a_supers = collect_receiver_simple_names(idx, file_a, enc_a, &ea);
            if a_supers
                .iter()
                .any(|s| normalize_param_simple_type(s) == sb)
            {
                return true;
            }
            let b_supers = collect_receiver_simple_names(idx, file_b, enc_b, &eb);
            b_supers
                .iter()
                .any(|s| normalize_param_simple_type(s) == sa)
        }
    }
}

/// Collect all candidate sibling/inherited/companion/extension overloads of `did` (across its
/// override family) that could share a call site with `did`.
fn collect_potential_overloads(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    did: DeclId,
) -> Vec<(DeclId, DeclId)> {
    let d = idx.decl(did);
    if d.kind != DeclKind::Function {
        return Vec::new();
    }
    let family = collect_override_family_cached(ctx, idx, did);
    let mut pairs: Vec<(DeclId, DeclId)> = Vec::new();
    let mut seen_pairs: FxHashSet<(DeclId, DeclId)> = FxHashSet::default();

    for &member_id in &family {
        let md = idx.decl(member_id);
        let mut candidates: Vec<DeclId> = Vec::new();

        if let Some(pidx) = md.parent_idx {
            let owner = DeclId {
                file: member_id.file,
                idx: pidx,
            };
            let owner_decl = idx.decl(owner);
            let mut hierarchy_types = FxHashSet::default();
            hierarchy_types.insert(owner);
            // Include companion object of `owner` (and owning class if `owner` IS a companion)
            for &m in idx.members_of(owner) {
                if idx.decl(m).kind == DeclKind::CompanionObject {
                    hierarchy_types.insert(m);
                }
            }
            if owner_decl.kind == DeclKind::CompanionObject {
                if let Some(host_idx) = owner_decl.parent_idx {
                    hierarchy_types.insert(DeclId {
                        file: owner.file,
                        idx: host_idx,
                    });
                }
            }
            let mut up_q = type_hierarchy_supertypes_with_mode(idx, owner, ResolveMode::Strict);
            while let Some(sup) = up_q.pop() {
                if hierarchy_types.insert(sup) {
                    up_q.extend(type_hierarchy_supertypes_with_mode(
                        idx,
                        sup,
                        ResolveMode::Strict,
                    ));
                }
            }
            for sub in collect_all_subtypes_with_mode(idx, owner, ResolveMode::Strict) {
                hierarchy_types.insert(sub);
            }
            for &htype in &hierarchy_types {
                for &m in idx.members_of(htype) {
                    let m_decl = idx.decl(m);
                    if htype != owner && m_decl.visibility == Visibility::Private {
                        continue;
                    }
                    // Keep member extensions (`fun Target.render()`) strictly separate from regular
                    // class members (`fun render()`) on the same host class!
                    if m_decl.receiver_type.is_some() != md.receiver_type.is_some() {
                        continue;
                    }
                    // Identical-signature class vs companion methods (e.g. `Tok.reset()` vs `Tok.Companion.reset()`)
                    // never collide because `Tok.reset()` is static-only, `t.reset()` is instance-only,
                    // and unqualified `reset()` inside `Tok` always shadows `Companion.reset()`!
                    // Only different-param-type overlapping overloads (`make(String)` vs `Companion.make(Int)`) collide.
                    let is_class_vs_companion = htype != owner
                        && (idx.decl(htype).kind == DeclKind::CompanionObject
                            || owner_decl.kind == DeclKind::CompanionObject);
                    if is_class_vs_companion
                        && params_signature_compatible(
                            idx,
                            m.file,
                            m_decl.parent_idx,
                            &m_decl.params,
                            member_id.file,
                            md.parent_idx,
                            &md.params,
                        )
                    {
                        continue;
                    }
                    candidates.push(m);
                }
            }
            // Member vs Extension overloads: check extensions targeting `owner` or its supertypes/subtypes!
            if md.receiver_type.is_none() {
                if let Some(exts) = idx.extension_by_name.get(&md.name) {
                    for &ext_id in exts {
                        let ed = idx.decl(ext_id);
                        if ed.kind == DeclKind::Function && ed.receiver_type.is_some() {
                            if receivers_may_collide(
                                idx,
                                owner.file,
                                owner_decl.parent_idx,
                                Some(&owner_decl.fqn),
                                ext_id.file,
                                ed.parent_idx,
                                ed.receiver_type.as_deref(),
                            ) {
                                candidates.push(ext_id);
                            }
                        }
                    }
                }
            }
        } else {
            let pkg = idx.file(member_id.file).summary.package.clone();
            if let Some(decls) = idx.pkg_to_decls.get(&(pkg, md.name.clone())) {
                candidates.extend(decls.iter().copied());
            }
        }

        // Cross-package non-extension top-level / object overloads co-imported in a 3rd file
        // (e.g. `import p1.process; import p2.process` in `p3/C.kt`):
        if md.receiver_type.is_none() {
            let is_importable_top_or_obj = md.parent_idx.map_or(true, |pi| {
                matches!(
                    idx.decl(DeclId {
                        file: member_id.file,
                        idx: pi,
                    })
                    .kind,
                    DeclKind::Object | DeclKind::CompanionObject
                )
            });
            if is_importable_top_or_obj {
                if let Some(same_name_decls) = idx.name_to_decls.get(&md.name) {
                    if let Some(cfiles) = idx.ident_to_files.get(md.name.as_str()) {
                        for &other in same_name_decls {
                            if other == member_id || family.contains(&other) {
                                continue;
                            }
                            let od = idx.decl(other);
                            if od.kind != DeclKind::Function || od.receiver_type.is_some() {
                                continue;
                            }
                            let other_importable = od.parent_idx.map_or(true, |pi| {
                                matches!(
                                    idx.decl(DeclId {
                                        file: other.file,
                                        idx: pi,
                                    })
                                    .kind,
                                    DeclKind::Object | DeclKind::CompanionObject
                                )
                            });
                            if !other_importable {
                                continue;
                            }
                            let co_in_scope = cfiles.iter().any(|&fid| {
                                file_brings_decl_in_unqualified_scope(idx, fid, member_id)
                                    && file_brings_decl_in_unqualified_scope(idx, fid, other)
                            }) || (md.parent_idx.is_some()
                                && file_brings_decl_in_unqualified_scope(
                                    idx,
                                    member_id.file,
                                    other,
                                ))
                                || (od.parent_idx.is_some()
                                    && file_brings_decl_in_unqualified_scope(
                                        idx, other.file, member_id,
                                    ));
                            if co_in_scope {
                                candidates.push(other);
                            }
                        }
                    }
                }
            }
        }

        // For extension functions: ALSO check same-named extensions across packages (since a 3rd file
        // can import both — skipping member extensions on unrelated host classes like HostA vs HostB!)
        // AND non-extension members on the extension's receiver type hierarchy!
        if let Some(ref recv_str) = md.receiver_type {
            let md_class_host = md.parent_idx.and_then(|pi| {
                let h = DeclId {
                    file: member_id.file,
                    idx: pi,
                };
                if matches!(
                    idx.decl(h).kind,
                    DeclKind::Object | DeclKind::CompanionObject
                ) {
                    None
                } else {
                    Some(h)
                }
            });
            if let Some(exts) = idx.extension_by_name.get(&md.name) {
                for &ext_id in exts {
                    let ed = idx.decl(ext_id);
                    let ed_class_host = ed.parent_idx.and_then(|pi| {
                        let h = DeclId {
                            file: ext_id.file,
                            idx: pi,
                        };
                        if matches!(
                            idx.decl(h).kind,
                            DeclKind::Object | DeclKind::CompanionObject
                        ) {
                            None
                        } else {
                            Some(h)
                        }
                    });
                    // Two member extensions declared in unrelated classes (`HostA` vs `HostB`) can
                    // never share a dispatch scope — UNLESS one host is a subtype or `inner`
                    // descendant of the other (`Outer` vs `Outer.Inner`)!
                    if let (Some(ha), Some(hb)) = (md_class_host, ed_class_host) {
                        if !hosts_can_share_dispatch_scope(idx, ha, hb) {
                            continue;
                        }
                    }
                    candidates.push(ext_id);
                }
            }
            let r_exp = expand_typealias(
                idx,
                member_id.file,
                &TypeExpr::parse(recv_str),
                md.parent_idx,
                ResolveMode::Strict,
                0,
            );
            if let Some(ResolvedTarget::WorkspaceDecl(recv_type_id)) = resolve_type_target_with_mode(
                idx,
                member_id.file,
                &r_exp.base,
                md.parent_idx,
                ResolveMode::Strict,
            ) {
                let mut rtypes = FxHashSet::default();
                rtypes.insert(recv_type_id);
                let mut up_q =
                    type_hierarchy_supertypes_with_mode(idx, recv_type_id, ResolveMode::Strict);
                while let Some(sup) = up_q.pop() {
                    if rtypes.insert(sup) {
                        up_q.extend(type_hierarchy_supertypes_with_mode(
                            idx,
                            sup,
                            ResolveMode::Strict,
                        ));
                    }
                }
                for sub in collect_all_subtypes_with_mode(idx, recv_type_id, ResolveMode::Strict) {
                    rtypes.insert(sub);
                }
                for rtype in rtypes {
                    for &m in idx.members_of(rtype) {
                        let m_decl = idx.decl(m);
                        if m_decl.kind == DeclKind::Function
                            && m_decl.name == md.name
                            && m_decl.receiver_type.is_none()
                        {
                            candidates.push(m);
                        }
                    }
                }
            }
        }

        for sib in candidates {
            if sib == member_id || family.contains(&sib) {
                continue;
            }
            let sd = idx.decl(sib);
            if sd.kind != DeclKind::Function || sd.name != md.name {
                continue;
            }
            // Member vs Extension pair is already receiver-filtered above; for same-side pairs check receivers
            let is_member_vs_ext = (md.parent_idx.is_some()
                && md.receiver_type.is_none()
                && sd.receiver_type.is_some())
                || (sd.parent_idx.is_some()
                    && sd.receiver_type.is_none()
                    && md.receiver_type.is_some());
            if !is_member_vs_ext
                && !receivers_may_collide(
                    idx,
                    member_id.file,
                    md.parent_idx,
                    md.receiver_type.as_deref(),
                    sib.file,
                    sd.parent_idx,
                    sd.receiver_type.as_deref(),
                )
            {
                continue;
            }
            if seen_pairs.insert((member_id, sib)) {
                pairs.push((member_id, sib));
            }
        }
    }
    pairs
}

fn hosts_can_share_dispatch_scope(idx: &WorkspaceIndex, ha: DeclId, hb: DeclId) -> bool {
    if ha == hb {
        return true;
    }
    let chain_a = enclosing_instance_type_chain(idx, ha.file, Some(ha.idx));
    let chain_b = enclosing_instance_type_chain(idx, hb.file, Some(hb.idx));
    for &ta in &chain_a {
        for &tb in &chain_b {
            if ta == tb || is_subtype_of(idx, ta, tb) || is_subtype_of(idx, tb, ta) {
                return true;
            }
        }
    }
    false
}

fn file_brings_decl_in_unqualified_scope(idx: &WorkspaceIndex, fid: FileId, did: DeclId) -> bool {
    let rf = idx.file(fid);
    let df = idx.file(did.file);
    let d = idx.decl(did);
    if d.parent_idx.is_none() && rf.summary.package == df.summary.package {
        return true;
    }
    let owner_fqn = d.parent_idx.map(|pi| {
        idx.decl(DeclId {
            file: did.file,
            idx: pi,
        })
        .fqn
        .as_str()
    });
    rf.summary.imports.iter().any(|imp| {
        if imp.is_wildcard {
            (d.parent_idx.is_none() && imp.path == df.summary.package)
                || owner_fqn == Some(imp.path.as_str())
        } else {
            imp.alias.is_none() && imp.path == d.fqn
        }
    })
}

fn check_param_overload_collision(
    ctx: &mut RenameCtx,
    idx: &WorkspaceIndex,
    owner_did: DeclId,
    param_name: &str,
    new_name: Option<&str>,
) -> Result<(), String> {
    let od = idx.decl(owner_did);
    if od.kind != DeclKind::Function
        && od.kind != DeclKind::Constructor
        && !od.kind.is_type()
    {
        return Ok(());
    }
    // A sibling conflicts when it declares either the old or the new spelling of the parameter:
    // renaming `a` -> `b` must see a sibling declaring `b` even though no sibling declares `a` (#449).
    let conflicts_with = |name: &str| name == param_name || new_name == Some(name);
    let mut conflicting_siblings = Vec::new();
    if od.kind == DeclKind::Function {
        for (member_id, sib) in collect_potential_overloads(ctx, idx, owner_did) {
            let md = idx.decl(member_id);
            let sd = idx.decl(sib);
            if arity_ranges_overlap(arity_range(&md.params), arity_range(&sd.params))
                && sd.params.iter().any(|p| conflicts_with(&p.name))
            {
                conflicting_siblings.push(sib);
            }
        }
    }
    // A secondary constructor's parameter can collide with the primary constructor's
    // same-named parameter (stored on the owning type) and with sibling constructors (#373).
    if od.kind == DeclKind::Constructor {
        if let Some(pidx) = od.parent_idx {
            let owner = DeclId {
                file: owner_did.file,
                idx: pidx,
            };
            let od_arity = arity_range(&od.params);
            if arity_ranges_overlap(od_arity, arity_range(&idx.decl(owner).params))
                && idx.decl(owner).params.iter().any(|p| conflicts_with(&p.name))
            {
                conflicting_siblings.push(owner);
            }
            for &m in idx.members_of(owner) {
                if m == owner_did || idx.decl(m).kind != DeclKind::Constructor {
                    continue;
                }
                if arity_ranges_overlap(od_arity, arity_range(&idx.decl(m).params))
                    && idx.decl(m).params.iter().any(|p| conflicts_with(&p.name))
                {
                    conflicting_siblings.push(m);
                }
            }
        }
    }
    // Also check same-FQN `class Person(val name: Int)` <-> `fun Person(name: String)` pairs!
    if let Some(same_fqn) = idx.fqn_to_decls.get(&od.fqn) {
        for &other in same_fqn {
            if other == owner_did {
                continue;
            }
            let other_d = idx.decl(other);
            let is_opposing = (od.kind.is_type() && other_d.kind == DeclKind::Function)
                || (od.kind == DeclKind::Function && other_d.kind.is_type());
            if is_opposing
                && arity_ranges_overlap(arity_range(&od.params), arity_range(&other_d.params))
                && other_d.params.iter().any(|p| conflicts_with(&p.name))
            {
                conflicting_siblings.push(other);
            }
        }
    }
    if conflicting_siblings.is_empty() {
        return Ok(());
    }
    let mut watch_set = collect_override_family_cached(ctx, idx, owner_did);
    watch_set.extend(conflicting_siblings);
    let mut scan_names: Vec<&str> = vec![param_name];
    if let Some(n) = new_name
        && n != param_name
    {
        scan_names.push(n);
    }
    for name in scan_names {
        if let Some(cfiles) = idx.ident_to_files.get(name) {
            for &cfid in cfiles {
                let cf = idx.file(cfid);
                for co in &cf.summary.occurrences {
                    if co.name == name && co.kind == OccKind::NamedArg {
                        let hits_watch =
                            match resolve_occurrence_with_mode(idx, cfid, co, ResolveMode::Strict) {
                                Some(ResolvedTarget::NamedParam { decl, .. }) => {
                                    watch_set.contains(&decl)
                                }
                                Some(ResolvedTarget::WorkspaceDecl(prop_did)) => {
                                    idx.decl(prop_did).parent_idx.map_or(false, |pi| {
                                        watch_set.contains(&DeclId {
                                            file: prop_did.file,
                                            idx: pi,
                                        })
                                    })
                                }
                                _ => false,
                            };
                        if hits_watch {
                            return Err(format!(
                                "Cannot safely rename parameter `{param_name}` of overloaded `{}` while ambiguous named-argument call sites exist",
                                od.name
                            ));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// Checks whether ANY member in `did`'s override family collides with another distinct overload
/// (same owner, companion, supertype/subtype hierarchy, cross-package extension, or member-vs-extension)
/// whose erased receiver and accepted `[min_required, max_params]` arity range overlap `did`'s.
fn has_same_arity_sibling_overload(ctx: &mut RenameCtx, idx: &WorkspaceIndex, did: DeclId) -> bool {
    for (member_id, sib) in collect_potential_overloads(ctx, idx, did) {
        let md = idx.decl(member_id);
        let sd = idx.decl(sib);
        if !arity_ranges_overlap(arity_range(&md.params), arity_range(&sd.params)) {
            continue;
        }
        // #486: an overlapping arity is not by itself ambiguous when every parameter position
        // has provably disjoint types (primitives/final classes) AND every call site resolves
        // to exactly one of the two overloads. Anything unproven keeps the old refusal.
        if params_provably_disjoint_for(idx, member_id, sib)
            && call_sites_resolve_unambiguously(idx, member_id, sib)
        {
            continue;
        }
        return true;
    }
    false
}

/// Java/Kotlin primitive and boxed names are spelled differently but denote the same final type.
fn normalize_final_type_name(t: &str) -> &str {
    match t {
        "int" => "Int",
        "long" => "Long",
        "short" => "Short",
        "byte" => "Byte",
        "float" => "Float",
        "double" => "Double",
        "boolean" => "Boolean",
        "char" => "Char",
        "void" => "Unit",
        other => other,
    }
}

/// Types that are final in both Kotlin and Java: primitives, boxed primitives and `String`.
fn is_known_final_type_name(t: &str) -> bool {
    matches!(
        normalize_final_type_name(t),
        "Int" | "Long" | "Short" | "Byte" | "Float" | "Double" | "Boolean" | "Char"
            | "String" | "Unit" | "Nothing"
    )
}

/// A workspace type that is provably final: enums, objects, annotations and data classes.
/// Plain classes are never assumed final (`open class` is not recorded), so they stay refused.
fn workspace_type_is_provably_final(idx: &WorkspaceIndex, did: DeclId) -> bool {
    let d = idx.decl(did);
    matches!(
        d.kind,
        DeclKind::EnumClass | DeclKind::Object | DeclKind::CompanionObject | DeclKind::AnnotationClass
    ) || d.modifiers.is_data
}

/// True only when an argument can never match both parameter types: distinct primitives/final
/// types, or two distinct provably-final workspace types with no subtype relation.
fn param_types_provably_disjoint(
    idx: &WorkspaceIndex,
    file_a: FileId,
    enc_a: Option<u32>,
    type_params_a: &[String],
    a: &ParamSummary,
    file_b: FileId,
    enc_b: Option<u32>,
    type_params_b: &[String],
    b: &ParamSummary,
) -> bool {
    let (Some(ta), Some(tb)) = (
        a.type_ref.as_deref().filter(|t| !t.trim().is_empty()),
        b.type_ref.as_deref().filter(|t| !t.trim().is_empty()),
    ) else {
        return false;
    };
    let ea = TypeExpr::parse(ta);
    let eb = TypeExpr::parse(tb);
    if ea.base.is_empty() || eb.base.is_empty() || ea.is_array || eb.is_array {
        return false;
    }
    // `null` matches both nullable parameters, so two nullable types are never disjoint.
    if ea.nullable && eb.nullable {
        return false;
    }
    let sa = ea.simple_base();
    let sb = eb.simple_base();
    if sa == sb
        || matches!(sa, "Any" | "*")
        || matches!(sb, "Any" | "*")
        || type_params_a.iter().any(|t| t == sa)
        || type_params_b.iter().any(|t| t == sb)
    {
        return false;
    }
    let final_a = is_known_final_type_name(sa);
    let final_b = is_known_final_type_name(sb);
    if final_a && final_b {
        return true;
    }
    let resolve = |file: FileId, enc: Option<u32>, ty: &TypeExpr| {
        match resolve_type_target_with_mode(idx, file, &ty.base, enc, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => Some(did),
            _ => None,
        }
    };
    let (Some(da), Some(db)) = (resolve(file_a, enc_a, &ea), resolve(file_b, enc_b, &eb)) else {
        return false;
    };
    if is_subtype_of(idx, da, db) || is_subtype_of(idx, db, da) {
        return false;
    }
    let final_da = workspace_type_is_provably_final(idx, da);
    let final_db = workspace_type_is_provably_final(idx, db);
    (final_da && final_db) || (final_da && final_b) || (final_db && final_a)
}

fn params_provably_disjoint(
    idx: &WorkspaceIndex,
    file_a: FileId,
    enc_a: Option<u32>,
    type_params_a: &[String],
    a: &[ParamSummary],
    file_b: FileId,
    enc_b: Option<u32>,
    type_params_b: &[String],
    b: &[ParamSummary],
) -> bool {
    if a.len() != b.len() || a.iter().any(|p| p.is_vararg) || b.iter().any(|p| p.is_vararg) {
        return false;
    }
    a.iter().zip(b).all(|(pa, pb)| {
        param_types_provably_disjoint(
            idx,
            file_a,
            enc_a,
            type_params_a,
            pa,
            file_b,
            enc_b,
            type_params_b,
            pb,
        )
    })
}

fn params_provably_disjoint_for(idx: &WorkspaceIndex, a: DeclId, b: DeclId) -> bool {
    let da = idx.decl(a);
    let db = idx.decl(b);
    params_provably_disjoint(
        idx,
        a.file,
        da.parent_idx,
        &da.type_params,
        &da.params,
        b.file,
        db.parent_idx,
        &db.type_params,
        &db.params,
    )
}

/// Can this hint still match `param`? Only clearly incompatible final types are excluded;
/// chains/lambdas/unknown hints stay "possible" so unproven call sites keep the rename refused.
fn hint_possibly_matches_param(hint: &ArgTypeHint, param: Option<&str>) -> bool {
    let Some(param) = param else { return true };
    let pt = TypeExpr::parse(param);
    let ps = pt.simple_base();
    if ps.is_empty() || ps == "Any" {
        return true;
    }
    match hint.value() {
        ArgTypeHint::Unknown | ArgTypeHint::Chain { .. } | ArgTypeHint::Lambda { .. } => true,
        ArgTypeHint::Named(..) => true,
        ArgTypeHint::Null => pt.nullable,
        ArgTypeHint::Type(h) => {
            let hs = TypeExpr::parse(h).simple_base().to_string();
            if hs == ps {
                return true;
            }
            !(is_known_final_type_name(&hs) && is_known_final_type_name(ps))
        }
    }
}

fn overload_possibly_applicable(
    d: &DeclSummary,
    arg_count: Option<u16>,
    hints: &[ArgTypeHint],
) -> bool {
    let (min, max) = arity_range(&d.params);
    if let Some(n) = arg_count {
        let n = n as usize;
        if n < min || n > max {
            return false;
        }
    }
    for (i, hint) in hints.iter().enumerate() {
        // Named arguments bind by label, not position: never claim the mapping is proven.
        if hint.name().is_some() {
            return true;
        }
        let param = d.params.get(i).or_else(|| d.params.last().filter(|p| p.is_vararg));
        if !hint_possibly_matches_param(hint, param.and_then(|p| p.type_ref.as_deref())) {
            return false;
        }
    }
    true
}

/// Every call site that could target `a` or `b` must Strict-resolve to exactly one of them,
/// and that one must be the only overload compatible with the recorded argument hints.
fn call_sites_resolve_unambiguously(idx: &WorkspaceIndex, a: DeclId, b: DeclId) -> bool {
    let name = idx.decl(a).name.clone();
    let da = idx.decl(a);
    let db = idx.decl(b);
    let Some(files) = idx.ident_to_files.get(name.as_str()) else {
        return true;
    };
    for &fid in files {
        let f = idx.file(fid);
        let in_scope = file_brings_decl_in_unqualified_scope(idx, fid, a)
            || file_brings_decl_in_unqualified_scope(idx, fid, b);
        for occ in &f.summary.occurrences {
            if occ.name.as_str() != name
                || !matches!(
                    occ.kind,
                    OccKind::Call | OccKind::SimpleRef | OccKind::MemberCall | OccKind::MemberAccess
                )
            {
                continue;
            }
            if let Some(n) = occ.arg_count {
                let n = n as usize;
                let ar = arity_range(&da.params);
                let br = arity_range(&db.params);
                if !(n >= ar.0 && n <= ar.1) && !(n >= br.0 && n <= br.1) {
                    continue;
                }
            }
            let resolved = match resolve_occurrence_with_mode(idx, fid, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(d)) => Some(d),
                _ => None,
            };
            if resolved != Some(a) && resolved != Some(b) {
                // An unresolved occurrence in a file that brings either overload into scope
                // could still be a call to it: never claim the rename is safe.
                if resolved.is_none() && in_scope {
                    return false;
                }
                continue;
            }
            let hints = f.summary.call_arg_hints(occ.span);
            let applies_a = overload_possibly_applicable(da, occ.arg_count, hints);
            let applies_b = overload_possibly_applicable(db, occ.arg_count, hints);
            if applies_a == applies_b {
                return false;
            }
            let unique = if applies_a { a } else { b };
            if resolved != Some(unique) {
                return false;
            }
        }
    }
    true
}

/// Map a Java call-site name of a Kotlin property accessor to the accessor name after the
/// property is renamed to `new`. Kotlin's JVM naming is special for Boolean `isFoo` properties:
/// the getter is `isFoo` and the setter is `setFoo` (the `is` is dropped).
fn java_accessor_rename(
    idx: &WorkspaceIndex,
    did: DeclId,
    old: &str,
    new: &str,
    occ: &str,
) -> Option<String> {
    let decl = idx.decl(did);
    // Fields (`@JvmField`, `const val`, Java fields) are accessed by their own name from Java,
    // so the accessor mapping must not apply.
    if decl.kind == DeclKind::Field || decl.modifiers.is_const || decl.modifiers.is_jvm_field {
        return None;
    }
    if occ == to_java_getter(old) || occ == to_java_is_getter(old) {
        return Some(to_java_getter(new));
    }
    if occ == to_java_setter(old) {
        return Some(to_java_setter(new));
    }
    None
}

fn is_operator_convention_name(name: &str) -> bool {
    if let Some(n) = name.strip_prefix("component") {
        if !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    matches!(
        name,
        "plus"
            | "minus"
            | "times"
            | "div"
            | "rem"
            | "mod"
            | "unaryPlus"
            | "unaryMinus"
            | "not"
            | "inc"
            | "dec"
            | "get"
            | "set"
            | "contains"
            | "rangeTo"
            | "rangeUntil"
            | "compareTo"
            | "equals"
            | "invoke"
            | "iterator"
            | "next"
            | "hasNext"
            | "getValue"
            | "setValue"
            | "provideDelegate"
            | "plusAssign"
            | "minusAssign"
            | "timesAssign"
            | "divAssign"
            | "remAssign"
    )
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

#[cfg(test)]
mod tests {
    use super::*;
    use knav_binary::{BinaryClass, BinaryClassKind, BinaryMember};
    use knav_index::{BuildOptions, WorkspaceIndex};
    use knav_syntax::OccKind;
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
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    fn mk_binary_member(
        name: &str,
        is_method: bool,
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
            None,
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

    fn occ_pos(
        idx: &WorkspaceIndex,
        fid: FileId,
        name: &str,
        kind: Option<OccKind>,
        nth: usize,
    ) -> (u32, u32) {
        idx.file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == name && kind.is_none_or(|k| o.kind == k))
            .nth(nth)
            .map(|o| (o.span.start_line, o.span.start_col))
            .unwrap_or_else(|| panic!("missing occurrence {name} kind={kind:?}"))
    }

    fn file_id(idx: &WorkspaceIndex, tmp: &tempfile::TempDir, rel: &str) -> FileId {
        idx.file_id_for_path(&tmp.path().join(rel)).unwrap()
    }

    /// #259: references on a Kotlin file facade class (`FooKt` / `@file:JvmName`) must at least
    /// return the cursor occurrence, even though the facade is not renameable.
    #[test]
    fn file_facade_references_include_cursor_occurrence() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/KotlinSide.kt",
                "package p\n\nfun topLevelKtFun(): Int = 1\n",
            ),
            (
                "app/src/main/java/p/JavaSide.java",
                "package p;\n\nclass JavaSide {\n    int x = KotlinSideKt.topLevelKtFun();\n}\n",
            ),
        ]);
        let jfid = file_id(&idx, &tmp, "app/src/main/java/p/JavaSide.java");
        let (line, col) = occ_pos(&idx, jfid, "KotlinSideKt", None, 0);
        let refs = find_references(&idx, jfid, line, col, true);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(jfid) && r.span.start_line == line),
            "cursor occurrence missing from facade references: {refs:?}"
        );
        assert!(
            can_rename_at(&idx, jfid, line, col).is_err(),
            "file facade must stay non-renameable"
        );
    }

    /// #259: a `@file:JvmName` facade is referenced from Java under its custom name.
    #[test]
    fn jvm_name_file_facade_references_include_cursor_occurrence() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Utils.kt",
                "@file:JvmName(\"Utils\")\npackage p\n\nfun utilFun(): Int = 1\n",
            ),
            (
                "app/src/main/java/p/JavaUser.java",
                "package p;\n\nclass JavaUser {\n    int x = Utils.utilFun();\n}\n",
            ),
        ]);
        let jfid = file_id(&idx, &tmp, "app/src/main/java/p/JavaUser.java");
        let (line, col) = occ_pos(&idx, jfid, "Utils", None, 0);
        let refs = find_references(&idx, jfid, line, col, true);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(jfid) && r.span.start_line == line),
            "cursor occurrence missing from @file:JvmName references: {refs:?}"
        );
        assert!(
            can_rename_at(&idx, jfid, line, col).is_err(),
            "@file:JvmName facade must stay non-renameable"
        );
    }

    /// #260: a binary member imported under an alias must include the alias import token and
    /// every call site that uses the alias.
    #[test]
    fn binary_member_references_include_import_alias() {
        let (tmp, mut idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

import kotlin.io.println as say

fun f() {
    say("hi")
}
"#,
        )]);
        add_binary_classes(
            &mut idx,
            vec![mk_binary_class(
                "kotlin.io.ConsoleKt",
                BinaryClassKind::FileFacade,
                vec![mk_binary_member(
                    "println",
                    true,
                    &[("message", "Any?")],
                    &[false],
                    "Unit",
                )],
            )],
        );
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "println", Some(OccKind::ImportRef), 0);
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            refs.iter().any(|r| r.span.start_line == 2 && r.span.start_col == 28),
            "alias import token missing from references: {refs:?}"
        );
        assert!(
            refs.iter().any(|r| r.span.start_line == 5),
            "aliased call site missing from references: {refs:?}"
        );
    }

    /// #505: a function-type parameter label is type syntax, not a reference. It must not be
    /// indexed as an occurrence, so it can never resolve to a same-named symbol and rename can
    /// never rewrite the name inside the type annotation (silent code corruption).
    #[test]
    fn typealias_function_type_label_is_not_a_reference() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

typealias Callback = (input: String) -> Unit

fun use(cb: Callback) {
    cb(input = "hello")
}
"#,
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        assert!(
            !idx.file(fid)
                .summary
                .occurrences
                .iter()
                .any(|o| o.name == "input" && o.kind == OccKind::SimpleRef),
            "typealias function-type parameter label is indexed as a reference"
        );
        let label_line = 2u32;
        let (al, ac) = occ_pos(&idx, fid, "input", Some(OccKind::NamedArg), 0);
        if can_rename_at(&idx, fid, al, ac).is_ok() {
            let edits = plan_rename(&idx, fid, al, ac, "renamed")
                .unwrap_or_else(|e| panic!("rename from named argument: {e}"));
            assert!(
                !edits.iter().any(|e| e.span.start_line == label_line),
                "rename from the named argument rewrote the typealias label: {edits:?}"
            );
        }
    }

    /// #274: a public top-level Java type must take its `.java` file with it, while Kotlin
    /// (file-name independent) must never emit a file operation.
    #[test]
    fn public_java_type_rename_emits_file_rename() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/Foo.java",
                "package p;\npublic class Foo { }\n",
            ),
            (
                "app/src/main/java/p/Use.java",
                "package p;\nclass Use { Foo f = new Foo(); }\n",
            ),
            (
                "app/src/main/kotlin/p/KFoo.kt",
                "package p\nclass KFoo\n",
            ),
        ]);
        let fid = file_id(&idx, &tmp, "app/src/main/java/p/Foo.java");
        let (line, col) = occ_pos(&idx, fid, "Foo", Some(OccKind::DeclName), 0);
        let edits = plan_rename(&idx, fid, line, col, "Bar").expect("java type rename");
        let file_op = edits
            .iter()
            .find_map(|e| e.file_rename.clone())
            .expect("missing RenameFile edit");
        assert!(file_op.0.ends_with("Foo.java"), "{file_op:?}");
        assert!(file_op.1.ends_with("Bar.java"), "{file_op:?}");
        // Text edits stay sorted and non-overlapping per file; the file op is not a text edit.
        let mut by_file: std::collections::BTreeMap<&std::path::Path, Vec<&RenameEdit>> =
            Default::default();
        for e in edits.iter().filter(|e| e.file_rename.is_none()) {
            by_file.entry(e.path.as_path()).or_default().push(e);
        }
        for (path, file_edits) in by_file {
            for pair in file_edits.windows(2) {
                assert!(
                    pair[0].span.end_byte <= pair[1].span.start_byte,
                    "overlapping edits in {}: {pair:?}",
                    path.display()
                );
            }
        }

        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/p/KFoo.kt");
        let (kline, kcol) = occ_pos(&idx, kfid, "KFoo", Some(OccKind::DeclName), 0);
        let kedits = plan_rename(&idx, kfid, kline, kcol, "KBaz").expect("kotlin rename");
        assert!(
            kedits.iter().all(|e| e.file_rename.is_none()),
            "Kotlin must never emit a file rename: {kedits:?}"
        );
    }

    /// #276: `return@myForEach` is an implicit-label reference to `myForEach` and must be
    /// listed by references and rewritten by rename.
    #[test]
    fn implicit_label_return_is_a_reference_and_renamed() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nfun myForEach(block: () -> Unit) { block() }\nfun use() { myForEach { return@myForEach } }\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "myForEach", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            refs.iter().any(|r| !r.is_declaration && r.span.start_line == 2),
            "return@myForEach jump missing from references: {refs:?}"
        );
        let edits = plan_rename(&idx, fid, line, col, "each").expect("rename function");
        assert!(
            edits.iter().any(|e| e.span.start_line == 2 && e.new_text == "each"),
            "return@myForEach jump not renamed: {edits:?}"
        );
    }

    /// #374: `return@foo` belongs to the nearest enclosing lambda call, not to every
    /// same-named callable in the file.
    #[test]
    fn implicit_label_return_does_not_leak_to_same_named_callable() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nfun foo() {}\nclass Holder { fun foo(block: () -> Unit) { block() } }\nfun use(h: Holder) { foo(); h.foo { return@foo } }\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let label_span = idx
            .file(fid)
            .summary
            .labels
            .iter()
            .find(|l| !l.is_declaration && l.name == "foo")
            .map(|l| l.span)
            .expect("return@foo label");
        let (line, col) = occ_pos(&idx, fid, "foo", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            !refs
                .iter()
                .any(|r| !r.is_declaration && r.span == label_span),
            "return@foo owned by Holder.foo leaked into top-level foo references: {refs:?}"
        );
        let edits = plan_rename(&idx, fid, line, col, "bar").expect("rename top-level foo");
        assert!(
            !edits.iter().any(|e| e.span == label_span),
            "rename rewrote a return@foo owned by Holder.foo: {edits:?}"
        );
        // The label must still be a reference of the callable that actually owns it.
        let (hline, hcol) = occ_pos(&idx, fid, "foo", Some(OccKind::DeclName), 1);
        let hrefs = find_references(&idx, fid, hline, hcol, true);
        assert!(
            hrefs.iter().any(|r| !r.is_declaration && r.span == label_span),
            "return@foo missing from Holder.foo references: {hrefs:?}"
        );
    }

    /// #276: renaming `foo` to `bar` must be refused when a `bar` label already exists in a
    /// referencing file, otherwise `return@bar` would be silently retargeted.
    #[test]
    fn implicit_label_capture_is_rejected() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nfun foo(block: () -> Unit) { block() }\nfun bar(block: () -> Unit) { block() }\nfun use() { foo { } ; bar { return@bar } }\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "foo", Some(OccKind::DeclName), 0);
        assert!(
            plan_rename(&idx, fid, line, col, "bar").is_err(),
            "rename that captures an existing `bar` label must be refused"
        );
    }

    /// #275: renaming an Android component referenced from AndroidManifest.xml must be
    /// refused rather than leaving the manifest pointing at the old class.
    #[test]
    fn android_component_rename_is_refused_when_manifest_references_it() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/kotlin/com/ex/app")).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            r#"android { namespace = "com.ex.app" }"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/AndroidManifest.xml"),
            r#"<manifest xmlns:android="http://schemas.android.com/apk/res/android"><application><activity android:name=".MainActivity"/></application></manifest>"#,
        )
        .unwrap();
        std::fs::write(
            root.join("app/src/main/kotlin/com/ex/app/MainActivity.kt"),
            "package com.ex.app\nclass MainActivity : AppCompatActivity()\n",
        )
        .unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx
            .file_id_for_path(&root.join("app/src/main/kotlin/com/ex/app/MainActivity.kt"))
            .unwrap();
        let (line, col) = occ_pos(&idx, fid, "MainActivity", Some(OccKind::DeclName), 0);
        let err = can_rename_at(&idx, fid, line, col).unwrap_err();
        assert!(
            err.contains("Android XML") && err.contains("AndroidManifest.xml"),
            "expected manifest refusal, got: {err}"
        );
        assert!(
            plan_rename(&idx, fid, line, col, "HomeActivity").is_err(),
            "plan_rename must refuse too"
        );
    }

    /// #292: a Kotlin function pinned with `@JvmName` is called from Java under the pinned
    /// name. The Java call must resolve to the Kotlin declaration, and rename must refuse
    /// rather than leave that call site dangling.
    #[test]
    fn function_jvm_name_java_call_resolves_and_rename_refuses() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/KotlinUse.kt",
                "package p\n\n@JvmName(\"renamedFun\")\nfun originalFun(): Int = 1\n",
            ),
            (
                "app/src/main/java/p/CallKt.java",
                "package p;\n\npublic class CallKt {\n    void use() {\n        int x = KotlinUseKt.renamedFun();\n    }\n}\n",
            ),
        ]);
        let jfid = file_id(&idx, &tmp, "app/src/main/java/p/CallKt.java");
        let (jl, jc) = occ_pos(&idx, jfid, "renamedFun", None, 0);
        let target = resolve_at(&idx, jfid, jl, jc).expect("Java call must resolve");
        match target {
            ResolvedTarget::WorkspaceDecl(d) => assert_eq!(idx.decl(d).name, "originalFun"),
            other => panic!("expected originalFun, got {other:?}"),
        }
        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/p/KotlinUse.kt");
        let (kl, kc) = occ_pos(&idx, kfid, "originalFun", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, kfid, kl, kc, false);
        assert!(
            refs.iter().any(|r| r.file_id == Some(jfid)),
            "Java call under the @JvmName-pinned name missing from references: {refs:?}"
        );
        let err = can_rename_at(&idx, kfid, kl, kc).unwrap_err();
        assert!(err.contains("JvmName"), "unexpected refusal: {err}");
        assert!(
            plan_rename(&idx, kfid, kl, kc, "newFun").is_err(),
            "plan_rename must refuse too"
        );
    }
    /// #291: a Java annotation element named argument (`@Ann(count = 2)`) must bind to the
    /// `@interface` element and join the same reference family as Kotlin named arguments.
    #[test]
    fn java_annotation_named_argument_resolves_to_element() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/p/Ann.java",
                "package p;\npublic @interface Ann {\n    int count();\n    String name() default \"\";\n}\n",
            ),
            (
                "app/src/main/java/p/JavaUse.java",
                "package p;\n@Ann(count = 2, name = \"x\")\npublic class JavaUse {}\n",
            ),
            (
                "app/src/main/kotlin/p/KotlinUse.kt",
                "package p\n@Ann(count = 3)\nclass KotlinUse\n",
            ),
        ]);
        let jfid = file_id(&idx, &tmp, "app/src/main/java/p/JavaUse.java");
        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/p/KotlinUse.kt");
        let afid = file_id(&idx, &tmp, "app/src/main/java/p/Ann.java");
        let (jl, jc) = occ_pos(&idx, jfid, "count", None, 0);
        match resolve_at(&idx, jfid, jl, jc) {
            Some(ResolvedTarget::WorkspaceDecl(d)) => {
                assert_eq!(idx.decl(d).name, "count");
                assert_eq!(idx.decl(d).kind, DeclKind::Function);
            }
            other => panic!("Java @Ann(count = 2) must bind to Ann.count, got {other:?}"),
        }
        let (al, ac) = occ_pos(&idx, afid, "count", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, afid, al, ac, false);
        for (label, fid) in [("Java", jfid), ("Kotlin", kfid)] {
            assert!(
                refs.iter().any(|r| r.file_id == Some(fid)),
                "{label} annotation use missing from references: {refs:?}"
            );
        }
    }
    /// #299: one rename request must compute each override family once. Before the per-request
    /// memo, `can_rename_at`, `has_same_arity_sibling_overload`, `collect_potential_overloads`,
    /// `find_references_for_decl`, the sibling check and `check_new_name_capture` each started a
    /// fresh bidirectional BFS (5 walks here). The result set must stay exactly the same.
    #[test]
    fn rename_computes_override_family_once() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            r#"package p

interface Base {
    fun run(x: Int)
}

open class ImplA : Base {
    override fun run(x: Int) {}
}

class ImplB : ImplA()

fun use(b: Base, a: ImplA, bb: ImplB) {
    b.run(1)
    a.run(2)
    bb.run(3)
}
"#,
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "run", Some(OccKind::DeclName), 0);

        // The family itself is unchanged: the interface member plus the one real override.
        let mut ctx = RenameCtx::default();
        let family = collect_override_family_cached(
            &mut ctx,
            &idx,
            DeclId {
                file: fid,
                idx: idx
                    .file(fid)
                    .summary
                    .decls
                    .iter()
                    .position(|d| d.name == "run")
                    .unwrap() as u32,
            },
        );
        let mut family_lines: Vec<u32> = family
            .iter()
            .map(|d| idx.decl(*d).name_span.start_line)
            .collect();
        family_lines.sort_unstable();
        assert_eq!(family_lines, vec![3, 7], "override family changed");

        let refs = find_references(&idx, fid, line, col, true);
        let mut ref_lines: Vec<u32> = refs.iter().map(|r| r.span.start_line).collect();
        ref_lines.sort_unstable();
        ref_lines.dedup();
        assert_eq!(ref_lines, vec![3, 7, 13, 14, 15], "reference set changed");

        reset_family_walks();
        let edits = plan_rename(&idx, fid, line, col, "execute").expect("rename interface member");
        let walks = family_walks();
        let mut edit_lines: Vec<u32> = edits.iter().map(|e| e.span.start_line).collect();
        edit_lines.sort_unstable();
        assert_eq!(edit_lines, vec![3, 7, 13, 14, 15], "rename edits changed");
        assert!(edits.iter().all(|e| e.new_text == "execute"));
        assert!(
            walks <= 2,
            "override family recomputed {walks} times in one rename (expected <= 2)"
        );
    }

    /// #337: a Java `import static` names a workspace member through a JVM owner that differs
    /// from the declaration's FQN: a `@JvmStatic` companion member (`Foo.bar` vs `Foo.Companion.bar`)
    /// and a static inherited from a workspace superclass (`Sub.run` vs `Base.run`). The import
    /// segment and the unqualified call it introduces must both join the reference family and be
    /// rewritten by rename.
    #[test]
    fn static_import_through_jvm_owner_is_a_reference() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/com/ex/Foo.kt",
                "package com.ex\nclass Foo {\n    companion object {\n        @JvmStatic\n        fun bar(): Int = 1\n    }\n}\n",
            ),
            (
                "app/src/main/java/com/ex/StaticImport.java",
                "package com.ex;\nimport static com.ex.Foo.bar;\nclass StaticImport { int x = bar(); }\n",
            ),
            (
                "app/src/main/java/com/ex/Base.java",
                "package com.ex;\nclass Base { static void run() {} }\n",
            ),
            (
                "app/src/main/java/com/ex/Sub.java",
                "package com.ex;\nclass Sub extends Base {}\n",
            ),
            (
                "app/src/main/java/com/ex/UseInherited.java",
                "package com.ex;\nimport static com.ex.Sub.run;\nclass UseInherited { void x() { run(); } }\n",
            ),
        ]);
        let ffid = file_id(&idx, &tmp, "app/src/main/kotlin/com/ex/Foo.kt");
        let (bl, bc) = occ_pos(&idx, ffid, "bar", Some(OccKind::DeclName), 0);
        let bar_refs = find_references(&idx, ffid, bl, bc, true);
        let sifid = file_id(&idx, &tmp, "app/src/main/java/com/ex/StaticImport.java");
        for line in [1, 2] {
            assert!(
                bar_refs
                    .iter()
                    .any(|r| r.file_id == Some(sifid) && r.span.start_line == line),
                "static import of @JvmStatic companion fun missing line {line}: {bar_refs:?}"
            );
        }
        let bar_edits = plan_rename(&idx, ffid, bl, bc, "baz").expect("rename companion member");
        for line in [1, 2] {
            assert!(
                bar_edits
                    .iter()
                    .any(|e| e.path == sifid_path(&idx, sifid) && e.span.start_line == line && e.new_text == "baz"),
                "rename missed static import/call line {line}: {bar_edits:?}"
            );
        }

        let bfid = file_id(&idx, &tmp, "app/src/main/java/com/ex/Base.java");
        let (rl, rc) = occ_pos(&idx, bfid, "run", Some(OccKind::DeclName), 0);
        let run_refs = find_references(&idx, bfid, rl, rc, true);
        let ufid = file_id(&idx, &tmp, "app/src/main/java/com/ex/UseInherited.java");
        for line in [1, 2] {
            assert!(
                run_refs
                    .iter()
                    .any(|r| r.file_id == Some(ufid) && r.span.start_line == line),
                "static import of inherited Java static fun missing line {line}: {run_refs:?}"
            );
        }
        let run_edits = plan_rename(&idx, bfid, rl, rc, "execute").expect("rename inherited static");
        for line in [1, 2] {
            assert!(
                run_edits
                    .iter()
                    .any(|e| e.path == sifid_path(&idx, ufid) && e.span.start_line == line && e.new_text == "execute"),
                "rename missed inherited static import/call line {line}: {run_edits:?}"
            );
        }
    }

    /// #486: a wildcard static import of a Kotlin file facade (`import static p.UtilKt.*;`)
    /// brings every top-level member into scope, so its unqualified call must join the
    /// reference family and be renamed - while the facade token itself stays untouched.
    #[test]
    fn wildcard_static_import_through_file_facade_is_a_reference() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/com/ex/util/Util.kt",
                "package com.ex.util\nfun helper(): Int = 1\n",
            ),
            (
                "app/src/main/java/com/ex/app/Wild.java",
                "package com.ex.app;\nimport static com.ex.util.UtilKt.*;\nclass Wild { int x = helper(); }\n",
            ),
        ]);
        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/com/ex/util/Util.kt");
        let jfid = file_id(&idx, &tmp, "app/src/main/java/com/ex/app/Wild.java");
        let (line, col) = occ_pos(&idx, kfid, "helper", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, kfid, line, col, true);
        assert!(
            refs.iter()
                .any(|r| r.file_id == Some(jfid) && r.span.start_line == 2),
            "wildcard static import call site missing from references: {refs:?}"
        );
        assert!(
            !refs
                .iter()
                .any(|r| r.file_id == Some(jfid) && r.span.start_line == 1),
            "the wildcard facade token is not a reference to each member: {refs:?}"
        );
        let edits = plan_rename(&idx, kfid, line, col, "helper2").expect("rename top-level helper");
        assert!(
            edits
                .iter()
                .any(|e| e.path == sifid_path(&idx, jfid) && e.span.start_line == 2 && e.new_text == "helper2"),
            "rename missed the wildcard-imported call site: {edits:?}"
        );
        assert!(
            !edits
                .iter()
                .any(|e| e.path == sifid_path(&idx, jfid) && e.span.start_line == 1),
            "rename must not rewrite the wildcard facade token: {edits:?}"
        );
    }

    /// #486: same-arity overloads with provably disjoint parameter types can be renamed when
    /// every call site Strict-resolves to exactly one of them.
    #[test]
    fn disjoint_overload_rename_is_allowed_when_call_sites_are_unambiguous() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nfun process(x: Int) {}\nfun process(x: String) {}\nfun use() {\n    process(1)\n    process(\"a\")\n}\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "process", Some(OccKind::DeclName), 0);
        assert!(
            can_rename_at(&idx, fid, line, col).is_ok(),
            "disjoint overload with unambiguous call sites must be renameable"
        );
        let edits = plan_rename(&idx, fid, line, col, "handle").expect("rename Int overload");
        assert!(
            edits.iter().any(|e| e.span.start_line == 4),
            "the Int call site must be renamed: {edits:?}"
        );
        assert!(
            !edits.iter().any(|e| e.span.start_line == 5),
            "the String call site belongs to the other overload: {edits:?}"
        );
    }

    /// #486 guardrail: an ambiguous call site keeps the rename refused even though the
    /// parameter types are provably disjoint.
    #[test]
    fn ambiguous_call_site_still_blocks_disjoint_overload_rename() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nfun process(x: Int) {}\nfun process(x: String) {}\nfun use(x: Any) {\n    process(x)\n}\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let (line, col) = occ_pos(&idx, fid, "process", Some(OccKind::DeclName), 0);
        assert!(
            can_rename_at(&idx, fid, line, col).is_err(),
            "an ambiguous call site must keep the overload rename refused"
        );
        assert!(
            plan_rename(&idx, fid, line, col, "handle").is_err(),
            "rename must refuse while a call site is ambiguous"
        );
    }

    /// #338: a Kotlin write to a Java bean property belongs to the setter, never the getter.
    #[test]
    fn java_bean_write_belongs_to_setter() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/java/com/ex/Bean.java",
                "package com.ex;\npublic class Bean {\n    private int v;\n    public int getV() { return v; }\n    public void setV(int v) { this.v = v; }\n}\n",
            ),
            (
                "app/src/main/kotlin/com/ex/SetterUse.kt",
                "package com.ex\nfun setIt(b: Bean) { b.v = 3 }\nfun readIt(b: Bean): Int = b.v\n",
            ),
        ]);
        let bfid = file_id(&idx, &tmp, "app/src/main/java/com/ex/Bean.java");
        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/com/ex/SetterUse.kt");
        let (sl, sc) = occ_pos(&idx, bfid, "setV", Some(OccKind::DeclName), 0);
        let (gl, gc) = occ_pos(&idx, bfid, "getV", Some(OccKind::DeclName), 0);

        let setter_refs = find_references(&idx, bfid, sl, sc, true);
        assert!(
            setter_refs
                .iter()
                .any(|r| r.file_id == Some(kfid) && r.span.start_line == 1),
            "Kotlin write missing from setter references: {setter_refs:?}"
        );
        let getter_refs = find_references(&idx, bfid, gl, gc, true);
        assert!(
            !getter_refs
                .iter()
                .any(|r| r.file_id == Some(kfid) && r.span.start_line == 1),
            "getter must not own the Kotlin write: {getter_refs:?}"
        );
        assert!(
            getter_refs
                .iter()
                .any(|r| r.file_id == Some(kfid) && r.span.start_line == 2),
            "getter must still own the Kotlin read: {getter_refs:?}"
        );
    }

    /// #375: the `getIdentifier` argument window must clamp to a char boundary. A long CJK
    /// line with no closing `)` used to slice mid-UTF-8 and panic.
    #[test]
    fn get_identifier_window_clamps_to_char_boundary() {
        let cjk = "漢".repeat(200);
        let src = format!("package p\nfun probe() {{ getIdentifier(xy{cjk}\n");
        let (_tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
        assert!(
            idx.ident_to_files.get("getIdentifier").is_some(),
            "getIdentifier occurrence missing"
        );
        assert_eq!(android_dynamic_name_usage(&idx, "app_name"), None);
    }

    /// #380: XML references link through the merged resource table, not the caller's R
    /// class. A layout in `:app` must reach a string/attr declared only in `:lib` for
    /// definition, references, prepareRename and rename.
    #[test]
    fn android_xml_reference_reaches_dependency_module_resource() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app", ":lib")"#).unwrap();
        std::fs::create_dir_all(root.join("app/src/main/res/layout")).unwrap();
        std::fs::create_dir_all(root.join("lib/src/main/res/values")).unwrap();
        std::fs::write(
            root.join("app/build.gradle.kts"),
            "android { namespace = \"com.ex.app\" }\ndependencies { implementation(project(\":lib\")) }\n",
        )
        .unwrap();
        std::fs::write(
            root.join("lib/build.gradle.kts"),
            "android { namespace = \"com.ex.lib\" }\n",
        )
        .unwrap();
        let strings = root.join("lib/src/main/res/values/strings.xml");
        std::fs::write(
            &strings,
            r#"<resources><string name="lib_only">Lib</string><string name="lib_explicit">Explicit</string><attr name="lib_attr" format="color"/></resources>"#,
        )
        .unwrap();
        let layout = root.join("app/src/main/res/layout/main.xml");
        let layout_text = r#"<TextView xmlns:android="http://schemas.android.com/apk/res/android" android:text="@string/lib_only" android:hint="@com.ex.lib:string/lib_explicit" android:tag="@com.foreign:string/foreign_only" android:background="?attr/lib_attr" />"#;
        std::fs::write(&layout, layout_text).unwrap();

        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();

        let string_byte = layout_text.find("lib_only").unwrap();
        match resolve_android_xml_at(&idx, &layout, string_byte) {
            Some(ResolvedTarget::AndroidResource {
                namespace,
                kind,
                name,
                entries,
                ..
            }) => {
                assert_eq!(namespace.as_deref(), Some("com.ex.lib"));
                assert_eq!(kind, ResourceKind::String);
                assert_eq!(name, "lib_only");
                assert_eq!(entries.len(), 1);
                assert!(entries[0].file.ends_with("lib/src/main/res/values/strings.xml"));
            }
            other => panic!("cross-module string reference must resolve: {other:?}"),
        }
        let attr_byte = layout_text.find("lib_attr").unwrap();
        match resolve_android_xml_at(&idx, &layout, attr_byte) {
            Some(ResolvedTarget::AndroidResource {
                namespace, kind, ..
            }) => {
                assert_eq!(namespace.as_deref(), Some("com.ex.lib"));
                assert_eq!(kind, ResourceKind::Attr);
            }
            other => panic!("cross-module attr reference must resolve: {other:?}"),
        }
        // An explicit `@pkg:type/name` naming a workspace namespace is kept and resolves.
        let explicit_byte = layout_text.find("lib_explicit").unwrap();
        assert!(matches!(
            resolve_android_xml_at(&idx, &layout, explicit_byte),
            Some(ResolvedTarget::AndroidResource { namespace: Some(ref ns), .. }) if ns == "com.ex.lib"
        ));
        // A foreign package cannot resolve to this workspace and is not recorded.
        assert!(
            idx.android_res
                .references_to(None, ResourceKind::String, "foreign_only", false)
                .is_empty()
        );

        let refs = find_android_xml_references(&idx, &layout, string_byte, true);
        assert!(
            refs.iter()
                .any(|r| r.path.ends_with("values/strings.xml") && r.is_declaration),
            "declaration missing from references: {refs:?}"
        );
        assert!(
            refs.iter()
                .any(|r| r.path.ends_with("layout/main.xml") && !r.is_declaration),
            "layout usage missing from references: {refs:?}"
        );

        // prepareRename and rename must agree on the resolved cross-module identity.
        let (span, placeholder) =
            android_xml_rename_span(&idx, &layout, string_byte).expect("prepareRename");
        assert_eq!(placeholder, "lib_only");
        assert_eq!(
            &layout_text[span.start_byte as usize..span.end_byte as usize],
            "lib_only"
        );
        let (kind, name, ns) =
            android_resource_at_xml(&idx, &layout, string_byte).expect("rename target");
        assert_eq!(kind, ResourceKind::String);
        assert_eq!(name, "lib_only");
        assert_eq!(ns.as_deref(), Some("com.ex.lib"));
        let edits = plan_android_resource_rename(&idx, kind, &name, ns.as_deref(), "lib_renamed")
            .expect("cross-module rename");
        assert!(
            edits
                .iter()
                .any(|e| e.path.ends_with("values/strings.xml") && e.new_text == "lib_renamed"),
            "declaration not renamed: {edits:?}"
        );
        assert!(
            edits
                .iter()
                .any(|e| e.path.ends_with("layout/main.xml") && e.new_text == "lib_renamed"),
            "cross-module layout reference not renamed: {edits:?}"
        );
    }

    fn sifid_path(idx: &WorkspaceIndex, fid: FileId) -> PathBuf {
        idx.file(fid).path.clone()
    }

    /// #373: a secondary-constructor parameter, the primary-constructor property and another
    /// constructor's parameter are distinct symbols. Renaming the secondary parameter must
    /// never rewrite a named argument bound to the primary property.
    #[test]
    fn secondary_ctor_param_rename_does_not_touch_primary_ctor_named_arg() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/A.kt",
            "package p\nclass Person(name: String) {\n    constructor(name: Int) : this(name.toString())\n}\nfun probe() { Person(name = \"x\") }\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let file = idx.file(fid);
        let ctor_param = file
            .summary
            .occurrences
            .iter()
            .find(|o| {
                o.name == "name"
                    && o.kind == OccKind::DeclName
                    && o.enclosing_decl.is_some_and(|d| {
                        file.summary.decls[d as usize].kind == DeclKind::Constructor
                    })
            })
            .expect("secondary constructor parameter");
        let (line, col) = (ctor_param.span.start_line, ctor_param.span.start_col);
        let probe_line = 4;
        let refs = find_references(&idx, fid, line, col, true);
        assert!(
            !refs.iter().any(|r| r.span.start_line == probe_line),
            "secondary ctor param references must not include the primary-property named arg: {refs:?}"
        );
        match plan_rename(&idx, fid, line, col, "renamed") {
            Err(_) => {}
            Ok(edits) => assert!(
                !edits.iter().any(|e| e.span.start_line == probe_line),
                "rename rewrote the primary-property named arg: {edits:?}"
            ),
        }
    }

    /// Regression: implicit receiver scopes inside one lambda region are resolved once and
    /// reused. Every occurrence used to re-walk the file's locals and re-resolve the lambda
    /// receiver type, which dominated `references`/`completion` p95 on large Android modules.
    #[test]
    fn implicit_receiver_scope_is_memoized_per_region() {
        use crate::resolve::{
            ResolveSessionGuard, ResolveMode, enclosing_implicit_receiver_types,
            implicit_scope_cache_stats, reset_implicit_scope_cache_stats,
        };
        let calls: String = (0..8).map(|_| "        target()\n").collect();
        let src = format!(
            "package p\nclass Target {{ fun target() {{}} }}\nfun run(block: Target.() -> Unit) {{}}\nfun use() {{\n    run {{\n{calls}    }}\n}}\n"
        );
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src.as_str())]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/A.kt");
        let occurrences: Vec<_> = idx
            .file(fid)
            .summary
            .occurrences
            .iter()
            .filter(|o| o.name == "target" && o.kind == OccKind::Call)
            .collect();
        assert!(occurrences.len() >= 2, "expected the calls inside the lambda");
        let enclosing = occurrences[0]
            .enclosing_decl
            .expect("call inside a declaration");

        let _guard = ResolveSessionGuard::enter();
        reset_implicit_scope_cache_stats();
        let first = enclosing_implicit_receiver_types(
            &idx,
            fid,
            Some(enclosing),
            Some(occurrences[0].span.start_byte),
            ResolveMode::Strict,
        );
        assert!(
            !first.is_empty(),
            "the `Target.() -> Unit` lambda receiver must be in scope"
        );
        let second = enclosing_implicit_receiver_types(
            &idx,
            fid,
            Some(enclosing),
            Some(occurrences[1].span.start_byte),
            ResolveMode::Strict,
        );
        assert_eq!(first, second);
        let (computes, hits) = implicit_scope_cache_stats();
        assert_eq!(computes, 1, "scope recomputed instead of memoized");
        assert_eq!(hits, 1, "second occurrence in the region must hit the memo");
    }

    // ---- #489: findReferences module-cone pruning ----

    use knav_project::{
        ModelTier, ModuleDep, ModuleId, SourceSet, SourceSetKind, WorkspaceModel,
    };

    fn write_module_file(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    fn fixture_module(
        root: &Path,
        id: u32,
        name: &str,
        deps: &[(u32, bool)],
        with_test: bool,
    ) -> knav_project::ModuleInfo {
        let dir = root.join(name);
        let mut source_sets = vec![SourceSet {
            name: "main".to_string(),
            kind: SourceSetKind::Main,
            source_dirs: vec![dir.join("src/main/kotlin")],
            generated_dirs: Vec::new(),
            resource_dirs: Vec::new(),
            manifest: None,
            depends_on: Vec::new(),
        }];
        if with_test {
            source_sets.push(SourceSet {
                name: "test".to_string(),
                kind: SourceSetKind::Test,
                source_dirs: vec![dir.join("src/test/kotlin")],
                generated_dirs: Vec::new(),
                resource_dirs: Vec::new(),
                manifest: None,
                depends_on: Vec::new(),
            });
        }
        knav_project::ModuleInfo {
            id: ModuleId(id),
            gradle_path: format!(":{name}"),
            accessor_key: name.to_string(),
            dir,
            namespace: None,
            is_android: false,
            source_sets,
            deps: deps
                .iter()
                .map(|&(target, is_test)| ModuleDep {
                    target: ModuleId(target),
                    is_api: false,
                    is_test,
                })
                .collect(),
            libraries: Vec::new(),
            res_values: Vec::new(),
            build_config_fields: Vec::new(),
            view_binding: false,
            compose_resources_package: None,
            compose_resources_dirs: Vec::new(),
        }
    }

    fn fixture_model(
        root: &Path,
        tier: ModelTier,
        modules: Vec<knav_project::ModuleInfo>,
    ) -> WorkspaceModel {
        let mut model = WorkspaceModel {
            root: root.to_path_buf(),
            tier,
            modules,
            android_jar: None,
            android_sources_dir: None,
            jdk_home: None,
            global_libraries: Vec::new(),
            path_to_id: FxHashMap::default(),
            visible_modules: Vec::new(),
            module_ranks: Vec::new(),
            reverse_dependents: Vec::new(),
            all_reverse_dependents: Vec::new(),
            build_scripts: Vec::new(),
            version_catalogs: Vec::new(),
            artifact_resolution: Default::default(),
        };
        model.finalize_graphs();
        model
    }

    fn fixture_index(model: WorkspaceModel) -> WorkspaceIndex {
        WorkspaceIndex::build_from_model(
            model,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap()
    }

    fn rel_path(idx: &WorkspaceIndex, tmp: &tempfile::TempDir, fid: FileId) -> String {
        idx.file(fid)
            .path
            .strip_prefix(tmp.path())
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/")
    }

    fn target_decl_at(idx: &WorkspaceIndex, fid: FileId, name: &str) -> DeclId {
        let (line, col) = occ_pos(idx, fid, name, Some(OccKind::DeclName), 0);
        match resolve_at_with_mode(idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(d)) => d,
            other => panic!("expected a workspace declaration, got {other:?}"),
        }
    }

    fn candidate_paths(
        idx: &WorkspaceIndex,
        target: DeclId,
        tmp: &tempfile::TempDir,
    ) -> FxHashSet<String> {
        let mut ctx = RenameCtx::default();
        let scope = reference_search(&mut ctx, idx, target);
        scope
            .candidate_files
            .iter()
            .map(|&f| rel_path(idx, tmp, f))
            .collect()
    }

    /// #489 Part A: a public class in `featureA` may only be named from `featureA` (main + test)
    /// and `app` (which depends on it). `core` is a dependency, and `featureB..H` are unrelated:
    /// all eight mention the same simple name `UiState` but must not be scanned.
    #[test]
    fn find_references_prunes_to_reverse_dependent_module_cone() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        let names = [
            "app", "featureA", "core", "featureB", "featureC", "featureD", "featureE", "featureF",
            "featureG", "featureH",
        ];
        for (i, name) in names.iter().enumerate() {
            // `app` and `featureA` get purpose-built files below.
            if *name == "app" || *name == "featureA" {
                continue;
            }
            let pkg = name.to_ascii_lowercase();
            write_module_file(
                root,
                &format!("{name}/src/main/kotlin/com/example/{pkg}/State.kt"),
                &format!(
                    "package com.example.{pkg}\n\nclass UiState\n\nfun render{i}(s: UiState) = s\n"
                ),
            );
        }
        write_module_file(
            root,
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
            "package com.example.featurea\n\nclass UiState\n\nfun renderUi(s: UiState) = s\n",
        );
        write_module_file(
            root,
            "featureA/src/test/kotlin/com/example/featurea/UiStateTest.kt",
            "package com.example.featurea\n\nfun exerciseUi() {\n    val state = UiState()\n}\n",
        );
        write_module_file(
            root,
            "app/src/main/kotlin/com/example/app/App.kt",
            "package com.example.app\n\nimport com.example.featurea.UiState\n\nfun appRender(s: UiState) = s\n",
        );

        // app -> featureA -> core; featureB..H only depend on core.
        let modules = vec![
            fixture_module(root, 0, "app", &[(1, false)], false),
            fixture_module(root, 1, "featureA", &[(2, false)], true),
            fixture_module(root, 2, "core", &[], false),
            fixture_module(root, 3, "featureB", &[(2, false)], false),
            fixture_module(root, 4, "featureC", &[(2, false)], false),
            fixture_module(root, 5, "featureD", &[(2, false)], false),
            fixture_module(root, 6, "featureE", &[(2, false)], false),
            fixture_module(root, 7, "featureF", &[(2, false)], false),
            fixture_module(root, 8, "featureG", &[(2, false)], false),
            fixture_module(root, 9, "featureH", &[(2, false)], false),
        ];
        let idx = fixture_index(fixture_model(root, ModelTier::StaticZeroGradle, modules));

        // The fixture really does have every module in the `UiState` posting list.
        assert!(
            idx.ident_to_files.get("UiState").unwrap().len() >= names.len(),
            "fixture must mention UiState in all ten modules"
        );

        let fa = file_id(
            &idx,
            &tmp,
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
        );
        let target = target_decl_at(&idx, fa, "UiState");
        let visited = candidate_paths(&idx, target, &tmp);
        let expected: FxHashSet<String> = [
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
            "featureA/src/test/kotlin/com/example/featurea/UiStateTest.kt",
            "app/src/main/kotlin/com/example/app/App.kt",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            visited, expected,
            "only featureA (main+test) and app may be scanned"
        );
        for pruned in [
            "core", "featureB", "featureC", "featureD", "featureE", "featureF", "featureG",
            "featureH",
        ] {
            assert!(
                !visited.iter().any(|p| p.contains(&format!("/{pruned}/"))),
                "{pruned} must be pruned: {visited:?}"
            );
        }

        let (line, col) = occ_pos(&idx, fa, "UiState", Some(OccKind::DeclName), 0);
        let refs = find_references(&idx, fa, line, col, true);
        let touched: FxHashSet<String> = refs
            .iter()
            .filter_map(|r| r.file_id)
            .map(|f| rel_path(&idx, &tmp, f))
            .collect();
        assert_eq!(
            touched, expected,
            "references must be found in every kept file"
        );
    }

    /// #489 guardrail: `StaticZeroGradle` discovery can miss dependencies declared by dynamic
    /// Gradle scripts, so a candidate file that imports the family's package is kept even when
    /// the graph does not link it. With a complete `GradleJson` model the same file is pruned.
    #[test]
    fn static_zero_gradle_keeps_importing_file_outside_the_cone() {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        write_module_file(
            root,
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
            "package com.example.featurea\n\nclass UiState\n",
        );
        write_module_file(
            root,
            "app/src/main/kotlin/com/example/app/App.kt",
            "package com.example.app\n\nimport com.example.featurea.UiState\n\nfun appRender(s: UiState) = s\n",
        );
        // `orphan` imports featureA but the (incomplete) graph records no dependency on it.
        write_module_file(
            root,
            "orphan/src/main/kotlin/com/example/orphan/Orphan.kt",
            "package com.example.orphan\n\nimport com.example.featurea.UiState\n\nfun orphanRender(s: UiState) = s\n",
        );
        let modules = |root: &Path| {
            vec![
                fixture_module(root, 0, "featureA", &[], false),
                fixture_module(root, 1, "app", &[(0, false)], false),
                fixture_module(root, 2, "orphan", &[], false),
            ]
        };

        let static_idx = fixture_index(fixture_model(
            root,
            ModelTier::StaticZeroGradle,
            modules(root),
        ));
        let fa = file_id(
            &static_idx,
            &tmp,
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
        );
        let target = target_decl_at(&static_idx, fa, "UiState");
        assert!(
            candidate_paths(&static_idx, target, &tmp)
                .iter()
                .any(|p| p.contains("/orphan/")),
            "import-based fallback must keep the unlinked importer"
        );
        let (line, col) = occ_pos(&static_idx, fa, "UiState", Some(OccKind::DeclName), 0);
        let refs = find_references(&static_idx, fa, line, col, true);
        assert!(
            refs.iter()
                .any(|r| r.path.to_string_lossy().contains("/orphan/")),
            "the orphan importer's reference must survive the fallback: {refs:?}"
        );

        let json_idx = fixture_index(fixture_model(root, ModelTier::GradleJson, modules(root)));
        let fa = file_id(
            &json_idx,
            &tmp,
            "featureA/src/main/kotlin/com/example/featurea/State.kt",
        );
        let target = target_decl_at(&json_idx, fa, "UiState");
        assert!(
            !candidate_paths(&json_idx, target, &tmp)
                .iter()
                .any(|p| p.contains("/orphan/")),
            "a complete exported graph prunes the unlinked importer"
        );
    }
    /// Resolve `name` at its `nth` occurrence of `kind` in Strict mode and return the decl id.
    fn strict_decl_at(
        idx: &WorkspaceIndex,
        fid: FileId,
        name: &str,
        kind: OccKind,
        nth: usize,
    ) -> DeclId {
        let (line, col) = occ_pos(idx, fid, name, Some(kind), nth);
        match resolve_at_with_mode(idx, fid, line, col, ResolveMode::Strict) {
            Some(ResolvedTarget::WorkspaceDecl(d)) => d,
            other => panic!("`{name}` did not resolve in Strict mode: {other:?}"),
        }
    }

    /// #495: a fluent call segment must be looked up with its real arity. `HttpUrl.Builder` has
    /// both `var host: String?` and `fun host(host: String): Builder`; binding the property makes
    /// the rest of the chain (`port(...)`, `build()`) unresolvable in Strict mode.
    #[test]
    fn chain_call_segment_prefers_function_over_same_named_property() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/HttpUrl.kt",
            "package p\n\nclass HttpUrl {\n  class Builder {\n    var scheme: String? = null\n    fun scheme(scheme: String): Builder = this\n    var host: String? = null\n    fun host(host: String): Builder = this\n    var port: Int = -1\n    fun port(port: Int): Builder = this\n    fun build(): HttpUrl = HttpUrl()\n  }\n}\n\nval url: HttpUrl = HttpUrl.Builder().scheme(\"https\").host(\"x\").port(8080).build()\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/HttpUrl.kt");
        let d = strict_decl_at(&idx, fid, "build", OccKind::MemberCall, 0);
        let decl = idx.decl(d);
        assert_eq!(decl.name, "build");
        assert_eq!(decl.kind, DeclKind::Function, "must bind the called function, not a property");
    }

    /// #495: same shape inside a constructor delegation - `Builder.headers` is both a property
    /// and a function, and the one-argument call must bind the function.
    #[test]
    fn constructor_delegation_chain_call_uses_argument_arity() {
        let (tmp, idx) = build_single_file(&[(
            "app/src/main/kotlin/p/MockResponse.kt",
            "package p\n\nclass MockResponse {\n  constructor() : this(Builder().code(200).headers(emptyList()).body(\"x\"))\n  private constructor(b: Builder) {}\n  class Builder {\n    val headers: List<String> = emptyList()\n    fun code(code: Int): Builder = this\n    fun headers(headers: List<String>): Builder = this\n    fun body(body: String): Builder = this\n  }\n}\n",
        )]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/MockResponse.kt");
        let d = strict_decl_at(&idx, fid, "headers", OccKind::MemberCall, 0);
        let decl = idx.decl(d);
        assert_eq!(decl.name, "headers");
        assert_eq!(decl.kind, DeclKind::Function, "must bind the called function, not a property");
    }


    /// A named argument of an annotation constructor/element is a reference to that
    /// parameter, for both Kotlin (`annotation class`) and Java (`@interface`) annotations.
    #[test]
    fn annotation_named_argument_is_a_reference_to_the_annotation_parameter() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Ann.kt",
                "package p\n\nannotation class KAnn(val entity: KClass<*>)\n\nclass SomeType\n\n@KAnn(entity = SomeType::class)\nfun kuse() {}\n",
            ),
            (
                "app/src/main/java/p/JAnn.java",
                "package p;\n\npublic @interface JAnn {\n    Class<?> entity();\n}\n",
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                "package p\n\n@JAnn(entity = SomeType::class)\nfun juse() {}\n",
            ),
        ]);
        let kfid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Ann.kt");
        let jfid = file_id(&idx, &tmp, "app/src/main/java/p/JAnn.java");
        let ufid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Use.kt");

        let kparam = strict_decl_at(&idx, kfid, "entity", OccKind::DeclName, 0);
        let krefs = find_references_for_decl(&idx, kparam, true);
        let (kline, kcol) = occ_pos(&idx, kfid, "entity", Some(OccKind::NamedArg), 0);
        assert!(
            krefs
                .iter()
                .any(|r| r.file_id == Some(kfid)
                    && r.span.start_line == kline
                    && r.span.start_col == kcol),
            "Kotlin annotation named argument missing from the parameter family: {krefs:?}"
        );

        let jparam = strict_decl_at(&idx, jfid, "entity", OccKind::DeclName, 0);
        let jrefs = find_references_for_decl(&idx, jparam, true);
        let (jline, jcol) = occ_pos(&idx, ufid, "entity", Some(OccKind::NamedArg), 0);
        assert!(
            jrefs
                .iter()
                .any(|r| r.file_id == Some(ufid)
                    && r.span.start_line == jline
                    && r.span.start_col == jcol),
            "Java annotation named argument missing from the element family: {jrefs:?}"
        );
    }

    /// A nested subtype is referenced through both spellings: the qualified `Outer.Inner`
    /// (keeping `Outer` itself in its own family) and the imported bare `Inner`.
    #[test]
    fn nested_subtype_references_cover_qualified_and_imported_spellings() {
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/Outer.kt",
                "package p\n\nsealed interface Outer {\n  class Inner : Outer\n}\n",
            ),
            (
                "app/src/main/kotlin/p/Imported.kt",
                "package q\n\nimport p.Outer.Inner\n\nfun imported(x: Inner) {}\n",
            ),
            (
                "app/src/main/kotlin/p/Qualified.kt",
                "package p\n\nimport p.Outer\n\nfun qualified(x: Outer.Inner) {\n  val y = Outer.Inner()\n  when (x) {\n    is Outer.Inner -> {}\n    else -> {}\n  }\n  println(y)\n}\n",
            ),
        ]);
        let ofid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Outer.kt");
        let ifid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Imported.kt");
        let qfid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Qualified.kt");

        let inner = strict_decl_at(&idx, ofid, "Inner", OccKind::DeclName, 0);
        let inner_refs = find_references_for_decl(&idx, inner, true);
        let has = |file: FileId, name: &str, kind: OccKind, nth: usize| {
            let (line, col) = occ_pos(&idx, file, name, Some(kind), nth);
            inner_refs
                .iter()
                .any(|r| r.file_id == Some(file) && r.span.start_line == line && r.span.start_col == col)
        };
        assert!(has(ifid, "Inner", OccKind::TypeRef, 0), "imported spelling missing");
        assert!(has(qfid, "Inner", OccKind::TypeRef, 0), "qualified type position missing");
        assert!(has(qfid, "Inner", OccKind::MemberCall, 0), "qualified constructor missing");

        // The outer type must stay in its own family at every `Outer.Inner` qualifier.
        let outer = strict_decl_at(&idx, ofid, "Outer", OccKind::DeclName, 0);
        let outer_refs = find_references_for_decl(&idx, outer, true);
        let (line, col) = occ_pos(&idx, qfid, "Outer", Some(OccKind::TypeRef), 1);
        assert!(
            outer_refs
                .iter()
                .any(|r| r.file_id == Some(qfid) && r.span.start_line == line && r.span.start_col == col),
            "outer type missing from the nested reference family"
        );
    }

    /// `map`/`filter`/... also exist as generic members on non-collection receivers
    /// (`Provider<T>.map((T) -> R)`). Their absence of an element type must not abort the
    /// lambda-parameter inference: resolve the callee and use its function parameter type.
    #[test]
    fn generic_non_collection_map_types_its_lambda_parameter() {
        let (tmp, mut idx) = build_single_file(&[
            (
                "app/src/main/kotlin/p/VersionInfo.kt",
                "package p\n\nclass VersionInfo(val versionCode: Int)\n",
            ),
            (
                "app/src/main/kotlin/p/Use.kt",
                "package p\n\nfun use(provider: Provider<VersionInfo>) {\n  val mapped = provider.map { it.versionCode }\n}\n",
            ),
        ]);
        let mut cls = mk_binary_class(
            "p.Provider",
            BinaryClassKind::Interface,
            vec![mk_binary_member(
                "map",
                true,
                &[("transform", "Function1<T, R>")],
                &[],
                "Provider<R>",
            )],
        );
        cls.type_params = vec!["T".into()];
        add_binary_classes(&mut idx, vec![cls]);
        let fid = file_id(&idx, &tmp, "app/src/main/kotlin/p/Use.kt");
        let d = strict_decl_at(&idx, fid, "versionCode", OccKind::MemberAccess, 0);
        assert_eq!(idx.decl(d).name, "versionCode");
        assert_eq!(idx.decl(d).kind, DeclKind::Property);
    }
}

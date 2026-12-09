use crate::completion::{
    KOTLIN_DEFAULT_IMPORT_PACKAGES, compute_import_anchor, is_ident_byte,
    is_inside_comment_or_plain_string, line_col_to_byte,
};
use crate::resolve::{
    ResolveMode, ResolvedTarget, is_decl_visible_from, resolve_occurrence_with_mode,
    resolve_type_target_with_mode,
};
use crate::types::TypeExpr;
use knav_binary::{BinaryClassKind, format_binary_type_display};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, OccKind, SourceLanguage, Visibility};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone)]
pub struct CodeActionEdit {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
}

#[derive(Debug, Clone)]
pub struct CodeActionSuggestion {
    pub title: String,
    pub is_quickfix: bool,
    pub is_preferred: bool,
    pub edits: Vec<CodeActionEdit>,
}

/// Compute LSP `textDocument/codeAction` quick-fixes at `(line, utf8_col)` (0-based):
/// 1. `Import <fqn>` for unresolved symbols (workspace decls, binary classes, binary FileFacade functions/extensions)
/// 2. `Implement missing members (N)` on classes/objects inheriting unimplemented interface/abstract members
pub fn code_actions_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
) -> Vec<CodeActionSuggestion> {
    let Some(file) = idx.get_file(file_id) else {
        return Vec::new();
    };
    let mut actions = Vec::new();

    collect_auto_import_actions(idx, file_id, source_text, line, utf8_col, &mut actions);
    collect_implement_members_action(idx, file_id, source_text, line, utf8_col, &mut actions);

    // Deduplicate identical titles
    let mut seen = FxHashSet::default();
    actions.retain(|a| seen.insert(a.title.clone()));
    let _ = file;
    actions
}

fn collect_auto_import_actions(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
    out: &mut Vec<CodeActionSuggestion>,
) {
    let file = idx.file(file_id);
    let cursor_byte = line_col_to_byte(source_text, line, utf8_col);

    // Never offer import quick-fixes inside comments or plain string literals.
    if is_inside_comment_or_plain_string(source_text, cursor_byte, file.summary.language) {
        return;
    }

    // Check occurrence at cursor (skip declarations & import paths)
    let occ_opt = file.summary.occurrence_at(line, utf8_col).map(|(_, o)| o);
    if let Some(occ) = occ_opt {
        if matches!(
            occ.kind,
            OccKind::DeclName | OccKind::ImportRef | OccKind::NamedArg
        ) {
            return;
        }
        // Already strictly resolved -> no import needed!
        if resolve_occurrence_with_mode(idx, file_id, occ, ResolveMode::Strict).is_some() {
            return;
        }
    }

    let (ident, is_member_ext, enclosing) = if let Some(occ) = occ_opt {
        (
            occ.name.clone(),
            matches!(occ.kind, OccKind::MemberCall | OccKind::MemberAccess),
            occ.enclosing_decl,
        )
    } else {
        let Some(id) = ident_under_cursor(source_text, cursor_byte) else {
            return;
        };
        (id, false, None)
    };

    if ident.len() < 2 {
        return;
    }

    let anchor = compute_import_anchor(source_text, file.summary.language);
    let semi = if anchor.is_java { ";" } else { "" };
    let leading = if anchor.leading_blank { "\n" } else { "" };

    let mut candidate_fqns: Vec<(u32, String)> = Vec::new();
    let mut seen_fqns: FxHashSet<String> = FxHashSet::default();

    // 1. Workspace declarations matching `ident`
    if let Some(decls) = idx.name_to_decls.get(&ident) {
        let from_mod = file.module_id;
        for &did in decls {
            if !is_decl_visible_from(idx, file_id, enclosing, did) {
                continue;
            }
            let d = idx.decl(did);
            if d.parent_idx.is_some() && !d.kind.is_type() {
                continue;
            }
            if is_member_ext && d.receiver_type.is_none() {
                continue;
            }
            if !is_member_ext && d.receiver_type.is_some() {
                continue;
            }
            if needs_import(idx, file_id, &d.fqn) && seen_fqns.insert(d.fqn.clone()) {
                let rank = idx
                    .project
                    .module_rank(from_mod, idx.file(did.file).module_id);
                candidate_fqns.push((rank, d.fqn.clone()));
            }
        }
    }

    // 2. Binary classes matching `ident` (unless this is a `.ext()` member call)
    if !is_member_ext {
        for cls in idx.binary.lookup_simple(&ident) {
            if cls.kind == BinaryClassKind::FileFacade || cls.simple_name.contains('$') {
                continue;
            }
            if needs_import(idx, file_id, &cls.fqn) && seen_fqns.insert(cls.fqn.clone()) {
                candidate_fqns.push((100, cls.fqn.clone()));
            }
        }
    }

    // 3. Binary FileFacade top-level / extension functions & properties
    if file.summary.language == SourceLanguage::Kotlin {
        for (cls, mem) in idx.binary.lookup_facade_by_name(&ident) {
            if is_member_ext && mem.receiver_type.is_none() {
                continue;
            }
            if !is_member_ext && mem.receiver_type.is_some() {
                continue;
            }
            let fqn = format!("{}.{}", cls.package, mem.name);
            if needs_import(idx, file_id, &fqn) && seen_fqns.insert(fqn.clone()) {
                let rank = if cls.package.starts_with("androidx.compose.") {
                    80
                } else {
                    110
                };
                candidate_fqns.push((rank, fqn));
            }
        }
    }

    candidate_fqns.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let total = candidate_fqns.len();
    for (idx_pos, (_, fqn)) in candidate_fqns.into_iter().take(6).enumerate() {
        out.push(CodeActionSuggestion {
            title: format!("Import {fqn}"),
            is_quickfix: true,
            is_preferred: idx_pos == 0 && total == 1,
            edits: vec![CodeActionEdit {
                start_line: anchor.insert_line,
                start_col: 0,
                end_line: anchor.insert_line,
                end_col: 0,
                new_text: format!("{leading}import {fqn}{semi}\n"),
            }],
        });
    }
}

fn collect_implement_members_action(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
    out: &mut Vec<CodeActionSuggestion>,
) {
    let file = idx.file(file_id);
    if file.summary.language != SourceLanguage::Kotlin {
        return;
    }
    let cursor_byte = line_col_to_byte(source_text, line, utf8_col);

    // Find a concrete class or object declaration whose header line (or body) encloses the cursor
    let target_did = file
        .summary
        .decls
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            matches!(d.kind, DeclKind::Class | DeclKind::Object)
                && !d.modifiers.is_abstract
                && !d.supertypes.is_empty()
                && d.full_span.start_byte <= cursor_byte
                && cursor_byte <= d.full_span.end_byte
        })
        .min_by_key(|(_, d)| d.full_span.len())
        .map(|(i, _)| DeclId {
            file: file_id,
            idx: i as u32,
        });

    let Some(cls_did) = target_did else {
        return;
    };
    let cls_decl = idx.decl(cls_did);

    // Already-declared members on `cls_did` (keyed by (name, is_fn, arity) so distinct-arity overloads are preserved)
    let mut implemented: FxHashSet<(String, bool, usize)> = FxHashSet::default();
    for &mid in idx.members_of(cls_did) {
        let md = idx.decl(mid);
        if matches!(
            md.kind,
            DeclKind::Function | DeclKind::Property | DeclKind::Field
        ) {
            let is_fn = md.kind == DeclKind::Function;
            implemented.insert((
                md.name.clone(),
                is_fn,
                if is_fn { md.params.len() } else { 0 },
            ));
        }
    }

    let mut file_text_cache: FxHashMap<FileId, Option<String>> = FxHashMap::default();
    file_text_cache.insert(file_id, Some(source_text.to_string()));

    let mut visited_ws: FxHashSet<DeclId> = FxHashSet::from_iter([cls_did]);
    let mut visited_bin: FxHashSet<String> = FxHashSet::default();
    let mut ws_queue: std::collections::VecDeque<(DeclId, Vec<(String, String)>)> =
        std::collections::VecDeque::new();
    let mut bin_queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();

    for sup in supertype_exprs_with_args(idx, cls_did, &mut file_text_cache) {
        let ty = TypeExpr::parse(&sup);
        match resolve_type_target_with_mode(
            idx,
            file_id,
            &ty.base,
            cls_decl.parent_idx,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(sdid)) => {
                let subst = build_type_subst(idx.decl(sdid), &ty.args);
                ws_queue.push_back((sdid, subst));
            }
            Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push_back(fqn),
            _ => {}
        }
    }

    // Walk workspace supertypes in BFS order, recording concrete implementations from superclasses
    // BEFORE emitting missing abstract/interface stubs!
    let mut ws_supers_ordered: Vec<(DeclId, Vec<(String, String)>)> = Vec::new();
    while let Some((curr, subst)) = ws_queue.pop_front() {
        if !visited_ws.insert(curr) {
            continue;
        }
        let cd = idx.decl(curr);
        // Any concrete (non-abstract) member on a superclass (Class/Object) is already inherited!
        if matches!(cd.kind, DeclKind::Class | DeclKind::Object) {
            for &mid in idx.members_of(curr) {
                let md = idx.decl(mid);
                if matches!(
                    md.kind,
                    DeclKind::Function | DeclKind::Property | DeclKind::Field
                ) && !md.modifiers.is_abstract
                    && !md.modifiers.is_static
                    && md.receiver_type.is_none()
                    && !matches!(md.visibility, Visibility::Private)
                {
                    let is_fn = md.kind == DeclKind::Function;
                    implemented.insert((
                        md.name.clone(),
                        is_fn,
                        if is_fn { md.params.len() } else { 0 },
                    ));
                }
            }
        }
        for sup in supertype_exprs_with_args(idx, curr, &mut file_text_cache) {
            let ty = TypeExpr::parse(&sup);
            match resolve_type_target_with_mode(
                idx,
                curr.file,
                &ty.base,
                cd.parent_idx,
                ResolveMode::Lenient,
            ) {
                Some(ResolvedTarget::WorkspaceDecl(sdid)) => {
                    let next_raw = build_type_subst(idx.decl(sdid), &ty.args);
                    let composed = next_raw
                        .into_iter()
                        .map(|(k, v)| (k, TypeExpr::parse(&v).substitute(&subst).format()))
                        .collect();
                    ws_queue.push_back((sdid, composed));
                }
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push_back(fqn),
                _ => {}
            }
        }
        ws_supers_ordered.push((curr, subst));
    }

    let mut stubs: Vec<String> = Vec::new();
    let mut seen_stubs: FxHashSet<(String, bool, usize)> = FxHashSet::default();

    // 1. Workspace interfaces & abstract superclasses
    for (curr, subst) in ws_supers_ordered {
        let cd = idx.decl(curr);
        let is_iface = cd.kind == DeclKind::Interface;
        for &mid in idx.members_of(curr) {
            let md = idx.decl(mid);
            let is_fn = md.kind == DeclKind::Function;
            let is_prop = md.kind == DeclKind::Property;
            if (!is_fn && !is_prop) || md.receiver_type.is_some() || md.modifiers.is_static {
                continue;
            }
            if matches!(md.visibility, Visibility::Private) {
                continue;
            }
            // Skip concrete superclass members and Kotlin interface members that already have a default body!
            let needs_impl = md.modifiers.is_abstract
                || (is_iface && !workspace_member_has_default_body(idx, mid, &mut file_text_cache));
            if !needs_impl {
                continue;
            }
            let key = (
                md.name.clone(),
                is_fn,
                if is_fn { md.params.len() } else { 0 },
            );
            if implemented.contains(&key) || !seen_stubs.insert(key) {
                continue;
            }
            let comp = if md.modifiers.is_composable {
                "    @Composable\n"
            } else {
                ""
            };
            if is_fn {
                let susp = if md.modifiers.is_suspend {
                    "suspend "
                } else {
                    ""
                };
                let params_str = md
                    .params
                    .iter()
                    .map(|p| {
                        let raw_ty = p.type_ref.as_deref().unwrap_or("Any");
                        let ty = if subst.is_empty() {
                            raw_ty.to_string()
                        } else {
                            TypeExpr::parse(raw_ty).substitute(&subst).format()
                        };
                        format!("{}: {ty}", p.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_str = md
                    .return_type
                    .as_deref()
                    .map(|r| {
                        if subst.is_empty() {
                            r.to_string()
                        } else {
                            TypeExpr::parse(r).substitute(&subst).format()
                        }
                    })
                    .filter(|r| r != "Unit")
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default();
                stubs.push(format!(
                    "{comp}    override {susp}fun {}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                    md.name
                ));
            } else {
                let kw = if md.modifiers.is_mutable {
                    "var"
                } else {
                    "val"
                };
                let raw_ty = md.return_type.as_deref().unwrap_or("Any");
                let ty = if subst.is_empty() {
                    raw_ty.to_string()
                } else {
                    TypeExpr::parse(raw_ty).substitute(&subst).format()
                };
                stubs.push(format!(
                    "{comp}    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
                    md.name
                ));
            }
        }
    }

    // 2. Binary interfaces (e.g. `Runnable`, `Closeable`, `Comparator`)
    while let Some(fqn) = bin_queue.pop_front() {
        if !visited_bin.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        if cls.kind == BinaryClassKind::Interface {
            for m in &cls.members {
                if m.is_static() || m.receiver_type.is_some() {
                    continue;
                }
                if matches!(
                    &*m.name,
                    "equals"
                        | "hashCode"
                        | "toString"
                        | "wait"
                        | "notify"
                        | "notifyAll"
                        | "getClass"
                ) {
                    continue;
                }
                let arity = if m.is_method() {
                    m.param_types().len()
                } else {
                    0
                };
                let key = (m.name.to_string(), m.is_method(), arity);
                if implemented.contains(&key) || !seen_stubs.insert(key) {
                    continue;
                }
                let comp = if m.is_composable() {
                    "    @Composable\n"
                } else {
                    ""
                };
                if m.is_method() {
                    let susp = if m.is_suspend() { "suspend " } else { "" };
                    let pnames = m.param_names();
                    let params_str = m
                        .param_types()
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let short_ty = format_binary_type_display(ty);
                            let pname = pnames
                                .get(i)
                                .filter(|n| !n.is_empty())
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("p{i}"));
                            format!("{pname}: {short_ty}")
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    let ret_short = format_binary_type_display(&m.return_type);
                    let ret_str = if ret_short == "Unit" || ret_short == "Void" {
                        String::new()
                    } else {
                        format!(": {ret_short}")
                    };
                    stubs.push(format!(
                        "{comp}    override {susp}fun {}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                        m.name
                    ));
                } else {
                    let kw = if m.is_mutable() { "var" } else { "val" };
                    let ty = format_binary_type_display(&m.return_type);
                    stubs.push(format!(
                        "{comp}    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
                        m.name
                    ));
                }
            }
        }
        if let Some(ref sup) = cls.super_fqn {
            bin_queue.push_back(sup.clone());
        }
        for iface in &cls.interfaces {
            bin_queue.push_back(iface.clone());
        }
    }

    if stubs.is_empty() {
        return;
    }

    let cls_end_byte = (cls_decl.full_span.end_byte as usize).min(source_text.len());
    let cls_start_byte = (cls_decl.full_span.start_byte as usize).min(cls_end_byte);
    let cls_slice = &source_text[cls_start_byte..cls_end_byte];

    // Only match a top-level class body `{ ... }` AFTER the header/constructor/supertypes so a
    // default-lambda primary constructor (`class Foo(val cb: () -> Unit = {}) : Bar`) is NEVER corrupted!
    let edit = if let Some((_, rel_close)) = find_top_level_body_braces(cls_slice) {
        let insert_byte = cls_start_byte + rel_close;
        let (ins_line, ins_col) = byte_to_line_col(source_text, insert_byte);
        let prefix_nl = if insert_byte > 0 && source_text.as_bytes()[insert_byte - 1] != b'\n' {
            "\n"
        } else {
            ""
        };
        CodeActionEdit {
            start_line: ins_line,
            start_col: ins_col,
            end_line: ins_line,
            end_col: ins_col,
            new_text: format!("{prefix_nl}{}\n", stubs.join("\n\n")),
        }
    } else {
        // Class has no `{}` body yet (`class Foo : Bar`) -> append body!
        let (ins_line, ins_col) = byte_to_line_col(source_text, cls_end_byte);
        CodeActionEdit {
            start_line: ins_line,
            start_col: ins_col,
            end_line: ins_line,
            end_col: ins_col,
            new_text: format!(" {{\n{}\n}}", stubs.join("\n\n")),
        }
    };

    out.push(CodeActionSuggestion {
        title: format!("Implement missing members ({})", stubs.len()),
        is_quickfix: true,
        is_preferred: true,
        edits: vec![edit],
    });
}

fn build_type_subst(decl: &knav_syntax::DeclSummary, args: &[String]) -> Vec<(String, String)> {
    let mut map = Vec::new();
    for (tp, arg) in decl.type_params.iter().zip(args.iter()) {
        let name = tp.split(':').next().unwrap_or(tp).trim();
        if !name.is_empty() {
            map.push((name.to_string(), arg.clone()));
        }
    }
    map
}

/// Returns `(open_brace_rel, close_brace_rel)` for a top-level `{ ... }` class body in `cls_slice`,
/// skipping any `{}` nested inside primary constructor parentheses `(...)`, `<...>`, strings, or comments.
fn find_top_level_body_braces(cls_slice: &str) -> Option<(usize, usize)> {
    let bytes = cls_slice.as_bytes();
    let mut i = 0usize;
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut db = 0i32;
    let mut in_str = false;
    let mut in_char = false;
    let mut in_line_comment = false;
    let mut block_depth = 0u32;
    let mut open_pos: Option<usize> = None;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_depth > 0 {
            if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_str {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if in_char {
            if b == b'\\' {
                i += 2;
                continue;
            }
            if b == b'\'' {
                in_char = false;
            }
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() {
            if bytes[i + 1] == b'/' {
                in_line_comment = true;
                i += 2;
                continue;
            }
            if bytes[i + 1] == b'*' {
                block_depth = 1;
                i += 2;
                continue;
            }
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_char = true,
            b'(' if open_pos.is_none() => dp += 1,
            b')' if open_pos.is_none() => dp = (dp - 1).max(0),
            b'<' if open_pos.is_none() && dp == 0 => da += 1,
            b'>' if open_pos.is_none() && dp == 0 => da = (da - 1).max(0),
            b'{' if dp == 0 && da == 0 => {
                if open_pos.is_none() {
                    open_pos = Some(i);
                }
                db += 1;
            }
            b'}' if open_pos.is_some() => {
                db -= 1;
                if db == 0 {
                    return open_pos.map(|op| (op, i));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extracts raw supertype expressions (preserving generic arguments like `Greeter<String>`)
/// from a declaration's source header, falling back to `decl.supertypes` if source is unavailable.
pub(crate) fn supertype_exprs_with_args(
    idx: &WorkspaceIndex,
    did: DeclId,
    cache: &mut FxHashMap<FileId, Option<String>>,
) -> Vec<String> {
    let decl = idx.decl(did);
    if decl.supertypes.is_empty() {
        return Vec::new();
    }
    let lang = idx.file(did.file).summary.language;
    let text_opt = cache
        .entry(did.file)
        .or_insert_with(|| std::fs::read_to_string(&idx.file(did.file).path).ok());
    let Some(text) = text_opt.as_deref() else {
        return decl.supertypes.clone();
    };
    let s = (decl.full_span.start_byte as usize).min(text.len());
    let e = (decl.full_span.end_byte as usize).min(text.len());
    let extracted = extract_header_supertypes(&text[s..e], lang);
    if extracted.is_empty() {
        return decl.supertypes.clone();
    }
    decl.supertypes
        .iter()
        .map(|bare| {
            let bare_base = TypeExpr::parse(bare).base;
            extracted
                .iter()
                .find(|raw| TypeExpr::parse(raw).base == bare_base)
                .cloned()
                .unwrap_or_else(|| bare.clone())
        })
        .collect()
}

fn extract_header_supertypes(slice: &str, lang: SourceLanguage) -> Vec<String> {
    let header_end = find_top_level_body_braces(slice)
        .map(|(open, _)| open)
        .unwrap_or(slice.len());
    let header = &slice[..header_end];
    let hbytes = header.as_bytes();

    if lang == SourceLanguage::Kotlin {
        let mut i = 0usize;
        let mut dp = 0i32;
        let mut da = 0i32;
        let mut in_str = false;
        let mut in_char = false;
        let mut in_line_comment = false;
        let mut block_depth = 0i32;
        let mut colon_pos = None;
        while i < hbytes.len() {
            let b = hbytes[i];
            if in_line_comment {
                if b == b'\n' {
                    in_line_comment = false;
                }
                i += 1;
                continue;
            }
            if block_depth > 0 {
                if b == b'/' && i + 1 < hbytes.len() && hbytes[i + 1] == b'*' {
                    block_depth += 1;
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < hbytes.len() && hbytes[i + 1] == b'/' {
                    block_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if in_str {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'"' {
                    in_str = false;
                }
                i += 1;
                continue;
            }
            if in_char {
                if b == b'\\' {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    in_char = false;
                }
                i += 1;
                continue;
            }
            if b == b'/' && i + 1 < hbytes.len() {
                if hbytes[i + 1] == b'/' {
                    in_line_comment = true;
                    i += 2;
                    continue;
                }
                if hbytes[i + 1] == b'*' {
                    block_depth = 1;
                    i += 2;
                    continue;
                }
            }
            match b {
                b'"' => in_str = true,
                b'\'' => in_char = true,
                b'(' => dp += 1,
                b')' => dp = (dp - 1).max(0),
                b'<' if dp == 0 => da += 1,
                b'>' if dp == 0 => da = (da - 1).max(0),
                b':' if dp == 0 && da == 0 => {
                    colon_pos = Some(i + 1);
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let Some(start) = colon_pos else {
            return Vec::new();
        };
        let list_raw = &header[start..];
        let list_str = truncate_at_top_level_keyword(list_raw, "where");
        split_top_level_commas(list_str)
            .into_iter()
            .filter_map(|entry| {
                let entry = truncate_at_top_level_keyword(entry, "by");
                let cleaned = strip_top_level_call_args(entry).trim();
                if cleaned.is_empty() {
                    None
                } else {
                    Some(cleaned.to_string())
                }
            })
            .collect()
    } else {
        let mut out = Vec::new();
        for kw in ["extends", "implements"] {
            if let Some(pos) = find_top_level_keyword(header, kw) {
                let rest = &header[pos + kw.len()..];
                let seg = if kw == "extends" {
                    truncate_at_top_level_keyword(rest, "implements")
                } else {
                    rest
                };
                let seg = truncate_at_top_level_keyword(seg, "permits");
                for entry in split_top_level_commas(seg) {
                    let cleaned = entry.trim();
                    if !cleaned.is_empty() {
                        out.push(cleaned.to_string());
                    }
                }
            }
        }
        out
    }
}

fn find_top_level_keyword(s: &str, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kbytes = kw.as_bytes();
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut i = 0usize;
    while i + kbytes.len() <= bytes.len() {
        match bytes[i] {
            b'(' => dp += 1,
            b')' => dp = (dp - 1).max(0),
            b'<' => da += 1,
            b'>' => da = (da - 1).max(0),
            _ if dp == 0 && da == 0 && &bytes[i..i + kbytes.len()] == kbytes => {
                let prev_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
                let next_ok =
                    i + kbytes.len() == bytes.len() || !is_ident_byte(bytes[i + kbytes.len()]);
                if prev_ok && next_ok {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn truncate_at_top_level_keyword<'a>(s: &'a str, kw: &str) -> &'a str {
    find_top_level_keyword(s, kw).map(|p| &s[..p]).unwrap_or(s)
}

fn split_top_level_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut start = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => dp += 1,
            b')' => dp = (dp - 1).max(0),
            b'<' => da += 1,
            b'>' => da = (da - 1).max(0),
            b',' if dp == 0 && da == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= s.len() {
        out.push(&s[start..]);
    }
    out
}

fn strip_top_level_call_args(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut da = 0i32;
    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'<' => da += 1,
            b'>' => da = (da - 1).max(0),
            b'(' if da == 0 => return &s[..i],
            _ => {}
        }
    }
    s
}

/// Checks whether a Kotlin interface member has a default implementation (`{ ... }`, `= expr`, or `get()`).
fn workspace_member_has_default_body(
    idx: &WorkspaceIndex,
    mid: DeclId,
    cache: &mut FxHashMap<FileId, Option<String>>,
) -> bool {
    let md = idx.decl(mid);
    if md.init_hint.is_some() {
        return true;
    }
    let text_opt = cache
        .entry(mid.file)
        .or_insert_with(|| std::fs::read_to_string(&idx.file(mid.file).path).ok());
    let Some(text) = text_opt.as_deref() else {
        return false;
    };
    let s = (md.full_span.start_byte as usize).min(text.len());
    let e = (md.full_span.end_byte as usize).min(text.len());
    let slice = &text[s..e];
    if md.kind == DeclKind::Function {
        // Scan past parameter parens `(...)` for top-level `{` or `=`
        let bytes = slice.as_bytes();
        let mut i = 0usize;
        let mut dp = 0i32;
        let mut saw_paren = false;
        while i < bytes.len() {
            match bytes[i] {
                b'(' => {
                    dp += 1;
                    saw_paren = true;
                }
                b')' => dp = (dp - 1).max(0),
                b'{' | b'=' if saw_paren && dp == 0 => return true,
                _ => {}
            }
            i += 1;
        }
        false
    } else {
        // Property: default getter `get()` / `get() =` or initializer `=`
        slice.contains("get()") || slice.contains('=')
    }
}

fn needs_import(idx: &WorkspaceIndex, file_id: FileId, fqn: &str) -> bool {
    let Some((pkg, _)) = fqn.rsplit_once('.') else {
        return false;
    };
    let file = idx.file(file_id);
    if pkg == file.summary.package {
        return false;
    }
    if file.summary.language == SourceLanguage::Kotlin
        && KOTLIN_DEFAULT_IMPORT_PACKAGES.contains(&pkg)
    {
        return false;
    }
    if file.summary.language == SourceLanguage::Java && pkg == "java.lang" {
        return false;
    }
    !file
        .summary
        .imports
        .iter()
        .any(|imp| (!imp.is_wildcard && imp.path == fqn) || (imp.is_wildcard && imp.path == pkg))
}

fn ident_under_cursor(text: &str, cursor_byte: u32) -> Option<String> {
    let bytes = text.as_bytes();
    let pos = (cursor_byte as usize).min(bytes.len());
    let mut start = pos;
    while start > 0 && is_ident_byte(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = pos;
    while end < bytes.len() && is_ident_byte(bytes[end]) {
        end += 1;
    }
    if start < end {
        Some(text[start..end].to_string())
    } else {
        None
    }
}

fn byte_to_line_col(text: &str, byte_offset: usize) -> (u32, u32) {
    let clamped = byte_offset.min(text.len());
    let before = &text[..clamped];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let col = before
        .rfind('\n')
        .map(|p| (clamped - p - 1) as u32)
        .unwrap_or(clamped as u32);
    (line, col)
}

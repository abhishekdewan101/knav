use crate::completion::{compute_import_anchor, is_ident_byte, line_col_to_byte};
use crate::resolve::{
    is_decl_visible_from, resolve_occurrence_with_mode, resolve_type_target_with_mode, ResolveMode,
    ResolvedTarget,
};
use crate::types::TypeExpr;
use knav_binary::{format_binary_type_display, BinaryClassKind};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, OccKind, SourceLanguage, Visibility};
use rustc_hash::FxHashSet;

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

    // Check occurrence at cursor (skip declarations & import paths)
    let occ_opt = file.summary.occurrence_at(line, utf8_col).map(|(_, o)| o);
    if let Some(occ) = occ_opt {
        if matches!(occ.kind, OccKind::DeclName | OccKind::ImportRef | OccKind::NamedArg) {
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
                let rank = idx.project.module_rank(from_mod, idx.file(did.file).module_id);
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

    // Already-declared members on `cls_did`
    let mut implemented: FxHashSet<(String, bool)> = FxHashSet::default();
    for &mid in idx.members_of(cls_did) {
        let md = idx.decl(mid);
        if matches!(md.kind, DeclKind::Function | DeclKind::Property | DeclKind::Field) {
            implemented.insert((md.name.clone(), md.kind == DeclKind::Function));
        }
    }

    let mut visited_ws: FxHashSet<DeclId> = FxHashSet::from_iter([cls_did]);
    let mut visited_bin: FxHashSet<String> = FxHashSet::default();
    let mut ws_queue: std::collections::VecDeque<DeclId> = std::collections::VecDeque::new();
    let mut bin_queue: std::collections::VecDeque<String> = std::collections::VecDeque::new();

    for sup in &cls_decl.supertypes {
        let ty = TypeExpr::parse(sup);
        match resolve_type_target_with_mode(idx, file_id, &ty.base, cls_decl.parent_idx, ResolveMode::Lenient) {
            Some(ResolvedTarget::WorkspaceDecl(sdid)) => ws_queue.push_back(sdid),
            Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push_back(fqn),
            _ => {}
        }
    }

    let mut stubs: Vec<String> = Vec::new();
    let mut seen_stubs: FxHashSet<(String, bool)> = FxHashSet::default();

    // 1. Workspace interfaces & abstract superclasses
    while let Some(curr) = ws_queue.pop_front() {
        if !visited_ws.insert(curr) {
            continue;
        }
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
            // Only require abstract members or interface members without default body
            let needs_impl = md.modifiers.is_abstract || is_iface;
            if !needs_impl {
                continue;
            }
            let key = (md.name.clone(), is_fn);
            if implemented.contains(&key) || !seen_stubs.insert(key) {
                continue;
            }
            if is_fn {
                let susp = if md.modifiers.is_suspend { "suspend " } else { "" };
                let params_str = md
                    .params
                    .iter()
                    .map(|p| {
                        let ty = p.type_ref.as_deref().unwrap_or("Any");
                        format!("{}: {ty}", p.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_str = md
                    .return_type
                    .as_deref()
                    .filter(|r| *r != "Unit")
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default();
                stubs.push(format!(
                    "    override {susp}fun {}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                    md.name
                ));
            } else {
                let kw = if md.modifiers.is_mutable { "var" } else { "val" };
                let ty = md.return_type.as_deref().unwrap_or("Any");
                stubs.push(format!(
                    "    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
                    md.name
                ));
            }
        }
        for sup in &cd.supertypes {
            let ty = TypeExpr::parse(sup);
            match resolve_type_target_with_mode(idx, curr.file, &ty.base, cd.parent_idx, ResolveMode::Lenient) {
                Some(ResolvedTarget::WorkspaceDecl(sdid)) => ws_queue.push_back(sdid),
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => bin_queue.push_back(fqn),
                _ => {}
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
                if m.is_static || m.receiver_type.is_some() {
                    continue;
                }
                if matches!(
                    m.name.as_str(),
                    "equals" | "hashCode" | "toString" | "wait" | "notify" | "notifyAll" | "getClass"
                ) {
                    continue;
                }
                let key = (m.name.clone(), m.is_method);
                if implemented.contains(&key) || !seen_stubs.insert(key) {
                    continue;
                }
                if m.is_method {
                    let susp = if m.is_suspend { "suspend " } else { "" };
                    let params_str = m
                        .param_types
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let short_ty = format_binary_type_display(ty);
                            let pname = m
                                .param_names
                                .get(i)
                                .filter(|n| !n.is_empty())
                                .cloned()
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
                        "    override {susp}fun {}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                        m.name
                    ));
                } else {
                    let kw = if m.is_mutable { "var" } else { "val" };
                    let ty = format_binary_type_display(&m.return_type);
                    stubs.push(format!(
                        "    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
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

    let edit = if let Some(rel_close) = cls_slice.rfind('}') {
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

fn needs_import(idx: &WorkspaceIndex, file_id: FileId, fqn: &str) -> bool {
    let Some((pkg, _)) = fqn.rsplit_once('.') else {
        return false;
    };
    let file = idx.file(file_id);
    if pkg == file.summary.package {
        return false;
    }
    if file.summary.language == SourceLanguage::Kotlin
        && matches!(
            pkg,
            "kotlin"
                | "kotlin.collections"
                | "kotlin.text"
                | "kotlin.io"
                | "kotlin.ranges"
                | "kotlin.sequences"
                | "java.lang"
        )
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

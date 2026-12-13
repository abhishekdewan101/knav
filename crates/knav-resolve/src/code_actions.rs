use crate::completion::{
    compute_import_anchor, is_ident_byte, is_inside_comment_or_plain_string, line_col_to_byte,
};
use crate::imports::is_default_import_package;
use crate::references::{can_rename_at, find_references_for_decl, static_import_brings_member};
use crate::resolve::{
    ResolveMode, ResolvedTarget, is_decl_visible_from, resolve_at_with_mode,
    resolve_binary_typealias_target, resolve_occurrence_with_mode, resolve_type_target_with_mode,
};
use crate::types::TypeExpr;
use knav_binary::{BinaryClassKind, format_binary_type_display};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, ImportDecl, OccKind, SourceLanguage, Visibility};
use rustc_hash::{FxHashMap, FxHashSet};

#[derive(Debug, Clone)]
pub struct CodeActionEdit {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
}

/// LSP `CodeActionKind` of a [`CodeActionSuggestion`]. `knav-resolve` deliberately does not
/// depend on `lsp-types`, so the small subset it can emit is modelled here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuggestionKind {
    QuickFix,
    Refactor,
    SourceOrganizeImports,
}

impl SuggestionKind {
    /// LSP `CodeActionKind` string (e.g. `quickfix`, `source.organizeImports`).
    pub fn as_str(self) -> &'static str {
        match self {
            SuggestionKind::QuickFix => "quickfix",
            SuggestionKind::Refactor => "refactor",
            SuggestionKind::SourceOrganizeImports => "source.organizeImports",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CodeActionSuggestion {
    pub title: String,
    pub kind: SuggestionKind,
    pub is_preferred: bool,
    pub edits: Vec<CodeActionEdit>,
}

impl CodeActionSuggestion {
    pub fn is_quickfix(&self) -> bool {
        self.kind == SuggestionKind::QuickFix
    }
}

/// Compute LSP `textDocument/codeAction` fixes at `(line, utf8_col)` (0-based):
/// 1. `Import <fqn>` for unresolved symbols (workspace decls, binary classes, binary FileFacade functions/extensions)
/// 2. `Implement missing members (N)` on classes/objects/enums inheriting unimplemented
///    interface or abstract-class members (workspace and binary)
/// 3. `Organize imports` (`source.organizeImports`) and `Remove unused import` quick-fixes
/// 4. `Safe Delete <name>` (`refactor`) when the declaration and everything nested in it is
///    unreferenced (see [`plan_safe_delete`])
pub fn code_actions_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
) -> Vec<CodeActionSuggestion> {
    code_actions_at_with_overlays(
        idx,
        file_id,
        source_text,
        line,
        utf8_col,
        &FxHashMap::default(),
        None,
    )
}

/// Which collectors a `context.only` request can possibly return. Collectors that are not
/// allowed are skipped entirely: `Safe Delete` in particular runs a workspace reference search,
/// which must never happen for a `quickfix`-only request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CollectorPlan {
    auto_import: bool,
    implement_members: bool,
    import_hygiene: bool,
    override_modifier: bool,
    safe_delete: bool,
}

/// LSP `context.only` filtering is hierarchical: a request for `source` includes
/// `source.organizeImports`, a request for `refactor` includes `refactor`.
fn collector_plan(only: Option<&[&str]>) -> CollectorPlan {
    let allows = |kind: SuggestionKind| match only {
        None => true,
        Some(only) => only.iter().any(|o| kind.as_str().starts_with(o)),
    };
    CollectorPlan {
        auto_import: allows(SuggestionKind::QuickFix),
        implement_members: allows(SuggestionKind::QuickFix),
        import_hygiene: allows(SuggestionKind::QuickFix)
            || allows(SuggestionKind::SourceOrganizeImports),
        override_modifier: allows(SuggestionKind::QuickFix),
        safe_delete: allows(SuggestionKind::Refactor),
    }
}

/// Like [`code_actions_at`], but `overlays` holds unsaved buffer text for open documents so
/// cross-file analysis (e.g. an interface member with a default body) never reads stale disk.
///
/// `only` mirrors LSP `context.only`: collectors whose kind cannot match are not run at all.
/// `None` means no filtering; `Some(&[])` allows nothing.
pub fn code_actions_at_with_overlays(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
    overlays: &FxHashMap<FileId, String>,
    only: Option<&[&str]>,
) -> Vec<CodeActionSuggestion> {
    let Some(file) = idx.get_file(file_id) else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    let lines = LineStarts::new(source_text);
    let plan = collector_plan(only);

    if plan.auto_import {
        collect_auto_import_actions(idx, file_id, source_text, line, utf8_col, &mut actions);
    }
    if plan.implement_members {
        collect_implement_members_action(
            idx,
            file_id,
            source_text,
            line,
            utf8_col,
            overlays,
            &lines,
            &mut actions,
        );
    }
    if plan.import_hygiene {
        collect_import_hygiene_actions(idx, file_id, source_text, line, &lines, &mut actions);
    }
    if plan.override_modifier {
        collect_override_modifier_action(
            idx,
            file_id,
            source_text,
            line,
            utf8_col,
            &lines,
            &mut actions,
        );
    }
    if plan.safe_delete {
        collect_safe_delete_action(
            idx,
            file_id,
            source_text,
            line,
            utf8_col,
            &lines,
            &mut actions,
        );
    }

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
            occ.name.to_string(),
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
            kind: SuggestionKind::QuickFix,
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
    overlays: &FxHashMap<FileId, String>,
    lines: &LineStarts,
    out: &mut Vec<CodeActionSuggestion>,
) {
    let file = idx.file(file_id);
    let is_java = file.summary.language == SourceLanguage::Java;
    let cursor_byte = line_col_to_byte(source_text, line, utf8_col);

    // Find a concrete class or object declaration whose header line (or body) encloses the cursor.
    // Java abstract classes are offered too (IntelliJ does the same for `Implement methods`).
    let target_did = file
        .summary
        .decls
        .iter()
        .enumerate()
        .filter(|(_, d)| {
            matches!(
                d.kind,
                DeclKind::Class | DeclKind::Object | DeclKind::EnumClass
            ) && (!d.modifiers.is_abstract || is_java)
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

    // Already-declared members on `cls_did`. Identity includes parameter types so same-arity
    // overloads are never collapsed (#82).
    let mut implemented: FxHashSet<MemberKey> = FxHashSet::default();
    for &mid in idx.members_of(cls_did) {
        let md = idx.decl(mid);
        if matches!(
            md.kind,
            DeclKind::Function | DeclKind::Property | DeclKind::Field
        ) {
            implemented.insert(decl_member_key(md));
        }
    }

    let mut file_text_cache: FxHashMap<FileId, Option<String>> = overlays
        .iter()
        .map(|(fid, text)| (*fid, Some(text.clone())))
        .collect();
    file_text_cache.insert(file_id, Some(source_text.to_string()));

    let cls_end_byte = (cls_decl.full_span.end_byte as usize).min(source_text.len());
    let cls_start_byte = (cls_decl.full_span.start_byte as usize).min(cls_end_byte);
    let cls_slice = &source_text[cls_start_byte..cls_end_byte];
    let delegated_bases = extract_delegated_supertype_bases(cls_slice, file.summary.language);

    let mut visited_ws: FxHashSet<DeclId> = FxHashSet::from_iter([cls_did]);
    let mut visited_bin: FxHashSet<String> = FxHashSet::default();
    let mut ws_queue: std::collections::VecDeque<(DeclId, Vec<(String, String)>, bool)> =
        std::collections::VecDeque::new();
    // #474: binary supertypes carry their own type-argument substitution, exactly like
    // workspace supertypes, so `class C : Comparator<Foo>` renders `compare(Foo, Foo)`.
    let mut bin_queue: std::collections::VecDeque<(String, Vec<(String, String)>)> =
        std::collections::VecDeque::new();

    for sup in supertype_exprs_with_args(idx, cls_did, &mut file_text_cache) {
        let ty = TypeExpr::parse(&sup);
        let delegated = is_delegated_base(&delegated_bases, &ty.base);
        match resolve_type_target_with_mode(
            idx,
            file_id,
            &ty.base,
            cls_decl.parent_idx,
            ResolveMode::Lenient,
        ) {
            Some(ResolvedTarget::WorkspaceDecl(sdid)) => {
                let subst = build_type_subst(idx.decl(sdid), &ty.args);
                ws_queue.push_back((sdid, subst, delegated));
            }
            Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                push_binary_super(&mut bin_queue, idx, &fqn, &ty.args, &[])
            }
            _ => {}
        }
    }

    // Walk workspace supertypes in BFS order, recording concrete implementations from superclasses
    // BEFORE emitting missing abstract/interface stubs!
    let mut ws_supers_ordered: Vec<(DeclId, Vec<(String, String)>)> = Vec::new();
    while let Some((curr, subst, delegated)) = ws_queue.pop_front() {
        if !visited_ws.insert(curr) {
            continue;
        }
        let cd = idx.decl(curr);
        // Interface delegation (`class C : I by d`) already implements every member of `I` (#84).
        if delegated {
            for &mid in idx.members_of(curr) {
                let md = idx.decl(mid);
                if matches!(
                    md.kind,
                    DeclKind::Function | DeclKind::Property | DeclKind::Field
                ) && !md.modifiers.is_static
                    && md.receiver_type.is_none()
                {
                    implemented.insert(decl_member_key(md));
                }
            }
        }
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
                    implemented.insert(decl_member_key(md));
                }
            }
        }
        for sup in supertype_exprs_with_args(idx, curr, &mut file_text_cache) {
            let ty = TypeExpr::parse(&sup);
            let next_delegated = delegated || is_delegated_base(&delegated_bases, &ty.base);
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
                    ws_queue.push_back((sdid, composed, next_delegated));
                }
                Some(ResolvedTarget::BinarySymbol { fqn, .. }) => {
                    push_binary_super(&mut bin_queue, idx, &fqn, &ty.args, &subst)
                }
                _ => {}
            }
        }
        ws_supers_ordered.push((curr, subst));
    }

    // Populate `implemented` from concrete binary superclasses/interfaces BEFORE emitting any
    // workspace stubs, so inherited implementations (e.g. `Thread.run`) are never re-stubbed (#80).
    let mut impl_queue: std::collections::VecDeque<String> =
        bin_queue.iter().map(|(fqn, _)| fqn.clone()).collect();
    let mut impl_visited: FxHashSet<String> = FxHashSet::default();
    while let Some(fqn) = impl_queue.pop_front() {
        if !impl_visited.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        for m in &cls.members {
            if !m.is_static() && m.receiver_type.is_none() && m.has_default_impl() {
                implemented.insert(binary_member_key(m));
            }
            // Kotlin metadata properties carry no `MEMBER_IS_DEFAULT` flag themselves; a
            // property whose getter is concrete is implemented all the same (#207).
            if !m.is_method()
                && !m.is_static()
                && m.receiver_type.is_none()
                && property_getter_candidates(m).iter().any(|c| {
                    cls.members
                        .iter()
                        .any(|g| g.is_method() && &*g.name == *c && g.has_default_impl())
                })
            {
                implemented.insert(binary_member_key(m));
            }
        }
        if let Some(ref sup) = cls.super_fqn {
            impl_queue.push_back(sup.clone());
        }
        for iface in &cls.interfaces {
            impl_queue.push_back(iface.clone());
        }
    }

    let mut stubs: Vec<String> = Vec::new();
    let mut seen_stubs: FxHashSet<MemberKey> = FxHashSet::default();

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
            let raw_key = decl_member_key(md);
            if is_member_implemented(&implemented, &raw_key, &cd.type_params) {
                continue;
            }
            let subst_params: Vec<String> = md
                .params
                .iter()
                .map(|p| substitute_type(p.type_ref.as_deref().unwrap_or("Any"), &subst))
                .collect();
            let stub_key: MemberKey = if is_fn {
                (md.name.clone(), true, subst_params)
            } else {
                (
                    md.name.clone(),
                    false,
                    vec![substitute_type(
                        md.return_type.as_deref().unwrap_or("Any"),
                        &subst,
                    )],
                )
            };
            if !seen_stubs.insert(stub_key) {
                continue;
            }
            if is_java {
                if is_fn {
                    let type_params: Vec<String> = md
                        .type_params
                        .iter()
                        .map(|tp| tp.split(':').next().unwrap_or(tp).trim().to_string())
                        .filter(|tp| !tp.is_empty())
                        .collect();
                    let mut params: Vec<(String, String, bool)> = md
                        .params
                        .iter()
                        .enumerate()
                        .map(|(i, p)| {
                            let raw_ty = p.type_ref.as_deref().unwrap_or("Any");
                            (
                                java_param_name(&p.name, i),
                                java_render_type(&substitute_type(raw_ty, &subst)),
                                p.is_vararg,
                            )
                        })
                        .collect();
                    let mut ret = java_render_type(
                        &md.return_type
                            .as_deref()
                            .map(|r| substitute_type(r, &subst))
                            .unwrap_or_else(|| "void".to_string()),
                    );
                    if md.modifiers.is_suspend {
                        params.push((
                            "$continuation".to_string(),
                            java_continuation_type(&ret),
                            false,
                        ));
                        ret = "Object".to_string();
                    }
                    stubs.push(render_java_method_stub(
                        false,
                        &type_params,
                        &ret,
                        &md.name,
                        &params,
                    ));
                } else {
                    let ty = java_render_type(&substitute_type(
                        md.return_type.as_deref().unwrap_or("Any"),
                        &subst,
                    ));
                    stubs.extend(render_java_property_stubs(
                        false,
                        &ty,
                        &md.name,
                        md.modifiers.is_mutable,
                    ));
                }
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
                let tparams = if md.type_params.is_empty() {
                    String::new()
                } else {
                    format!("<{}> ", md.type_params.join(", "))
                };
                let params_str = md
                    .params
                    .iter()
                    .map(|p| {
                        let raw_ty = p.type_ref.as_deref().unwrap_or("Any");
                        let ty = substitute_type(raw_ty, &subst);
                        let va = if p.is_vararg { "vararg " } else { "" };
                        format!("{va}{}: {ty}", p.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_str = md
                    .return_type
                    .as_deref()
                    .map(|r| substitute_type(r, &subst))
                    .filter(|r| r != "Unit")
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default();
                stubs.push(format!(
                    "{comp}    override {susp}fun {tparams}{}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                    md.name
                ));
            } else {
                let kw = if md.modifiers.is_mutable {
                    "var"
                } else {
                    "val"
                };
                let ty = substitute_type(md.return_type.as_deref().unwrap_or("Any"), &subst);
                stubs.push(format!(
                    "{comp}    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
                    md.name
                ));
            }
        }
    }

    // 2. Binary interfaces & abstract classes (e.g. `Runnable`, `Closeable`, `InputStream`)
    while let Some((fqn, subst)) = bin_queue.pop_front() {
        if !visited_bin.insert(fqn.clone()) {
            continue;
        }
        let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
            continue;
        };
        let is_iface = cls.kind == BinaryClassKind::Interface;
        // Kotlin abstract properties compile to an abstract getter plus a metadata property
        // entry. Stub the property once and suppress the raw getter (#207).
        let (abstract_props, abstract_getters) = if is_iface {
            (FxHashSet::default(), FxHashSet::default())
        } else {
            abstract_binary_properties(cls)
        };
        for m in &cls.members {
            if m.is_static() || m.receiver_type.is_some() {
                continue;
            }
            if is_iface {
                if m.has_default_impl() {
                    continue;
                }
            } else {
                // Only members without a concrete implementation are abstract (#207).
                if m.has_default_impl() {
                    continue;
                }
                if m.is_method() {
                    if abstract_getters.contains(&*m.name) {
                        continue;
                    }
                } else if !abstract_props.contains(&*m.name) {
                    // Plain fields and concrete metadata properties are already implemented.
                    continue;
                }
            }
            if matches!(
                &*m.name,
                "equals" | "hashCode" | "toString" | "wait" | "notify" | "notifyAll" | "getClass"
            ) {
                continue;
            }
            let key = binary_member_key(m);
            if is_member_implemented(&implemented, &key, &cls.type_params)
                || !seen_stubs.insert(key)
            {
                continue;
            }
            if is_java {
                if m.is_method() {
                    let pnames = m.param_names();
                    let mut params: Vec<(String, String, bool)> = m
                        .param_types()
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let pname = pnames
                                .get(i)
                                .map(|s| java_param_name(s, i))
                                .unwrap_or_else(|| format!("p{i}"));
                            (
                                pname,
                                java_render_type(&substitute_type(
                                    &format_binary_type_display(ty),
                                    &subst,
                                )),
                                m.param_is_vararg(i),
                            )
                        })
                        .collect();
                    let type_params = binary_member_type_params(m, cls);
                    let mut ret = java_render_type(&substitute_type(
                        &format_binary_type_display(&m.return_type),
                        &subst,
                    ));
                    if m.is_suspend() {
                        params.push((
                            "$continuation".to_string(),
                            java_continuation_type(&ret),
                            false,
                        ));
                        ret = "Object".to_string();
                    }
                    stubs.push(render_java_method_stub(
                        false,
                        &type_params,
                        &ret,
                        &m.name,
                        &params,
                    ));
                } else {
                    let ty = java_render_type(&substitute_type(
                        &format_binary_type_display(&m.return_type),
                        &subst,
                    ));
                    stubs.extend(render_java_property_stubs(
                        false,
                        &ty,
                        &m.name,
                        m.is_mutable(),
                    ));
                }
                continue;
            }
            let comp = if m.is_composable() {
                "    @Composable\n"
            } else {
                ""
            };
            if m.is_method() {
                let susp = if m.is_suspend() { "suspend " } else { "" };
                let tparams = binary_member_type_params(m, cls);
                let tparams_str = if tparams.is_empty() {
                    String::new()
                } else {
                    format!("<{}> ", tparams.join(", "))
                };
                let pnames = m.param_names();
                let params_str = m
                    .param_types()
                    .iter()
                    .enumerate()
                    .map(|(i, ty)| {
                        let short_ty = substitute_type(&format_binary_type_display(ty), &subst);
                        let pname = pnames
                            .get(i)
                            .filter(|n| !n.is_empty())
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| format!("p{i}"));
                        let va = if m.param_is_vararg(i) { "vararg " } else { "" };
                        format!("{va}{pname}: {short_ty}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_short =
                    substitute_type(&format_binary_type_display(&m.return_type), &subst);
                let ret_str = if ret_short == "Unit" || ret_short == "Void" {
                    String::new()
                } else {
                    format!(": {ret_short}")
                };
                stubs.push(format!(
                    "{comp}    override {susp}fun {tparams_str}{}({params_str}){ret_str} {{\n        TODO(\"Not yet implemented\")\n    }}",
                    m.name
                ));
            } else {
                let kw = if m.is_mutable() { "var" } else { "val" };
                let ty = substitute_type(&format_binary_type_display(&m.return_type), &subst);
                stubs.push(format!(
                    "{comp}    override {kw} {}: {ty} = TODO(\"Not yet implemented\")",
                    m.name
                ));
            }
        }
        if let Some(ref sup) = cls.super_fqn {
            let ty = TypeExpr::parse(sup);
            push_binary_super(&mut bin_queue, idx, &ty.base, &ty.args, &subst);
        }
        for iface in &cls.interfaces {
            let ty = TypeExpr::parse(iface);
            push_binary_super(&mut bin_queue, idx, &ty.base, &ty.args, &subst);
        }
    }

    if stubs.is_empty() {
        return;
    }

    // Only match a top-level class body `{ ... }` AFTER the header/constructor/supertypes so a
    // default-lambda primary constructor (`class Foo(val cb: () -> Unit = {}) : Bar`) is NEVER corrupted!
    let stub_text = stubs.join("\n\n");
    let mut edits: Vec<CodeActionEdit> = Vec::new();
    if let Some((open_rel, rel_close)) = find_top_level_body_braces(cls_slice) {
        let insert_byte = cls_start_byte + rel_close;
        let (ins_line, ins_col) = lines.to_line_col(source_text, insert_byte);
        let prefix_nl = if insert_byte > 0 && source_text.as_bytes()[insert_byte - 1] != b'\n' {
            "\n"
        } else {
            ""
        };
        let mut new_text = format!("{prefix_nl}{stub_text}\n");
        if cls_decl.kind == DeclKind::EnumClass {
            // Kotlin requires `;` between the enum entry list and any member declarations (#208).
            match enum_entry_terminator(&cls_slice[open_rel + 1..rel_close]) {
                EnumTerminator::Terminated => {}
                EnumTerminator::Missing { trailing_comma } => match trailing_comma {
                    Some(comma_rel) => {
                        let comma_byte = cls_start_byte + open_rel + 1 + comma_rel;
                        let (sl, sc) = lines.to_line_col(source_text, comma_byte);
                        let (el, ec) = lines.to_line_col(source_text, comma_byte + 1);
                        edits.push(CodeActionEdit {
                            start_line: sl,
                            start_col: sc,
                            end_line: el,
                            end_col: ec,
                            new_text: ";".to_string(),
                        });
                        new_text = format!("\n{stub_text}\n");
                    }
                    None => new_text = format!(";\n{stub_text}\n"),
                },
            }
        }
        edits.push(CodeActionEdit {
            start_line: ins_line,
            start_col: ins_col,
            end_line: ins_line,
            end_col: ins_col,
            new_text,
        });
    } else {
        // Class has no `{}` body yet (`class Foo : Bar`) -> append body!
        let (ins_line, ins_col) = lines.to_line_col(source_text, cls_end_byte);
        edits.push(CodeActionEdit {
            start_line: ins_line,
            start_col: ins_col,
            end_line: ins_line,
            end_col: ins_col,
            new_text: format!(" {{\n{stub_text}\n}}"),
        });
    }

    out.push(CodeActionSuggestion {
        title: format!("Implement missing members ({})", stubs.len()),
        kind: SuggestionKind::QuickFix,
        is_preferred: true,
        edits,
    });
}

/// Substitution for a binary supertype edge: `args` are already expressed in the current
/// scope, and are mapped onto the target class's declared type parameters (#474).
fn push_binary_super(
    queue: &mut std::collections::VecDeque<(String, Vec<(String, String)>)>,
    idx: &WorkspaceIndex,
    fqn: &str,
    args: &[String],
    outer: &[(String, String)],
) {
    let resolved_args: Vec<String> = args
        .iter()
        .map(|a| substitute_type(a, outer))
        .collect();
    let subst = idx
        .binary
        .lookup_fqn(fqn)
        .map(|cls| {
            cls.type_params
                .iter()
                .cloned()
                .zip(resolved_args)
                .collect()
        })
        .unwrap_or_default();
    queue.push_back((fqn.to_string(), subst));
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

/// Member identity: `(name, is_function, normalized parameter types)`. Parameter types are part of
/// the key so same-arity overloads are distinct (#82).
type MemberKey = (String, bool, Vec<String>);

fn normalize_member_type(raw: &str) -> String {
    TypeExpr::parse(raw)
        .format()
        .trim()
        .trim_end_matches('?')
        .trim()
        .to_string()
}

fn decl_member_key(md: &knav_syntax::DeclSummary) -> MemberKey {
    let is_fn = md.kind == DeclKind::Function;
    let tys = if is_fn {
        md.params
            .iter()
            .map(|p| normalize_member_type(p.type_ref.as_deref().unwrap_or("Any")))
            .collect()
    } else {
        vec![normalize_member_type(
            md.return_type.as_deref().unwrap_or("Any"),
        )]
    };
    (md.name.clone(), is_fn, tys)
}

/// Render a Kotlin/Java type for a Java stub. Kotlin scalars become their Java primitive (or
/// boxed type inside generic arguments), `Unit` becomes `void`, and `Any` becomes `Object`.
fn java_render_type(raw: &str) -> String {
    java_render_type_expr(&TypeExpr::parse(raw), false)
}

fn java_render_type_expr(t: &TypeExpr, boxed: bool) -> String {
    let base = t.base.trim();
    // #474: a nullable Kotlin primitive is the boxed Java type (`Int?` -> `Integer`), even at
    // the top level of a signature.
    let boxed = boxed || t.nullable;
    // Kotlin function types are `kotlin.jvm.functions.FunctionN` on the JVM.
    if base.contains("->") {
        return java_render_function_type(base).unwrap_or_else(|| base.to_string());
    }
    // Kotlin `Array<T>` -> Java `T[]` (primitive elements stay primitive).
    if base == "Array" && t.args.len() == 1 {
        let elem = java_render_type_expr(&TypeExpr::parse(&t.args[0]), false);
        return format!("{elem}[]");
    }
    let mut out = if t.args.is_empty() {
        java_type_base(base, boxed)
    } else {
        let args = t
            .args
            .iter()
            .map(|a| java_render_type_expr(&TypeExpr::parse(a), true))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{}<{args}>", java_type_base(base, true))
    };
    if t.is_array {
        out.push_str("[]");
    }
    out
}

/// Map a Kotlin function type (`(A, B) -> C`, `R.(A) -> B`, `suspend (A) -> B`) to its JVM
/// `kotlin.jvm.functions.FunctionN` spelling (#474).
fn java_render_function_type(raw: &str) -> Option<String> {
    let s = raw.trim().trim_end_matches('?').trim();
    let s = s.strip_prefix("suspend ").unwrap_or(s).trim();
    let arrow = top_level_arrow_index(s)?;
    let left = s[..arrow].trim();
    let ret = java_function_type_arg(s[arrow + 2..].trim());
    let (params, has_paren) = if let Some(open) = left.rfind('(') {
        if left.ends_with(')') {
            let inner = &left[open + 1..left.len() - 1];
            (split_top_level_commas(inner), true)
        } else {
            (Vec::new(), false)
        }
    } else {
        (Vec::new(), false)
    };
    let mut types: Vec<String> = Vec::new();
    let receiver = if has_paren {
        left[..open_for(left)].trim().trim_end_matches('.')
    } else {
        ""
    };
    if !receiver.is_empty() {
        types.push(java_function_type_arg(receiver));
    }
    for p in params {
        let p = p.trim();
        if !p.is_empty() {
            types.push(java_function_type_arg(p));
        }
    }
    types.push(ret);
    let n = types.len().saturating_sub(1);
    Some(format!(
        "kotlin.jvm.functions.Function{n}<{}>",
        types.join(", ")
    ))
}

/// Argument type of a JVM `FunctionN`: always boxed, and Kotlin `Unit` is the real class
/// `kotlin.Unit` (not `void`).
fn java_function_type_arg(raw: &str) -> String {
    let t = TypeExpr::parse(raw);
    if t.base == "Unit" {
        "kotlin.Unit".to_string()
    } else {
        java_render_type_expr(&t, true)
    }
}

fn open_for(left: &str) -> usize {
    left.rfind('(').unwrap_or(left.len())
}

fn top_level_arrow_index(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'(' | b'<' | b'[' => depth += 1,
            b')' | b'>' | b']' => depth -= 1,
            b'-' if bytes[i + 1] == b'>' && depth == 0 => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}


fn java_continuation_type(return_type: &str) -> String {
    let bound = if return_type == "void" {
        "kotlin.Unit".to_string()
    } else {
        java_render_type_expr(&TypeExpr::parse(return_type), true)
    };
    format!("kotlin.coroutines.Continuation<? super {bound}>")
}

fn binary_member_type_params(
    m: &knav_binary::BinaryMember,
    cls: &knav_binary::BinaryClass,
) -> Vec<String> {
    m.type_params()
        .iter()
        .map(|t| t.to_string())
        .filter(|t| !cls.type_params.iter().any(|c| c == t))
        .collect()
}

fn java_type_base(base: &str, boxed: bool) -> String {
    let b = base.trim().trim_end_matches('?');
    let simple = b.rsplit('.').next().unwrap_or(b);
    match simple {
        "Unit" | "Void" | "void" => if boxed { "Void" } else { "void" }.to_string(),
        "Any" => "Object".to_string(),
        "Nothing" => if boxed { "Void" } else { "void" }.to_string(),
        "Int" => if boxed { "Integer" } else { "int" }.to_string(),
        "Long" => if boxed { "Long" } else { "long" }.to_string(),
        "Short" => if boxed { "Short" } else { "short" }.to_string(),
        "Byte" => if boxed { "Byte" } else { "byte" }.to_string(),
        "Float" => if boxed { "Float" } else { "float" }.to_string(),
        "Double" => if boxed { "Double" } else { "double" }.to_string(),
        "Boolean" => if boxed { "Boolean" } else { "boolean" }.to_string(),
        "Char" => if boxed { "Character" } else { "char" }.to_string(),
        "List" | "MutableList" => "java.util.List".to_string(),
        "Set" | "MutableSet" => "java.util.Set".to_string(),
        "Map" | "MutableMap" => "java.util.Map".to_string(),
        "Collection" => "java.util.Collection".to_string(),
        "Iterable" => "java.lang.Iterable".to_string(),
        other => other.to_string(),
    }
}

fn java_param_name(name: &str, i: usize) -> String {
    let valid = !name.is_empty()
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_' || c == '$')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$');
    if valid && !is_java_keyword(name) {
        name.to_string()
    } else {
        format!("p{i}")
    }
}

fn is_java_keyword(name: &str) -> bool {
    matches!(
        name,
        "abstract"
            | "assert"
            | "boolean"
            | "break"
            | "byte"
            | "case"
            | "catch"
            | "char"
            | "class"
            | "const"
            | "continue"
            | "default"
            | "do"
            | "double"
            | "else"
            | "enum"
            | "extends"
            | "final"
            | "finally"
            | "float"
            | "for"
            | "goto"
            | "if"
            | "implements"
            | "import"
            | "instanceof"
            | "int"
            | "interface"
            | "long"
            | "native"
            | "new"
            | "package"
            | "private"
            | "protected"
            | "public"
            | "return"
            | "short"
            | "static"
            | "strictfp"
            | "super"
            | "switch"
            | "synchronized"
            | "this"
            | "throw"
            | "throws"
            | "transient"
            | "try"
            | "void"
            | "volatile"
            | "while"
            | "true"
            | "false"
            | "null"
            | "var"
            | "record"
            | "sealed"
            | "permits"
            | "yield"
            | "_"
    )
}

fn render_java_method_stub(
    composable: bool,
    type_params: &[String],
    return_type: &str,
    name: &str,
    params: &[(String, String, bool)],
) -> String {
    let comp = if composable { "    @Composable\n" } else { "" };
    let tparams = if type_params.is_empty() {
        String::new()
    } else {
        format!("<{}> ", type_params.join(", "))
    };
    let params_str = params
        .iter()
        .map(|(pname, ty, vararg)| {
            let ty = if ty == "void" { "Object" } else { ty.as_str() };
            let va = if *vararg { "..." } else { "" };
            format!("{ty}{va} {pname}")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let ret = if return_type == "Void" {
        "void"
    } else {
        return_type
    };
    format!(
        "{comp}    @Override\n    public {tparams}{ret} {name}({params_str}) {{\n        throw new UnsupportedOperationException(\"Not yet implemented\");\n    }}"
    )
}

fn render_java_property_stubs(
    composable: bool,
    ty: &str,
    name: &str,
    mutable: bool,
) -> Vec<String> {
    let comp = if composable { "    @Composable\n" } else { "" };
    let ty = if ty == "void" { "Object" } else { ty };
    let (getter, setter_base) = java_accessor_names(name, ty);
    let mut out = vec![format!(
        "{comp}    @Override\n    public {ty} {getter}() {{\n        throw new UnsupportedOperationException(\"Not yet implemented\");\n    }}"
    )];
    if mutable {
        out.push(format!(
            "{comp}    @Override\n    public void set{setter_base}({ty} value) {{\n        throw new UnsupportedOperationException(\"Not yet implemented\");\n    }}"
        ));
    }
    out
}

fn java_accessor_names(name: &str, ty: &str) -> (String, String) {
    let boolean = ty == "boolean" || ty == "Boolean";
    if boolean && name.len() > 2 && name.starts_with("is") {
        let rest = &name[2..];
        if rest.chars().next().is_some_and(|c| c.is_uppercase()) {
            return (name.to_string(), rest.to_string());
        }
    }
    let cap = capitalize_ident(name);
    (format!("get{cap}"), cap)
}

fn capitalize_ident(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Getter simple names that could expose property `m` (`getFoo`, `isFoo`).
fn property_getter_candidates(m: &knav_binary::BinaryMember) -> [String; 2] {
    let cap = capitalize_ident(&m.name);
    [format!("get{cap}"), format!("is{cap}")]
}

/// Split the members of a binary class into metadata properties that are abstract and the
/// abstract getter methods backing them (#207). Concrete properties have a concrete getter, so
/// they are never included; plain fields have no getter at all.
fn abstract_binary_properties(
    cls: &knav_binary::BinaryClass,
) -> (FxHashSet<String>, FxHashSet<String>) {
    let mut props = FxHashSet::default();
    let mut getters = FxHashSet::default();
    for m in &cls.members {
        if m.is_method() || m.is_static() {
            continue;
        }
        for cand in property_getter_candidates(m) {
            if cls.members.iter().any(|g| {
                g.is_method() && !g.is_static() && &*g.name == cand && !g.has_default_impl()
            }) {
                props.insert(m.name.to_string());
                getters.insert(cand);
            }
        }
    }
    (props, getters)
}

fn binary_member_key(m: &knav_binary::BinaryMember) -> MemberKey {
    let is_fn = m.is_method();
    let tys = if is_fn {
        m.param_types()
            .iter()
            .map(|t| normalize_member_type(&format_binary_type_display(t)))
            .collect()
    } else {
        vec![normalize_member_type(&format_binary_type_display(
            &m.return_type,
        ))]
    };
    (m.name.to_string(), is_fn, tys)
}

fn is_type_var_name(name: &str, type_params: &[String]) -> bool {
    let t = name.trim_end_matches('?').trim();
    if type_params
        .iter()
        .any(|tp| tp.split(':').next().unwrap_or(tp).trim() == t)
    {
        return true;
    }
    // Common erased/generic single-letter type variables even when metadata omitted bounds.
    t.len() == 1 && t.chars().next().is_some_and(|c| c.is_ascii_uppercase())
}

fn type_base_short(ty: &str) -> String {
    let base = TypeExpr::parse(ty).base;
    let base = if base.is_empty() { ty } else { base.as_str() };
    base.trim_end_matches('?')
        .rsplit('.')
        .next()
        .unwrap_or(base)
        .to_string()
}

fn type_names_compatible(a: &str, b: &str, type_params: &[String]) -> bool {
    if a == b {
        return true;
    }
    if is_type_var_name(a, type_params) || is_type_var_name(b, type_params) {
        return true;
    }
    let ab = type_base_short(a);
    let bb = type_base_short(b);
    ab == bb
        || ab == "Any"
        || bb == "Any"
        || ab == "Object"
        || bb == "Object"
        || ab == "Unit"
        || bb == "Unit"
}

fn is_member_implemented(
    implemented: &FxHashSet<MemberKey>,
    candidate: &MemberKey,
    candidate_type_params: &[String],
) -> bool {
    implemented.iter().any(|done| {
        done.0 == candidate.0
            && done.1 == candidate.1
            && done.2.len() == candidate.2.len()
            && candidate
                .2
                .iter()
                .zip(done.2.iter())
                .all(|(a, b)| type_names_compatible(a, b, candidate_type_params))
    })
}

fn substitute_type(raw: &str, subst: &[(String, String)]) -> String {
    if subst.is_empty() {
        raw.to_string()
    } else {
        TypeExpr::parse(raw).substitute(subst).format()
    }
}

fn is_delegated_base(delegated: &FxHashSet<String>, base: &str) -> bool {
    if delegated.is_empty() {
        return false;
    }
    let short = type_base_short(base);
    delegated.contains(base) || delegated.contains(&short)
}

/// Collect the base names of supertypes implemented with Kotlin interface delegation `I by d` (#84).
fn extract_delegated_supertype_bases(slice: &str, lang: SourceLanguage) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    if lang != SourceLanguage::Kotlin {
        return out;
    }
    let header_end = find_top_level_body_braces(slice)
        .map(|(open, _)| open)
        .unwrap_or(slice.len());
    let header = &slice[..header_end];
    let Some(list_raw) = kotlin_supertype_list_raw(header) else {
        return out;
    };
    let list_str = truncate_at_top_level_keyword(list_raw, "where");
    for entry in split_top_level_commas(list_str) {
        if let Some(by_pos) = find_top_level_keyword(entry, "by") {
            let cleaned = strip_top_level_call_args(&entry[..by_pos]).trim();
            if !cleaned.is_empty() {
                out.insert(TypeExpr::parse(cleaned).base);
                out.insert(type_base_short(cleaned));
            }
        }
    }
    out
}

/// Returns the raw Kotlin supertype list (text after the header `:`) for `header`.
fn kotlin_supertype_list_raw(header: &str) -> Option<&str> {
    let hbytes = header.as_bytes();
    let mut i = 0usize;
    let mut dp = 0i32;
    let mut da = 0i32;
    let mut in_str = false;
    let mut in_char = false;
    let mut in_line_comment = false;
    let mut block_depth = 0i32;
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
            b'>' if dp == 0 && !(i > 0 && hbytes[i - 1] == b'-') => da = (da - 1).max(0),
            b':' if dp == 0 && da == 0 => return Some(&header[i + 1..]),
            _ => {}
        }
        i += 1;
    }
    None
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
            b'>' if open_pos.is_none() && dp == 0 && !(i > 0 && bytes[i - 1] == b'-') => {
                da = (da - 1).max(0)
            }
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

/// State of the `;` separator Kotlin requires between an enum entry list and its members.
enum EnumTerminator {
    /// A top-level `;` already terminates the entry list.
    Terminated,
    /// No `;` yet; `trailing_comma` is the body-relative offset of a trailing entry comma.
    Missing { trailing_comma: Option<usize> },
}

/// Scan an enum body (text between the body braces) for a top-level `;` separator, ignoring
/// comments, strings and nested entry bodies/argument lists (#208).
fn enum_entry_terminator(body: &str) -> EnumTerminator {
    let bytes = body.as_bytes();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut last_sig: Option<usize> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if b == b'"' || b == b'\'' {
            let quote = b;
            let triple = quote == b'"'
                && i + 2 < bytes.len()
                && bytes[i + 1] == b'"'
                && bytes[i + 2] == b'"';
            i += if triple { 3 } else { 1 };
            while i < bytes.len() {
                if !triple && bytes[i] == b'\\' {
                    i += 2;
                    continue;
                }
                if triple
                    && i + 2 < bytes.len()
                    && bytes[i] == b'"'
                    && bytes[i + 1] == b'"'
                    && bytes[i + 2] == b'"'
                {
                    i += 3;
                    break;
                }
                if !triple && bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            last_sig = Some(i.saturating_sub(1));
            continue;
        }
        match b {
            b'{' | b'(' | b'[' => depth += 1,
            b'}' | b')' | b']' => depth = (depth - 1).max(0),
            b';' if depth == 0 => return EnumTerminator::Terminated,
            _ if !b.is_ascii_whitespace() => last_sig = Some(i),
            _ => {}
        }
        i += 1;
    }
    EnumTerminator::Missing {
        trailing_comma: last_sig.filter(|&p| bytes[p] == b','),
    }
}

/// Per-request source text for `file`, preferring the live buffer overlay from
/// [`WorkspaceIndex::file_text`] over stale on-disk content (#139). The cache guarantees at most
/// one read per distinct [`FileId`] for the duration of a request.
pub(crate) fn cached_file_text<'a>(
    idx: &WorkspaceIndex,
    cache: &'a mut FxHashMap<FileId, Option<String>>,
    file: FileId,
) -> Option<&'a str> {
    cache
        .entry(file)
        .or_insert_with(|| idx.file_text(file).map(|t| t.into_owned()))
        .as_deref()
}

/// Returns the source slice for `decl` only when it is safe: valid UTF-8 boundaries
/// and the declaration's name really sits at its recorded span (otherwise the buffer changed).
fn trusted_disk_slice<'a>(text: &'a str, decl: &knav_syntax::DeclSummary) -> Option<&'a str> {
    let s = (decl.full_span.start_byte as usize).min(text.len());
    let e = (decl.full_span.end_byte as usize).min(text.len());
    let (ns, ne) = (
        decl.name_span.start_byte as usize,
        decl.name_span.end_byte as usize,
    );
    if s >= e
        || !text.is_char_boundary(s)
        || !text.is_char_boundary(e)
        || ne > text.len()
        || !text.is_char_boundary(ns)
        || !text.is_char_boundary(ne)
        || &text[ns..ne] != decl.name.as_str()
    {
        return None;
    }
    Some(&text[s..e])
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
    let Some(text) = cached_file_text(idx, cache, did.file) else {
        return decl.supertypes.clone();
    };
    let Some(slice) = trusted_disk_slice(text, &decl) else {
        // The buffer text no longer matches the in-memory spans (unsaved edits): fall back.
        return decl.supertypes.clone();
    };
    let extracted = extract_header_supertypes(slice, lang);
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
            b'>' if !(i > 0 && bytes[i - 1] == b'-') => da = (da - 1).max(0),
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
            b'>' if !(i > 0 && bytes[i - 1] == b'-') => da = (da - 1).max(0),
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
            b'>' if !(i > 0 && bytes[i - 1] == b'-') => da = (da - 1).max(0),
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
    let Some(text) = cached_file_text(idx, cache, mid.file) else {
        // Unreadable (unsaved/deleted) source: assume a default body so we never offer a
        // duplicate override for a member that already has one.
        return true;
    };
    let Some(slice) = trusted_disk_slice(text, &md) else {
        // Cannot trust the on-disk text; assume a default body so we never suggest a
        // duplicate override for a member that already has one.
        return true;
    };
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
    let file = idx.file(file_id);
    // #417: only Java bails on a dotless FQN; a Kotlin declaration in the root package is
    // importable (`import RootThing`) from a file in a named package.
    let pkg = match fqn.rsplit_once('.') {
        Some((pkg, _)) => pkg,
        None if file.summary.language == SourceLanguage::Java => return false,
        None => "",
    };
    if pkg == file.summary.package {
        return false;
    }
    if is_default_import_package(&pkg, file.summary.language) {
        return false;
    }
    !file.summary.imports.iter().any(|imp| {
        // #401: `import a.b.C as D` binds only `D`, not `C`, so it must never satisfy a
        // needed import of `a.b.C` (same for aliased extension imports).
        (!imp.is_wildcard && imp.alias.is_none() && imp.path == fqn)
            || (imp.is_wildcard && imp.path == pkg)
    })
}

/// Line-start table built once per code-action request (#401): every line lookup and every
/// byte→line/col conversion below is a binary search instead of rescanning from byte 0.
struct LineStarts {
    starts: Vec<usize>,
}

impl LineStarts {
    fn new(text: &str) -> Self {
        let mut starts = vec![0usize];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
        }
        Self { starts }
    }

    /// Byte offset where `line` starts (clamped to `text.len()`).
    fn line_start(&self, text: &str, line: u32) -> usize {
        self.starts
            .get(line as usize)
            .copied()
            .unwrap_or(text.len())
            .min(text.len())
    }

    /// Byte offset just past `line` (including its newline), clamped to `text.len()`.
    fn line_end(&self, text: &str, line: u32) -> usize {
        let start = self.line_start(text, line);
        if start >= text.len() {
            return text.len();
        }
        text[start..]
            .find('\n')
            .map(|off| start + off + 1)
            .unwrap_or(text.len())
    }

    fn to_line_col(&self, text: &str, byte_offset: usize) -> (u32, u32) {
        let clamped = byte_offset.min(text.len());
        let line = self
            .starts
            .partition_point(|&s| s <= clamped)
            .saturating_sub(1);
        let col = clamped.saturating_sub(self.starts[line]);
        (line as u32, col as u32)
    }
}

fn import_rendered(imp: &ImportDecl, language: SourceLanguage) -> String {
    let mut s = String::from("import ");
    // Java static imports must keep the keyword: `import a.B.c;` does not compile.
    if imp.is_static {
        s.push_str("static ");
    }
    s.push_str(&imp.path);
    if imp.is_wildcard {
        s.push_str(".*");
    }
    if let Some(alias) = &imp.alias {
        s.push_str(" as ");
        s.push_str(alias);
    }
    if language == SourceLanguage::Java {
        s.push(';');
    }
    s
}

/// Name an import binds in the file: its alias, else the last path segment.
fn import_binding_name(imp: &ImportDecl) -> Option<&str> {
    if let Some(alias) = imp.alias.as_deref() {
        return Some(alias);
    }
    imp.path.rsplit('.').next().filter(|n| !n.is_empty())
}

/// Operator functions are called through syntax (`a + b`, `xs[0]`, destructuring) that never
/// emits an occurrence with the function's name, so their imports must never be judged unused.
fn is_operator_like_import_name(name: &str) -> bool {
    let base = name.trim_end_matches("Assign");
    matches!(
        base,
        "plus"
            | "minus"
            | "times"
            | "div"
            | "rem"
            | "mod"
            | "unaryMinus"
            | "unaryPlus"
            | "inc"
            | "dec"
            | "not"
            | "contains"
            | "get"
            | "set"
            | "invoke"
            | "iterator"
            | "next"
            | "hasNext"
            | "compareTo"
            | "equals"
            | "hashCode"
            | "toString"
            | "rangeTo"
            | "rangeUntil"
            | "getValue"
            | "setValue"
            | "provideDelegate"
    ) || name
        .strip_prefix("component")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
}

fn resolved_target_matches_import(
    idx: &WorkspaceIndex,
    target: &ResolvedTarget,
    path: &str,
) -> bool {
    match target {
        ResolvedTarget::WorkspaceDecl(did) => {
            let fqn = &idx.decl(*did).fqn;
            fqn == path || fqn.starts_with(&format!("{path}."))
        }
        ResolvedTarget::BinarySymbol {
            fqn, member_name, ..
        } => {
            fqn == path
                || fqn.starts_with(&format!("{path}."))
                || member_name
                    .as_ref()
                    .is_some_and(|m| format!("{fqn}.{m}") == path)
                // #359: a top-level extension/property lives in a JVM file facade
                // (`...layout.PaddingKt`) but is imported by its package-level declaration
                // path (`...layout.padding`). Dropping that import breaks compilation.
                || member_name.as_ref().is_some_and(|m| {
                    idx.binary
                        .lookup_fqn(fqn)
                        .is_some_and(|c| c.kind == BinaryClassKind::FileFacade)
                        && fqn
                            .rsplit_once('.')
                            .is_some_and(|(pkg, _)| format!("{pkg}.{m}") == path)
                })
        }
        // Resource/namespace imports cannot be matched by FQN: keep them.
        ResolvedTarget::AndroidResource { .. } | ResolvedTarget::AndroidNamespace { .. } => true,
        ResolvedTarget::FileFacade { file } => {
            knav_index::file_facade_fqn(idx.file(*file)).is_some_and(|fqn| fqn == path)
        }
        ResolvedTarget::LocalVar { .. }
        | ResolvedTarget::NamedParam { .. }
        | ResolvedTarget::TypeParam { .. } => false,
    }
}

/// Names referenced from KDoc `[Link]` / Javadoc `{@link Link}` documentation. Comment text is
/// never an `IdentOccurrence`, so import hygiene has to consult the doc blocks directly (#294).
fn doc_referenced_names(source_text: &str) -> FxHashSet<String> {
    let mut out = FxHashSet::default();
    let mut rest = source_text;
    while let Some(start) = rest.find("/**") {
        let after = &rest[start + 3..];
        let Some(end) = after.find("*/") else {
            break;
        };
        collect_doc_refs(&after[..end], &mut out);
        rest = &after[end + 2..];
    }
    out
}

fn collect_doc_refs(doc: &str, out: &mut FxHashSet<String>) {
    // KDoc: `[Widget]`, `[Widget.member]`, `[label][Widget]`.
    let mut rest = doc;
    while let Some(open) = rest.find('[') {
        let after = &rest[open + 1..];
        let Some(close) = after.find(']') else {
            break;
        };
        insert_doc_target_idents(&after[..close], out);
        rest = &after[close + 1..];
    }
    // Javadoc: `{@link Widget}` / `{@linkplain Widget#member}`.
    for tag in ["{@link", "{@linkplain"] {
        let mut rest = doc;
        while let Some(open) = rest.find(tag) {
            let after = &rest[open + tag.len()..];
            let Some(close) = after.find('}') else {
                break;
            };
            insert_doc_target_idents(&after[..close], out);
            rest = &after[close + 1..];
        }
    }
}

fn insert_doc_target_idents(target: &str, out: &mut FxHashSet<String>) {
    let mut cur = String::new();
    for c in target.chars() {
        if c.is_alphanumeric() || c == '_' {
            cur.push(c);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
}

/// An import is unused when its bound name has no occurrence in the file that resolves back to
/// it. Wildcard, operator, unresolvable and doc-referenced imports are kept conservatively (#209,
/// #294).
/// #415: an import may name a binary typealias (`kotlin.test.Test` -> `org.junit.Test`) whose
/// expansion is the resolved target, so the import path never equals the target FQN.
fn import_path_expands_to_target(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    imp: &ImportDecl,
    target: &ResolvedTarget,
) -> bool {
    if imp.is_wildcard {
        return false;
    }
    let Some(expanded) = resolve_binary_typealias_target(
        idx,
        file_id,
        enclosing,
        &TypeExpr::parse(&imp.path),
        ResolveMode::Strict,
    ) else {
        return false;
    };
    expanded.identity().is_some() && expanded.identity() == target.identity()
}

/// #415: `static_import_brings_member` (#337) only needs the occurrence and a candidate
/// declaration; try every workspace declaration sharing the occurrence's name.
fn static_import_brings_workspace_member(
    idx: &WorkspaceIndex,
    file_id: FileId,
    occ: &knav_syntax::IdentOccurrence,
) -> bool {
    idx.name_to_decls
        .get(&*occ.name)
        .is_some_and(|decls| decls.iter().any(|&did| {
            static_import_brings_member(idx, file_id, occ, did)
        }))
}

fn import_is_unused(
    idx: &WorkspaceIndex,
    file_id: FileId,
    imp: &ImportDecl,
    doc_refs: &FxHashSet<String>,
) -> bool {
    if imp.is_wildcard {
        return false;
    }
    let Some(name) = import_binding_name(imp) else {
        return false;
    };
    if is_operator_like_import_name(name) || doc_refs.contains(name) {
        return false;
    }
    let file = idx.file(file_id);
    for occ in &file.summary.occurrences {
        if &*occ.name != name || occ.kind == OccKind::ImportRef {
            continue;
        }
        match resolve_occurrence_with_mode(idx, file_id, occ, ResolveMode::Strict) {
            Some(target) => {
                if resolved_target_matches_import(idx, &target, &imp.path) {
                    return false;
                }
                // #415/#337: a Java static import may reach a workspace member through a JVM
                // owner that differs from the declaration's FQN (file facade, `@JvmStatic`
                // companion, inherited static). The occurrence may even resolve to an unrelated
                // stdlib member first (`run()` -> `kotlin.Any.run`), so check every workspace
                // declaration with the imported name.
                if static_import_brings_workspace_member(idx, file_id, occ) {
                    return false;
                }
                if import_path_expands_to_target(idx, file_id, occ.enclosing_decl, imp, &target) {
                    return false;
                }
            }
            // Cannot prove it is unused -> keep.
            None => return false,
        }
    }
    true
}

fn unused_import_indices(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
) -> FxHashSet<usize> {
    let file = idx.file(file_id);
    let doc_refs = doc_referenced_names(source_text);
    let mut out = FxHashSet::default();
    for (i, imp) in file.summary.imports.iter().enumerate() {
        if import_is_unused(idx, file_id, imp, &doc_refs) {
            out.insert(i);
        }
    }
    out
}

fn import_deletion_edit(text: &str, imp: &ImportDecl, lines: &LineStarts) -> CodeActionEdit {
    let start_byte = (imp.span.start_byte as usize).min(text.len());
    let end_byte = (imp.span.end_byte as usize).min(text.len());
    let line_start = lines.line_start(text, imp.span.start_line).min(start_byte);
    let line_end = lines.line_end(text, imp.span.end_line).max(end_byte);
    let alone_on_line = text[line_start..start_byte].trim().is_empty()
        && text[end_byte..line_end].trim().is_empty();
    let (start, end) = if alone_on_line {
        (line_start, line_end)
    } else {
        (start_byte, end_byte)
    };
    let (sl, sc) = lines.to_line_col(text, start);
    let (el, ec) = lines.to_line_col(text, end);
    CodeActionEdit {
        start_line: sl,
        start_col: sc,
        end_line: el,
        end_col: ec,
        new_text: String::new(),
    }
}

fn collect_import_hygiene_actions(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    lines: &LineStarts,
    out: &mut Vec<CodeActionSuggestion>,
) {
    let imports = &idx.file(file_id).summary.imports;
    if imports.is_empty() {
        return;
    }
    let language = idx.file(file_id).summary.language;
    let unused = unused_import_indices(idx, file_id, source_text);

    // Per-import quickfix when the cursor sits on an unused import line.
    for (i, imp) in imports.iter().enumerate() {
        if !unused.contains(&i) || line < imp.span.start_line || line > imp.span.end_line {
            continue;
        }
        out.push(CodeActionSuggestion {
            title: format!(
                "Remove unused import '{}'",
                import_rendered(imp, language)
                    .trim_start_matches("import ")
                    .trim_end_matches(';')
            ),
            kind: SuggestionKind::QuickFix,
            is_preferred: false,
            edits: vec![import_deletion_edit(source_text, imp, lines)],
        });
    }

    // File-wide `source.organizeImports`: drop unused imports and sort/dedupe the rest.
    let mut block_start = u32::MAX;
    let mut block_end = 0u32;
    for imp in imports {
        let ls = lines.line_start(source_text, imp.span.start_line);
        let start = (imp.span.start_byte as usize).min(source_text.len());
        let end = (imp.span.end_byte as usize).min(source_text.len());
        let le = lines.line_end(source_text, imp.span.end_line);
        if !source_text[ls.min(start)..start].trim().is_empty()
            || !source_text[end..le.max(end)].trim().is_empty()
        {
            // Code or a comment shares the line: never rewrite the block.
            return;
        }
        block_start = block_start.min(imp.span.start_line);
        block_end = block_end.max(imp.span.end_line);
    }
    let import_lines: FxHashSet<u32> = imports
        .iter()
        .flat_map(|i| i.span.start_line..=i.span.end_line)
        .collect();
    for l in block_start..=block_end {
        if import_lines.contains(&l) {
            continue;
        }
        let ls = lines.line_start(source_text, l);
        let le = lines.line_end(source_text, l);
        if !source_text[ls..le].trim().is_empty() {
            // A comment between imports would be destroyed by the rewrite.
            return;
        }
    }

    let mut original: Vec<String> = Vec::new();
    let mut kept_regular: Vec<String> = Vec::new();
    let mut kept_static: Vec<String> = Vec::new();
    for (i, imp) in imports.iter().enumerate() {
        let rendered = import_rendered(imp, language);
        if !original.contains(&rendered) {
            original.push(rendered.clone());
        }
        if unused.contains(&i) {
            continue;
        }
        let kept = if imp.is_static {
            &mut kept_static
        } else {
            &mut kept_regular
        };
        if !kept.contains(&rendered) {
            kept.push(rendered);
        }
    }
    // #415: duplicates are a real defect even when the deduped kept set equals the deduped
    // original set; the early return below must not swallow that edit.
    let has_duplicates = imports.len() != original.len();
    kept_regular.sort();
    kept_static.sort();
    // Java convention: regular imports, then a blank line, then the static block.
    let mut kept = kept_regular;
    if !kept_static.is_empty() {
        if !kept.is_empty() {
            kept.push(String::new());
        }
        kept.extend(kept_static);
    }
    // A pure grouping/blank-line change is not worth an edit.
    let kept_flat: Vec<&String> = kept.iter().filter(|l| !l.is_empty()).collect();
    if !has_duplicates
        && kept_flat
            .iter()
            .map(|l| l.as_str())
            .eq(original.iter().map(|l| l.as_str()))
    {
        return;
    }

    let start = lines.line_start(source_text, block_start);
    let end = lines.line_start(source_text, block_end.saturating_add(1));
    let (sl, sc) = lines.to_line_col(source_text, start);
    let (el, ec) = lines.to_line_col(source_text, end);
    let new_text = if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    };
    out.push(CodeActionSuggestion {
        title: "Organize imports".to_string(),
        kind: SuggestionKind::SourceOrganizeImports,
        is_preferred: false,
        edits: vec![CodeActionEdit {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
            new_text,
        }],
    });
}

/// `Add 'override' modifier` (#361): a Kotlin member that hides a supertype member without
/// the `override` modifier is a hard compile error. The quickfix is only offered when a
/// compatible supertype member is positively found, so it can never introduce an
/// "'x' overrides nothing" error.
fn collect_override_modifier_action(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    col: u32,
    lines: &LineStarts,
    out: &mut Vec<CodeActionSuggestion>,
) {
    let file = idx.file(file_id);
    if file.summary.language != SourceLanguage::Kotlin || file.is_external {
        return;
    }
    match file.summary.occurrence_at(line, col).map(|(_, o)| o.kind) {
        Some(OccKind::DeclName) => {}
        _ => return,
    }
    let target = match resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict) {
        Some(ResolvedTarget::WorkspaceDecl(did)) => did,
        _ => return,
    };
    if target.file != file_id {
        return;
    }
    let member = idx.decl(target);
    if member.modifiers.is_override
        || member.receiver_type.is_some()
        || !matches!(member.kind, DeclKind::Function | DeclKind::Property)
    {
        return;
    }
    let Some(parent_idx) = member.parent_idx else {
        return;
    };
    let type_decl = DeclId {
        file: file_id,
        idx: parent_idx,
    };
    let parent_kind = idx.decl(type_decl).kind;
    if !parent_kind.is_type() && parent_kind != DeclKind::EnumEntry {
        return;
    }
    if !has_overridable_supertype_member(idx, type_decl, member) {
        return;
    }
    let Some(insert_at) = modifier_insert_offset(source_text, member) else {
        return;
    };
    let (sl, sc) = lines.to_line_col(source_text, insert_at);
    out.push(CodeActionSuggestion {
        title: "Add 'override' modifier".to_string(),
        kind: SuggestionKind::QuickFix,
        is_preferred: true,
        edits: vec![CodeActionEdit {
            start_line: sl,
            start_col: sc,
            end_line: sl,
            end_col: sc,
            new_text: "override ".to_string(),
        }],
    });
}

/// Walk the workspace supertype graph of `type_decl`, carrying the type-argument substitution
/// of each inheritance edge so generic supertype members are compared with concrete types.
fn collect_supertypes_with_subst(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    subst: &[(String, String)],
    visited: &mut FxHashSet<DeclId>,
    out: &mut Vec<(DeclId, Vec<(String, String)>)>,
) {
    let d = idx.decl(type_decl);
    for sup in &d.supertypes {
        let expr = TypeExpr::parse(sup);
        let expr = if subst.is_empty() {
            expr
        } else {
            expr.substitute(subst)
        };
        let Some(ResolvedTarget::WorkspaceDecl(sid)) = resolve_type_target_with_mode(
            idx,
            type_decl.file,
            &expr.base,
            d.parent_idx,
            ResolveMode::Strict,
        ) else {
            continue;
        };
        if idx.file(sid.file).is_external || !visited.insert(sid) {
            continue;
        }
        let sd = idx.decl(sid);
        let inner: Vec<(String, String)> = sd
            .type_params
            .iter()
            .cloned()
            .zip(expr.args.iter().cloned())
            .collect();
        out.push((sid, inner.clone()));
        collect_supertypes_with_subst(idx, sid, &inner, visited, out);
    }
}

fn has_overridable_supertype_member(
    idx: &WorkspaceIndex,
    type_decl: DeclId,
    member: &knav_syntax::DeclSummary,
) -> bool {
    let mut visited: FxHashSet<DeclId> = FxHashSet::default();
    let mut supers = Vec::new();
    collect_supertypes_with_subst(idx, type_decl, &[], &mut visited, &mut supers);
    supers.iter().any(|(sid, subst)| {
        idx.members_of(*sid)
            .iter()
            .any(|&mid| override_candidate_compatible(idx.decl(mid), member, subst))
    })
}

/// Strict signature compatibility: an offered `override` must actually override. Unlike the
/// stub-rendering helper, `Any`/`Unit`/`Object` are NOT treated as interchangeable here.
fn override_candidate_compatible(
    cand: &knav_syntax::DeclSummary,
    member: &knav_syntax::DeclSummary,
    subst: &[(String, String)],
) -> bool {
    if cand.name != member.name
        || cand.visibility == Visibility::Private
        || cand.modifiers.is_static
        || cand.receiver_type.is_some()
    {
        return false;
    }
    // #401: an override can keep or widen visibility, never narrow it (`private override` and
    // `internal override` of a public member do not compile).
    if visibility_rank(member.visibility) < visibility_rank(cand.visibility) {
        return false;
    }
    let same_type = |a: &str, b: &str| -> bool {
        let a = substitute_type(a, subst);
        TypeExpr::parse(&a).format() == TypeExpr::parse(b).format()
    };
    match (cand.kind, member.kind) {
        (DeclKind::Function, DeclKind::Function) => {
            // #472: `suspend` is part of the signature; a non-suspend function cannot override
            // a suspend one (and vice versa).
            if cand.modifiers.is_suspend != member.modifiers.is_suspend {
                return false;
            }
            // #401/#472: a same-arity override with an incompatible return type is a compile
            // error. A missing annotation on a block body means `Unit`, so it is compared too
            // instead of being treated as unknown.
            let at = cand.return_type.as_deref().unwrap_or("Unit");
            let bt = member.return_type.as_deref().unwrap_or("Unit");
            if !same_type(at, bt) {
                return false;
            }
            cand.params.len() == member.params.len()
                && cand.params.iter().zip(member.params.iter()).all(|(a, b)| {
                    a.is_vararg == b.is_vararg
                        && match (&a.type_ref, &b.type_ref) {
                            (Some(at), Some(bt)) => same_type(at, bt),
                            // Unknown parameter type: never risk a bogus override.
                            _ => false,
                        }
                })
        }
        (DeclKind::Property, DeclKind::Property) => {
            if cand.modifiers.is_mutable && !member.modifiers.is_mutable {
                return false;
            }
            match (&cand.return_type, &member.return_type) {
                (Some(at), Some(bt)) => same_type(at, bt),
                _ => false,
            }
        }
        _ => false,
    }
}

/// Ordering used to reject access-narrowing overrides: public > protected > internal > private.
fn visibility_rank(v: Visibility) -> u8 {
    match v {
        Visibility::Public => 3,
        Visibility::Protected => 2,
        Visibility::Internal => 1,
        Visibility::Private => 0,
    }
}

/// Byte offset where an `override ` modifier can be inserted: directly before the `fun`/`val`/
/// `var` keyword, after any annotations and existing modifiers.
fn modifier_insert_offset(text: &str, decl: &knav_syntax::DeclSummary) -> Option<usize> {
    let start = (decl.full_span.start_byte as usize).min(text.len());
    let end = (decl.name_span.start_byte as usize).min(text.len());
    if start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return None;
    }
    let header = &text[start..end];
    let bytes = header.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b if b.is_ascii_whitespace() => i += 1,
            b'@' => {
                i += 1;
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.' | b':'))
                {
                    i += 1;
                }
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'(' {
                    i = skip_balanced_parens(bytes, i);
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            b'"' | b'\'' => i = skip_string_literal(bytes, i),
            b if b.is_ascii_alphabetic() || b == b'_' => {
                let word_start = i;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                if matches!(&header[word_start..i], "fun" | "val" | "var") {
                    return Some(start + word_start);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn skip_string_literal(bytes: &[u8], mut i: usize) -> usize {
    let quote = bytes[i];
    i += 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i += 1;
    }
    i
}

fn skip_balanced_parens(bytes: &[u8], mut i: usize) -> usize {
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                i += 1;
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i;
                }
            }
            b'"' | b'\'' => i = skip_string_literal(bytes, i),
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
            }
            _ => i += 1,
        }
    }
    i
}

fn collect_safe_delete_action(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    col: u32,
    lines: &LineStarts,
    out: &mut Vec<CodeActionSuggestion>,
) {
    if let Some(action) = safe_delete_action_with_lines(idx, file_id, source_text, line, col, lines)
    {
        out.push(action);
    }
}

/// Eagerly compute the `Safe Delete` suggestion at `(line, utf8_col)`.
///
/// `codeAction/resolve` calls this too, so the lazy and eager paths are guaranteed to emit the
/// exact same title and edits.
pub fn safe_delete_action(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
) -> Option<CodeActionSuggestion> {
    let lines = LineStarts::new(source_text);
    safe_delete_action_with_lines(idx, file_id, source_text, line, utf8_col, &lines)
}

fn safe_delete_action_with_lines(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    col: u32,
    lines: &LineStarts,
) -> Option<CodeActionSuggestion> {
    let (title, edits) = plan_safe_delete(idx, file_id, source_text, line, col, lines).ok()?;
    Some(CodeActionSuggestion {
        title,
        kind: SuggestionKind::Refactor,
        is_preferred: false,
        edits,
    })
}

/// Cheap anchor for a deferred `Safe Delete` action: verify the cursor sits on a workspace
/// declaration name in its own file and return the action title WITHOUT running any workspace
/// reference search. `codeAction/resolve` later calls [`safe_delete_action`] to fill in the edit.
pub fn safe_delete_title(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line: u32,
    col: u32,
) -> Option<String> {
    let file = idx.get_file(file_id)?;
    if file.is_external {
        return None;
    }
    match file.summary.occurrence_at(line, col).map(|(_, o)| o.kind) {
        Some(OccKind::DeclName) => {}
        _ => return None,
    }
    let target = match resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict)? {
        ResolvedTarget::WorkspaceDecl(did) => did,
        _ => return None,
    };
    let decl = idx.decl(target);
    if decl.kind == DeclKind::Constructor || target.file != file_id {
        return None;
    }
    if let Some(parent_idx) = decl.parent_idx {
        let parent = idx.decl(DeclId {
            file: target.file,
            idx: parent_idx,
        });
        if parent.params.iter().any(|p| p.span == decl.name_span) {
            return None;
        }
    }
    Some(format!("Safe Delete '{}'", decl.name))
}

/// Plan a `Safe Delete` for the declaration at `(line, utf8_col)`.
///
/// The declaration is deleted whole, together with every declaration nested inside it, but
/// only when nothing outside that span still refers to it (or to one of its members/overrides).
/// Otherwise this refuses with a reason: a partial delete that leaves dangling references is
/// never emitted. Rename admissibility ([`can_rename_at`]) is reused because it already rejects
/// targets whose references cannot be tracked completely (operator conventions, ambiguous
/// overloads, external libraries, ...).
fn plan_safe_delete(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    col: u32,
    lines: &LineStarts,
) -> Result<(String, Vec<CodeActionEdit>), String> {
    let file = idx
        .get_file(file_id)
        .ok_or_else(|| "File not indexed".to_string())?;
    if file.is_external {
        return Err("Cannot safe-delete inside an external library file".to_string());
    }
    // Only the declaration name is a safe-delete anchor: offering it on every usage would run a
    // workspace reference search on each code-action request for no added value.
    match file.summary.occurrence_at(line, col).map(|(_, o)| o.kind) {
        Some(OccKind::DeclName) => {}
        _ => return Err("Safe delete is only offered on a declaration name".to_string()),
    }

    // Resolve first: a constructor shares its class's name, and deleting the whole class from a
    // constructor call site would be a surprise. Refuse instead of widening the target.
    let raw_target = resolve_at_with_mode(idx, file_id, line, col, ResolveMode::Strict)
        .ok_or_else(|| "No deletable symbol at cursor".to_string())?;
    let target = match raw_target {
        ResolvedTarget::WorkspaceDecl(did) => did,
        _ => return Err("Safe delete only supports workspace declarations".to_string()),
    };
    if idx.decl(target).kind == DeclKind::Constructor {
        return Err("Cannot safe-delete a constructor independently of its class".to_string());
    }
    if target.file != file_id {
        return Err("Safe delete is only offered in the declaration's own file".to_string());
    }

    // Primary-constructor `val`/`var` parameters are only one element of the parameter list:
    // deleting them alone would leave a malformed signature and stale positional call sites.
    if let Some(parent_idx) = idx.decl(target).parent_idx {
        let parent = idx.decl(DeclId {
            file: target.file,
            idx: parent_idx,
        });
        if parent
            .params
            .iter()
            .any(|p| p.span == idx.decl(target).name_span)
        {
            return Err("Cannot safe-delete a primary constructor parameter/property".to_string());
        }
    }

    // Reuse rename admissibility: external targets, convention/operator call sites that carry no
    // identifier occurrence, ambiguous overloads and other untrackable references are refused.
    can_rename_at(idx, file_id, line, col)?;

    let decl = idx.decl(target);
    if trusted_disk_slice(source_text, decl).is_none() {
        return Err(
            "Document changed since it was indexed; save and retry safe delete".to_string(),
        );
    }
    let delete_span = decl.full_span;

    // Deleting a type also deletes every declaration nested in it, so references to those
    // members (and override-family declarations) must block the delete too.
    let mut subtree = vec![target];
    let mut stack = vec![target];
    while let Some(parent) = stack.pop() {
        for &member in idx.members_of(parent) {
            subtree.push(member);
            stack.push(member);
        }
    }

    for &did in &subtree {
        let d = idx.decl(did);
        // `include_declaration` also surfaces other declarations of an override family: deleting
        // one member of a family would leave the rest dangling.
        for r in find_references_for_decl(idx, did, true) {
            if r.file_id == Some(file_id)
                && r.span.start_byte >= delete_span.start_byte
                && r.span.end_byte <= delete_span.end_byte
            {
                // Inside the deleted span (self-recursion, member-to-member uses): goes away too.
                continue;
            }
            if r.is_declaration && r.file_id == Some(did.file) && r.span == d.name_span {
                continue;
            }
            return Err(format!(
                "Cannot safely delete `{}`: it is still referenced",
                decl.name
            ));
        }
    }

    let mut start = delete_span.start_byte as usize;
    let mut end = delete_span.end_byte as usize;
    if end > source_text.len()
        || !source_text.is_char_boundary(start)
        || !source_text.is_char_boundary(end)
    {
        return Err(
            "Document changed since it was indexed; save and retry safe delete".to_string(),
        );
    }
    // An enum entry is comma-separated: deleting a non-final entry must take its separator with
    // it, otherwise `{ A, B }` would become the invalid `{ , B }`. For the final entry, take the
    // preceding separator so `{ A, B }` does not become `{ A,  }`.
    if decl.kind == DeclKind::EnumEntry {
        let rest = &source_text[end..];
        let mut consumed = 0usize;
        let mut saw_comma = false;
        for (off, ch) in rest.char_indices() {
            match ch {
                ',' => {
                    consumed = off + 1;
                    saw_comma = true;
                    break;
                }
                c if c.is_whitespace() => continue,
                _ => break,
            }
        }
        if saw_comma {
            while consumed < rest.len() && matches!(rest.as_bytes()[consumed], b' ' | b'\t') {
                consumed += 1;
            }
            end += consumed;
        } else {
            let before = &source_text[..start];
            let mut back = before.len();
            while back > 0 && matches!(before.as_bytes()[back - 1], b' ' | b'\t') {
                back -= 1;
            }
            if back > 0 && before.as_bytes()[back - 1] == b',' {
                start = back - 1;
            }
        }
    }
    // A span ending at column 0 belongs to the previous line for whole-line deletion.
    let end_line = if delete_span.end_col == 0 && delete_span.end_line > delete_span.start_line {
        delete_span.end_line - 1
    } else {
        delete_span.end_line
    };
    let line_start = lines
        .line_start(source_text, delete_span.start_line)
        .min(start);
    let line_end = lines.line_end(source_text, end_line).max(end);
    let alone_on_lines = source_text[line_start..start].trim().is_empty()
        && source_text[end..line_end].trim().is_empty();
    let (del_start, del_end) = if alone_on_lines {
        // Collapse one blank separator line so deleting a declaration between two blank lines
        // does not leave a double blank line behind.
        let mut block_end = line_end;
        if block_end < source_text.len() {
            let next_line = lines.to_line_col(source_text, block_end).0;
            let next_end = lines.line_end(source_text, next_line);
            let prev_blank = line_start == 0
                || source_text[lines
                    .line_start(source_text, delete_span.start_line.saturating_sub(1))
                    ..line_start]
                    .trim()
                    .is_empty();
            if prev_blank && source_text[block_end..next_end].trim().is_empty() {
                block_end = next_end;
            }
        }
        (line_start, block_end)
    } else {
        (start, end)
    };
    let (sl, sc) = lines.to_line_col(source_text, del_start);
    let (el, ec) = lines.to_line_col(source_text, del_end);
    Ok((
        format!("Safe Delete '{}'", decl.name),
        vec![CodeActionEdit {
            start_line: sl,
            start_col: sc,
            end_line: el,
            end_col: ec,
            new_text: String::new(),
        }],
    ))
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

#[cfg(test)]
mod tests {
    use super::*;
    use knav_binary::{BinaryClass, BinaryMember, BinaryTypeAlias};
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

    fn apply_edits(text: &str, edits: &[CodeActionEdit]) -> String {
        let mut spans: Vec<(usize, usize, String)> = edits
            .iter()
            .map(|e| {
                (
                    line_col_to_byte(text, e.start_line, e.start_col) as usize,
                    line_col_to_byte(text, e.end_line, e.end_col) as usize,
                    e.new_text.clone(),
                )
            })
            .collect();
        spans.sort_by_key(|(s, _, _)| *s);
        let mut out = String::new();
        let mut pos = 0usize;
        for (start, end, new_text) in spans {
            out.push_str(&text[pos..start]);
            out.push_str(&new_text);
            pos = end;
        }
        out.push_str(&text[pos..]);
        out
    }

    fn organize(src: &str, idx: &WorkspaceIndex, fid: FileId) -> String {
        let actions = code_actions_at(idx, fid, src, 0, 0);
        let organize = actions
            .iter()
            .find(|a| a.title == "Organize imports")
            .unwrap_or_else(|| panic!("expected Organize imports: {actions:?}"));
        apply_edits(src, &organize.edits)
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

    fn mk_binary_member(name: &str, receiver: Option<&str>) -> BinaryMember {
        BinaryMember::new(
            name,
            true,
            false,
            false,
            false,
            false,
            false,
            receiver.map(str::to_string),
            Vec::new(),
            Vec::new(),
            &[],
            "Unit",
        )
    }

    /// #360: `import static a.B.c;` must keep the `static` keyword (and the Java `;`) when
    /// organize-imports rewrites the import block, otherwise the file stops compiling.
    #[test]
    fn organize_imports_preserves_java_static_imports() {
        // The static import comes first, so a plain lexicographic sort reorders the block.
        let src = "package p;\n\nimport static java.util.Collections.emptyList;\nimport java.util.List;\n\nclass A {\n    List<String> xs = emptyList();\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/java/p/A.java", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/A.java"))
            .unwrap();
        let applied = organize(src, &idx, fid);
        assert!(
            applied.contains("import static java.util.Collections.emptyList;"),
            "static import lost its `static` keyword: {applied}"
        );
        assert!(
            applied.contains("import java.util.List;"),
            "non-static import must keep its `;`: {applied}"
        );
    }

    /// #359: an extension function imported by its package-level path is used when the resolved
    /// target is the JVM facade class (`p.ext.Helper` + member `foo`), never dropped as unused.
    #[test]
    fn organize_imports_keeps_binary_extension_function_import() {
        let src = "package p\n\nimport p.base.Base\nimport p.ext.foo\nimport p.unused.X\n\nfun f(b: Base) = b.foo()\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        idx.binary.classes.push(mk_binary_class(
            "p.base.Base",
            BinaryClassKind::Class,
            Vec::new(),
        ));
        idx.binary.classes.push(mk_binary_class(
            "p.ext.Helper",
            BinaryClassKind::FileFacade,
            vec![mk_binary_member("foo", Some("p.base.Base"))],
        ));
        idx.binary.rebuild_maps();
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let file = idx.file(fid);
        let occ = file
            .summary
            .occurrences
            .iter()
            .find(|o| &*o.name == "foo" && o.kind != OccKind::ImportRef)
            .expect("foo occurrence");
        let target = resolve_occurrence_with_mode(&idx, fid, occ, ResolveMode::Strict)
            .unwrap_or_else(|| panic!("foo must resolve to the binary extension"));
        match &target {
            ResolvedTarget::BinarySymbol {
                fqn, member_name, ..
            } => {
                assert_eq!(fqn, "p.ext.Helper");
                assert_eq!(member_name.as_deref(), Some("foo"));
            }
            other => panic!("expected BinarySymbol, got {other:?}"),
        }
        let applied = organize(src, &idx, fid);
        assert!(
            applied.contains("import p.ext.foo"),
            "extension-function import must be kept: {applied}"
        );
        assert!(
            !applied.contains("p.unused.X"),
            "truly unused import must still be removed: {applied}"
        );
    }

    /// #415: a duplicated import is a real problem even though sorting/deduping the kept set
    /// leaves it unchanged; organize-imports must still emit an edit that removes the duplicate.
    #[test]
    fn organize_imports_removes_duplicate_import() {
        let src = "package p\n\nimport p.A\nimport p.A\n\nclass B { val a = A() }\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/A.kt", "package p\nclass A\n"),
            ("app/src/main/kotlin/p/B.kt", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/B.kt"))
            .unwrap();
        let applied = organize(src, &idx, fid);
        assert_eq!(
            applied.matches("import p.A").count(),
            1,
            "duplicate import must be removed: {applied}"
        );
    }

    /// #415: a Java static import can name a workspace member through a JVM owner that differs
    /// from the declaration's FQN (Kotlin file facade, `@JvmStatic` companion, inherited static).
    #[test]
    fn organize_imports_keeps_static_import_of_workspace_member_through_jvm_owner() {
        let src = "package com.ex;\n\nimport static com.ex.Sub.run;\nimport static com.ex.Foo.bar;\nimport static com.ex.ContextKt.navigateTo;\nimport java.util.List;\n\nclass Use { int x = bar() + navigateTo(); List<String> ys; void y() { run(); } }\n";
        let (tmp, idx) = build_single_file(&[
            (
                "app/src/main/kotlin/com/ex/Foo.kt",
                "package com.ex\nclass Foo {\n    companion object {\n        @JvmStatic\n        fun bar(): Int = 1\n    }\n}\n",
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
                "app/src/main/kotlin/com/ex/Context.kt",
                "package com.ex\nfun navigateTo(): Int = 1\n",
            ),
            ("app/src/main/java/com/ex/Use.java", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/com/ex/Use.java"))
            .unwrap();
        let applied = organize(src, &idx, fid);
        for imp in [
            "import static com.ex.ContextKt.navigateTo;",
            "import static com.ex.Foo.bar;",
            "import static com.ex.Sub.run;",
        ] {
            assert!(applied.contains(imp), "{imp} was deleted: {applied}");
        }
    }

    /// #415: `kotlin.test.Test` is a binary typealias for `org.junit.Test`; the import names the
    /// alias, so it must be kept even though the resolved target uses the expanded identity.
    #[test]
    fn organize_imports_keeps_binary_typealias_import() {
        let src = "package p\n\nimport p.A\nimport kotlin.test.Test\n\nclass B { val a = A() }\n\n@Test\nfun t() {}\n";
        let (tmp, mut idx) = build_single_file(&[
            ("app/src/main/kotlin/p/A.kt", "package p\nclass A\n"),
            ("app/src/main/kotlin/p/B.kt", src),
        ]);
        let mut facade = mk_binary_class(
            "kotlin.test.AssertionsKt",
            BinaryClassKind::FileFacade,
            Vec::new(),
        );
        facade.typealiases = vec![BinaryTypeAlias {
            name: "Test".to_string(),
            target: "org.junit.Test".to_string(),
            type_params: Vec::new(),
        }];
        idx.binary.classes.push(facade);
        idx.binary.classes.push(mk_binary_class(
            "org.junit.Test",
            BinaryClassKind::Class,
            Vec::new(),
        ));
        idx.binary.rebuild_maps();
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/B.kt"))
            .unwrap();
        let applied = organize(src, &idx, fid);
        assert!(
            applied.contains("import kotlin.test.Test"),
            "binary typealias import must be kept: {applied}"
        );
    }

    fn pos_of(src: &str, needle: &str, nth: usize) -> (u32, u32) {
        let mut seen = 0;
        for (line, text) in src.lines().enumerate() {
            let mut from = 0;
            while let Some(off) = text[from..].find(needle) {
                if seen == nth {
                    return (line as u32, (from + off) as u32);
                }
                seen += 1;
                from += off + needle.len();
            }
        }
        panic!("{needle} #{nth} not found");
    }

    fn implement_missing(src: &str, idx: &WorkspaceIndex, fid: FileId) -> String {
        let (line, col) = pos_of(src, "class C", 0);
        let actions = code_actions_at(idx, fid, src, line, col + 6);
        let action = actions
            .iter()
            .find(|a| a.title.starts_with("Implement missing members"))
            .unwrap_or_else(|| panic!("expected implement-missing-members: {actions:?}"));
        apply_edits(src, &action.edits)
    }

    /// #474: a binary supertype's type arguments must be substituted into the stub, and a
    /// member's own type parameters must be declared.
    #[test]
    fn implement_missing_substitutes_binary_type_arguments() {
        let src = "package p\n\nclass C : Comparator<Foo>\n";
        let (tmp, mut idx) = build_single_file(&[
            ("app/src/main/kotlin/p/Foo.kt", "package p\nclass Foo\n"),
            ("app/src/main/kotlin/p/C.kt", src),
        ]);
        let mut comparator = mk_binary_class(
            "java.util.Comparator",
            BinaryClassKind::Interface,
            vec![
                BinaryMember::new(
                    "compare",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["T".into(), "T".into()],
                    vec!["p0".into(), "p1".into()],
                    &[],
                    "Int",
                ),
                BinaryMember::new(
                    "map",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["U".into()],
                    vec!["value".into()],
                    &[],
                    "U",
                )
                .with_type_params(&["U".to_string()]),
            ],
        );
        comparator.type_params = vec!["T".to_string()];
        idx.binary.classes.push(comparator);
        idx.binary.rebuild_maps();
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/C.kt"))
            .unwrap();
        let applied = implement_missing(src, &idx, fid);
        assert!(
            applied.contains("override fun compare(p0: Foo, p1: Foo): Int"),
            "{applied}"
        );
        assert!(
            applied.contains("override fun <U> map(value: U): U"),
            "{applied}"
        );
        assert!(!applied.contains("p0: T"), "undeclared T: {applied}");
    }

    /// #474: Java stubs of a Kotlin supertype must use JVM types: nullable primitives boxed,
    /// function types as `FunctionN`, `suspend` takes a `Continuation`, and Kotlin-only
    /// annotations (`@Composable`) are not emitted.
    #[test]
    fn java_stubs_of_kotlin_supertypes_are_jvm_accurate() {
        let kt = "package p\n\ninterface I {\n    fun f(x: Int?): Int?\n    fun g(cb: (Int) -> Unit)\n    suspend fun h(): String\n    @Composable fun c()\n}\n";
        let src = "package p;\n\nclass C implements I {}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/p/I.kt", kt),
            ("app/src/main/java/p/C.java", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/C.java"))
            .unwrap();
        let applied = implement_missing(src, &idx, fid);
        assert!(applied.contains("public Integer f(Integer x)"), "{applied}");
        assert!(
            applied.contains("public void g(kotlin.jvm.functions.Function1<Integer, kotlin.Unit> cb)"),
            "{applied}"
        );
        assert!(
            applied.contains("public Object h(kotlin.coroutines.Continuation<? super String> $continuation)"),
            "{applied}"
        );
        assert!(applied.contains("public void c()"), "{applied}");
        assert!(!applied.contains("@Composable"), "{applied}");
    }

    /// #361: a Kotlin member that hides a supertype member without `override` gets a quickfix
    /// that inserts the modifier (functions and properties).
    #[test]
    fn code_action_adds_missing_override_modifier() {
        let src = "package p\n\ninterface I {\n    fun f()\n    val x: Int\n}\n\nclass C : I {\n    fun f() {}\n    val x: Int = 1\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        let (line, col) = pos_of(src, "fun f()", 1);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        let add = actions
            .iter()
            .find(|a| a.title == "Add 'override' modifier")
            .unwrap_or_else(|| panic!("expected override quickfix for f(): {actions:?}"));
        assert!(add.is_quickfix());
        let applied = apply_edits(src, &add.edits);
        assert!(applied.contains("override fun f() {}"), "{applied}");

        let (line, col) = pos_of(src, "val x: Int = 1", 0);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        let add = actions
            .iter()
            .find(|a| a.title == "Add 'override' modifier")
            .unwrap_or_else(|| panic!("expected override quickfix for x: {actions:?}"));
        let applied = apply_edits(src, &add.edits);
        assert!(applied.contains("override val x: Int = 1"), "{applied}");
    }

    /// #361 (safety): a same-named member with an incompatible signature is not an override,
    /// so no quickfix may be offered (it would not compile).
    #[test]
    fn code_action_no_override_for_incompatible_signature() {
        let src = "package p\n\ninterface I {\n    fun f(a: Int)\n}\n\nclass C : I {\n    fun f(a: String) {}\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "fun f(a: String)", 0);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        assert!(
            !actions.iter().any(|a| a.title.contains("override")),
            "must not offer override for a non-overriding signature: {actions:?}"
        );
    }

    /// #401: an aliased import does not bring the original name into scope, so an unresolved
    /// `C()` still needs the auto-import quickfix.
    #[test]
    fn auto_import_is_offered_when_the_import_is_aliased() {
        let lib = "package a.b\n\nclass Widget\n";
        let src = "package p\n\nimport a.b.Widget as D\n\nfun use() {\n    Widget()\n}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/a/b/C.kt", lib),
            ("app/src/main/kotlin/p/A.kt", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "Widget()", 0);
        let actions = code_actions_at(&idx, fid, src, line, col);
        assert!(
            actions.iter().any(|a| a.title == "Import a.b.Widget"),
            "aliased import must not suppress the auto-import: {actions:?}"
        );
    }

    /// #417: a Kotlin declaration in the root package has no dot in its FQN, but a file in a
    /// named package still needs `import RootThing` to use it.
    #[test]
    fn auto_import_is_offered_for_root_package_kotlin_declaration() {
        let lib = "class RootThing\n";
        let src = "package com.app\n\nfun use() {\n    RootThing()\n}\n";
        let (tmp, idx) = build_single_file(&[
            ("app/src/main/kotlin/RootThing.kt", lib),
            ("app/src/main/kotlin/com/app/Use.kt", src),
        ]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/com/app/Use.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "RootThing()", 0);
        let actions = code_actions_at(&idx, fid, src, line, col);
        assert!(
            actions.iter().any(|a| a.title == "Import RootThing"),
            "root-package declaration must be importable: {actions:?}"
        );
    }

    /// #401: a `private`/`internal` member cannot override a more visible supertype member;
    /// offering `override` would produce code that does not compile.
    #[test]
    fn code_action_no_override_for_narrower_visibility() {
        let src = "package p\n\ninterface I {\n    fun a()\n    fun b()\n}\n\nclass C : I {\n    private fun a() {}\n    internal fun b() {}\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (needle, nth) in [("fun a()", 1), ("fun b()", 1)] {
            let (line, col) = pos_of(src, needle, nth);
            let actions = code_actions_at(&idx, fid, src, line, col + 4);
            assert!(
                !actions.iter().any(|a| a.title.contains("override")),
                "must not weaken visibility for {needle}: {actions:?}"
            );
        }
    }

    /// #401: a same-arity function with a different return type is not a valid override.
    #[test]
    fn code_action_no_override_for_return_type_mismatch() {
        let src = "package p\n\ninterface I {\n    fun f(): String\n}\n\nclass C : I {\n    fun f(): Int = 0\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "fun f(): Int", 0);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        assert!(
            !actions.iter().any(|a| a.title.contains("override")),
            "return type mismatch must not get an override quickfix: {actions:?}"
        );
    }

    /// #472: `suspend` is part of the signature; a plain function cannot override a suspend
    /// member, so no quickfix may be offered.
    #[test]
    fn code_action_no_override_for_suspend_mismatch() {
        let src = "package p\n\ninterface I {\n    suspend fun f()\n}\n\nclass C : I {\n    fun f() {}\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "fun f()", 1);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        assert!(
            !actions.iter().any(|a| a.title.contains("override")),
            "suspend mismatch must not get an override quickfix: {actions:?}"
        );
    }

    /// #472: a block body without a return annotation returns `Unit`, so it cannot override a
    /// member returning `String`.
    #[test]
    fn code_action_no_override_for_missing_return_type_mismatch() {
        let src = "package p\n\ninterface I {\n    fun f(): String\n}\n\nclass C : I {\n    fun f() {}\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "fun f()", 1);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        assert!(
            !actions.iter().any(|a| a.title.contains("override")),
            "Unit cannot override String: {actions:?}"
        );
    }

    /// #361: the modifier goes right before `fun`, after annotations and existing modifiers.
    #[test]
    fn code_action_override_inserted_after_annotations_and_modifiers() {
        let src = "package p\n\ninterface I {\n    fun f()\n}\n\nclass C : I {\n    @Suppress(\"unused\")\n    fun f() {}\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let (line, col) = pos_of(src, "fun f() {}", 0);
        let actions = code_actions_at(&idx, fid, src, line, col + 4);
        let add = actions
            .iter()
            .find(|a| a.title == "Add 'override' modifier")
            .unwrap_or_else(|| panic!("expected override quickfix: {actions:?}"));
        let applied = apply_edits(src, &add.edits);
        assert!(applied.contains("override fun f() {}"), "{applied}");
        assert!(applied.contains("@Suppress(\"unused\")"), "{applied}");
    }

    /// #489: `context.only` gates the collectors themselves, so a `quickfix`-only request
    /// can never run the `Safe Delete` reference search.
    #[test]
    fn only_filtering_skips_disallowed_collectors() {
        let all = collector_plan(None);
        assert_eq!(
            all,
            CollectorPlan {
                auto_import: true,
                implement_members: true,
                import_hygiene: true,
                override_modifier: true,
                safe_delete: true,
            }
        );

        let quickfix = collector_plan(Some(&["quickfix"]));
        assert!(quickfix.auto_import && quickfix.implement_members && quickfix.override_modifier);
        assert!(quickfix.import_hygiene, "remove-unused-import is a quickfix");
        assert!(!quickfix.safe_delete, "Safe Delete must not run for quickfix-only");

        let organize = collector_plan(Some(&["source.organizeImports"]));
        assert!(organize.import_hygiene);
        assert!(
            !organize.auto_import
                && !organize.implement_members
                && !organize.override_modifier
                && !organize.safe_delete
        );

        // Hierarchical prefixes: `source` includes `source.organizeImports`.
        let source = collector_plan(Some(&["source"]));
        assert!(source.import_hygiene && !source.safe_delete);

        let refactor = collector_plan(Some(&["refactor"]));
        assert!(refactor.safe_delete);
        assert!(!refactor.implement_members && !refactor.import_hygiene && !refactor.auto_import);

        // An explicit empty list allows nothing (the LSP layer normalizes it to `None`).
        assert_eq!(
            collector_plan(Some(&[])),
            CollectorPlan {
                auto_import: false,
                implement_members: false,
                import_hygiene: false,
                override_modifier: false,
                safe_delete: false,
            }
        );
    }

    /// #489: an `only` filter still returns every action of the requested kind.
    #[test]
    fn only_filter_keeps_requested_actions() {
        let src = "package p\n\nfun unused(): Int = 1\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let overlays = FxHashMap::default();

        let quickfix = code_actions_at_with_overlays(
            &idx,
            fid,
            src,
            2,
            4,
            &overlays,
            Some(&["quickfix"]),
        );
        assert!(
            quickfix
                .iter()
                .all(|a| a.kind == SuggestionKind::QuickFix),
            "quickfix-only returned another kind: {quickfix:?}"
        );
        assert!(!quickfix.iter().any(|a| a.title.starts_with("Safe Delete")));

        let refactor =
            code_actions_at_with_overlays(&idx, fid, src, 2, 4, &overlays, Some(&["refactor"]));
        assert!(
            refactor.iter().any(|a| a.title == "Safe Delete 'unused'"),
            "refactor-only must keep Safe Delete: {refactor:?}"
        );
        assert!(
            refactor.iter().all(|a| a.kind == SuggestionKind::Refactor),
            "refactor-only returned another kind: {refactor:?}"
        );
    }

    /// #489: the lazy `codeAction/resolve` path computes exactly the eager edit.
    #[test]
    fn deferred_safe_delete_resolves_to_eager_edits() {
        let src = "package p\n\nfun unused(): Int = 1\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();

        let title = safe_delete_title(&idx, fid, 2, 4).expect("cheap safe-delete anchor");
        assert_eq!(title, "Safe Delete 'unused'");

        let lazy = safe_delete_action(&idx, fid, src, 2, 4).expect("lazy safe delete");
        let eager = code_actions_at(&idx, fid, src, 2, 4)
            .into_iter()
            .find(|a| a.title == title)
            .expect("eager safe delete");
        assert_eq!(lazy.title, eager.title);
        assert_eq!(lazy.kind, eager.kind);
        assert_eq!(apply_edits(src, &lazy.edits), apply_edits(src, &eager.edits));

        // A referenced declaration has a cheap anchor but no resolvable edit.
        let referenced = "package p\n\nfun used(): Int = 1\n\nfun call(): Int = used()\n";
        let (tmp2, idx2) = build_single_file(&[("app/src/main/kotlin/p/B.kt", referenced)]);
        let fid2 = idx2
            .file_id_for_path(&tmp2.path().join("app/src/main/kotlin/p/B.kt"))
            .unwrap();
        assert_eq!(
            safe_delete_title(&idx2, fid2, 2, 4),
            Some("Safe Delete 'used'".to_string())
        );
        assert!(safe_delete_action(&idx2, fid2, referenced, 2, 4).is_none());
    }
}

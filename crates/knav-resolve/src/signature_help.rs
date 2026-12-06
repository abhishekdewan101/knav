use crate::completion::{
    find_enclosing_decl_at, is_ident_byte, is_inside_comment_or_plain_string, line_col_to_byte,
    scan_qualifier_chain_backward,
};
use crate::resolve::{
    expand_typealias, is_decl_visible_from, resolve_occurrence_with_mode,
    resolve_type_target_with_mode, ResolveMode, ResolvedTarget,
};
use crate::types::TypeExpr;
use knav_binary::{format_binary_type_display, BinaryClass, BinaryClassKind, BinaryMember};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, DeclSummary, IdentOccurrence, OccKind, TextSpan};
use rustc_hash::FxHashSet;

#[derive(Debug, Clone)]
pub struct SignatureParamInfo {
    pub label: String,
    pub name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SignatureItem {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<SignatureParamInfo>,
    pub active_parameter: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct SignatureHelpResult {
    pub signatures: Vec<SignatureItem>,
    pub active_signature: u32,
    pub active_parameter: Option<u32>,
}

struct ActiveCall {
    callee_chain: Vec<String>,
    active_arg_index: u32,
    active_named_arg: Option<String>,
}

/// Compute LSP `textDocument/signatureHelp` at `(line, utf8_col)` (0-based) using the live unsaved
/// buffer text `source_text` + `WorkspaceIndex`.
pub fn signature_help_at(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    line: u32,
    utf8_col: u32,
) -> Option<SignatureHelpResult> {
    let file = idx.get_file(file_id)?;
    let cursor_byte = line_col_to_byte(source_text, line, utf8_col);
    if is_inside_comment_or_plain_string(source_text, cursor_byte, file.summary.language) {
        return None;
    }

    let end = (cursor_byte as usize).min(source_text.len());
    let before = &source_text[..end];
    let active = find_enclosing_call(before)?;
    let enclosing = find_enclosing_decl_at(file, cursor_byte);

    let callee_raw = active.callee_chain.last()?;
    let callee = callee_raw.trim_end_matches("()");
    let synth = IdentOccurrence {
        name: callee.to_string(),
        span: TextSpan {
            start_byte: cursor_byte,
            end_byte: cursor_byte,
            ..TextSpan::default()
        },
        kind: if active.callee_chain.len() > 1 {
            OccKind::MemberCall
        } else {
            OccKind::Call
        },
        qualifier_chain: active.callee_chain[..active.callee_chain.len() - 1].to_vec(),
        enclosing_decl: enclosing,
        arg_count: None,
        callee_hint: None,
    };

    let resolved = resolve_occurrence_with_mode(idx, file_id, &synth, ResolveMode::Lenient)
        .or_else(|| {
            if active.callee_chain.len() == 1 {
                resolve_type_target_with_mode(idx, file_id, callee, enclosing, ResolveMode::Lenient)
            } else {
                None
            }
        })?;

    let mut signatures: Vec<SignatureItem> = Vec::new();
    let mut seen_labels: FxHashSet<String> = FxHashSet::default();

    match resolved {
        ResolvedTarget::WorkspaceDecl(mut did) => {
            if idx.decl(did).kind == DeclKind::TypeAlias {
                let exp = expand_typealias(
                    idx,
                    did.file,
                    &TypeExpr::parse(&idx.decl(did).fqn),
                    idx.decl(did).parent_idx,
                    ResolveMode::Lenient,
                    0,
                );
                if let Some(ResolvedTarget::WorkspaceDecl(td)) = resolve_type_target_with_mode(
                    idx,
                    did.file,
                    &exp.base,
                    idx.decl(did).parent_idx,
                    ResolveMode::Lenient,
                ) {
                    did = td;
                }
            }
            let d = idx.decl(did);
            let mut overload_dids: Vec<DeclId> = Vec::new();
            if d.kind == DeclKind::Class || d.kind == DeclKind::EnumClass || d.kind == DeclKind::AnnotationClass {
                // Primary constructor (params on class decl itself) + secondary constructors
                overload_dids.push(did);
                for &mid in idx.members_of(did) {
                    let md = idx.decl(mid);
                    if md.kind == DeclKind::Constructor
                        && is_decl_visible_from(idx, file_id, enclosing, mid)
                    {
                        overload_dids.push(mid);
                    }
                }
            } else if d.kind == DeclKind::Function {
                // Gather sibling overloads in same owner/package with same name
                if let Some(pidx) = d.parent_idx {
                    let owner = DeclId {
                        file: did.file,
                        idx: pidx,
                    };
                    for &mid in idx.members_of(owner) {
                        let md = idx.decl(mid);
                        if md.kind == DeclKind::Function
                            && md.name == d.name
                            && is_decl_visible_from(idx, file_id, enclosing, mid)
                        {
                            overload_dids.push(mid);
                        }
                    }
                } else {
                    let df = idx.file(did.file);
                    if let Some(list) = idx
                        .pkg_to_decls
                        .get(&(df.summary.package.clone(), d.name.clone()))
                    {
                        for &cand in list {
                            let cd = idx.decl(cand);
                            if cd.kind == DeclKind::Function
                                && cd.receiver_type == d.receiver_type
                                && is_decl_visible_from(idx, file_id, enclosing, cand)
                            {
                                overload_dids.push(cand);
                            }
                        }
                    }
                }
                if overload_dids.is_empty() {
                    overload_dids.push(did);
                }
            } else {
                // `object` / `val` with `operator fun invoke(...)`
                for &mid in idx.members_of(did) {
                    let md = idx.decl(mid);
                    if md.kind == DeclKind::Function
                        && md.name == "invoke"
                        && is_decl_visible_from(idx, file_id, enclosing, mid)
                    {
                        overload_dids.push(mid);
                    }
                }
            }

            for odid in overload_dids {
                let od = idx.decl(odid);
                let item = build_workspace_signature(od);
                if seen_labels.insert(item.label.clone()) {
                    signatures.push(item);
                }
            }
        }
        ResolvedTarget::BinarySymbol { fqn, member_name } => {
            let cls = idx.binary.lookup_fqn(&fqn)?;
            if let Some(mname) = member_name {
                let mut pairs: Vec<(&BinaryClass, &BinaryMember)> = cls
                    .members
                    .iter()
                    .filter(|m| m.is_method() && &*m.name == mname)
                    .map(|m| (cls, m))
                    .collect();
                if cls.kind == BinaryClassKind::FileFacade {
                    for (fcls, fmem) in idx.binary.lookup_facade_member(&cls.package, &mname) {
                        if fcls.fqn != cls.fqn && fmem.is_method() {
                            pairs.push((fcls, fmem));
                        }
                    }
                }
                for (ocls, m) in pairs {
                    let item = build_binary_method_signature(ocls, m);
                    if seen_labels.insert(item.label.clone()) {
                        signatures.push(item);
                    }
                }
            } else {
                // Constructors from Kotlin `@Metadata`
                for ctor in &cls.ctor_params {
                    let params: Vec<SignatureParamInfo> = ctor
                        .iter()
                        .map(|p| {
                            let ty = format_binary_type_display(&p.ty);
                            let def = if p.has_default { " = ..." } else { "" };
                            let vararg = if p.is_vararg { "vararg " } else { "" };
                            let label = if p.name.is_empty() {
                                format!("{vararg}{ty}{def}")
                            } else {
                                format!("{vararg}{}: {ty}{def}", p.name)
                            };
                            SignatureParamInfo {
                                label,
                                name: if p.name.is_empty() {
                                    None
                                } else {
                                    Some(p.name.clone())
                                },
                            }
                        })
                        .collect();
                    let params_str = params
                        .iter()
                        .map(|p| p.label.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let label = format!("constructor {}({params_str})", cls.simple_name);
                    if seen_labels.insert(label.clone()) {
                        signatures.push(SignatureItem {
                            label,
                            documentation: Some(format!("Declared in `{}`", cls.fqn)),
                            parameters: params,
                            active_parameter: None,
                        });
                    }
                }
                // Java `@interface` annotation attributes as signature parameters
                if cls.kind == BinaryClassKind::Annotation && signatures.is_empty() {
                    let params: Vec<SignatureParamInfo> = cls
                        .members
                        .iter()
                        .filter(|m| {
                            m.is_method()
                                && !m.is_static()
                                && m.param_types().is_empty()
                                && !matches!(
                                    &*m.name,
                                    "annotationType" | "equals" | "hashCode" | "toString"
                                )
                        })
                        .map(|m| {
                            let ty = format_binary_type_display(&m.return_type);
                            SignatureParamInfo {
                                label: format!("{}: {ty}", m.name),
                                name: Some(m.name.to_string()),
                            }
                        })
                        .collect();
                    if !params.is_empty() {
                        let params_str = params
                            .iter()
                            .map(|p| p.label.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        signatures.push(SignatureItem {
                            label: format!("@{}({params_str})", cls.simple_name),
                            documentation: Some(format!("Annotation `{}`", cls.fqn)),
                            parameters: params,
                            active_parameter: None,
                        });
                    }
                }
            }
        }
        _ => return None,
    }

    if signatures.is_empty() {
        return None;
    }

    // Sort overloads by parameter count ascending for predictable overload selection
    signatures.sort_by_key(|s| s.parameters.len());

    // Compute per-signature active parameter and pick best overload
    let mut best_sig = 0usize;
    let mut best_score = (u8::MAX, usize::MAX);
    for (si, sig) in signatures.iter_mut().enumerate() {
        let mut matched_named = false;
        if let Some(ref named) = active.active_named_arg {
            if let Some(pi) = sig
                .parameters
                .iter()
                .position(|p| p.name.as_deref() == Some(named.as_str()))
            {
                sig.active_parameter = Some(pi as u32);
                matched_named = true;
            }
        }
        if sig.active_parameter.is_none() && !sig.parameters.is_empty() {
            let clamped = (active.active_arg_index as usize).min(sig.parameters.len() - 1);
            sig.active_parameter = Some(clamped as u32);
        }
        let score = if matched_named {
            (0u8, sig.parameters.len())
        } else if (active.active_arg_index as usize) < sig.parameters.len() {
            (1u8, sig.parameters.len())
        } else {
            (2u8, usize::MAX.saturating_sub(sig.parameters.len()))
        };
        if score < best_score {
            best_score = score;
            best_sig = si;
        }
    }

    let active_parameter = signatures[best_sig].active_parameter;
    Some(SignatureHelpResult {
        signatures,
        active_signature: best_sig as u32,
        active_parameter,
    })
}

fn build_workspace_signature(d: &DeclSummary) -> SignatureItem {
    let parameters: Vec<SignatureParamInfo> = d
        .params
        .iter()
        .map(|p| {
            let ty = p.type_ref.as_deref().unwrap_or("Any");
            let def = if p.has_default { " = ..." } else { "" };
            SignatureParamInfo {
                label: format!("{}: {ty}{def}", p.name),
                name: Some(p.name.clone()),
            }
        })
        .collect();
    let params_str = parameters
        .iter()
        .map(|p| p.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let comp = if d.modifiers.is_composable {
        "@Composable "
    } else {
        ""
    };
    let susp = if d.modifiers.is_suspend {
        "suspend "
    } else {
        ""
    };
    let label = match d.kind {
        DeclKind::Class | DeclKind::EnumClass | DeclKind::AnnotationClass | DeclKind::Constructor => {
            format!("constructor {}({params_str})", d.name)
        }
        _ => {
            let recv = d
                .receiver_type
                .as_deref()
                .map(|r| format!("{r}."))
                .unwrap_or_default();
            let ret = d
                .return_type
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            format!("{comp}{susp}fun {recv}{}({params_str}){ret}", d.name)
        }
    };
    SignatureItem {
        label,
        documentation: d.doc.clone(),
        parameters,
        active_parameter: None,
    }
}

fn build_binary_method_signature(cls: &BinaryClass, m: &BinaryMember) -> SignatureItem {
    let pnames = m.param_names();
    let parameters: Vec<SignatureParamInfo> = (0..m.param_types().len())
        .filter_map(|i| {
            let label = m.format_param(i)?;
            let name = pnames.get(i).filter(|n| !n.is_empty()).map(|s| s.to_string());
            Some(SignatureParamInfo { label, name })
        })
        .collect();
    let params_str = parameters
        .iter()
        .map(|p| p.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let comp = if m.is_composable() { "@Composable " } else { "" };
    let susp = if m.is_suspend() { "suspend " } else { "" };
    let recv = m
        .receiver_type
        .as_deref()
        .map(|r| format!("{}.", format_binary_type_display(r)))
        .unwrap_or_default();
    let ret = format_binary_type_display(&m.return_type);
    SignatureItem {
        label: format!("{comp}{susp}fun {recv}{}({params_str}): {ret}", m.name),
        documentation: Some(format!("Declared in `{}`", cls.fqn)),
        parameters,
        active_parameter: None,
    }
}

/// Scan backward from the end of `before` to find the innermost unclosed `(` call, counting
/// top-level commas and checking whether the current argument is a Kotlin named arg (`name = ...`).
fn find_enclosing_call(before: &str) -> Option<ActiveCall> {
    let bytes = before.as_bytes();
    let mut i = bytes.len();
    let mut depth_paren = 0i32;
    let mut depth_brace = 0i32;
    let mut depth_bracket = 0i32;
    let mut comma_count = 0u32;
    let mut cur_arg_start = bytes.len();
    let mut found_comma = false;
    let mut in_string = false;

    while i > 0 {
        i -= 1;
        let b = bytes[i];
        if b == b'"' {
            // Simple backward string skip (handling `\"`)
            if i == 0 || bytes[i - 1] != b'\\' {
                in_string = !in_string;
            }
            continue;
        }
        if in_string {
            continue;
        }
        match b {
            b')' => depth_paren += 1,
            b'}' => depth_brace += 1,
            b']' => depth_bracket += 1,
            b'{' => {
                if depth_brace == 0 {
                    return None;
                }
                depth_brace -= 1;
            }
            b'[' => {
                if depth_bracket == 0 {
                    return None;
                }
                depth_bracket -= 1;
            }
            b',' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => {
                if !found_comma {
                    cur_arg_start = i + 1;
                    found_comma = true;
                }
                comma_count += 1;
            }
            b'(' => {
                if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 {
                    if !found_comma {
                        cur_arg_start = i + 1;
                    }
                    let callee_chain = scan_qualifier_chain_backward(before, i);
                    if callee_chain.is_empty() {
                        return None;
                    }
                    let last = callee_chain.last().map(|s| s.as_str()).unwrap_or("");
                    if matches!(
                        last,
                        "if" | "while" | "for" | "when" | "catch" | "fun" | "class" | "constructor"
                    ) {
                        return None;
                    }
                    let active_named_arg = before
                        .get(cur_arg_start..)
                        .and_then(|seg| seg.split_once('='))
                        .and_then(|(lhs, _)| {
                            let n = lhs.trim();
                            if !n.is_empty() && n.bytes().all(is_ident_byte) {
                                Some(n.to_string())
                            } else {
                                None
                            }
                        });
                    return Some(ActiveCall {
                        callee_chain,
                        active_arg_index: comma_count,
                        active_named_arg,
                    });
                }
                depth_paren -= 1;
            }
            b';' if depth_paren == 0 && depth_brace == 0 && depth_bracket == 0 => return None,
            _ => {}
        }
    }
    None
}

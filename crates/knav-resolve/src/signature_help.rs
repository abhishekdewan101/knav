use crate::completion::{
    find_enclosing_decl_at, is_ident_byte, is_inside_comment_or_plain_string, line_col_to_byte,
    scan_qualifier_chain_backward,
};
use crate::resolve::{
    expand_typealias, infer_decl_type, infer_local_binding_type, is_decl_visible_from,
    resolve_member_on_type, resolve_occurrence_with_mode, resolve_type_target_with_mode,
    ResolveMode, ResolvedTarget,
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
        name: (callee.to_string()).into(),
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
        qualifier_chain: (active.callee_chain[..active.callee_chain.len() - 1].to_vec()).into(),
        enclosing_decl: enclosing,
        arg_count: None,
        callee_hint: None,
    };

    let mut resolved = resolve_occurrence_with_mode(idx, file_id, &synth, ResolveMode::Lenient)
        .or_else(|| {
            if active.callee_chain.len() == 1 {
                resolve_type_target_with_mode(idx, file_id, callee, enclosing, ResolveMode::Lenient)
            } else {
                None
            }
        })?;

    // Normalize `typealias` targets before dispatching: a workspace alias may expand to another
    // workspace declaration OR to a binary/JDK type (#78).
    if let ResolvedTarget::WorkspaceDecl(did) = resolved {
        if idx.decl(did).kind == DeclKind::TypeAlias {
            let exp = expand_typealias(
                idx,
                did.file,
                &TypeExpr::parse(&idx.decl(did).fqn),
                idx.decl(did).parent_idx,
                ResolveMode::Lenient,
                0,
            );
            if let Some(target) = resolve_type_target_with_mode(
                idx,
                did.file,
                &exp.base,
                idx.decl(did).parent_idx,
                ResolveMode::Lenient,
            ) {
                resolved = target;
            }
        }
    }

    let mut signatures: Vec<SignatureItem> = Vec::new();
    let mut seen_labels: FxHashSet<String> = FxHashSet::default();

    match resolved {
        ResolvedTarget::WorkspaceDecl(did) => {
            let d = idx.decl(did);
            let mut overload_dids: Vec<DeclId> = Vec::new();
            if d.kind == DeclKind::Class || d.kind == DeclKind::EnumClass || d.kind == DeclKind::AnnotationClass {
                // Collect explicit secondary constructors; only include the class decl as a primary
                // constructor when it declares params OR no explicit `DeclKind::Constructor` exists (#32)!
                let mut secondary_ctors: Vec<DeclId> = Vec::new();
                for &mid in idx.members_of(did) {
                    let md = idx.decl(mid);
                    if md.kind == DeclKind::Constructor
                        && is_decl_visible_from(idx, file_id, enclosing, mid)
                    {
                        secondary_ctors.push(mid);
                    }
                }
                if !d.params.is_empty() || secondary_ctors.is_empty() {
                    overload_dids.push(did);
                }
                overload_dids.extend(secondary_ctors);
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
                // A property/parameter holding a function type is invoked directly (#79).
                if overload_dids.is_empty() {
                    if let Some(ty) = infer_decl_type(idx, did, 0) {
                        append_invoke_signatures(
                            idx,
                            file_id,
                            enclosing,
                            &ty,
                            &mut signatures,
                            &mut seen_labels,
                        );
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
        ResolvedTarget::LocalVar {
            file,
            binding_idx,
            ..
        } => {
            let f = idx.get_file(file)?;
            let lb = f.summary.locals.get(binding_idx)?;
            let ty = infer_local_binding_type(idx, file, lb, enclosing, 0)?;
            append_invoke_signatures(
                idx,
                file_id,
                enclosing,
                &ty,
                &mut signatures,
                &mut seen_labels,
            );
        }
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            let d = idx.decl(decl);
            let p = d.params.iter().find(|p| p.name == param_name)?;
            let ty = TypeExpr::parse(p.type_ref.as_deref()?);
            append_invoke_signatures(
                idx,
                file_id,
                enclosing,
                &ty,
                &mut signatures,
                &mut seen_labels,
            );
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

/// Append signature(s) for invoking a value of `ty`: either a Kotlin function type (#79) or a
/// type exposing `operator fun invoke(...)` (workspace or binary).
fn append_invoke_signatures(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    ty: &TypeExpr,
    signatures: &mut Vec<SignatureItem>,
    seen_labels: &mut FxHashSet<String>,
) {
    if ty.function_arity().is_some() {
        if let Some(item) = build_function_type_signature(ty) {
            if seen_labels.insert(item.label.clone()) {
                signatures.push(item);
            }
        }
        return;
    }
    let Some(target) = resolve_member_on_type(idx, file_id, ty, "invoke", None, enclosing) else {
        return;
    };
    match target {
        ResolvedTarget::WorkspaceDecl(mid) => {
            let md = idx.decl(mid);
            let mut ids = vec![mid];
            if let Some(pidx) = md.parent_idx {
                let owner = DeclId {
                    file: mid.file,
                    idx: pidx,
                };
                for &sib in idx.members_of(owner) {
                    let sd = idx.decl(sib);
                    if sd.kind == DeclKind::Function
                        && sd.name == "invoke"
                        && is_decl_visible_from(idx, file_id, enclosing, sib)
                    {
                        ids.push(sib);
                    }
                }
            }
            for id in ids {
                let item = build_workspace_signature(idx.decl(id));
                if seen_labels.insert(item.label.clone()) {
                    signatures.push(item);
                }
            }
        }
        ResolvedTarget::BinarySymbol { fqn, member_name } => {
            let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
                return;
            };
            let mname = member_name.as_deref().unwrap_or("invoke");
            for m in cls
                .members
                .iter()
                .filter(|m| m.is_method() && &*m.name == mname)
            {
                let item = build_binary_method_signature(cls, m);
                if seen_labels.insert(item.label.clone()) {
                    signatures.push(item);
                }
            }
        }
        _ => {}
    }
}

fn build_function_type_signature(ty: &TypeExpr) -> Option<SignatureItem> {
    let arity = ty.function_arity()?;
    let mut parameters: Vec<SignatureParamInfo> = Vec::new();
    if let Some(recv) = ty.function_receiver_type() {
        parameters.push(SignatureParamInfo {
            label: recv.format(),
            name: None,
        });
    }
    for i in 0..arity {
        let pty = ty.function_param_type(i)?;
        parameters.push(SignatureParamInfo {
            label: pty.format(),
            name: None,
        });
    }
    let ret = function_return_type(ty)
        .map(|t| t.format())
        .unwrap_or_else(|| "Unit".to_string());
    let params_str = parameters
        .iter()
        .map(|p| p.label.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Some(SignatureItem {
        label: format!("fun invoke({params_str}): {ret}"),
        documentation: Some("Function type".to_string()),
        parameters,
        active_parameter: None,
    })
}

fn function_return_type(ty: &TypeExpr) -> Option<TypeExpr> {
    let s = ty.base.trim();
    let mut angle = 0i32;
    let mut paren = 0i32;
    let mut prev = '\0';
    for (i, ch) in s.char_indices() {
        match ch {
            '<' => angle += 1,
            '>' if prev != '-' => angle -= 1,
            '(' => paren += 1,
            ')' => paren -= 1,
            '-' if angle == 0 && paren == 0 && s[i + 1..].starts_with('>') => {
                return Some(TypeExpr::parse(s[i + 2..].trim()));
            }
            _ => {}
        }
        prev = ch;
    }
    None
}

/// Forward-lex `before` (properly skipping `//`, nested `/* */`, `'...'`, `"..."` with arbitrary
/// backslash runs like `"bar\\"`, and `"""..."""` raw strings) to find the innermost unclosed `(`
/// call, count top-level commas, and extract any Kotlin named arg (`name = ...`, excluding `==`/`!=`/`<=`/`>=`).
fn find_enclosing_call(before: &str) -> Option<ActiveCall> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ScanMode {
        Code,
        Str,
        RawStr,
        Char,
    }

    enum Delim {
        Paren {
            open_pos: usize,
            comma_count: u32,
            cur_arg_start: usize,
        },
        Brace,
        Bracket,
        Angle,
    }

    let bytes = before.as_bytes();
    let mut stack: Vec<Delim> = Vec::new();
    // Kotlin string templates: while inside a string, `${...}` switches back to code until the
    // matching `}`. `interp` remembers the suspended string mode and the brace depth.
    let mut mode = ScanMode::Code;
    let mut interp: Vec<(ScanMode, i32)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        match mode {
            ScanMode::Str => {
                if b == b'\\' {
                    i += 2;
                } else if b == b'"' {
                    mode = ScanMode::Code;
                    i += 1;
                } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    interp.push((ScanMode::Str, 0));
                    stack.push(Delim::Brace);
                    mode = ScanMode::Code;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            ScanMode::RawStr => {
                if b == b'"' && bytes.get(i + 1) == Some(&b'"') && bytes.get(i + 2) == Some(&b'"') {
                    mode = ScanMode::Code;
                    i += 3;
                } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                    interp.push((ScanMode::RawStr, 0));
                    stack.push(Delim::Brace);
                    mode = ScanMode::Code;
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            ScanMode::Char => {
                if b == b'\\' {
                    i += 2;
                } else if b == b'\'' {
                    mode = ScanMode::Code;
                    i += 1;
                } else {
                    i += 1;
                }
                continue;
            }
            ScanMode::Code => {}
        }

        // Line comment `// ... \n`
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */` (supports Kotlin nested block comments)
        if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            let mut depth = 1i32;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Enter string / char literal modes (interpolation is handled above).
        if b == b'"' {
            if bytes.get(i + 1) == Some(&b'"') && bytes.get(i + 2) == Some(&b'"') {
                mode = ScanMode::RawStr;
                i += 3;
            } else {
                mode = ScanMode::Str;
                i += 1;
            }
            continue;
        }
        if b == b'\'' {
            mode = ScanMode::Char;
            i += 1;
            continue;
        }

        // Conservative generic type-argument tracking: `Foo<A, B>` must not count its comma
        // as a call-argument separator (#76). Reject `<=`, `->`, and spaced comparisons.
        if b == b'<' && is_generic_angle_open(bytes, i) {
            stack.push(Delim::Angle);
            i += 1;
            continue;
        }

        match b {
            b'(' => stack.push(Delim::Paren {
                open_pos: i,
                comma_count: 0,
                cur_arg_start: i + 1,
            }),
            b'{' => {
                if let Some((_, depth)) = interp.last_mut() {
                    *depth += 1;
                }
                stack.push(Delim::Brace);
            }
            b'[' => stack.push(Delim::Bracket),
            b'>' => {
                // `->` is a function-type arrow, not the end of a type argument list.
                if !(i > 0 && bytes[i - 1] == b'-') && matches!(stack.last(), Some(Delim::Angle)) {
                    stack.pop();
                }
            }
            b')' => {
                while let Some(top) = stack.pop() {
                    if matches!(top, Delim::Paren { .. }) {
                        break;
                    }
                }
            }
            b'}' => {
                if let Some((_, depth)) = interp.last_mut() {
                    if *depth == 0 {
                        let ret = interp.pop().map(|(m, _)| m).unwrap_or(ScanMode::Code);
                        while let Some(top) = stack.pop() {
                            if matches!(top, Delim::Brace) {
                                break;
                            }
                        }
                        mode = ret;
                        i += 1;
                        continue;
                    }
                    *depth -= 1;
                }
                while let Some(top) = stack.pop() {
                    if matches!(top, Delim::Brace) {
                        break;
                    }
                }
            }
            b']' => {
                while let Some(top) = stack.pop() {
                    if matches!(top, Delim::Bracket) {
                        break;
                    }
                }
            }
            b',' => {
                // `<` may have started an unspaced comparison rather than a generic list
                // (`two(x<y, 3`): if no closing `>` remains, unwind the speculative angles.
                while matches!(stack.last(), Some(Delim::Angle)) && !has_angle_close_ahead(bytes, i + 1)
                {
                    stack.pop();
                }
                if let Some(Delim::Paren {
                    comma_count,
                    cur_arg_start,
                    ..
                }) = stack.last_mut()
                {
                    *comma_count += 1;
                    *cur_arg_start = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }

    let (open_pos, comma_count, cur_arg_start) = match stack.last()? {
        Delim::Paren {
            open_pos,
            comma_count,
            cur_arg_start,
        } => (*open_pos, *comma_count, *cur_arg_start),
        _ => return None,
    };

    let callee_chain = scan_qualifier_chain_backward(before, open_pos);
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

    let active_named_arg = before.get(cur_arg_start..).and_then(extract_named_arg_name);

    Some(ActiveCall {
        callee_chain,
        active_arg_index: comma_count,
        active_named_arg,
    })
}

/// True when a `>` closing the speculative generic list opened before `from` still appears
/// ahead, before the enclosing call closes. Used to abandon `<` misparses at a comma.
fn has_angle_close_ahead(bytes: &[u8], from: usize) -> bool {
    let mut depth = 0usize;
    // Parentheses opened inside the argument (e.g. `() -> Unit` in a type argument list) do not
    // close the enclosing call, so only a `)` at paren depth 0 ends the search.
    let mut paren = 0usize;
    let mut j = from;
    while j < bytes.len() {
        match bytes[j] {
            b'"' | b'\'' => {
                let quote = bytes[j];
                j += 1;
                while j < bytes.len() && bytes[j] != quote {
                    if bytes[j] == b'\\' {
                        j += 1;
                    }
                    j += 1;
                }
            }
            b'(' => paren += 1,
            b')' => {
                if paren == 0 {
                    return false;
                }
                paren -= 1;
            }
            b'<' => depth += 1,
            b'>' if !(j > 0 && bytes[j - 1] == b'-') => {
                if depth == 0 {
                    // `a>b` / `a > b` are comparisons: a generic list never closes before an
                    // operand. Only accept the close when the next token is not an identifier.
                    let mut k = j + 1;
                    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    // The first depth-0 `>` decides: if an operand follows, the original `<`
                    // was a comparison, not a generic list (do not keep scanning for a later `>`).
                    return bytes.get(k).map_or(true, |&n| !is_ident_byte(n));
                } else {
                    depth -= 1;
                }
            }
            b'}' | b'{' | b';' => return false,
            _ => {}
        }
        j += 1;
    }
    false
}

/// Conservative heuristic for `<` starting a generic type-argument list rather than a
/// comparison: no whitespace before it, an identifier/`>`/`)`/`]`/`?` immediately before it,
/// and a type-like token immediately after it (not `=` and not whitespace).
fn is_generic_angle_open(bytes: &[u8], i: usize) -> bool {
    if i == 0 || i + 1 >= bytes.len() {
        return false;
    }
    let prev = bytes[i - 1];
    if !(is_ident_byte(prev) || prev >= 0x80 || matches!(prev, b'>' | b')' | b']' | b'?')) {
        return false;
    }
    let next = bytes[i + 1];
    !next.is_ascii_whitespace()
        && next != b'='
        && (is_ident_byte(next)
            || next >= 0x80
            || matches!(next, b'?' | b'*' | b'(' | b'@' | b'>' | b'\'' | b'"'))
}

/// Extract `name` from a Kotlin named argument `name = <expr>`, strictly rejecting comparison
/// operators (`==`, `!=`, `<=`, `>=`, `===`, `!==`)!
fn extract_named_arg_name(seg: &str) -> Option<String> {
    let bytes = seg.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'=' {
            let prev = if idx > 0 { Some(bytes[idx - 1]) } else { None };
            let next = bytes.get(idx + 1).copied();
            if matches!(prev, Some(b'=' | b'!' | b'<' | b'>')) || next == Some(b'=') {
                return None;
            }
            let lhs = seg[..idx].trim();
            if !lhs.is_empty() && lhs.bytes().all(is_ident_byte) {
                return Some(lhs.to_string());
            }
            return None;
        }
    }
    None
}

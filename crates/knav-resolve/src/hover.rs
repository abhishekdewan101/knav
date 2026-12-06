use crate::resolve::{
    active_smart_cast, infer_decl_type, infer_local_binding_type, resolve_at, resolve_occurrence,
    ResolvedTarget,
};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, DeclSummary, OccKind, TextSpan};

#[derive(Debug, Clone)]
pub struct HoverInfo {
    pub markdown: String,
    pub span: Option<TextSpan>,
}

#[derive(Debug, Clone)]
pub struct InlayTypeHint {
    pub line: u32,
    pub col: u32,
    pub label: String,
    pub is_param_hint: bool,
}

pub fn hover_at(idx: &WorkspaceIndex, file_id: FileId, line: u32, col: u32) -> Option<HoverInfo> {
    let file = idx.get_file(file_id)?;
    let occ_opt = file.summary.occurrence_at(line, col).map(|(_, o)| o);
    let span = occ_opt.map(|o| o.span);
    let enclosing = occ_opt.and_then(|o| o.enclosing_decl);
    let target = resolve_at(idx, file_id, line, col)?;

    let markdown = match &target {
        ResolvedTarget::WorkspaceDecl(did) => {
            let mut base = format_decl_hover(idx, *did);
            if let Some(occ) = occ_opt {
                if let Some(sc) = active_smart_cast(idx, file_id, occ, &target) {
                    base.push_str(&format!("\n\n*(smart cast to `{}`)*", sc.cast_type));
                }
            }
            base
        }
        ResolvedTarget::LocalVar {
            file: lf,
            binding_idx,
            name,
            ..
        } => {
            let f = idx.file(*lf);
            let lb = &f.summary.locals[*binding_idx];
            let enc = enclosing.or_else(|| {
                f.summary
                    .decls
                    .iter()
                    .enumerate()
                    .rev()
                    .find(|(_, d)| d.full_span.contains_byte(lb.decl_span.start_byte))
                    .map(|(i, _)| i as u32)
            });
            let ty = infer_local_binding_type(idx, *lf, lb, enc, 0)
                .map(|t| t.format())
                .unwrap_or_else(|| "Unknown".to_string());
            let kind = if lb.is_param {
                "parameter"
            } else if lb.is_mutable {
                "var"
            } else {
                "val"
            };
            let mut md = format!("```kotlin\n{kind} {name}: {ty}\n```");
            if let Some(occ) = occ_opt {
                if let Some(sc) = active_smart_cast(idx, file_id, occ, &target) {
                    md.push_str(&format!("\n*(smart cast to `{}`)*", sc.cast_type));
                }
            }
            md
        }
        ResolvedTarget::NamedParam {
            decl, param_name, ..
        } => {
            let d = idx.decl(*decl);
            let ty = d
                .params
                .iter()
                .find(|p| &p.name == param_name)
                .and_then(|p| p.type_ref.as_deref())
                .unwrap_or("Any");
            format!(
                "```kotlin\nparameter {param_name}: {ty}\n```\nIn `{}`",
                d.fqn
            )
        }
        ResolvedTarget::AndroidResource {
            kind,
            name,
            entries,
            ..
        } => {
            let mut sb = format!(
                "```kotlin\nR.{}.{name}\n```\n",
                kind.as_r_class_name()
            );
            if let Some(first) = entries.first() {
                if let Some(ref val) = first.value_preview {
                    sb.push_str(&format!("Value: `{val}`\n\n"));
                }
                if let Some(ref ns) = first.namespace {
                    sb.push_str(&format!("Namespace: `{ns}`  \n"));
                }
                sb.push_str(&format!("Defined in: `{}`", first.file.display()));
                if entries.len() > 1 {
                    sb.push_str(&format!(" (+{} variants)", entries.len() - 1));
                }
            }
            sb
        }
        ResolvedTarget::BinarySymbol { fqn, member_name } => {
            if let Some(cls) = idx.binary.lookup_fqn(fqn) {
                if let Some(mname) = member_name {
                    if let Some(m) = cls.members.iter().find(|m| &m.name == mname) {
                        let comp = if m.is_composable { "@Composable " } else { "" };
                        let susp = if m.is_suspend { "suspend " } else { "" };
                        let recv = m
                            .receiver_type
                            .as_deref()
                            .map(|r| format!("{r}."))
                            .unwrap_or_default();
                        let sig = if m.is_method {
                            format!(
                                "{comp}{susp}fun {recv}{}({}): {}",
                                m.name,
                                m.format_params(),
                                knav_binary::format_binary_type_display(&m.return_type)
                            )
                        } else {
                            let kw = if m.is_mutable { "var" } else { "val" };
                            format!(
                                "{comp}{kw} {recv}{}: {}",
                                m.name,
                                knav_binary::format_binary_type_display(&m.return_type)
                            )
                        };
                        format!(
                            "```kotlin\n{sig}\n```\nLibrary: `{}` (`{}`)",
                            cls.fqn,
                            cls.jar_path
                                .file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                        )
                    } else {
                        format!("```kotlin\n{fqn}.{mname}\n```")
                    }
                } else {
                    let mut supers = Vec::new();
                    if let Some(ref s) = cls.super_fqn {
                        supers.push(s.as_str());
                    }
                    for i in &cls.interfaces {
                        supers.push(i.as_str());
                    }
                    let sup_str = if supers.is_empty() {
                        String::new()
                    } else {
                        format!(" : {}", supers.join(", "))
                    };
                    format!(
                        "```kotlin\n{:?} {}{sup_str}\n```\nLibrary: `{}`",
                        cls.kind,
                        cls.fqn,
                        cls.jar_path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                    )
                }
            } else {
                format!("```kotlin\n{fqn}\n```")
            }
        }
    };

    Some(HoverInfo { markdown, span })
}

pub fn format_decl_signature(d: &DeclSummary) -> String {
    let mut prefix = Vec::new();
    if d.modifiers.is_composable {
        prefix.push("@Composable");
    }
    if d.modifiers.is_override {
        prefix.push("override");
    }
    if d.modifiers.is_sealed {
        prefix.push("sealed");
    }
    if d.modifiers.is_data {
        prefix.push("data");
    }
    if d.modifiers.is_abstract && d.kind != DeclKind::Interface {
        prefix.push("abstract");
    }
    if d.modifiers.is_suspend {
        prefix.push("suspend");
    }

    let kw = match d.kind {
        DeclKind::Class => "class",
        DeclKind::Interface => "interface",
        DeclKind::Object => "object",
        DeclKind::CompanionObject => "companion object",
        DeclKind::EnumClass => "enum class",
        DeclKind::EnumEntry => "enum entry",
        DeclKind::AnnotationClass => "annotation class",
        DeclKind::TypeAlias => "typealias",
        DeclKind::Function => "fun",
        DeclKind::Property => {
            if d.modifiers.is_mutable {
                "var"
            } else {
                "val"
            }
        }
        DeclKind::Field => "field",
        DeclKind::Constructor => "constructor",
    };

    let pfx = if prefix.is_empty() {
        String::new()
    } else {
        format!("{} ", prefix.join(" "))
    };

    let recv = d
        .receiver_type
        .as_deref()
        .map(|r| format!("{r}."))
        .unwrap_or_default();

    let tparams = if d.type_params.is_empty() {
        String::new()
    } else {
        format!("<{}>", d.type_params.join(", "))
    };

    match d.kind {
        DeclKind::Function | DeclKind::Constructor => {
            let params = d
                .params
                .iter()
                .map(|p| match &p.type_ref {
                    Some(t) => format!("{}: {t}", p.name),
                    None => p.name.clone(),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let ret = d
                .return_type
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            format!("{pfx}{kw} {tparams}{recv}{}({params}){ret}", d.name)
        }
        DeclKind::Property | DeclKind::Field => {
            let ret = d
                .return_type
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            format!("{pfx}{kw} {recv}{}{ret}", d.name)
        }
        DeclKind::TypeAlias => {
            let rhs = d
                .return_type
                .as_deref()
                .map(|r| format!(" = {r}"))
                .unwrap_or_default();
            format!("{pfx}{kw} {}{tparams}{rhs}", d.name)
        }
        _ => {
            let supers = if d.supertypes.is_empty() {
                String::new()
            } else {
                format!(" : {}", d.supertypes.join(", "))
            };
            format!("{pfx}{kw} {}{tparams}{supers}", d.name)
        }
    }
}

fn format_decl_hover(idx: &WorkspaceIndex, did: DeclId) -> String {
    let d = idx.decl(did);
    let f = idx.file(did.file);
    let mod_path = idx
        .project
        .module(f.module_id)
        .map(|m| m.gradle_path.as_str())
        .unwrap_or(":");
    let mut sig = format_decl_signature(d);
    if matches!(d.kind, DeclKind::Property | DeclKind::Field) && d.return_type.is_none() {
        if let Some(inferred) = infer_decl_type(idx, did, 0) {
            sig.push_str(&format!(": {}", inferred.format()));
        }
    }
    let mut sb = format!("```kotlin\n{sig}\n```\n");
    sb.push_str(&format!("`{}` • module `{mod_path}`", d.fqn));
    if let Some(ref doc) = d.doc {
        sb.push_str("\n\n---\n\n");
        sb.push_str(doc);
    }
    sb
}

/// Compute inferred type inlay hints for local `val`/`var` declarations without explicit type annotations.
pub fn inlay_hints(
    idx: &WorkspaceIndex,
    file_id: FileId,
    start_line: u32,
    end_line: u32,
) -> Vec<InlayTypeHint> {
    let f = idx.file(file_id);
    let mut hints = Vec::new();
    for lb in &f.summary.locals {
        if lb.is_param || lb.declared_type.is_some() {
            continue;
        }
        if lb.decl_span.start_line < start_line || lb.decl_span.start_line > end_line {
            continue;
        }
        let enc = f
            .summary
            .decls
            .iter()
            .enumerate()
            .rev()
            .find(|(_, d)| d.full_span.contains_byte(lb.decl_span.start_byte))
            .map(|(i, _)| i as u32);
        if let Some(ty) = infer_local_binding_type(idx, file_id, lb, enc, 0) {
            let simple = ty.simple_base();
            if !simple.is_empty() && simple != "Unit" {
                let label = if ty.args.is_empty() {
                    format!(": {simple}{}", if ty.nullable { "?" } else { "" })
                } else {
                    format!(
                        ": {simple}<{}>{}",
                        ty.args
                            .iter()
                            .map(|a| a.rsplit('.').next().unwrap_or(a))
                            .collect::<Vec<_>>()
                            .join(", "),
                        if ty.nullable { "?" } else { "" }
                    )
                };
                hints.push(InlayTypeHint {
                    line: lb.decl_span.end_line,
                    col: lb.decl_span.end_col,
                    label,
                    is_param_hint: false,
                });
            }
        }
    }
    hints
}

/// Compute both inferred-type inlay hints (`: Type`) AND positional call-argument parameter hints
/// (`param =`) across `[start_line, end_line]`.
pub fn inlay_hints_with_source(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    start_line: u32,
    end_line: u32,
) -> Vec<InlayTypeHint> {
    let mut hints = inlay_hints(idx, file_id, start_line, end_line);
    let f = idx.file(file_id);
    let bytes = source_text.as_bytes();

    for occ in &f.summary.occurrences {
        if !matches!(occ.kind, OccKind::Call | OccKind::MemberCall) {
            continue;
        }
        if occ.span.start_line < start_line || occ.span.start_line > end_line {
            continue;
        }
        // Locate `(` immediately after call identifier (skipping optional whitespace & `<...>`)
        let mut p = (occ.span.end_byte as usize).min(bytes.len());
        while p < bytes.len() && bytes[p].is_ascii_whitespace() {
            p += 1;
        }
        if p < bytes.len() && bytes[p] == b'<' {
            let mut da = 0i32;
            while p < bytes.len() {
                match bytes[p] {
                    b'<' => da += 1,
                    b'>' => {
                        da -= 1;
                        p += 1;
                        if da == 0 {
                            break;
                        }
                        continue;
                    }
                    _ => {}
                }
                p += 1;
            }
            while p < bytes.len() && bytes[p].is_ascii_whitespace() {
                p += 1;
            }
        }
        if p >= bytes.len() || bytes[p] != b'(' {
            continue;
        }
        let Some(args) = extract_positional_arg_spans(source_text, p) else {
            continue;
        };
        if args.is_empty() {
            continue;
        }

        let param_names = match resolve_occurrence(idx, file_id, occ) {
            Some(ResolvedTarget::WorkspaceDecl(did)) => {
                let d = idx.decl(did);
                d.params.iter().map(|p| p.name.clone()).collect::<Vec<_>>()
            }
            Some(ResolvedTarget::BinarySymbol { fqn, member_name }) => {
                let Some(cls) = idx.binary.lookup_fqn(&fqn) else {
                    continue;
                };
                if let Some(mname) = member_name {
                    // Pick best overload by arg count that has decoded Kotlin `@Metadata` param names
                    cls.members
                        .iter()
                        .filter(|m| m.is_method && m.name == mname && !m.param_names.is_empty())
                        .min_by_key(|m| m.param_names.len().abs_diff(args.len()))
                        .map(|m| m.param_names.clone())
                        .unwrap_or_default()
                } else {
                    cls.ctor_params
                        .iter()
                        .min_by_key(|c| c.len().abs_diff(args.len()))
                        .map(|c| c.iter().map(|p| p.name.clone()).collect())
                        .unwrap_or_default()
                }
            }
            _ => continue,
        };
        if param_names.is_empty() {
            continue;
        }

        for (arg_idx, (arg_start_byte, arg_text, is_named)) in args.into_iter().enumerate() {
            if is_named {
                continue;
            }
            let Some(pname) = param_names.get(arg_idx) else {
                break;
            };
            // Skip noisy hints: 1-char generic params or args whose identifier already matches `pname`
            if pname.len() < 2 || arg_text == pname.as_str() || arg_text.ends_with(&format!(".{pname}")) {
                continue;
            }
            let (l, c) = offset_to_line_col(source_text, arg_start_byte);
            if l >= start_line && l <= end_line {
                hints.push(InlayTypeHint {
                    line: l,
                    col: c,
                    label: format!("{pname} ="),
                    is_param_hint: true,
                });
            }
        }
    }

    hints
}

fn extract_positional_arg_spans(text: &str, open_paren: usize) -> Option<Vec<(usize, &str, bool)>> {
    let bytes = text.as_bytes();
    let mut i = open_paren + 1;
    let mut dp = 1i32;
    let mut db = 0i32;
    let mut dk = 0i32;
    let mut in_str = false;
    let mut seg_start = i;
    let mut out = Vec::new();

    while i < bytes.len() && dp > 0 {
        let b = bytes[i];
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
        match b {
            b'"' => in_str = true,
            b'(' => dp += 1,
            b')' => {
                dp -= 1;
                if dp == 0 {
                    push_arg_seg(text, seg_start, i, &mut out);
                    return Some(out);
                }
            }
            b'{' => db += 1,
            b'}' => db -= 1,
            b'[' => dk += 1,
            b']' => dk -= 1,
            b',' if dp == 1 && db == 0 && dk == 0 => {
                push_arg_seg(text, seg_start, i, &mut out);
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn push_arg_seg<'a>(text: &'a str, start: usize, end: usize, out: &mut Vec<(usize, &'a str, bool)>) {
    let raw = &text[start..end];
    let trimmed_start = raw.len() - raw.trim_start().len();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    // Detect `name = expr` (ignoring `==`, `!=`, `<=`, `>=`)
    let is_named = trimmed
        .split_once('=')
        .map(|(lhs, rhs)| {
            let l = lhs.trim();
            !l.is_empty()
                && !rhs.starts_with('=')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        .unwrap_or(false);
    out.push((start + trimmed_start, trimmed, is_named));
}

fn offset_to_line_col(text: &str, byte_offset: usize) -> (u32, u32) {
    let clamped = byte_offset.min(text.len());
    let before = &text[..clamped];
    let line = before.bytes().filter(|&b| b == b'\n').count() as u32;
    let col = before
        .rfind('\n')
        .map(|p| (clamped - p - 1) as u32)
        .unwrap_or(clamped as u32);
    (line, col)
}

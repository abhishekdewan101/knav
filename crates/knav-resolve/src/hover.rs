use crate::resolve::{
    ResolveMode, ResolveSessionGuard, ResolvedTarget, active_smart_cast, binary_arg_type_penalty,
    infer_decl_type, infer_local_binding_type, is_decl_visible_from, resolve_at,
    resolve_member_on_type, resolve_occurrence_with_mode,
};
use knav_binary::{BinaryClass, BinaryClassKind};
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{
    ArgTypeHint, DeclKind, DeclSummary, InitExprHint, OccKind, ParamSummary, SourceLanguage,
    TextSpan, Visibility,
};

use crate::types::TypeExpr;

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
    let _resolve_session = ResolveSessionGuard::enter();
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
        ResolvedTarget::AndroidNamespace { namespace } => {
            format!("```kotlin\nR\n```\nNamespace: `{namespace}`")
        }
        ResolvedTarget::FileFacade { file } => {
            let f = idx.file(*file);
            let name = knav_index::file_facade_fqn(f)
                .and_then(|fqn| fqn.rsplit('.').next().map(str::to_string))
                .unwrap_or_else(|| "FileFacade".to_string());
            format!(
                "```kotlin\nobject {name}\n```\nKotlin file facade for `{}`",
                f.path.display()
            )
        }
        ResolvedTarget::TypeParam { decl, name, .. } => {
            format!(
                "```kotlin\ntype parameter {name}\n```\nIn `{}`",
                idx.decl(*decl).fqn
            )
        }
        ResolvedTarget::AndroidResource {
            kind,
            name,
            entries,
            is_kind,
            ..
        } => {
            let mut sb = if *is_kind {
                format!("```kotlin\nR.{}\n```\n", kind.as_r_class_name())
            } else {
                format!("```kotlin\nR.{}.{name}\n```\n", kind.as_r_class_name())
            };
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
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => {
            if let Some(cls) = idx.binary.lookup_fqn(fqn) {
                if let Some(mname) = member_name {
                    let want_call =
                        occ_opt.map(|o| matches!(o.kind, OccKind::Call | OccKind::MemberCall));
                    let arg_count = occ_opt.and_then(|o| o.arg_count);
                    let arg_hints: &[knav_syntax::ArgTypeHint] = occ_opt
                        .map(|o| file.summary.call_arg_hints(o.span))
                        .unwrap_or(&[]);
                    // #473: the resolver already chose the overload (`member_index`); never
                    // re-pick a same-named member by heuristic and show a different one.
                    let resolved = member_index
                        .and_then(|i| cls.members.get(i as usize))
                        .filter(|m| &*m.name == mname);
                    let mut cands: Vec<&knav_binary::BinaryMember> =
                        cls.members.iter().filter(|m| &*m.name == mname).collect();
                    if cls.kind == BinaryClassKind::FileFacade {
                        for (fcls, fmem) in idx.binary.lookup_facade_member(&cls.package, mname) {
                            if fcls.fqn != cls.fqn {
                                cands.push(fmem);
                            }
                        }
                    }
                    let picked = resolved.or_else(|| cands.into_iter().min_by_key(|m| {
                        let kind_pen: u8 = match want_call {
                            Some(wc) if m.is_method() == wc => 0,
                            Some(_) => 1,
                            None => 0,
                        };
                        let arity_pen: usize = match (m.is_method(), arg_count) {
                            (true, Some(ac)) => {
                                let ac = ac as usize;
                                let plen = m.param_types().len();
                                if m.accepts_arg_count(ac) {
                                    usize::from(m.vararg_index().is_some() && ac <= plen)
                                } else {
                                    plen.abs_diff(ac) + 1
                                }
                            }
                            _ => 0,
                        };
                        let has_names_pen: u8 =
                            if m.param_names().is_empty() && !m.param_types().is_empty() {
                                1
                            } else {
                                0
                            };
                        (
                            kind_pen,
                            arity_pen,
                            binary_arg_type_penalty(idx, m, arg_hints),
                            has_names_pen,
                        )
                    }));
                    if let Some(m) = picked {
                        let comp = if m.is_composable() {
                            "@Composable "
                        } else {
                            ""
                        };
                        let susp = if m.is_suspend() { "suspend " } else { "" };
                        let recv = m
                            .receiver_type
                            .as_deref()
                            .map(|r| format!("{r}."))
                            .unwrap_or_default();
                        let sig = if m.is_method() {
                            format!(
                                "{comp}{susp}fun {recv}{}({}): {}",
                                m.name,
                                m.format_params(),
                                knav_binary::format_binary_type_display(&m.return_type)
                            )
                        } else {
                            let kw = if m.is_mutable() { "var" } else { "val" };
                            format!(
                                "{comp}{kw} {recv}{}: {}",
                                m.name,
                                knav_binary::format_binary_type_display(&m.return_type)
                            )
                        };
                        format!(
                            "```kotlin\n{sig}\n```\nLibrary: `{}` (`{}`)",
                            cls.fqn,
                            idx.binary.jar_display_name(cls)
                        )
                    } else {
                        format!("```kotlin\n{fqn}.{mname}\n```")
                    }
                } else {
                    let sup_str = binary_class_supertypes(cls)
                        .map(|s| format!(" : {s}"))
                        .unwrap_or_default();
                    format!(
                        "```kotlin\n{}{sup_str}\n```\nLibrary: `{}`",
                        binary_class_decl(cls),
                        idx.binary.jar_display_name(cls)
                    )
                }
            } else {
                format!("```kotlin\n{fqn}\n```")
            }
        }
    };

    Some(HoverInfo { markdown, span })
}

/// Kotlin keyword for a binary class kind. `BinaryClassKind` is a Rust enum: its `Debug` name
/// must never leak into hover (#400).
fn binary_class_keyword(kind: BinaryClassKind) -> &'static str {
    match kind {
        BinaryClassKind::Class => "class",
        BinaryClassKind::Interface => "interface",
        BinaryClassKind::Enum => "enum class",
        BinaryClassKind::Annotation => "annotation class",
        BinaryClassKind::Object => "object",
        BinaryClassKind::FileFacade => "object",
    }
}

/// Render a binary class as a Kotlin declaration. A JVM file facade is not a user-visible
/// class: it is the synthetic object holding a Kotlin file's top-level declarations.
fn binary_class_decl(cls: &BinaryClass) -> String {
    if cls.kind == BinaryClassKind::FileFacade {
        return format!("object {}", cls.simple_name);
    }
    format!("{} {}", binary_class_keyword(cls.kind), cls.fqn)
}

/// Supertypes in Kotlin syntax: a superclass is a constructor call (`Base()`), interfaces are
/// not. File facades have no user-visible supertypes.
fn binary_class_supertypes(cls: &BinaryClass) -> Option<String> {
    if cls.kind == BinaryClassKind::FileFacade {
        return None;
    }
    let mut supers = Vec::new();
    if let Some(ref s) = cls.super_fqn {
        if cls.kind == BinaryClassKind::Class {
            supers.push(format!("{s}()"));
        } else {
            supers.push(s.clone());
        }
    }
    supers.extend(cls.interfaces.iter().cloned());
    if supers.is_empty() {
        None
    } else {
        Some(supers.join(", "))
    }
}

pub fn format_decl_signature(d: &DeclSummary) -> String {
    format_decl_signature_for_lang(d, SourceLanguage::Kotlin)
}

/// Language-aware declaration signature used by hover (#400): Java declarations must never be
/// rendered with Kotlin keywords (`fun`, `field`, `val`, `: ReturnType`).
pub fn format_decl_signature_for_lang(d: &DeclSummary, lang: SourceLanguage) -> String {
    if lang == SourceLanguage::Java {
        return format_java_decl_signature(d);
    }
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
            let params = format_params(&d.params);
            // A type-parameter list must be separated from the receiver/name: `fun <T> List<T>.x()`.
            let tp = if tparams.is_empty() {
                String::new()
            } else {
                format!("{tparams} ")
            };
            // Constructors have no return type in Kotlin or Java (`return_type` stores the class name).
            let ret = if d.kind == DeclKind::Constructor {
                String::new()
            } else {
                d.return_type
                    .as_deref()
                    .map(|r| format!(": {r}"))
                    .unwrap_or_default()
            };
            format!("{pfx}{kw} {tp}{recv}{}({params}){ret}", d.name)
        }
        DeclKind::Property | DeclKind::Field => {
            let ret = d
                .return_type
                .as_deref()
                .map(|r| format!(": {r}"))
                .unwrap_or_default();
            // #287: a generic property must declare its type parameters, exactly like a
            // function: `val <T> List<T>.secondOrNull: T?`.
            let tp = if tparams.is_empty() {
                String::new()
            } else {
                format!("{tparams} ")
            };
            format!("{pfx}{kw} {tp}{recv}{}{ret}", d.name)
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
            // #214/#473: every type kind that can declare a primary constructor stores its
            // parameters on the class decl itself (`enum class Color(val rgb: Int)`), so render
            // them like a function signature instead of dropping them.
            let params = if matches!(
                d.kind,
                DeclKind::Class | DeclKind::EnumClass | DeclKind::AnnotationClass
            ) && !d.params.is_empty()
            {
                format!("({})", format_params(&d.params))
            } else {
                String::new()
            };
            format!("{pfx}{kw} {}{tparams}{params}{supers}", d.name)
        }
    }
}

/// Java declaration syntax: `Type name` for fields, `Type name(params)` for methods and
/// `Name(params)` for constructors. Kotlin's `fun`/`field`/`: Type` never appear here.
fn format_java_decl_signature(d: &DeclSummary) -> String {
    let vis = match d.visibility {
        Visibility::Public => "public ",
        Visibility::Protected => "protected ",
        Visibility::Private => "private ",
        Visibility::Internal => "",
    };
    let tparams = if d.type_params.is_empty() {
        String::new()
    } else {
        format!("<{}> ", d.type_params.join(", "))
    };
    let params = d
        .params
        .iter()
        .map(format_java_param)
        .collect::<Vec<_>>()
        .join(", ");
    match d.kind {
        DeclKind::Function => {
            let ret = d.return_type.as_deref().unwrap_or("void");
            format!("{vis}{tparams}{ret} {}({params})", d.name)
        }
        DeclKind::Constructor => format!("{vis}{}({params})", d.name),
        DeclKind::Field | DeclKind::Property => {
            let ty = d.return_type.as_deref().unwrap_or("var");
            format!("{vis}{ty} {}", d.name)
        }
        DeclKind::Class => format!("{vis}class {}{tparams}", d.name),
        DeclKind::Interface => format!("{vis}interface {}{tparams}", d.name),
        DeclKind::EnumClass => format!("{vis}enum {}{tparams}", d.name),
        DeclKind::EnumEntry => d.name.clone(),
        DeclKind::AnnotationClass => format!("{vis}@interface {}{tparams}", d.name),
        DeclKind::Object | DeclKind::CompanionObject => {
            format!("{vis}class {}{tparams}", d.name)
        }
        DeclKind::TypeAlias => format!("{vis}{}", d.name),
    }
}

fn format_java_param(p: &ParamSummary) -> String {
    let ty = p.type_ref.as_deref().unwrap_or("var");
    if p.is_vararg && !ty.trim_end().ends_with("...") {
        format!("{ty}... {}", p.name)
    } else {
        format!("{ty} {}", p.name)
    }
}

/// Renders a parameter list body (`name: Type, ...`) shared by functions, constructors and
/// class primary constructors.
fn format_params(params: &[ParamSummary]) -> String {
    params
        .iter()
        .map(|p| {
            // #288: keep the markers that change a parameter's arity/requiredness, otherwise
            // hover implies `vararg` is one argument and hides that a value may be omitted.
            let vararg = if p.is_vararg { "vararg " } else { "" };
            let default = if p.has_default { " = ..." } else { "" };
            match &p.type_ref {
                Some(t) => format!("{vararg}{}: {t}{default}", p.name),
                None => format!("{vararg}{}{default}", p.name),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_decl_hover(idx: &WorkspaceIndex, did: DeclId) -> String {
    let d = idx.decl(did);
    let f = idx.file(did.file);
    let mod_path = idx
        .project
        .module(f.module_id)
        .map(|m| m.gradle_path.as_str())
        .unwrap_or(":");
    let lang = f.summary.language;
    let mut sig = format_decl_signature_for_lang(d, lang);
    if matches!(d.kind, DeclKind::Property | DeclKind::Field) && d.return_type.is_none() {
        if let Some(inferred) = infer_decl_type(idx, did, 0) {
            sig.push_str(&format!(": {}", inferred.format()));
        }
    }
    let fence = match lang {
        SourceLanguage::Kotlin => "kotlin",
        SourceLanguage::Java => "java",
    };
    let mut sb = format!("```{fence}\n{sig}\n```\n");
    sb.push_str(&format!("`{}` • module `{mod_path}`", d.fqn));
    if let Some(ref doc) = d.doc {
        let rendered = format_kdoc_markdown(doc);
        if !rendered.is_empty() {
            sb.push_str("\n\n---\n\n");
            sb.push_str(&rendered);
        }
    }
    sb
}

/// Render a cleaned KDoc block as Markdown.
///
/// Paragraphs and fenced/indented code blocks are preserved, KDoc `[Link]` references become
/// inline code, and block tags (`@param`, `@return`, `@throws`, ...) become titled sections.
pub fn format_kdoc_markdown(doc: &str) -> String {
    let mut preamble: Vec<&str> = Vec::new();
    let mut tags: Vec<(String, String, Vec<&str>)> = Vec::new();
    let mut in_fence = false;
    for line in doc.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence && trimmed.starts_with('@') {
            let after = &trimmed[1..];
            let mut parts = after.splitn(2, char::is_whitespace);
            let tag = parts.next().unwrap_or_default().to_string();
            let rest = parts.next().unwrap_or_default().trim().to_string();
            tags.push((tag, rest, Vec::new()));
        } else if let Some(last) = tags.last_mut() {
            last.2.push(line);
        } else {
            preamble.push(line);
        }
    }

    let mut params: Vec<(String, String)> = Vec::new();
    let mut properties: Vec<(String, String)> = Vec::new();
    let mut returns = String::new();
    let mut throws: Vec<(String, String)> = Vec::new();
    let mut receiver = String::new();
    let mut see: Vec<String> = Vec::new();
    let mut misc: Vec<(String, String)> = Vec::new();

    for (tag, rest, continuation) in tags {
        let body = |first: &str| -> String {
            let mut lines: Vec<&str> = Vec::new();
            if !first.is_empty() {
                lines.push(first);
            }
            lines.extend(continuation.iter().copied());
            render_prose(&lines)
        };
        match tag.as_str() {
            "param" => {
                let (subject, first) = split_tag_subject(&rest);
                params.push((subject, body(first)));
            }
            "property" => {
                let (subject, first) = split_tag_subject(&rest);
                properties.push((subject, body(first)));
            }
            "return" => returns = body(&rest),
            "throws" | "exception" => {
                let (subject, first) = split_tag_subject(&rest);
                throws.push((subject, body(first)));
            }
            "receiver" => receiver = body(&rest),
            "see" => {
                let text = body(&rest);
                if !text.is_empty() {
                    see.push(text);
                }
            }
            other => misc.push((other.to_string(), body(&rest))),
        }
    }

    let mut out = String::new();
    let desc = render_prose(&preamble);
    if !desc.is_empty() {
        out.push_str(&desc);
    }
    if !params.is_empty() {
        push_section(&mut out, "Parameters", &render_tag_list(&params));
    }
    if !properties.is_empty() {
        push_section(&mut out, "Properties", &render_tag_list(&properties));
    }
    if !returns.is_empty() {
        push_section(&mut out, "Returns", &returns);
    }
    if !throws.is_empty() {
        push_section(&mut out, "Throws", &render_tag_list(&throws));
    }
    if !receiver.is_empty() {
        push_section(&mut out, "Receiver", &receiver);
    }
    if !see.is_empty() {
        push_section(&mut out, "See also", &see.join("\n\n"));
    }
    for (tag, text) in misc {
        push_section(&mut out, &format!("@{tag}"), &text);
    }
    out
}

fn split_tag_subject(rest: &str) -> (String, &str) {
    let mut parts = rest.splitn(2, char::is_whitespace);
    let subject = parts.next().unwrap_or_default().to_string();
    let first = parts.next().unwrap_or_default().trim();
    (subject, first)
}

fn push_section(out: &mut String, title: &str, body: &str) {
    if !out.is_empty() {
        out.push_str("\n\n");
    }
    out.push_str("**");
    out.push_str(title);
    out.push_str("**");
    if !body.is_empty() {
        out.push_str("\n\n");
        out.push_str(body);
    }
}

fn render_tag_list(entries: &[(String, String)]) -> String {
    entries
        .iter()
        .map(|(name, desc)| {
            let mut line = if name.is_empty() {
                String::from("-")
            } else {
                format!("- `{name}`")
            };
            if !desc.is_empty() {
                line.push_str(": ");
                line.push_str(&desc.replace('\n', "\n  "));
            }
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Join KDoc prose lines into Markdown: consecutive text becomes one paragraph, blank lines
/// separate paragraphs, and fenced/indented code blocks are kept verbatim.
fn render_prose(lines: &[&str]) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut in_fence = false;
    let flush = |paragraph: &mut Vec<String>, out: &mut Vec<String>| {
        if !paragraph.is_empty() {
            // Markdown blocks (lists, tables, quotes, headings) depend on line breaks: joining
            // them with a space collapses them into a run-on paragraph (#364).
            let text = if paragraph.iter().any(|l| is_markdown_block_line(l)) {
                paragraph.join("\n")
            } else {
                paragraph.join(" ")
            };
            out.push(convert_kdoc_links(&text));
            paragraph.clear();
        }
    };
    for raw in lines {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            flush(&mut paragraph, &mut out);
            in_fence = !in_fence;
            out.push(trimmed.to_string());
        } else if in_fence || line.starts_with("    ") {
            flush(&mut paragraph, &mut out);
            out.push(line.to_string());
        } else if trimmed.is_empty() {
            flush(&mut paragraph, &mut out);
            if out.last().is_some_and(|l| !l.is_empty()) {
                out.push(String::new());
            }
        } else {
            paragraph.push(trimmed.to_string());
        }
    }
    flush(&mut paragraph, &mut out);
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    out.join("\n")
}

/// Whether a KDoc line starts (or belongs to) a Markdown block whose line breaks are
/// significant: bullet/numbered lists, block quotes, headings and table rows.
fn is_markdown_block_line(line: &str) -> bool {
    let t = line.trim_start();
    if t.contains('|') || t.starts_with('>') || t.starts_with('#') {
        return true;
    }
    if t == "-" || t.starts_with("- ") || t.starts_with("* ") || t.starts_with("+ ") {
        return true;
    }
    let digits = t.bytes().take_while(|b| b.is_ascii_digit()).count();
    digits > 0 && (t[digits..].starts_with(". ") || t[digits..].starts_with(") "))
}

/// Convert KDoc `[Symbol]` references into inline code, leaving Markdown links and code spans
/// untouched.
fn convert_kdoc_links(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_code = false;
    while let Some(c) = chars.next() {
        if c == '`' {
            in_code = !in_code;
            out.push(c);
            continue;
        }
        if c == '[' && !in_code {
            let mut inner = String::new();
            let mut closed = false;
            for n in chars.by_ref() {
                if n == ']' {
                    closed = true;
                    break;
                }
                inner.push(n);
            }
            let is_link = closed && chars.peek() == Some(&'(');
            if closed && !inner.is_empty() && !is_link {
                out.push('`');
                out.push_str(inner.trim());
                out.push('`');
            } else {
                out.push('[');
                out.push_str(&inner);
                if closed {
                    out.push(']');
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Compute inferred type inlay hints for local `val`/`var` declarations without explicit type annotations.
pub fn inlay_hints(
    idx: &WorkspaceIndex,
    file_id: FileId,
    start_line: u32,
    end_line: u32,
) -> Vec<InlayTypeHint> {
    let _resolve_session = ResolveSessionGuard::enter();
    let f = idx.file(file_id);
    let decl_spans = sorted_decl_spans(&f.summary.decls);
    let mut hints = Vec::new();
    for lb in &f.summary.locals {
        if lb.is_param || lb.declared_type.is_some() {
            continue;
        }
        // #400: destructuring components are ordinary locals, but `val (a: Int, b: String)`
        // is illegal Kotlin, so never paint a type hint inside a destructuring pattern.
        if matches!(
            lb.init_hint,
            Some(InitExprHint::DestructuredComponent { .. })
                | Some(InitExprHint::ForLoopElement {
                    destructured_index: Some(_),
                    ..
                })
        ) {
            continue;
        }
        if lb.decl_span.start_line < start_line || lb.decl_span.start_line > end_line {
            continue;
        }
        let enc = enclosing_decl_index(&decl_spans, lb.decl_span.start_byte);
        if let Some(ty) = infer_local_binding_type(idx, file_id, lb, enc, 0) {
            if let Some(label) = type_hint_label(&ty) {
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
/// (`param =` in Kotlin, `param:` in Java) across `[start_line, end_line]`.
pub fn inlay_hints_with_source(
    idx: &WorkspaceIndex,
    file_id: FileId,
    source_text: &str,
    start_line: u32,
    end_line: u32,
) -> Vec<InlayTypeHint> {
    let _resolve_session = ResolveSessionGuard::enter();
    let mut hints = inlay_hints(idx, file_id, start_line, end_line);
    let f = idx.file(file_id);
    let lang = f.summary.language;
    let is_kotlin = lang == SourceLanguage::Kotlin;
    let bytes = source_text.as_bytes();
    let line_starts = build_line_starts(source_text);

    for occ in &f.summary.occurrences {
        if !matches!(occ.kind, OccKind::Call | OccKind::MemberCall) {
            continue;
        }
        // The callee line may sit above the requested range while its argument list (and
        // every hint position) is inside it (#365); only skip calls that start after the range.
        if occ.span.start_line > end_line {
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
        let Some(args) = extract_positional_arg_spans(source_text, p, is_kotlin) else {
            continue;
        };
        if args.is_empty() {
            continue;
        }
        // #472: a call whose last argument ends before the requested range cannot contribute a
        // hint; skip it before Strict resolution instead of resolving every earlier call.
        if let Some((start, text, _)) = args.last() {
            let (end_line_of_call, _) = offset_to_line_col_fast(&line_starts, start + text.len());
            if end_line_of_call < start_line {
                continue;
            }
        }

        let enclosing = occ.enclosing_decl;
        // Strict resolution prevents Lenient global fallbacks from painting unrelated parameter names
        // onto opaque/unresolved receivers!
        let param_meta: Vec<(String, bool)> =
            match resolve_occurrence_with_mode(idx, file_id, occ, ResolveMode::Strict) {
                Some(ResolvedTarget::WorkspaceDecl(did)) => {
                    let params = workspace_call_params(
                        idx,
                        did,
                        args.len(),
                        f.summary.call_arg_hints(occ.span),
                    );
                    if params.is_empty()
                        && matches!(idx.decl(did).kind, DeclKind::Property | DeclKind::Field)
                    {
                        // A property of function type / with `operator fun invoke` has no
                        // parameters of its own (#290).
                        infer_decl_type(idx, did, 0)
                            .map(|ty| invoke_call_params(idx, file_id, enclosing, &ty, args.len()))
                            .unwrap_or_default()
                    } else {
                        params
                    }
                }
                Some(ResolvedTarget::BinarySymbol {
                    fqn,
                    member_name,
                    member_index,
                }) => binary_call_params(
                    idx,
                    &fqn,
                    member_name.as_deref(),
                    member_index,
                    args.len(),
                ),
                Some(ResolvedTarget::LocalVar {
                    file, binding_idx, ..
                }) => {
                    let Some(f) = idx.get_file(file) else {
                        continue;
                    };
                    let Some(lb) = f.summary.locals.get(binding_idx) else {
                        continue;
                    };
                    infer_local_binding_type(idx, file, lb, enclosing, 0)
                        .map(|ty| invoke_call_params(idx, file_id, enclosing, &ty, args.len()))
                        .unwrap_or_default()
                }
                Some(ResolvedTarget::NamedParam {
                    decl, param_name, ..
                }) => {
                    let d = idx.decl(decl);
                    let Some(p) = d.params.iter().find(|p| p.name == param_name) else {
                        continue;
                    };
                    let Some(type_ref) = p.type_ref.as_deref() else {
                        continue;
                    };
                    let ty = TypeExpr::parse(type_ref);
                    invoke_call_params(idx, file_id, enclosing, &ty, args.len())
                }
                _ => continue,
            };
        if param_meta.is_empty() {
            continue;
        }
        let arg_to_param = map_args_to_params(&param_meta, &args);
        // A `vararg` accepts many arguments but has one name: hint only its first argument so a
        // call like `join(prefix, "x", "y")` does not repeat `items =` on every element.
        let mut hinted_vararg: Option<usize> = None;

        for (arg_idx, (arg_start_byte, arg_text, is_named)) in args.into_iter().enumerate() {
            if is_named {
                continue;
            }
            let Some(&param_idx) = arg_to_param.get(arg_idx) else {
                break;
            };
            let Some((pname, is_vararg)) = param_meta.get(param_idx) else {
                break;
            };
            if *is_vararg {
                if hinted_vararg.replace(param_idx).is_some() {
                    continue;
                }
            }
            // Skip noisy hints: 1-char generic params or args whose identifier already matches `pname`
            if pname.len() >= 2
                && arg_text != pname.as_str()
                && !arg_text.ends_with(&format!(".{pname}"))
            {
                let (l, c) = offset_to_line_col_fast(&line_starts, arg_start_byte);
                if l >= start_line && l <= end_line {
                    let label = if is_kotlin {
                        format!("{pname} =")
                    } else {
                        format!("{pname}:")
                    };
                    hints.push(InlayTypeHint {
                        line: l,
                        col: c,
                        label,
                        is_param_hint: true,
                    });
                }
            }
        }
    }

    hints
}

/// Declarations sorted by start byte, for O(log n) enclosing-declaration lookup (#472).
fn sorted_decl_spans(decls: &[DeclSummary]) -> Vec<(u32, u32, u32)> {
    let mut spans: Vec<(u32, u32, u32)> = decls
        .iter()
        .enumerate()
        .map(|(i, d)| (d.full_span.start_byte, d.full_span.end_byte, i as u32))
        .collect();
    // Source order, not end order: with equal starts the later (inner) declaration must win,
    // exactly like the old reverse scan.
    spans.sort_unstable_by_key(|(start, _, idx)| (*start, *idx));
    spans
}

/// Innermost declaration containing `at_byte`. `spans` comes from [`sorted_decl_spans`].
fn enclosing_decl_index(spans: &[(u32, u32, u32)], at_byte: u32) -> Option<u32> {
    let end = spans.partition_point(|(start, _, _)| *start <= at_byte);
    spans[..end]
        .iter()
        .rev()
        .find(|(start, stop, _)| *start <= at_byte && at_byte <= *stop)
        .map(|(_, _, i)| *i)
}

/// Render a TYPE inlay hint label, suppressing unresolved type variables and erased types.
/// `T`, `A`, `K`, `V`, `List<T>` or the erased `Function` are not types of the value, so an
/// unresolvable inference result must produce no hint at all rather than a bogus one.
fn type_hint_label(ty: &TypeExpr) -> Option<String> {
    if has_unresolved_type_param(ty) {
        return None;
    }
    let simple = ty.simple_base();
    if simple.is_empty() || simple == "Unit" || simple == "Function" {
        return None;
    }
    let suffix = if ty.nullable { "?" } else { "" };
    if ty.args.is_empty() {
        Some(format!(": {simple}{suffix}"))
    } else {
        Some(format!(
            ": {simple}<{}>{suffix}",
            ty.args
                .iter()
                .map(|a| a.rsplit('.').next().unwrap_or(a))
                .collect::<Vec<_>>()
                .join(", ")
        ))
    }
}

fn has_unresolved_type_param(ty: &TypeExpr) -> bool {
    let base = ty.simple_base();
    if is_type_variable_name(base) || base == "Function" {
        return true;
    }
    ty.args
        .iter()
        .any(|a| has_unresolved_type_param(&TypeExpr::parse(a)))
}

fn is_type_variable_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_uppercase() => chars.all(|c| c.is_ascii_digit()),
        _ => false,
    }
}

/// Pick the constructor/function parameter list that best matches a call's argument count.
/// Primary constructors live on the class declaration while secondary constructors are members,
/// so a Java/Kotlin `new Foo(a, b, c, d)` must match the 4-arg secondary constructor rather than
/// always painting the primary constructor's parameters.
fn workspace_call_params(
    idx: &WorkspaceIndex,
    did: DeclId,
    arg_count: usize,
    hints: &[ArgTypeHint],
) -> Vec<(String, bool)> {
    let d = idx.decl(did);
    let mut candidates: Vec<&DeclSummary> = vec![d];
    if d.kind.is_type() {
        for &m in idx.members_of(did) {
            let md = idx.decl(m);
            if md.kind == DeclKind::Constructor {
                candidates.push(md);
            }
        }
    }
    candidates
        .into_iter()
        .min_by_key(|c| {
            (
                param_list_penalty(&c.params, arg_count),
                param_type_penalty(c, hints),
            )
        })
        .map(|c| {
            c.params
                .iter()
                .map(|p| (p.name.clone(), p.is_vararg))
                .collect()
        })
        .unwrap_or_default()
}

/// Cheap argument-type scoring for workspace constructor/function candidates (#363): a
/// literal/constructor hint that cannot bind a parameter type costs one point. Unknown hints
/// (chains, lambdas) stay neutral, and generic or common supertype parameters accept anything.
fn param_type_penalty(d: &DeclSummary, hints: &[ArgTypeHint]) -> usize {
    const SUPERTYPES: &[&str] = &[
        "Any",
        "Object",
        "Number",
        "Comparable",
        "CharSequence",
        "Serializable",
        "Iterable",
        "Collection",
        "List",
        "Set",
        "Map",
    ];
    let mut penalty = 0;
    for (i, hint) in hints.iter().enumerate() {
        let param = match hint.name() {
            Some(name) => d.params.iter().find(|p| p.name == name),
            None => d.params.get(i),
        };
        let Some(param) = param else { break };
        let Some(ptype) = param.type_ref.as_deref() else {
            continue;
        };
        let pbase = TypeExpr::parse(ptype).simple_base().to_string();
        if pbase.is_empty()
            || d.type_params.iter().any(|t| *t == pbase)
            || SUPERTYPES.contains(&pbase.as_str())
        {
            continue;
        }
        match hint.value() {
            ArgTypeHint::Type(t) => {
                let abase = TypeExpr::parse(t).simple_base().to_string();
                if !abase.is_empty() && abase != pbase {
                    penalty += 1;
                }
            }
            ArgTypeHint::Null => {
                if !ptype.trim_end().ends_with('?') {
                    penalty += 1;
                }
            }
            _ => {}
        }
    }
    penalty
}

fn param_list_penalty(params: &[knav_syntax::ParamSummary], arg_count: usize) -> usize {
    let required = params
        .iter()
        .filter(|p| !p.has_default && !p.is_vararg)
        .count();
    let has_vararg = params.iter().any(|p| p.is_vararg);
    if arg_count < required {
        return required - arg_count + 2;
    }
    if !has_vararg && arg_count > params.len() {
        return arg_count - params.len() + 2;
    }
    params.len().abs_diff(arg_count)
}

/// Map every argument index to the parameter it binds.
///
/// Named arguments bind their parameter by name and mark that slot as consumed, so the
/// following positional arguments fill the next *unfilled* parameters (`f(c = 3, 1, 2)` binds
/// `1` to `a` and `2` to `b`, not `b`/`c`) (#400).
///
/// A `vararg` parameter absorbs every argument that is not needed by the parameters around it:
/// the leading parameters take the first arguments and the trailing ones take the last, so
/// `greet("a", "b")` with `greet(vararg names: String, punctuation: String = "!")` binds `"a"`
/// to `names` and `"b"` to `punctuation` (#289). A trailing parameter only receives an argument
/// once the leading parameters and at least one vararg slot are covered.
fn map_args_to_params(param_meta: &[(String, bool)], args: &[(usize, &str, bool)]) -> Vec<usize> {
    let mut out = vec![usize::MAX; args.len()];
    let mut filled = vec![false; param_meta.len()];
    for (i, (_, text, is_named)) in args.iter().enumerate() {
        if !*is_named {
            continue;
        }
        let name = text.split_once('=').map(|(l, _)| l.trim()).unwrap_or("");
        if let Some(pi) = param_meta.iter().position(|(pn, _)| pn == name) {
            out[i] = pi;
            filled[pi] = true;
        }
    }
    let positional: Vec<usize> = args
        .iter()
        .enumerate()
        .filter(|(_, a)| !a.2)
        .map(|(i, _)| i)
        .collect();
    let n = positional.len();
    let Some(vararg) = param_meta.iter().position(|(_, is_vararg)| *is_vararg) else {
        let mut next = 0;
        for i in positional {
            while next < param_meta.len() && filled[next] {
                next += 1;
            }
            out[i] = next;
            if next < param_meta.len() {
                next += 1;
            }
        }
        return out;
    };
    let leading: Vec<usize> = (0..vararg).filter(|&p| !filled[p]).collect();
    let trailing: Vec<usize> = (vararg + 1..param_meta.len())
        .filter(|&p| !filled[p])
        .collect();
    let vararg_filled = filled[vararg];
    let trailing_fill = if vararg_filled {
        trailing.len().min(n.saturating_sub(leading.len()))
    } else {
        trailing.len().min(n.saturating_sub(leading.len() + 1))
    };
    let vararg_count = if vararg_filled {
        0
    } else {
        n.saturating_sub(leading.len())
            .saturating_sub(trailing_fill)
    };
    let mut slots = leading;
    slots.extend(std::iter::repeat(vararg).take(vararg_count));
    slots.extend(trailing.into_iter().take(trailing_fill));
    for (k, i) in positional.into_iter().enumerate() {
        out[i] = slots.get(k).copied().unwrap_or(param_meta.len());
    }
    out
}

/// Parameter metadata for a call to a workspace or binary method/constructor, keeping the
/// overload whose arity best matches the call.
fn binary_call_params(
    idx: &WorkspaceIndex,
    fqn: &str,
    member_name: Option<&str>,
    member_index: Option<u32>,
    arg_count: usize,
) -> Vec<(String, bool)> {
    let Some(cls) = idx.binary.lookup_fqn(fqn) else {
        return Vec::new();
    };
    if let Some(mname) = member_name {
        // #473: keep the overload the resolver actually chose instead of re-scoring by arity.
        if let Some(m) = member_index
            .and_then(|i| cls.members.get(i as usize))
            .filter(|m| m.is_method() && &*m.name == mname && !m.param_names().is_empty())
        {
            return m
                .param_names()
                .iter()
                .map(|n| (n.to_string(), false))
                .collect();
        }
        let mut cands: Vec<&knav_binary::BinaryMember> = cls
            .members
            .iter()
            .filter(|m| m.is_method() && &*m.name == mname && !m.param_names().is_empty())
            .collect();
        if cls.kind == BinaryClassKind::FileFacade {
            for (fcls, fmem) in idx.binary.lookup_facade_member(&cls.package, mname) {
                if fcls.fqn != cls.fqn && fmem.is_method() && !fmem.param_names().is_empty() {
                    cands.push(fmem);
                }
            }
        }
        cands
            .into_iter()
            .min_by_key(|m| m.param_names().len().abs_diff(arg_count))
            .map(|m| {
                m.param_names()
                    .iter()
                    .map(|n| (n.to_string(), false))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        // Constructors from Kotlin `@Metadata` (or Java bytecode).
        cls.ctor_params
            .iter()
            .min_by_key(|c| c.len().abs_diff(arg_count))
            .map(|c| c.iter().map(|p| (p.name.clone(), p.is_vararg)).collect())
            .unwrap_or_default()
    }
}

/// Parameter metadata for invoking a value of `ty`: a workspace/binary `operator fun invoke`
/// (overloads scored by arity) or a Kotlin function type. Function types carry no parameter
/// names, so they produce no hints rather than invented `p0` names (#290).
fn invoke_call_params(
    idx: &WorkspaceIndex,
    file_id: FileId,
    enclosing: Option<u32>,
    ty: &TypeExpr,
    arg_count: usize,
) -> Vec<(String, bool)> {
    if ty.function_arity().is_some() {
        return Vec::new();
    }
    let Some(target) = resolve_member_on_type(idx, file_id, ty, "invoke", None, enclosing) else {
        return Vec::new();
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
            ids.into_iter()
                .min_by_key(|id| param_list_penalty(&idx.decl(*id).params, arg_count))
                .map(|id| {
                    idx.decl(id)
                        .params
                        .iter()
                        .map(|p| (p.name.clone(), p.is_vararg))
                        .collect()
                })
                .unwrap_or_default()
        }
        ResolvedTarget::BinarySymbol {
            fqn,
            member_name,
            member_index,
        } => binary_call_params(
            idx,
            &fqn,
            member_name.as_deref(),
            member_index,
            arg_count,
        ),
        _ => Vec::new(),
    }
}

/// Heuristic angle-bracket open detection for call arguments. Requires a type-like preceding
/// token and a matching `>` before the next top-level `,`/`)`, so `a < b, c` stays a comparison.
fn looks_like_type_args(bytes: &[u8], open: usize) -> bool {
    let mut j = open;
    while j > 0 && bytes[j - 1].is_ascii_whitespace() {
        j -= 1;
    }
    if j == 0 {
        return false;
    }
    let prev = bytes[j - 1];
    if !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'>' | b']' | b')' | b'?')) {
        return false;
    }
    let mut k = open + 1;
    while k < bytes.len() && bytes[k].is_ascii_whitespace() {
        k += 1;
    }
    if k < bytes.len() && bytes[k] == b'=' {
        return false;
    }

    // Bounded lookahead: find the matching `>` before a top-level separator. The bound keeps the
    // scan O(1) per `<`, so argument extraction stays O(N) over the file.
    const LOOKAHEAD_LIMIT: usize = 1024;
    let end = bytes.len().min(open + LOOKAHEAD_LIMIT);
    let mut depth = 1i32;
    let mut pd = 0i32;
    let mut p = open + 1;
    let mut in_str = false;
    let mut in_char = false;
    while p < end {
        let b = bytes[p];
        if in_str {
            if b == b'\\' {
                p += 2;
                continue;
            }
            if b == b'"' {
                in_str = false;
            }
            p += 1;
            continue;
        }
        if in_char {
            if b == b'\\' {
                p += 2;
                continue;
            }
            if b == b'\'' {
                in_char = false;
            }
            p += 1;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'\'' => in_char = true,
            b'(' => pd += 1,
            b')' if pd > 0 => pd -= 1,
            b'<' => depth += 1,
            b'>' if !(p > 0 && bytes[p - 1] == b'-') => {
                depth -= 1;
                if depth == 0 {
                    // A comparison (`1 < 2, 3 > 4`) also has a `>` before the next separator:
                    // only accept the angle list when its content actually looks like types.
                    return type_arg_list_is_plausible(bytes, open, p);
                }
            }
            b')' | b';' | b'{' if depth == 1 => return false,
            _ => {}
        }
        p += 1;
    }
    false
}

/// Validate the speculative `<...>` found by [`looks_like_type_args`]: the closing `>` must
/// directly follow a type-like token and the contents must not be bare numeric operands.
/// `pair(1 < 2, 3 > 4)` is rejected while `emptyMap<String, Int>()` and `Map<(Int) -> Unit, X>`
/// are accepted.
fn type_arg_list_is_plausible(bytes: &[u8], open: usize, close: usize) -> bool {
    if close == open + 1 {
        return false;
    }
    let prev = bytes[close - 1];
    if !(prev.is_ascii_alphanumeric() || matches!(prev, b'_' | b'>' | b'?' | b')' | b']')) {
        return false;
    }
    let mut seg_start = open + 1;
    let mut segments = Vec::new();
    for (i, &b) in bytes[open + 1..close].iter().enumerate() {
        if b == b',' {
            segments.push(&bytes[seg_start..open + 1 + i]);
            seg_start = open + 2 + i;
        }
    }
    segments.push(&bytes[seg_start..close]);
    segments.iter().all(|seg| {
        let text = String::from_utf8_lossy(seg);
        let trimmed = text.trim();
        !trimmed.is_empty() && !trimmed.bytes().all(|b| b.is_ascii_digit())
    })
}

fn extract_positional_arg_spans(
    text: &str,
    open_paren: usize,
    is_kotlin: bool,
) -> Option<Vec<(usize, &str, bool)>> {
    let bytes = text.as_bytes();
    let mut i = open_paren + 1;
    let mut dp = 1i32;
    let mut db = 0i32;
    let mut dk = 0i32;
    // Angle-bracket depth for explicit generic type arguments (`empty<String, String?>()`).
    // A comma inside `<...>` is a type-argument separator, never a call-argument separator.
    let mut da = 0i32;
    let mut in_str = false;
    let mut in_raw_str = false;
    let mut in_char = false;
    let mut in_line_comment = false;
    let mut block_comment_depth = 0u32;
    let mut seg_start = i;
    let mut out = Vec::new();

    while i < bytes.len() && dp > 0 {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if is_kotlin && b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if b == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_raw_str {
            if b == b'"' && i + 2 < bytes.len() && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                in_raw_str = false;
                i += 3;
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
                block_comment_depth = 1;
                i += 2;
                continue;
            }
        }
        if b == b'"' {
            if is_kotlin && i + 2 < bytes.len() && bytes[i + 1] == b'"' && bytes[i + 2] == b'"' {
                in_raw_str = true;
                i += 3;
                continue;
            }
            in_str = true;
            i += 1;
            continue;
        }
        if b == b'\'' {
            in_char = true;
            i += 1;
            continue;
        }

        match b {
            b'(' => dp += 1,
            b')' => {
                dp -= 1;
                if dp == 0 {
                    push_arg_seg(text, seg_start, i, is_kotlin, &mut out);
                    return Some(out);
                }
            }
            b'{' => db += 1,
            b'}' => db -= 1,
            b'[' => dk += 1,
            b']' => dk -= 1,
            b'<' if da > 0 => da += 1,
            b'<' if looks_like_type_args(bytes, i) => da += 1,
            // `->` contains `>`: it must never close a type-argument list.
            b'>' if da > 0 && !(i > 0 && bytes[i - 1] == b'-') => da -= 1,
            b',' if dp == 1 && db == 0 && dk == 0 && da == 0 => {
                push_arg_seg(text, seg_start, i, is_kotlin, &mut out);
                seg_start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn push_arg_seg<'a>(
    text: &'a str,
    start: usize,
    end: usize,
    is_kotlin: bool,
    out: &mut Vec<(usize, &'a str, bool)>,
) {
    // Advance past leading whitespace and `//` / `/* */` comments so hints land on the expression itself
    let bytes = text.as_bytes();
    let mut s = start;
    while s < end {
        while s < end && bytes[s].is_ascii_whitespace() {
            s += 1;
        }
        if s + 1 < end && bytes[s] == b'/' && bytes[s + 1] == b'/' {
            s += 2;
            while s < end && bytes[s] != b'\n' {
                s += 1;
            }
            continue;
        }
        if s + 1 < end && bytes[s] == b'/' && bytes[s + 1] == b'*' {
            s += 2;
            let mut depth = 1u32;
            while s < end && depth > 0 {
                if is_kotlin && s + 1 < end && bytes[s] == b'/' && bytes[s + 1] == b'*' {
                    depth += 1;
                    s += 2;
                } else if s + 1 < end && bytes[s] == b'*' && bytes[s + 1] == b'/' {
                    depth -= 1;
                    s += 2;
                } else {
                    s += 1;
                }
            }
            continue;
        }
        break;
    }
    let trimmed = text[s..end].trim_end();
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
    out.push((s, trimmed, is_named));
}

fn build_line_starts(text: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (i, b) in text.bytes().enumerate() {
        if b == b'\n' {
            starts.push(i + 1);
        }
    }
    starts
}

fn offset_to_line_col_fast(line_starts: &[usize], byte_offset: usize) -> (u32, u32) {
    let line = line_starts
        .partition_point(|&s| s <= byte_offset)
        .saturating_sub(1);
    let col = byte_offset.saturating_sub(line_starts[line]);
    (line as u32, col as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use knav_index::{BuildOptions, WorkspaceIndex};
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

    fn param_labels(hints: &[InlayTypeHint]) -> Vec<String> {
        hints
            .iter()
            .filter(|h| h.is_param_hint)
            .map(|h| h.label.clone())
            .collect()
    }

    fn line_of(src: &str, needle: &str) -> u32 {
        src.lines()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?}")) as u32
    }

    /// #362: `pair(1 < 2, 3 > 4)` is two arguments, not one generic argument list.
    #[test]
    fn comparison_operators_are_not_generic_arguments() {
        let src = r#"package p

fun pair(alpha: Int, beta: Int) {}

fun useAll() {
    pair(1 < 2, 3 > 4)
    val xs = listOf<String>("a")
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Pair.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Pair.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let call_line = line_of(src, "pair(1 < 2");
        let labels: Vec<String> = hints
            .iter()
            .filter(|h| h.is_param_hint && h.line == call_line)
            .map(|h| h.label.clone())
            .collect();
        assert_eq!(
            labels,
            vec!["alpha =", "beta ="],
            "comparison must not merge the two call arguments: {labels:?}"
        );
    }
    /// #365: a range starting on the first argument line still yields every hint inside it.
    #[test]
    fn multi_line_call_hints_survive_a_range_starting_after_the_callee() {
        let src = r#"package p

fun multiLine(first: Int, second: Int, third: Int) {}

fun useAll() {
    multiLine(
        1,
        2,
        3,
    )
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Multi.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Multi.kt"))
            .unwrap();
        let first_arg_line = line_of(src, "        1,");
        let closing_line = line_of(src, "    )");
        let hints = inlay_hints_with_source(&idx, fid, src, first_arg_line, closing_line);
        let labels = param_labels(&hints);
        assert_eq!(
            labels,
            vec!["first =", "second =", "third ="],
            "multi-line call lost its hints when the range starts after the callee: {labels:?}"
        );
    }

    /// #363: a same-arity secondary constructor must win when only it accepts the argument type.
    #[test]
    fn constructor_hints_prefer_the_applicable_secondary_constructor() {
        let src = r#"package p

class Widget(name: String) {
    constructor(count: Int) : this("x")
}

fun make() {
    Widget(42)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/Widget.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/Widget.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let call_line = line_of(src, "Widget(42)");
        let labels: Vec<String> = hints
            .iter()
            .filter(|h| h.is_param_hint && h.line == call_line)
            .map(|h| h.label.clone())
            .collect();
        assert_eq!(
            labels,
            vec!["count ="],
            "Int argument only binds the secondary constructor: {labels:?}"
        );
    }


    /// #400: a Java field is not a Kotlin `field`, a Java method has no `fun`/`: Return`, and
    /// the hover fence must say `java`.
    #[test]
    fn java_declarations_hover_with_java_syntax() {
        let src = "package p;\n\nclass Foo {\n    int count;\n    String getName(int id) { return \"\"; }\n}\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/java/p/Foo.java", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/java/p/Foo.java"))
            .unwrap();

        let field_line = line_of(src, "int count");
        let field_col = src
            .lines()
            .nth(field_line as usize)
            .unwrap()
            .find("count")
            .unwrap() as u32;
        let field = hover_at(&idx, fid, field_line, field_col).unwrap();
        assert!(field.markdown.contains("```java"), "{}", field.markdown);
        assert!(field.markdown.contains("int count"), "{}", field.markdown);
        assert!(
            !field.markdown.contains("field count"),
            "{}",
            field.markdown
        );

        let method_line = line_of(src, "String getName");
        let method_col = src
            .lines()
            .nth(method_line as usize)
            .unwrap()
            .find("getName")
            .unwrap() as u32;
        let method = hover_at(&idx, fid, method_line, method_col).unwrap();
        assert!(method.markdown.contains("```java"), "{}", method.markdown);
        assert!(
            method.markdown.contains("String getName(int id)"),
            "{}",
            method.markdown
        );
        assert!(
            !method.markdown.contains("fun getName"),
            "{}",
            method.markdown
        );
    }

    /// #400: binary classes must hover as Kotlin declarations, not as the Rust `Debug` name of
    /// `BinaryClassKind`; a superclass is a constructor call, interfaces are not.
    #[test]
    fn binary_class_hover_uses_kotlin_keywords() {
        let src = "package p\n\nfun use(w: Widget) {}\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut cls = mk_binary_class("lib.Widget", BinaryClassKind::Class);
        cls.super_fqn = Some("lib.Base".to_string());
        cls.interfaces = vec!["lib.I".to_string()];
        idx.binary.classes.push(cls);
        idx.binary.rebuild_maps();
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let line = line_of(src, "Widget");
        let col = src
            .lines()
            .nth(line as usize)
            .unwrap()
            .find("Widget")
            .unwrap() as u32;
        let hover = hover_at(&idx, fid, line, col).unwrap();
        assert!(
            hover.markdown.contains("class lib.Widget"),
            "{}",
            hover.markdown
        );
        assert!(hover.markdown.contains("lib.Base()"), "{}", hover.markdown);
        assert!(hover.markdown.contains("lib.I"), "{}", hover.markdown);
        assert!(
            !hover.markdown.contains("Class lib.Widget"),
            "{}",
            hover.markdown
        );
    }

    /// #400: a file facade is not a class; it renders as the Kotlin file facade object.
    #[test]
    fn binary_file_facade_hover_is_not_a_class() {
        let cls = mk_binary_class("lib.HelperKt", BinaryClassKind::FileFacade);
        assert_eq!(binary_class_decl(&cls), "object HelperKt");
    }

    /// #400: a named argument fills its parameter slot, so the following positional arguments
    /// bind the next unfilled parameters instead of being shifted right.
    #[test]
    fn named_argument_does_not_shift_positional_hints() {
        let src = r#"package p

fun f(alpha: Int, beta: Int, gamma: Int) {}

fun use() {
    f(gamma = 3, 1, 2)
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/N.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/N.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let call_line = line_of(src, "f(gamma = 3");
        let labels: Vec<String> = hints
            .iter()
            .filter(|h| h.is_param_hint && h.line == call_line)
            .map(|h| h.label.clone())
            .collect();
        assert_eq!(labels, vec!["alpha =", "beta ="], "{labels:?}");
    }

    fn mk_binary_class(fqn: &str, kind: BinaryClassKind) -> knav_binary::BinaryClass {
        let (package, simple) = fqn.rsplit_once('.').unwrap_or(("", fqn));
        knav_binary::BinaryClass {
            fqn: fqn.to_string(),
            simple_name: simple.to_string(),
            package: package.to_string(),
            kind,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            jar_id: knav_binary::BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    /// #364: KDoc bullet lists and Markdown tables keep their line structure.
    #[test]
    fn kdoc_preserves_lists_and_tables() {
        let doc = "Widget helper.\nFeatures:\n- fast\n- small\n\n| a | b |\n| - | - |\n| 1 | 2 |";
        let rendered = format_kdoc_markdown(doc);
        assert!(
            rendered.contains("- fast\n- small"),
            "list collapsed: {rendered:?}"
        );
        assert!(
            rendered.contains("| a | b |\n| - | - |\n| 1 | 2 |"),
            "table collapsed: {rendered:?}"
        );
        assert!(
            rendered.contains("Widget helper.\nFeatures:"),
            "block preamble must keep its line break: {rendered:?}"
        );
    }
    /// #472: `for ((k, v) in ...)` binds destructured components; `for ((k: String, v: Int) in ...)`
    /// is illegal Kotlin, so no type hint may be painted there.
    #[test]
    fn for_loop_destructuring_gets_no_type_hints() {
        let src = r#"package p

fun use(xs: Map<String, Int>) {
    for ((k, v) in xs) {
        println(k)
    }
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/L.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/L.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let loop_line = line_of(src, "for ((k, v)");
        assert!(
            !hints
                .iter()
                .any(|h| !h.is_param_hint && h.line == loop_line),
            "for-loop destructuring must not get type hints: {hints:?}"
        );
    }

    /// #400: destructuring components are locals too, but `val (a: Int, b: String) = ...`
    /// is not legal Kotlin, so no type hint may be painted inside a destructuring pattern.
    #[test]
    fn destructured_bindings_get_no_type_hints() {
        let src = r#"package p

data class Point(val x: Int, val y: String)

fun use() {
    val (a, b) = Point(1, "x")
    val plain = Point(2, "y")
}
"#;
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/D.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/D.kt"))
            .unwrap();
        let hints = inlay_hints_with_source(&idx, fid, src, 0, 20);
        let destructured_line = line_of(src, "val (a, b)");
        assert!(
            !hints
                .iter()
                .any(|h| !h.is_param_hint && h.line == destructured_line),
            "destructured components must not get type hints: {hints:?}"
        );
        assert!(
            hints
                .iter()
                .any(|h| !h.is_param_hint && h.line == line_of(src, "val plain")),
            "ordinary locals must keep their type hint: {hints:?}"
        );
    }

    /// #473: hover must show the overload the resolver picked (`member_index`), not the first
    /// same-named member in declaration order (a member extension before `pick(): Int`).
    #[test]
    fn binary_overload_hover_uses_the_resolved_member_index() {
        let src = "package p\n\nfun use(h: Widget) {\n    h.pick()\n}\n";
        let (tmp, mut idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let mut cls = mk_binary_class("p.Widget", BinaryClassKind::Class);
        cls.members = vec![
            knav_binary::BinaryMember::new(
                "pick",
                true,
                false,
                false,
                false,
                false,
                false,
                Some("p.Widget".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "String",
            ),
            knav_binary::BinaryMember::new(
                "pick",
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
                "Int",
            ),
        ];
        idx.binary.classes.push(cls);
        idx.binary.rebuild_maps();
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        let line = line_of(src, "h.pick()");
        let col = src
            .lines()
            .nth(line as usize)
            .unwrap()
            .find("pick")
            .unwrap() as u32;
        let target = resolve_at(&idx, fid, line, col).unwrap();
        match &target {
            ResolvedTarget::BinarySymbol { member_index, .. } => {
                assert_eq!(*member_index, Some(1), "resolver must pick pick(): Int");
            }
            other => panic!("expected a binary symbol, got {other:?}"),
        }
        let hover = hover_at(&idx, fid, line, col).unwrap();
        assert!(hover.markdown.contains(": Int"), "{}", hover.markdown);
        assert!(
            !hover.markdown.contains(": String"),
            "hover must not re-pick the extension overload: {}",
            hover.markdown
        );
    }

    /// #473: enum and annotation classes have primary constructors too; hover must render them.
    #[test]
    fn enum_and_annotation_primary_constructor_params_hover() {
        let src = "package p\n\nenum class Color(val rgb: Int)\n\nannotation class Tag(val name: String)\n";
        let (tmp, idx) = build_single_file(&[("app/src/main/kotlin/p/A.kt", src)]);
        let fid = idx
            .file_id_for_path(&tmp.path().join("app/src/main/kotlin/p/A.kt"))
            .unwrap();
        for (needle, expected) in [
            ("enum class Color", "enum class Color(rgb: Int)"),
            ("annotation class Tag", "annotation class Tag(name: String)"),
        ] {
            let line = line_of(src, needle);
            let col = src
                .lines()
                .nth(line as usize)
                .unwrap()
                .find(needle.split(' ').last().unwrap())
                .unwrap() as u32;
            let hover = hover_at(&idx, fid, line, col).unwrap_or_else(|| panic!("no hover for {needle}"));
            assert!(hover.markdown.contains(expected), "{}", hover.markdown);
        }
    }


}

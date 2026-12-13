use crate::resolve::{
    ResolveMode, ResolveSessionGuard, active_smart_cast, resolve_occurrence_with_mode, ResolvedTarget,
};
use knav_binary::BinaryClassKind;
use knav_index::{DeclId, FileId, WorkspaceIndex};
use knav_syntax::{DeclKind, OccKind, TextSpan};

pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "namespace",     // 0
    "class",         // 1
    "interface",     // 2
    "enum",          // 3
    "enumMember",    // 4
    "typeParameter", // 5
    "type",          // 6
    "parameter",     // 7
    "variable",      // 8
    "property",      // 9
    "function",      // 10
    "method",        // 11
    "decorator",     // 12
];

pub const SEMANTIC_TOKEN_MODIFIERS: &[&str] = &[
    "declaration",     // bit 0
    "readonly",        // bit 1
    "static",          // bit 2
    "deprecated",      // bit 3
    "async",           // bit 4
    "defaultLibrary",  // bit 5
    "abstract",        // bit 6
    "composable",      // bit 7
    "extension",       // bit 8
    "namedArgument",   // bit 9
    "androidResource", // bit 10
    "mutable",         // bit 11
    "smartCast",       // bit 12
];

pub const TOK_NAMESPACE: u32 = 0;
pub const TOK_CLASS: u32 = 1;
pub const TOK_INTERFACE: u32 = 2;
pub const TOK_ENUM: u32 = 3;
pub const TOK_ENUM_MEMBER: u32 = 4;
pub const TOK_TYPE_PARAM: u32 = 5;
pub const TOK_TYPE: u32 = 6;
pub const TOK_PARAMETER: u32 = 7;
pub const TOK_VARIABLE: u32 = 8;
pub const TOK_PROPERTY: u32 = 9;
pub const TOK_FUNCTION: u32 = 10;
pub const TOK_METHOD: u32 = 11;
pub const TOK_DECORATOR: u32 = 12;

pub const MOD_DECLARATION: u32 = 1 << 0;
pub const MOD_READONLY: u32 = 1 << 1;
pub const MOD_STATIC: u32 = 1 << 2;
pub const MOD_DEPRECATED: u32 = 1 << 3;
pub const MOD_ASYNC: u32 = 1 << 4;
pub const MOD_DEFAULT_LIBRARY: u32 = 1 << 5;
pub const MOD_ABSTRACT: u32 = 1 << 6;
pub const MOD_COMPOSABLE: u32 = 1 << 7;
pub const MOD_EXTENSION: u32 = 1 << 8;
pub const MOD_NAMED_ARG: u32 = 1 << 9;
pub const MOD_ANDROID_RESOURCE: u32 = 1 << 10;
pub const MOD_MUTABLE: u32 = 1 << 11;
pub const MOD_SMART_CAST: u32 = 1 << 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticTokenSpan {
    pub span: TextSpan,
    pub token_type: u32,
    pub modifiers: u32,
}

// Test-only record of the source lines for which semantic-token collection actually
// invoked the resolver. Thread-local so parallel tests never observe each other's counts.
#[cfg(test)]
thread_local! {
    static RESOLVED_LINES: std::cell::RefCell<Vec<u32>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn record_resolved_line(line: u32) {
    RESOLVED_LINES.with(|lines| lines.borrow_mut().push(line));
}

#[cfg(test)]
fn reset_resolved_lines() {
    RESOLVED_LINES.with(|lines| lines.borrow_mut().clear());
}

#[cfg(test)]
fn take_resolved_lines() -> Vec<u32> {
    RESOLVED_LINES.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

/// Collect sorted, strictly non-overlapping semantic tokens for a single workspace file.
/// Designed for Zed's `"semantic_tokens": "combined"` mode (Tree-sitter handles keywords/strings/comments,
/// `knav` overlays Android Studio–grade semantic classification on identifiers, calls, types & resources).
pub fn collect_semantic_tokens(idx: &WorkspaceIndex, file_id: FileId) -> Vec<SemanticTokenSpan> {
    collect_semantic_tokens_impl(idx, file_id, None)
}

/// Range-bounded variant for `textDocument/semanticTokens/range` (#487): occurrences whose
/// raw span lies outside `[start_line, end_line]` are dropped BEFORE any resolution work, so a
/// small visible range never pays for resolving the whole file. `end_line` is inclusive here;
/// the LSP handler still applies its exact half-open column filter to the resulting tokens.
pub fn collect_semantic_tokens_in_range(
    idx: &WorkspaceIndex,
    file_id: FileId,
    start_line: u32,
    end_line: u32,
) -> Vec<SemanticTokenSpan> {
    collect_semantic_tokens_impl(idx, file_id, Some((start_line, end_line)))
}

fn collect_semantic_tokens_impl(
    idx: &WorkspaceIndex,
    file_id: FileId,
    line_range: Option<(u32, u32)>,
) -> Vec<SemanticTokenSpan> {
    let _resolve_session = ResolveSessionGuard::enter();
    let Some(file) = idx.get_file(file_id) else {
        return Vec::new();
    };

    let mut raw: Vec<SemanticTokenSpan> = Vec::with_capacity(file.summary.occurrences.len());

    for occ in &file.summary.occurrences {
        // Range-bounded collection filters on the RAW span before any resolution.
        if let Some((start_line, end_line)) = line_range
            && (occ.span.start_line < start_line || occ.span.start_line > end_line)
        {
            continue;
        }

        // LSP semantic tokens must be single-line and non-empty
        if occ.span.start_line != occ.span.end_line || occ.span.end_col <= occ.span.start_col {
            continue;
        }

        // 1. Annotations (`@Composable`, `@Preview`, `@Inject`, `@HiltViewModel`)
        if occ.kind == OccKind::AnnotationRef {
            raw.push(SemanticTokenSpan {
                span: occ.span,
                token_type: TOK_DECORATOR,
                modifiers: 0,
            });
            continue;
        }

        // 2. Named arguments (`Text(text = ..., modifier = ...)`)
        if occ.kind == OccKind::NamedArg {
            raw.push(SemanticTokenSpan {
                span: occ.span,
                token_type: TOK_PARAMETER,
                modifiers: MOD_NAMED_ARG,
            });
            continue;
        }

        // 3. Unqualified type parameter references (`T`, `R`, `K`, `V` declared on enclosing class/function)
        //    and the type parameter declarations themselves (`<T>`).
        if matches!(occ.kind, OccKind::TypeRef | OccKind::DeclName)
            && occ.qualifier_chain.is_empty()
            && is_enclosing_type_param(&file.summary.decls, occ.enclosing_decl, &occ.name)
            && (occ.kind == OccKind::TypeRef
                || is_type_param_decl_span(&file.summary.decls, occ.enclosing_decl, occ))
        {
            let is_decl = occ.kind == OccKind::DeclName
                && is_type_param_decl_span(&file.summary.decls, occ.enclosing_decl, occ);
            raw.push(SemanticTokenSpan {
                span: occ.span,
                token_type: TOK_TYPE_PARAM,
                modifiers: if is_decl { MOD_DECLARATION } else { 0 },
            });
            continue;
        }

        let is_decl = occ.kind == OccKind::DeclName;

        #[cfg(test)]
        record_resolved_line(occ.span.start_line);
        let Some(target) = resolve_occurrence_with_mode(idx, file_id, occ, ResolveMode::Strict)
        else {
            continue;
        };

        let is_smart_cast = !is_decl && active_smart_cast(idx, file_id, occ, &target).is_some();

        let mut mods = if is_decl { MOD_DECLARATION } else { 0 };
        if is_smart_cast {
            mods |= MOD_SMART_CAST;
        }

        let tok_ty = match target {
            ResolvedTarget::AndroidResource { .. } => {
                mods |= MOD_ANDROID_RESOURCE | MOD_READONLY;
                TOK_PROPERTY
            }
            ResolvedTarget::NamedParam { .. } => {
                mods |= MOD_NAMED_ARG;
                TOK_PARAMETER
            }
            ResolvedTarget::AndroidNamespace { .. } => {
                mods |= MOD_ANDROID_RESOURCE;
                TOK_NAMESPACE
            }
            ResolvedTarget::TypeParam { .. } => TOK_TYPE_PARAM,
            ResolvedTarget::FileFacade { .. } => TOK_CLASS,
            ResolvedTarget::LocalVar {
                file: lf,
                binding_idx,
                ..
            } => {
                let lb = &idx.file(lf).summary.locals[binding_idx];
                if lb.is_mutable {
                    mods |= MOD_MUTABLE;
                } else {
                    mods |= MOD_READONLY;
                }
                if lb.is_param {
                    TOK_PARAMETER
                } else {
                    TOK_VARIABLE
                }
            }
            ResolvedTarget::WorkspaceDecl(did) => {
                let d = idx.decl(did);
                // Synthesized `data class` `.copy(...)` resolves to the class for named-arg unification,
                // but should be highlighted as a method call rather than a class reference!
                if occ.kind == OccKind::MemberCall
                    && occ.name == "copy"
                    && d.modifiers.is_data
                    && d.kind.is_type()
                {
                    TOK_METHOD
                } else {
                    if d.modifiers.is_composable {
                        mods |= MOD_COMPOSABLE;
                    }
                    if d.modifiers.is_suspend {
                        mods |= MOD_ASYNC;
                    }
                    if d.modifiers.is_extension {
                        mods |= MOD_EXTENSION;
                    }
                    if d.modifiers.is_abstract {
                        mods |= MOD_ABSTRACT;
                    }
                    if d.modifiers.is_deprecated {
                        mods |= MOD_DEPRECATED;
                    }
                    if d.modifiers.is_static
                        || matches!(d.kind, DeclKind::Object | DeclKind::CompanionObject)
                    {
                        mods |= MOD_STATIC;
                    }
                    match d.kind {
                        DeclKind::Class | DeclKind::Object | DeclKind::CompanionObject => TOK_CLASS,
                        DeclKind::Interface => TOK_INTERFACE,
                        DeclKind::EnumClass => TOK_ENUM,
                        DeclKind::EnumEntry => {
                            mods |= MOD_READONLY | MOD_STATIC;
                            TOK_ENUM_MEMBER
                        }
                        DeclKind::AnnotationClass => TOK_DECORATOR,
                        DeclKind::TypeAlias => TOK_TYPE,
                        DeclKind::Function | DeclKind::Constructor => {
                            // A local function (in a function/lambda/init body) has a non-type parent:
                            // it is a `function`, not a `method` (#89).
                            let parent_is_type = d.parent_idx.is_some_and(|p| {
                                idx.decl(DeclId {
                                    file: did.file,
                                    idx: p,
                                })
                                .kind
                                .is_type()
                            });
                            if parent_is_type && !d.modifiers.is_extension {
                                TOK_METHOD
                            } else {
                                TOK_FUNCTION
                            }
                        }
                        DeclKind::Property | DeclKind::Field => {
                            if d.modifiers.is_mutable {
                                mods |= MOD_MUTABLE;
                            } else {
                                mods |= MOD_READONLY;
                            }
                            TOK_PROPERTY
                        }
                    }
                }
            }
            ResolvedTarget::BinarySymbol { fqn, member_name, ..} => {
                mods |= MOD_DEFAULT_LIBRARY;
                if let Some(cls) = idx.binary.lookup_fqn(&fqn) {
                    if let Some(ref mname) = member_name {
                        let prefer_prop = !matches!(occ.kind, OccKind::Call | OccKind::MemberCall);
                        let bmem = if prefer_prop {
                            cls.members
                                .iter()
                                .find(|m| &*m.name == mname && !m.is_method())
                                .or_else(|| cls.members.iter().find(|m| &*m.name == mname))
                        } else {
                            cls.members
                                .iter()
                                .find(|m| &*m.name == mname && m.is_method())
                                .or_else(|| cls.members.iter().find(|m| &*m.name == mname))
                        };
                        if let Some(m) = bmem {
                            if m.is_composable() {
                                mods |= MOD_COMPOSABLE;
                            }
                            if m.is_suspend() {
                                mods |= MOD_ASYNC;
                            }
                            if m.receiver_type.is_some() {
                                mods |= MOD_EXTENSION;
                            }
                            if m.is_static() {
                                mods |= MOD_STATIC;
                            }
                            if m.is_deprecated() {
                                mods |= MOD_DEPRECATED;
                            }
                            if !m.is_method() {
                                if m.is_mutable() {
                                    mods |= MOD_MUTABLE;
                                } else {
                                    mods |= MOD_READONLY;
                                }
                                if m.is_enum_entry() {
                                    mods |= MOD_STATIC;
                                    TOK_ENUM_MEMBER
                                } else {
                                    TOK_PROPERTY
                                }
                            } else if cls.kind == BinaryClassKind::FileFacade
                                || m.receiver_type.is_some()
                            {
                                TOK_FUNCTION
                            } else {
                                TOK_METHOD
                            }
                        } else {
                            TOK_FUNCTION
                        }
                    } else {
                        match cls.kind {
                            BinaryClassKind::Interface => TOK_INTERFACE,
                            BinaryClassKind::Enum => TOK_ENUM,
                            BinaryClassKind::Annotation => TOK_DECORATOR,
                            BinaryClassKind::Object => {
                                mods |= MOD_STATIC;
                                TOK_CLASS
                            }
                            BinaryClassKind::Class | BinaryClassKind::FileFacade => TOK_CLASS,
                        }
                    }
                } else {
                    TOK_CLASS
                }
            }
        };

        raw.push(SemanticTokenSpan {
            span: occ.span,
            token_type: tok_ty,
            modifiers: mods,
        });
    }

    // Sort by (start_line, start_col, end_col) and drop overlapping spans (required by LSP 3.17)
    raw.sort_by_key(|t| (t.span.start_line, t.span.start_col, t.span.end_col));
    let mut out: Vec<SemanticTokenSpan> = Vec::with_capacity(raw.len());
    for tok in raw {
        if let Some(prev) = out.last() {
            if prev.span.start_line == tok.span.start_line
                && tok.span.start_col < prev.span.end_col
            {
                continue;
            }
        }
        out.push(tok);
    }
    out
}

/// True when a `DeclName` occurrence is exactly the declaration span of a type parameter
/// (`<T>`), as opposed to a value parameter/property that merely shares the name.
fn is_type_param_decl_span(
    decls: &[knav_syntax::DeclSummary],
    mut enclosing: Option<u32>,
    occ: &knav_syntax::IdentOccurrence,
) -> bool {
    while let Some(idx) = enclosing {
        let Some(d) = decls.get(idx as usize) else {
            break;
        };
        if d.type_param_spans
            .iter()
            .any(|(n, sp)| n == &occ.name && sp.start_byte == occ.span.start_byte && sp.end_byte == occ.span.end_byte)
        {
            return true;
        }
        enclosing = d.parent_idx;
    }
    false
}

fn is_enclosing_type_param(
    decls: &[knav_syntax::DeclSummary],
    mut enclosing: Option<u32>,
    name: &str,
) -> bool {
    while let Some(idx) = enclosing {
        let Some(d) = decls.get(idx as usize) else {
            break;
        };
        if d.type_params.iter().any(|tp| tp == name) {
            return true;
        }
        enclosing = d.parent_idx;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use knav_index::BuildOptions;
    use tempfile::tempdir;

    fn build_single_file(rel: &str, src: &str) -> (tempfile::TempDir, WorkspaceIndex, FileId) {
        let tmp = tempdir().unwrap();
        let root = tmp.path();
        std::fs::write(root.join("settings.gradle.kts"), r#"include(":app")"#).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        std::fs::write(root.join("app/build.gradle.kts"), "").unwrap();
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, src).unwrap();
        let idx = WorkspaceIndex::build(
            root,
            BuildOptions {
                use_disk_cache: false,
                index_binaries: false,
                static_project_only: true,
            },
        )
        .unwrap();
        let fid = idx.file_id_for_path(&path).unwrap();
        (tmp, idx, fid)
    }

    /// #487: range collection must equal filtering the full stream by the same line range,
    /// and must never invoke the resolver for an occurrence outside that range.
    #[test]
    fn range_collection_matches_full_filter_and_never_resolves_out_of_range() {
        let src = r#"package p
class Alpha { fun first() {} }
class Beta { fun second() {} }
fun demo(a: Alpha, b: Beta) {
    a.first()
    b.second()
}
"#;
        let (_tmp, idx, fid) = build_single_file("app/src/main/kotlin/p/A.kt", src);
        let full = collect_semantic_tokens(&idx, fid);
        let (start_line, end_line) = (4, 4);
        let expected: Vec<SemanticTokenSpan> = full
            .iter()
            .copied()
            .filter(|t| (start_line..=end_line).contains(&t.span.start_line))
            .collect();
        // Guard against a vacuous test: the file must have tokens outside the range.
        assert!(
            full.iter()
                .any(|t| !(start_line..=end_line).contains(&t.span.start_line)),
            "fixture has no out-of-range tokens: {full:?}"
        );

        reset_resolved_lines();
        let ranged = collect_semantic_tokens_in_range(&idx, fid, start_line, end_line);
        let resolved_lines = take_resolved_lines();

        assert_eq!(ranged, expected);
        assert!(
            !resolved_lines.is_empty(),
            "in-range occurrences must still be resolved"
        );
        assert!(
            resolved_lines
                .iter()
                .all(|l| (start_line..=end_line).contains(l)),
            "resolver ran for out-of-range lines: {resolved_lines:?}"
        );
    }
}

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SourceLanguage {
    Kotlin,
    Java,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct TextSpan {
    pub start_byte: u32,
    pub end_byte: u32,
    /// 0-based line & UTF-8 byte/char column (ASCII fast path; UTF-16 adjusted at LSP layer)
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

impl TextSpan {
    pub fn contains_pos(&self, line: u32, col: u32) -> bool {
        if line < self.start_line || line > self.end_line {
            return false;
        }
        if line == self.start_line && col < self.start_col {
            return false;
        }
        if line == self.end_line && col > self.end_col {
            return false;
        }
        true
    }

    pub fn contains_byte(&self, byte: u32) -> bool {
        byte >= self.start_byte && byte <= self.end_byte
    }

    pub fn len(&self) -> u32 {
        self.end_byte.saturating_sub(self.start_byte)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportDecl {
    /// Full imported path without trailing `.*` (e.g. `com.example.Foo` or `com.example`)
    pub path: String,
    pub alias: Option<String>,
    pub is_wildcard: bool,
    pub is_static: bool,
    pub span: TextSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeclKind {
    Class,
    Interface,
    Object,
    CompanionObject,
    EnumClass,
    EnumEntry,
    AnnotationClass,
    TypeAlias,
    Function,
    Property,
    Field,
    Constructor,
}

impl DeclKind {
    pub fn is_type(self) -> bool {
        matches!(
            self,
            Self::Class
                | Self::Interface
                | Self::Object
                | Self::CompanionObject
                | Self::EnumClass
                | Self::AnnotationClass
                | Self::TypeAlias
        )
    }

    pub fn is_callable(self) -> bool {
        matches!(self, Self::Function | Self::Constructor)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum Visibility {
    #[default]
    Public,
    Internal,
    Protected,
    Private,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamSummary {
    pub name: String,
    pub type_ref: Option<String>,
    pub has_default: bool,
    pub is_vararg: bool,
    pub span: TextSpan,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeclModifiers {
    pub is_sealed: bool,
    pub is_data: bool,
    pub is_abstract: bool,
    pub is_override: bool,
    pub is_suspend: bool,
    pub is_composable: bool,
    pub is_static: bool,
    pub is_extension: bool,
    pub is_mutable: bool,
    pub is_inner: bool,
    pub is_deprecated: bool,
    #[serde(default)]
    pub is_expect: bool,
    #[serde(default)]
    pub is_actual: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeclSummary {
    pub name: String,
    pub fqn: String,
    pub kind: DeclKind,
    pub visibility: Visibility,
    pub modifiers: DeclModifiers,
    pub parent_idx: Option<u32>,
    pub receiver_type: Option<String>,
    pub type_params: Vec<String>,
    #[serde(default)]
    pub type_param_spans: Vec<(String, TextSpan)>,
    pub params: Vec<ParamSummary>,
    pub return_type: Option<String>,
    /// Initializer expression hint for unannotated top-level/member properties (e.g. `val x = repo.flow.stateIn(...)`)
    pub init_hint: Option<InitExprHint>,
    pub supertypes: Vec<String>,
    pub doc: Option<String>,
    pub name_span: TextSpan,
    pub full_span: TextSpan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OccKind {
    DeclName,
    TypeRef,
    SupertypeRef,
    AnnotationRef,
    ImportRef,
    Call,
    MemberCall,
    MemberAccess,
    CallableRef,
    SimpleRef,
    NamedArg,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdentOccurrence {
    pub name: String,
    pub span: TextSpan,
    pub kind: OccKind,
    /// For `a.b.c`, the occurrence at `c` has qualifier_chain = `["a", "b"]`.
    pub qualifier_chain: Vec<String>,
    /// Index into `ParsedFileSummary.decls` for the innermost enclosing declaration.
    pub enclosing_decl: Option<u32>,
    /// For calls: argument count (for overload disambiguation).
    pub arg_count: Option<u16>,
    /// For `NamedArg` (e.g. `Foo(title = "x")`): callee name if statically visible.
    pub callee_hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InitExprHint {
    /// Direct type annotation or literal type
    KnownType(String),
    /// Chain of identifiers/calls: e.g. `["repo", "getUser"]` or `["User"]`
    Chain {
        segments: Vec<String>,
        last_is_call: bool,
    },
    /// Receiver of a lambda passed to a call, e.g. `items.map { it -> ... }`
    LambdaParam {
        callee_chain: Vec<String>,
        param_index: usize,
    },
    /// Delegated property `val x by expr` (unwraps State/Lazy/ReadOnlyProperty value type)
    Delegated {
        inner: Box<InitExprHint>,
    },
    /// For-loop element over an iterable expression chain
    ForLoopElement {
        iterable_chain: Vec<String>,
        destructured_index: Option<usize>,
    },
    /// Destructured component `val (a, b) = expr` (0-based component index)
    DestructuredComponent {
        inner: Box<InitExprHint>,
        index: usize,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalBinding {
    pub name: String,
    pub decl_span: TextSpan,
    pub scope_span: TextSpan,
    /// Byte offset after which this binding is visible (prevents `val x = x + 1` self-shadowing)
    pub visible_from_byte: u32,
    pub declared_type: Option<String>,
    pub init_hint: Option<InitExprHint>,
    pub is_param: bool,
    /// True for compiler-synthesized implicit bindings like lambda `it` (cannot be renamed).
    pub is_implicit: bool,
    /// True for mutable `var` bindings (used for Kotlin/IntelliJ-style semantic underline).
    pub is_mutable: bool,
    /// Optional whitelist of sub-spans inside `scope_span` where this binding is visible
    /// (used for Kotlin primary-constructor non-`val`/`var` params: only delegation specifiers,
    /// `init` blocks, property initializers/delegates, and the primary constructor itself).
    #[serde(default)]
    pub allowed_spans: Vec<TextSpan>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmartCast {
    pub var_name: String,
    pub cast_type: String,
    pub scope_span: TextSpan,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFileSummary {
    pub language: SourceLanguage,
    pub package: String,
    pub imports: Vec<ImportDecl>,
    pub decls: Vec<DeclSummary>,
    pub occurrences: Vec<IdentOccurrence>,
    pub locals: Vec<LocalBinding>,
    pub smart_casts: Vec<SmartCast>,
    /// False for pure-ASCII files, enabling O(1) zero-disk-read LSP UTF-16 <-> UTF-8 mapping.
    pub has_non_ascii: bool,
}

impl ParsedFileSummary {
    /// Find the innermost occurrence covering `(line, col)` (0-based).
    pub fn occurrence_at(&self, line: u32, col: u32) -> Option<(usize, &IdentOccurrence)> {
        let mut best: Option<(usize, &IdentOccurrence)> = None;
        for (i, occ) in self.occurrences.iter().enumerate() {
            if occ.span.contains_pos(line, col) {
                if best.map_or(true, |(_, b)| occ.span.len() < b.span.len()) {
                    best = Some((i, occ));
                }
            }
        }
        best
    }

    pub fn decl_at_name(&self, line: u32, col: u32) -> Option<(u32, &DeclSummary)> {
        for (i, d) in self.decls.iter().enumerate() {
            if d.name_span.contains_pos(line, col) {
                return Some((i as u32, d));
            }
        }
        None
    }
}

use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::HashMap;
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Deref;
use std::sync::{OnceLock, RwLock};

// ---------------------------------------------------------------------------
// Interned identifier names
// ---------------------------------------------------------------------------

/// An interned identifier string (4-byte id).
///
/// Occurrence-heavy summaries store a 4-byte id instead of an owned `String`, so a name that
/// appears thousands of times has exactly one heap allocation for the whole process. Reads are
/// lock-free: strings live in append-only chunks published through `OnceLock`, so `as_str` (and
/// therefore hashing, comparison and formatting) never takes a global lock. An earlier design
/// used a single `RwLock<Vec<_>>`, which showed up as a 10x references p95 regression under the
/// parallel resolver.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Symbol(NonZeroU32);

const SYMBOL_CHUNK_BITS: usize = 12;
const SYMBOL_CHUNK_SIZE: usize = 1 << SYMBOL_CHUNK_BITS;
const SYMBOL_MAX_CHUNKS: usize = 256;

/// `chunk[id >> BITS][id & (SIZE - 1)]` is the interned string for `id`. Chunks are allocated
/// lazily and entries are written once before the id escapes the interner.
static SYMBOL_CHUNKS: [OnceLock<Box<[OnceLock<&'static str>]>>; SYMBOL_MAX_CHUNKS] =
    [const { OnceLock::new() }; SYMBOL_MAX_CHUNKS];

struct StringInterner {
    map: HashMap<&'static str, Symbol>,
}

static STRING_INTERNER: OnceLock<RwLock<StringInterner>> = OnceLock::new();

fn string_interner() -> &'static RwLock<StringInterner> {
    STRING_INTERNER.get_or_init(|| {
        RwLock::new(StringInterner {
            map: HashMap::new(),
        })
    })
}

impl Symbol {
    pub fn intern(s: &str) -> Self {
        {
            let guard = string_interner().read().unwrap_or_else(|e| e.into_inner());
            if let Some(&sym) = guard.map.get(s) {
                return sym;
            }
        }
        let mut guard = string_interner().write().unwrap_or_else(|e| e.into_inner());
        if let Some(&sym) = guard.map.get(s) {
            return sym;
        }
        let leaked: &'static str = Box::leak(s.to_owned().into_boxed_str());
        let id = guard.map.len();
        let chunk = SYMBOL_CHUNKS[id >> SYMBOL_CHUNK_BITS].get_or_init(|| {
            (0..SYMBOL_CHUNK_SIZE)
                .map(|_| OnceLock::new())
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        let _ = chunk[id & (SYMBOL_CHUNK_SIZE - 1)].set(leaked);
        let sym = Symbol(NonZeroU32::new(id as u32 + 1).unwrap());
        guard.map.insert(leaked, sym);
        sym
    }

    pub fn as_str(self) -> &'static str {
        let id = (self.0.get() - 1) as usize;
        SYMBOL_CHUNKS[id >> SYMBOL_CHUNK_BITS]
            .get()
            .and_then(|chunk| chunk[id & (SYMBOL_CHUNK_SIZE - 1)].get())
            .copied()
            .unwrap_or("")
    }
}

impl Default for Symbol {
    fn default() -> Self {
        Self::intern("")
    }
}

impl Deref for Symbol {
    type Target = str;
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl std::hash::Hash for Symbol {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        // Must agree with `str`'s hash so `HashMap<Symbol, _>::get(&str)` works.
        self.as_str().hash(state);
    }
}

impl Borrow<str> for Symbol {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Symbol {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for Symbol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl PartialEq<str> for Symbol {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Symbol {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Symbol {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialEq<Symbol> for str {
    fn eq(&self, other: &Symbol) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<Symbol> for &str {
    fn eq(&self, other: &Symbol) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<Symbol> for String {
    fn eq(&self, other: &Symbol) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for Symbol {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Symbol {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl From<&str> for Symbol {
    fn from(s: &str) -> Self {
        Self::intern(s)
    }
}

impl From<String> for Symbol {
    fn from(s: String) -> Self {
        Self::intern(&s)
    }
}

impl Serialize for Symbol {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Ok(Symbol::intern(&s))
    }
}

// ---------------------------------------------------------------------------
// Interned qualifier chains
// ---------------------------------------------------------------------------

/// Interned qualifier chain for an occurrence (`["a", "b"]` for `c` in `a.b.c`).
/// Most chains are empty, so the empty value costs 4 bytes and non-empty chains share
/// one allocation per distinct chain.
#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct QualifierChain(Option<NonZeroU32>);

struct ChainInterner {
    map: HashMap<&'static [String], u32>,
    chains: Vec<&'static [String]>,
}

static CHAIN_INTERNER: OnceLock<RwLock<ChainInterner>> = OnceLock::new();

fn chain_interner() -> &'static RwLock<ChainInterner> {
    CHAIN_INTERNER.get_or_init(|| {
        RwLock::new(ChainInterner {
            map: HashMap::new(),
            chains: Vec::new(),
        })
    })
}

fn intern_chain(chain: Vec<String>) -> QualifierChain {
    if chain.is_empty() {
        return QualifierChain(None);
    }
    {
        let guard = chain_interner().read().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = guard.map.get(chain.as_slice()) {
            return QualifierChain(NonZeroU32::new(id));
        }
    }
    let mut guard = chain_interner().write().unwrap_or_else(|e| e.into_inner());
    if let Some(&id) = guard.map.get(chain.as_slice()) {
        return QualifierChain(NonZeroU32::new(id));
    }
    let leaked: &'static [String] = Box::leak(chain.into_boxed_slice());
    let id = guard.chains.len() as u32 + 1;
    guard.chains.push(leaked);
    guard.map.insert(leaked, id);
    QualifierChain(NonZeroU32::new(id))
}

impl QualifierChain {
    pub fn as_slice(&self) -> &'static [String] {
        match self.0 {
            None => &[],
            Some(id) => {
                let guard = chain_interner().read().unwrap_or_else(|e| e.into_inner());
                guard.chains[(id.get() - 1) as usize]
            }
        }
    }

    /// Append a segment, re-interning the resulting chain (used by inference helpers).
    pub fn push(&mut self, name: Symbol) {
        let mut v = self.as_slice().to_vec();
        v.push(name.to_string());
        *self = v.into();
    }
}

impl Deref for QualifierChain {
    type Target = [String];
    fn deref(&self) -> &[String] {
        self.as_slice()
    }
}

impl From<Vec<String>> for QualifierChain {
    fn from(v: Vec<String>) -> Self {
        intern_chain(v)
    }
}

impl From<&[String]> for QualifierChain {
    fn from(v: &[String]) -> Self {
        intern_chain(v.to_vec())
    }
}

impl fmt::Debug for QualifierChain {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_slice(), f)
    }
}

impl PartialEq<Vec<&str>> for QualifierChain {
    fn eq(&self, other: &Vec<&str>) -> bool {
        self.len() == other.len() && self.iter().zip(other).all(|(a, b)| a == b)
    }
}

impl PartialEq<Vec<String>> for QualifierChain {
    fn eq(&self, other: &Vec<String>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Serialize for QualifierChain {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for QualifierChain {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let v = Vec::<String>::deserialize(deserializer)?;
        Ok(v.into())
    }
}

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
    /// `operator fun plus(...)`: convention call sites (`a + b`) are not tracked by rename.
    #[serde(default)]
    pub is_operator: bool,
    /// `const val`: a public static JVM field, so Java sees the field name, not an accessor.
    #[serde(default)]
    pub is_const: bool,
    /// `@JvmField`: exposes the backing field to Java under the property name.
    #[serde(default)]
    pub is_jvm_field: bool,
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
    pub name: Symbol,
    pub span: TextSpan,
    pub kind: OccKind,
    /// For `a.b.c`, the occurrence at `c` has qualifier_chain = `["a", "b"]`.
    pub qualifier_chain: QualifierChain,
    /// Index into `ParsedFileSummary.decls` for the innermost enclosing declaration.
    pub enclosing_decl: Option<u32>,
    /// For calls: argument count (for overload disambiguation).
    pub arg_count: Option<u16>,
    /// For `NamedArg` (e.g. `Foo(title = "x")`): callee name if statically visible.
    pub callee_hint: Option<Symbol>,
}

/// Lightweight static type of a call argument expression, used only to rank same-arity
/// overloads. `Unknown` never affects ordering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArgTypeHint {
    /// Simple type name (`Int`, `Long`, `String`, `Foo`), possibly fully qualified.
    Type(String),
    /// The `null` literal: only compatible with nullable parameters.
    Null,
    /// Unrecognized expression (lambda, arbitrary call, receiver chain, ...).
    Unknown,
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
        /// Index of the lambda's own parameter (`{ x, y -> }`), used to pick the function type's
        /// parameter at the same position.
        param_index: usize,
        /// Positional index of the lambda among the call's parenthesized arguments.
        #[serde(default)]
        arg_index: Option<usize>,
        /// Named-argument label the lambda is bound to (`first = { ... }`).
        #[serde(default)]
        arg_name: Option<Symbol>,
    },
    /// A lambda literal whose receiver comes from the declared function type of the property
    /// or parameter it initializes (`val content: Scope.() -> Unit = { ... }`). Registered as a
    /// non-referenceable implicit binding so `enclosing_implicit_receiver_types` can find the
    /// lambda scope without inventing an `it` parameter.
    LambdaReceiver { type_text: String },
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
    /// `@JvmName(...)` annotations with their span, pinned JVM name and owning declaration,
    /// recorded while parsing so rename safety never has to rescan the file (or read stale
    /// disk text).
    #[serde(default)]
    pub jvm_name_annotations: Vec<(TextSpan, String, Option<u32>)>,
    /// Lambda / loop / `return@` labels (`foo@`) with their name and span, recorded while
    /// parsing so rename safety can detect a label that would be captured or retargeted.
    #[serde(default)]
    pub labels: Vec<(String, TextSpan)>,
    /// Argument-expression type hints for calls, keyed by the callee occurrence span and
    /// sorted by `(start_byte, end_byte)` for O(log n) lookup during overload selection.
    #[serde(default)]
    pub call_arg_type_hints: Vec<(TextSpan, Vec<ArgTypeHint>)>,
}

impl ParsedFileSummary {
    /// Argument type hints recorded for a call occurrence (empty when none were inferred).
    pub fn call_arg_hints(&self, span: TextSpan) -> &[ArgTypeHint] {
        let key = (span.start_byte, span.end_byte);
        self.call_arg_type_hints
            .binary_search_by_key(&key, |(s, _)| (s.start_byte, s.end_byte))
            .ok()
            .map(|i| self.call_arg_type_hints[i].1.as_slice())
            .unwrap_or(&[])
    }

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

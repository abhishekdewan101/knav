pub mod classfile;
pub mod kotlin_meta;

use classfile::{
    ACC_ANNOTATION, ACC_ENUM, ACC_FINAL, ACC_INTERFACE, ACC_PROTECTED, ACC_PUBLIC, ACC_STATIC,
    ACC_SYNTHETIC, ACC_VARARGS,
    jvm_descriptor_to_kotlin, map_jvm_internal_to_binary_fqn, map_jvm_internal_to_kotlin,
    parse_class_file, parse_method_descriptor, ParsedClassFile,
};
use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::{Cell, RefCell};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use zip::ZipArchive;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryClassKind {
    Class,
    Interface,
    Enum,
    Annotation,
    Object,
    FileFacade,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryParam {
    pub name: String,
    pub ty: String,
    #[serde(default)]
    pub has_default: bool,
    #[serde(default)]
    pub is_vararg: bool,
}

pub const MEMBER_IS_METHOD: u8 = 1 << 0;
pub const MEMBER_IS_STATIC: u8 = 1 << 1;
pub const MEMBER_IS_SUSPEND: u8 = 1 << 2;
pub const MEMBER_IS_COMPOSABLE: u8 = 1 << 3;
pub const MEMBER_IS_MUTABLE: u8 = 1 << 4;
pub const MEMBER_IS_ENUM_ENTRY: u8 = 1 << 5;
/// The member has a concrete implementation (Java 8+ interface `default` method, or a
/// non-abstract method/field on a class). Used by `Implement missing members` to avoid
/// offering stubs for already-implemented binary members (#80).
pub const MEMBER_IS_DEFAULT: u8 = 1 << 6;
/// The member carries `@Deprecated` (Kotlin `@Metadata` annotation, or a JVM deprecation
/// marker). Consumers use it for the `deprecated` semantic-token modifier and the LSP
/// `DEPRECATED` completion tag (#296).
pub const MEMBER_IS_DEPRECATED: u8 = 1 << 7;

pub const BUILTIN_JAR_ID: u32 = u32::MAX;

/// Separates bare type-parameter names from their source-like declarations inside
/// [`BinaryMember::type_params`]. Never a valid Kotlin identifier.
const TYPE_PARAM_DECL_SEPARATOR: &str = "\u{0}knav-type-param-decls";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryMemberParams {
    pub types: Box<[Arc<str>]>,
    pub names: Box<[Arc<str>]>,
    /// Bit `i` is set when parameter `i` has a Kotlin default value.
    #[serde(default)]
    pub param_defaults_mask: u64,
    /// Bit `i` is set when parameter `i` is a Kotlin `vararg` (accepts `0..N` arguments).
    #[serde(default)]
    pub vararg_mask: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryMember {
    pub name: Arc<str>,
    pub return_type: Arc<str>,
    pub receiver_type: Option<Arc<str>>,
    /// Parameter types/names plus the default/vararg masks. The masks live here so this
    /// struct stays within its 96-byte budget while gaining `context_receiver_types`.
    pub params: Option<Box<BinaryMemberParams>>,
    /// Type parameters declared by this member's Kotlin `@Metadata` (`fun <Elem> ...`).
    /// Needed because the rendered signature alone cannot distinguish a type variable from a
    /// real class name (`Elem`, `Key`, `Value` are not `T`/`T1`). Boxed slice keeps
    /// `BinaryMember` within its 96-byte budget.
    #[serde(default)]
    pub type_params: Option<Box<[Arc<str>]>>,
    /// Context receiver/parameter types required by this member (`context(Logger) fun log()`),
    /// from `@Metadata` `Function.context_receiver_type` (fields 10/11) or
    /// `Function.context_parameter` (field 13). Kept separate from `receiver_type`: a context
    /// parameter is an implicit JVM parameter, not an extension receiver.
    #[serde(default)]
    pub context_receiver_types: Box<[Arc<str>]>,
    pub flags: u8,
    /// The member is JVM `protected` (or Kotlin `protected` in `@Metadata`). Consumers must
    /// only expose it from a subclass, matching the workspace-declaration rules (#447).
    #[serde(default)]
    pub is_protected: bool,
}

impl std::ops::Deref for BinaryMember {
    type Target = BinaryMemberParams;

    /// Keeps the historical `member.param_defaults_mask` / `member.vararg_mask` field reads
    /// working now that the masks are stored alongside the parameters.
    fn deref(&self) -> &Self::Target {
        self.params
            .as_deref()
            .unwrap_or(&EMPTY_MEMBER_PARAMS)
    }
}

impl std::ops::DerefMut for BinaryMember {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.masks_mut()
    }
}

static EMPTY_MEMBER_PARAMS: std::sync::LazyLock<BinaryMemberParams> =
    std::sync::LazyLock::new(|| BinaryMemberParams {
        types: Box::new([]),
        names: Box::new([]),
        param_defaults_mask: 0,
        vararg_mask: 0,
    });

impl BinaryMember {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: impl Into<Arc<str>>,
        is_method: bool,
        is_static: bool,
        is_suspend: bool,
        is_composable: bool,
        is_mutable: bool,
        is_enum_entry: bool,
        receiver_type: Option<String>,
        param_types: Vec<String>,
        param_names: Vec<String>,
        param_defaults: &[bool],
        return_type: impl Into<Arc<str>>,
    ) -> Self {
        let mut flags = 0u8;
        if is_method {
            flags |= MEMBER_IS_METHOD;
        }
        if is_static {
            flags |= MEMBER_IS_STATIC;
        }
        if is_suspend {
            flags |= MEMBER_IS_SUSPEND;
        }
        if is_composable {
            flags |= MEMBER_IS_COMPOSABLE;
        }
        if is_mutable {
            flags |= MEMBER_IS_MUTABLE;
        }
        if is_enum_entry {
            flags |= MEMBER_IS_ENUM_ENTRY;
        }
        let mut mask = 0u64;
        for (i, &d) in param_defaults.iter().enumerate() {
            if d && i < 64 {
                mask |= 1u64 << i;
            }
        }
        let params = if param_types.is_empty() && param_names.is_empty() && mask == 0 {
            None
        } else {
            Some(Box::new(BinaryMemberParams {
                types: param_types
                    .into_iter()
                    .map(Arc::<str>::from)
                    .collect(),
                names: param_names
                    .into_iter()
                    .map(Arc::<str>::from)
                    .collect(),
                param_defaults_mask: mask,
                vararg_mask: 0,
            }))
        };
        Self {
            name: name.into(),
            return_type: return_type.into(),
            receiver_type: receiver_type.map(Arc::<str>::from),
            params,
            type_params: None,
            context_receiver_types: Box::new([]),
            flags,
            is_protected: false,
        }
    }

    /// Mutable parameter masks, materializing the parameter box when a mask is set on a
    /// zero-parameter member (keeps `params: None` meaning "no masks either").
    fn masks_mut(&mut self) -> &mut BinaryMemberParams {
        self.params.get_or_insert_with(|| {
            Box::new(BinaryMemberParams {
                types: Box::new([]),
                names: Box::new([]),
                param_defaults_mask: 0,
                vararg_mask: 0,
            })
        })
    }

    /// Mark this member `protected` so completion/resolution can gate it on a subclass
    /// relationship instead of dropping it at index time (#447).
    pub fn with_protected(mut self, is_protected: bool) -> Self {
        self.is_protected = is_protected;
        self
    }

    /// True when this member is `protected` in the JVM or Kotlin metadata.
    #[inline]
    pub fn is_protected(&self) -> bool {
        self.is_protected
    }

    /// Attach the context receiver/parameter types required by this member.
    pub fn with_context_receiver_types(mut self, types: &[String]) -> Self {
        self.context_receiver_types = types
            .iter()
            .map(|t| Arc::<str>::from(t.as_str()))
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self
    }

    /// Context receiver/parameter types required by this member, in declaration order.
    #[inline]
    pub fn context_receiver_types(&self) -> &[Arc<str>] {
        &self.context_receiver_types
    }

    /// Record which parameters are Kotlin `vararg` parameters.
    pub fn with_vararg_mask(mut self, vararg_mask: u64) -> Self {
        self.masks_mut().vararg_mask = vararg_mask;
        self
    }

    /// Mark this member `@Deprecated` (semantic tokens / completion demotion).
    pub fn with_deprecated(mut self, deprecated: bool) -> Self {
        if deprecated {
            self.flags |= MEMBER_IS_DEPRECATED;
        }
        self
    }

    /// Attach the type-parameter names declared by the Kotlin `@Metadata` of this member.
    pub fn with_type_params(mut self, type_params: &[String]) -> Self {
        self.type_params = if type_params.is_empty() {
            None
        } else {
            Some(
                type_params
                    .iter()
                    .map(|t| Arc::<str>::from(t.as_str()))
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            )
        };
        self
    }

    /// Type parameters declared by this member's Kotlin `@Metadata`, in declaration order.
    ///
    /// Source-like declarations are stored after an internal separator in the same boxed
    /// slice (keeping `BinaryMember` within its 96-byte budget); only the bare names are
    /// returned here so generic substitution keeps working unchanged.
    #[inline]
    pub fn type_params(&self) -> &[Arc<str>] {
        let all = self.type_params.as_deref().unwrap_or(&[]);
        match all.iter().position(|t| &**t == TYPE_PARAM_DECL_SEPARATOR) {
            Some(i) => &all[..i],
            None => all,
        }
    }

    /// Attach source-like type-parameter declarations (variance/reified/upper bounds).
    pub fn with_type_param_decls(mut self, decls: &[String]) -> Self {
        let mut all: Vec<Arc<str>> = self
            .type_params
            .take()
            .map(|b| b.into_vec())
            .unwrap_or_default();
        if let Some(i) = all.iter().position(|t| &**t == TYPE_PARAM_DECL_SEPARATOR) {
            all.truncate(i);
        }
        if !decls.is_empty() {
            all.push(Arc::<str>::from(TYPE_PARAM_DECL_SEPARATOR));
            all.extend(decls.iter().map(|t| Arc::<str>::from(t.as_str())));
        }
        self.type_params = if all.is_empty() {
            None
        } else {
            Some(all.into_boxed_slice())
        };
        self
    }

    /// Source-like type-parameter declarations, empty when metadata had no modifiers.
    #[inline]
    pub fn type_param_decls(&self) -> &[Arc<str>] {
        let all = self.type_params.as_deref().unwrap_or(&[]);
        match all.iter().position(|t| &**t == TYPE_PARAM_DECL_SEPARATOR) {
            Some(i) => &all[i + 1..],
            None => &[],
        }
    }

    #[inline]
    pub fn is_method(&self) -> bool {
        (self.flags & MEMBER_IS_METHOD) != 0
    }

    #[inline]
    pub fn is_static(&self) -> bool {
        (self.flags & MEMBER_IS_STATIC) != 0
    }

    #[inline]
    pub fn is_suspend(&self) -> bool {
        (self.flags & MEMBER_IS_SUSPEND) != 0
    }

    #[inline]
    pub fn is_composable(&self) -> bool {
        (self.flags & MEMBER_IS_COMPOSABLE) != 0
    }

    #[inline]
    pub fn is_mutable(&self) -> bool {
        (self.flags & MEMBER_IS_MUTABLE) != 0
    }

    #[inline]
    pub fn is_enum_entry(&self) -> bool {
        (self.flags & MEMBER_IS_ENUM_ENTRY) != 0
    }

    /// True when this binary member already has a concrete implementation (default interface
    /// method or concrete class member), so an `override` stub must not be offered for it.
    #[inline]
    pub fn has_default_impl(&self) -> bool {
        (self.flags & MEMBER_IS_DEFAULT) != 0
    }

    /// True when this binary member is annotated `@Deprecated`.
    #[inline]
    pub fn is_deprecated(&self) -> bool {
        (self.flags & MEMBER_IS_DEPRECATED) != 0
    }

    #[inline]
    pub fn param_types(&self) -> &[Arc<str>] {
        self.params.as_deref().map_or(&[], |p| &p.types)
    }

    #[inline]
    pub fn param_names(&self) -> &[Arc<str>] {
        self.params.as_deref().map_or(&[], |p| &p.names)
    }

    #[inline]
    pub fn param_has_default(&self, i: usize) -> bool {
        i < 64 && (self.param_defaults_mask & (1u64 << i)) != 0
    }

    #[inline]
    pub fn default_param_count(&self) -> usize {
        let n = self.param_types().len().min(64);
        let valid_mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        (self.param_defaults_mask & valid_mask).count_ones() as usize
    }

    #[inline]
    pub fn has_any_default(&self) -> bool {
        self.param_defaults_mask != 0
    }

    #[inline]
    pub fn param_is_vararg(&self, i: usize) -> bool {
        i < 64 && (self.vararg_mask & (1u64 << i)) != 0
    }

    /// Index of the Kotlin `vararg` parameter, if any.
    #[inline]
    pub fn vararg_index(&self) -> Option<usize> {
        let n = self.param_types().len().min(64);
        (0..n).find(|&i| self.param_is_vararg(i))
    }

    /// Whether this member can be called with `arg_count` positional arguments
    /// (a `vararg` parameter accepts `0..N`, everything else needs an exact slot or default).
    #[inline]
    pub fn accepts_arg_count(&self, arg_count: usize) -> bool {
        let total = self.param_types().len();
        let defaults = self.default_param_count();
        let vararg = self
            .vararg_index()
            .map(|i| usize::from(!self.param_has_default(i)))
            .unwrap_or(0);
        let min = total.saturating_sub(defaults).saturating_sub(vararg);
        arg_count >= min && (arg_count <= total || vararg == 1)
    }

    /// Format method parameters for hover, completion detail, and signature help:
    /// uses decoded Kotlin `@Metadata` parameter names, short type names, and `= ...` default markers
    /// when available, falling back to erased JVM parameter types.
    pub fn format_params(&self) -> String {
        let pnames = self.param_names();
        self.param_types()
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                let short_ty = format_binary_type_display(ty);
                let def = if self.param_has_default(i) {
                    " = ..."
                } else {
                    ""
                };
                match pnames.get(i).filter(|n| !n.is_empty()) {
                    Some(name) => {
                        let va = if self.param_is_vararg(i) { "vararg " } else { "" };
                        format!("{va}{name}: {short_ty}{def}")
                    }
                    None => {
                        let va = if self.param_is_vararg(i) { "vararg " } else { "" };
                        format!("{va}{short_ty}{def}")
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Format a single parameter at index `i` (used by signature help & named-arg details).
    pub fn format_param(&self, i: usize) -> Option<String> {
        let ty = self.param_types().get(i)?;
        let short_ty = format_binary_type_display(ty);
        let def = if self.param_has_default(i) {
            " = ..."
        } else {
            ""
        };
        Some(match self.param_names().get(i).filter(|n| !n.is_empty()) {
            Some(name) => {
                let va = if self.param_is_vararg(i) { "vararg " } else { "" };
                format!("{va}{name}: {short_ty}{def}")
            }
            None => {
                let va = if self.param_is_vararg(i) { "vararg " } else { "" };
                format!("{va}{short_ty}{def}")
            }
        })
    }
}

/// Format a binary FQN/generic/FunctionN/extension-lambda type cleanly for UI display.
pub fn format_binary_type_display(ty: &str) -> String {
    let trimmed = ty.trim();
    // Handle nullable parenthesized function types like `(RowScope.() -> Unit)?`
    if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(")?")) {
        if find_top_level_arrow(inner).is_some() {
            return format!("({})?", format_binary_type_display(inner));
        }
    }
    // Handle already-formatted function/extension-lambda types (`[suspend ][Recv.](A, B) -> Ret`)
    if let Some(arrow_pos) = find_top_level_arrow(trimmed) {
        let lhs = trimmed[..arrow_pos].trim();
        let rhs = trimmed[arrow_pos + 4..].trim();
        let (susp, rest) = match lhs.strip_prefix("suspend ") {
            Some(r) => ("suspend ", r.trim()),
            None => ("", lhs),
        };
        let ret_short = format_binary_type_display(rhs);
        if let Some(lp) = find_top_level_open_paren(rest) {
            if let Some(rp) = rest.rfind(')') {
                let recv_part = rest[..lp].trim();
                let params_inner = &rest[lp + 1..rp];
                let params_short = if params_inner.trim().is_empty() {
                    String::new()
                } else {
                    split_top_level_type_args(params_inner)
                        .into_iter()
                        .map(format_binary_type_display)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if let Some(recv) = recv_part.strip_suffix('.') {
                    let recv_short = format_binary_type_display(recv);
                    return format!("{susp}{recv_short}.({params_short}) -> {ret_short}");
                }
                return format!("{susp}({params_short}) -> {ret_short}");
            }
        }
    }
    let (core, nullable) = match trimmed.strip_suffix('?') {
        Some(c) => (c, true),
        None => (trimmed, false),
    };
    let formatted = if let Some(lt) = core.find('<') {
        let base = &core[..lt];
        let args_str = core[lt + 1..].strip_suffix('>').unwrap_or(&core[lt + 1..]);
        let args = split_top_level_type_args(args_str);
        let base_simple = base.rsplit('.').next().unwrap_or(base);
        // Pretty-print Kotlin `FunctionN<A, B, R>` and `SuspendFunctionN<A, R>` as `(A, B) -> R`
        let is_suspend_fn = base_simple.starts_with("SuspendFunction")
            && base_simple["SuspendFunction".len()..]
                .chars()
                .all(|c| c.is_ascii_digit());
        let is_plain_fn = base_simple.starts_with("Function")
            && base_simple["Function".len()..]
                .chars()
                .all(|c| c.is_ascii_digit());
        if (is_suspend_fn || is_plain_fn) && !args.is_empty() {
            let ret = format_binary_type_display(args.last().unwrap());
            let ps: Vec<String> = args[..args.len() - 1]
                .iter()
                .map(|a| format_binary_type_display(a))
                .collect();
            let susp = if is_suspend_fn { "suspend " } else { "" };
            let fn_str = format!("{susp}({}) -> {ret}", ps.join(", "));
            if nullable {
                return format!("({fn_str})?");
            }
            return fn_str;
        }
        let formatted_args: Vec<String> =
            args.iter().map(|a| format_binary_type_display(a)).collect();
        format!("{base_simple}<{}>", formatted_args.join(", "))
    } else {
        core.rsplit('.').next().unwrap_or(core).to_string()
    };
    if nullable {
        format!("{formatted}?")
    } else {
        formatted
    }
}

fn find_top_level_arrow(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut depth = 0i32;
    for i in 0..bytes.len() {
        match bytes[i] {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth = (depth - 1).max(0),
            b' ' if depth == 0 && s[i..].starts_with(" -> ") => return Some(i),
            _ => {}
        }
    }
    None
}

fn find_top_level_open_paren(s: &str) -> Option<usize> {
    let mut angle = 0i32;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'<' => angle += 1,
            b'>' => angle = (angle - 1).max(0),
            b'(' if angle == 0 => return Some(i),
            _ => {}
        }
    }
    None
}

fn split_top_level_type_args(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut start = 0usize;
    for (i, b) in s.bytes().enumerate() {
        match b {
            b'<' | b'(' => depth += 1,
            b'>' | b')' => depth -= 1,
            b',' if depth == 0 => {
                let seg = s[start..i].trim();
                if !seg.is_empty() {
                    out.push(seg);
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let last = s[start..].trim();
    if !last.is_empty() {
        out.push(last);
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinaryTypeAlias {
    /// Simple alias name as written in source (`RowContent`).
    pub name: String,
    /// Expanded target type (`RowScope.() -> Unit`, `List<T>`).
    pub target: String,
    /// Declared type parameter names, in order, for generic substitution.
    #[serde(default)]
    pub type_params: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinaryClass {
    pub fqn: String,
    pub simple_name: String,
    pub package: String,
    pub kind: BinaryClassKind,
    pub super_fqn: Option<String>,
    pub interfaces: Vec<String>,
    pub members: Vec<BinaryMember>,
    #[serde(default)]
    pub ctor_params: Vec<Vec<BinaryParam>>,
    #[serde(default)]
    pub type_params: Vec<String>,
    /// Source-like declarations for `type_params` (`out E : Comparable<in E>`), keeping
    /// `type_params` bare for generic substitution.
    #[serde(default)]
    pub type_param_decls: Vec<String>,
    #[serde(default)]
    pub typealiases: Vec<BinaryTypeAlias>,
    /// Unboxed underlying Kotlin type when this class is a value (inline) class.
    #[serde(default)]
    pub value_class_underlying: Option<Arc<str>>,
    /// `@Deprecated` / `Deprecated` on the class itself (JVM-only classes carry no metadata).
    #[serde(default)]
    pub is_deprecated: bool,
    /// Index into `BinaryIndex.jars`, or `BUILTIN_JAR_ID` for synthetic Kotlin stdlib builtins.
    #[serde(skip)]
    pub jar_id: u32,
}

/// Serialized per-JAR summary payload cached on disk under `.knav/cache/jars/`:
/// `(strings, underlyings, value_classes_fingerprint, classes)`.
///
/// Every `Arc<str>` field of a cached class is stored as a [`StrId`] into `strings`, so a
/// warm start shares one `Arc<str>` per distinct spelling instead of allocating one string
/// per member field (#490). The table is also interned into a build-wide pool so identical
/// spellings are shared across archives. The version/stamp/sources-JAR/content-hash checks
/// live in the fixed [`JarCacheHeader`] prefix so a stale entry is rejected before this
/// payload is deserialized (#446).
type CachedJarPayload = (
    Vec<Arc<str>>,
    FxHashMap<String, String>,
    u64,
    Vec<CachedClass>,
);

/// Index into a cached JAR payload's string table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct StrId(u32);

/// Builds the string table for one cached JAR, deduplicating spellings by content.
#[derive(Default)]
struct JarStringTable {
    strings: Vec<Arc<str>>,
    ids: FxHashMap<Arc<str>, u32>,
}

impl JarStringTable {
    fn intern(&mut self, s: &Arc<str>) -> StrId {
        if let Some(&id) = self.ids.get(s.as_ref()) {
            return StrId(id);
        }
        let id = self.strings.len() as u32;
        self.strings.push(s.clone());
        self.ids.insert(s.clone(), id);
        StrId(id)
    }

    /// Id of an already-interned string. `u32::MAX` is never a valid table index, so a
    /// corrupted payload is rejected by the reader instead of resolving to another string.
    fn id(&self, s: &Arc<str>) -> StrId {
        self.ids
            .get(s.as_ref())
            .copied()
            .map(StrId)
            .unwrap_or(StrId(u32::MAX))
    }

    fn intern_class(&mut self, cls: &BinaryClass) {
        for m in &cls.members {
            self.intern(&m.name);
            self.intern(&m.return_type);
            if let Some(recv) = &m.receiver_type {
                self.intern(recv);
            }
            if let Some(tps) = &m.type_params {
                for tp in tps.iter() {
                    self.intern(tp);
                }
            }
            for ctx in m.context_receiver_types.iter() {
                self.intern(ctx);
            }
            if let Some(params) = &m.params {
                for ty in params.types.iter() {
                    self.intern(ty);
                }
                for name in params.names.iter() {
                    self.intern(name);
                }
            }
        }
        if let Some(underlying) = &cls.value_class_underlying {
            self.intern(underlying);
        }
    }
}

/// Zero-copy borrowing wrapper for serializing per-JAR summaries without cloning `Vec<BinaryClass>`.
/// Field order MUST match [`CachedJarPayload`]: postcard encodes a struct and a tuple identically.
#[derive(Serialize)]
struct CachedJarDataRef<'a> {
    strings: &'a [Arc<str>],
    underlyings: &'a FxHashMap<String, String>,
    value_classes_fingerprint: u64,
    classes: Vec<CachedClassRef<'a>>,
}

/// Borrowing serialization mirror of [`BinaryClass`] with `Arc<str>` fields replaced by ids.
#[derive(Serialize)]
struct CachedClassRef<'a> {
    fqn: &'a str,
    simple_name: &'a str,
    package: &'a str,
    kind: &'a BinaryClassKind,
    super_fqn: &'a Option<String>,
    interfaces: &'a [String],
    members: Vec<CachedMemberRef>,
    ctor_params: &'a [Vec<BinaryParam>],
    type_params: &'a [String],
    type_param_decls: &'a [String],
    typealiases: &'a [BinaryTypeAlias],
    value_class_underlying: Option<StrId>,
    is_deprecated: bool,
}

impl<'a> CachedClassRef<'a> {
    fn new(cls: &'a BinaryClass, table: &JarStringTable) -> Self {
        Self {
            fqn: &cls.fqn,
            simple_name: &cls.simple_name,
            package: &cls.package,
            kind: &cls.kind,
            super_fqn: &cls.super_fqn,
            interfaces: &cls.interfaces,
            members: cls
                .members
                .iter()
                .map(|m| CachedMemberRef::new(m, table))
                .collect(),
            ctor_params: &cls.ctor_params,
            type_params: &cls.type_params,
            type_param_decls: &cls.type_param_decls,
            typealiases: &cls.typealiases,
            value_class_underlying: cls.value_class_underlying.as_ref().map(|s| table.id(s)),
            is_deprecated: cls.is_deprecated,
        }
    }
}

/// Serialization mirror of [`BinaryMember`] with `Arc<str>` fields replaced by ids.
#[derive(Serialize)]
struct CachedMemberRef {
    name: StrId,
    return_type: StrId,
    receiver_type: Option<StrId>,
    params: Option<CachedMemberParamsRef>,
    type_params: Option<Vec<StrId>>,
    context_receiver_types: Vec<StrId>,
    flags: u8,
    is_protected: bool,
}

impl CachedMemberRef {
    fn new(m: &BinaryMember, table: &JarStringTable) -> Self {
        Self {
            name: table.id(&m.name),
            return_type: table.id(&m.return_type),
            receiver_type: m.receiver_type.as_ref().map(|s| table.id(s)),
            params: m.params.as_ref().map(|p| CachedMemberParamsRef {
                types: p.types.iter().map(|s| table.id(s)).collect(),
                names: p.names.iter().map(|s| table.id(s)).collect(),
                param_defaults_mask: p.param_defaults_mask,
                vararg_mask: p.vararg_mask,
            }),
            type_params: m
                .type_params
                .as_ref()
                .map(|tps| tps.iter().map(|s| table.id(s)).collect()),
            context_receiver_types: m
                .context_receiver_types
                .iter()
                .map(|s| table.id(s))
                .collect(),
            flags: m.flags,
            is_protected: m.is_protected,
        }
    }
}

#[derive(Serialize)]
struct CachedMemberParamsRef {
    types: Vec<StrId>,
    names: Vec<StrId>,
    param_defaults_mask: u64,
    vararg_mask: u64,
}

/// Owned deserialization mirror of [`BinaryClass`]; ids are resolved against the payload table.
#[derive(Deserialize)]
struct CachedClass {
    fqn: String,
    simple_name: String,
    package: String,
    kind: BinaryClassKind,
    super_fqn: Option<String>,
    interfaces: Vec<String>,
    members: Vec<CachedMember>,
    ctor_params: Vec<Vec<BinaryParam>>,
    type_params: Vec<String>,
    type_param_decls: Vec<String>,
    typealiases: Vec<BinaryTypeAlias>,
    value_class_underlying: Option<StrId>,
    is_deprecated: bool,
}

#[derive(Deserialize)]
struct CachedMember {
    name: StrId,
    return_type: StrId,
    receiver_type: Option<StrId>,
    params: Option<CachedMemberParams>,
    type_params: Option<Box<[StrId]>>,
    context_receiver_types: Box<[StrId]>,
    flags: u8,
    is_protected: bool,
}

#[derive(Deserialize)]
struct CachedMemberParams {
    types: Box<[StrId]>,
    names: Box<[StrId]>,
    param_defaults_mask: u64,
    vararg_mask: u64,
}

fn table_get(table: &[Arc<str>], id: StrId) -> Option<Arc<str>> {
    table.get(id.0 as usize).cloned()
}

impl CachedClass {
    fn into_binary(self, table: &[Arc<str>]) -> Option<BinaryClass> {
        let members = self
            .members
            .into_iter()
            .map(|m| m.into_binary(table))
            .collect::<Option<Vec<_>>>()?;
        let value_class_underlying = match self.value_class_underlying {
            Some(id) => Some(table_get(table, id)?),
            None => None,
        };
        Some(BinaryClass {
            fqn: self.fqn,
            simple_name: self.simple_name,
            package: self.package,
            kind: self.kind,
            super_fqn: self.super_fqn,
            interfaces: self.interfaces,
            members,
            ctor_params: self.ctor_params,
            type_params: self.type_params,
            type_param_decls: self.type_param_decls,
            typealiases: self.typealiases,
            value_class_underlying,
            is_deprecated: self.is_deprecated,
            jar_id: 0,
        })
    }
}

impl CachedMember {
    fn into_binary(self, table: &[Arc<str>]) -> Option<BinaryMember> {
        let receiver_type = match self.receiver_type {
            Some(id) => Some(table_get(table, id)?),
            None => None,
        };
        let params = match self.params {
            Some(p) => Some(Box::new(p.into_binary(table)?)),
            None => None,
        };
        let type_params = match self.type_params {
            Some(ids) => Some(
                ids.iter()
                    .map(|&id| table_get(table, id))
                    .collect::<Option<Box<[_]>>>()?,
            ),
            None => None,
        };
        let context_receiver_types = self
            .context_receiver_types
            .iter()
            .map(|&id| table_get(table, id))
            .collect::<Option<Box<[_]>>>()?;
        Some(BinaryMember {
            name: table_get(table, self.name)?,
            return_type: table_get(table, self.return_type)?,
            receiver_type,
            params,
            type_params,
            context_receiver_types,
            flags: self.flags,
            is_protected: self.is_protected,
        })
    }
}

impl CachedMemberParams {
    fn into_binary(self, table: &[Arc<str>]) -> Option<BinaryMemberParams> {
        Some(BinaryMemberParams {
            types: self
                .types
                .iter()
                .map(|&id| table_get(table, id))
                .collect::<Option<Box<[_]>>>()?,
            names: self
                .names
                .iter()
                .map(|&id| table_get(table, id))
                .collect::<Option<Box<[_]>>>()?,
            param_defaults_mask: self.param_defaults_mask,
            vararg_mask: self.vararg_mask,
        })
    }
}

fn encode_cached_jar_payload(
    underlyings: &FxHashMap<String, String>,
    value_classes_fingerprint: u64,
    classes: &[BinaryClass],
) -> Option<Vec<u8>> {
    let mut table = JarStringTable::default();
    for cls in classes {
        table.intern_class(cls);
    }
    let data = CachedJarDataRef {
        strings: &table.strings,
        underlyings,
        value_classes_fingerprint,
        classes: classes
            .iter()
            .map(|c| CachedClassRef::new(c, &table))
            .collect(),
    };
    postcard::to_allocvec(&data).ok()
}

/// Build-wide string pool shared by every warm JAR cache read, so one `Arc<str>` backs a
/// spelling used by any archive after the first one that interns it (#490).
type SharedStringPool = std::sync::Mutex<FxHashSet<Arc<str>>>;

fn intern_table_into_pool(table: Vec<Arc<str>>, pool: &SharedStringPool) -> Vec<Arc<str>> {
    let mut pool = pool.lock().unwrap();
    table
        .into_iter()
        .map(|s| {
            let existing = pool.get(s.as_ref()).cloned();
            match existing {
                Some(existing) => existing,
                None => {
                    pool.insert(s.clone());
                    s
                }
            }
        })
        .collect()
}

/// Stat stamp for a JAR/AAR. `ctime` cannot be set back by userspace, so a same-size
/// rewrite inside one `mtime` tick is still detected without hashing the archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct JarStamp {
    size: u64,
    mtime_secs: u64,
    mtime_nanos: u32,
    ctime_secs: u64,
    ctime_nanos: u32,
    inode: u64,
}

impl JarStamp {
    fn is_trusted(&self) -> bool {
        self.ctime_secs != 0
            && self.inode != 0
            && self.mtime_nanos != 0
            && self.ctime_nanos != 0
    }
}

fn jar_stamp(path: &Path) -> Option<JarStamp> {
    let meta = std::fs::metadata(path).ok()?;
    let (mtime_secs, mtime_nanos) = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| (d.as_secs(), d.subsec_nanos()))
        .unwrap_or((0, 0));
    let (ctime_secs, ctime_nanos, inode) = {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            (
                meta.ctime().max(0) as u64,
                meta.ctime_nsec().max(0) as u32,
                meta.ino(),
            )
        }
        #[cfg(not(unix))]
        {
            let _ = &meta;
            (0, 0, 0)
        }
    };
    Some(JarStamp {
        size: meta.len(),
        mtime_secs,
        mtime_nanos,
        ctime_secs,
        ctime_nanos,
        inode,
    })
}

fn hash_file(path: &Path) -> Option<[u8; 32]> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hasher.finalize().into())
}

fn path_digest(path: &Path) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.finalize().into()
}

/// Fixed, self-describing prefix of a per-JAR cache file. It is validated *before* the
/// postcard payload is deserialized, so a version bump or a changed archive never allocates
/// every `BinaryClass`/member/`Arc<str>` just to discard them (#446).
const JAR_CACHE_MAGIC: [u8; 8] = *b"KNAVJAR\x01";
const JAR_CACHE_HEADER_LEN: usize = 8 + 4 + 8 + 8 + 4 + 8 + 4 + 8 + 1 + 32 + 1 + 32;

struct JarCacheHeader {
    format_version: u32,
    stamp: JarStamp,
    /// SHA-256 of the sources-JAR path (the path itself is not needed to validate a cache).
    sources_jar: Option<[u8; 32]>,
    /// SHA-256 of the archive, only stored/consulted when `stamp` is not trustworthy
    /// (non-Unix or coarse timestamps), following the `knav-index` #221 pattern.
    content_hash: Option<[u8; 32]>,
}

impl JarCacheHeader {
    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(JAR_CACHE_HEADER_LEN);
        out.extend_from_slice(&JAR_CACHE_MAGIC);
        out.extend_from_slice(&self.format_version.to_le_bytes());
        out.extend_from_slice(&self.stamp.size.to_le_bytes());
        out.extend_from_slice(&self.stamp.mtime_secs.to_le_bytes());
        out.extend_from_slice(&self.stamp.mtime_nanos.to_le_bytes());
        out.extend_from_slice(&self.stamp.ctime_secs.to_le_bytes());
        out.extend_from_slice(&self.stamp.ctime_nanos.to_le_bytes());
        out.extend_from_slice(&self.stamp.inode.to_le_bytes());
        for digest in [self.sources_jar, self.content_hash] {
            match digest {
                Some(d) => {
                    out.push(1);
                    out.extend_from_slice(&d);
                }
                None => {
                    out.push(0);
                    out.extend_from_slice(&[0u8; 32]);
                }
            }
        }
        debug_assert_eq!(out.len(), JAR_CACHE_HEADER_LEN);
        out
    }

    fn decode(raw: &[u8]) -> Option<(Self, &[u8])> {
        if raw.len() < JAR_CACHE_HEADER_LEN || raw[..8] != JAR_CACHE_MAGIC {
            return None;
        }
        let mut pos = 8usize;
        let mut take = |n: usize| -> Option<&[u8]> {
            let slice = raw.get(pos..pos + n)?;
            pos += n;
            Some(slice)
        };
        let format_version = u32::from_le_bytes(take(4)?.try_into().ok()?);
        let stamp = JarStamp {
            size: u64::from_le_bytes(take(8)?.try_into().ok()?),
            mtime_secs: u64::from_le_bytes(take(8)?.try_into().ok()?),
            mtime_nanos: u32::from_le_bytes(take(4)?.try_into().ok()?),
            ctime_secs: u64::from_le_bytes(take(8)?.try_into().ok()?),
            ctime_nanos: u32::from_le_bytes(take(4)?.try_into().ok()?),
            inode: u64::from_le_bytes(take(8)?.try_into().ok()?),
        };
        let mut digest = || -> Option<Option<[u8; 32]>> {
            let present = take(1)?[0];
            let bytes: [u8; 32] = take(32)?.try_into().ok()?;
            match present {
                0 => Some(None),
                1 => Some(Some(bytes)),
                _ => None,
            }
        };
        let sources_jar = digest()?;
        let content_hash = digest()?;
        Some((
            JarCacheHeader {
                format_version,
                stamp,
                sources_jar,
                content_hash,
            },
            &raw[JAR_CACHE_HEADER_LEN..],
        ))
    }
}

const CACHE_FORMAT_VERSION: u32 = 41;

/// Highest `jar_id` stored in a [`JarSet`]'s dense bitset. Real JAR ids are small; the
/// synthetic sentinel ids (`u32::MAX`, `u32::MAX - 1`) live in `high` instead of forcing a
/// multi-gigabit allocation.
const JAR_SET_MAX_DENSE_ID: u32 = 1 << 20;

/// Compact set of `BinaryClass::jar_id` values.
///
/// One `JarSet` describes one module's binary classpath (or the JARs that only build-logic
/// modules can see). Iteration is ascending, so no result ever depends on hash order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JarSet {
    words: Vec<u64>,
    /// Sparse ids at or above [`JAR_SET_MAX_DENSE_ID`], kept sorted.
    high: Vec<u32>,
}

impl JarSet {
    pub fn insert(&mut self, id: u32) {
        if id < JAR_SET_MAX_DENSE_ID {
            let word = (id / 64) as usize;
            if self.words.len() <= word {
                self.words.resize(word + 1, 0);
            }
            self.words[word] |= 1u64 << (id % 64);
        } else if let Err(pos) = self.high.binary_search(&id) {
            self.high.insert(pos, id);
        }
    }

    pub fn remove(&mut self, id: u32) {
        if id < JAR_SET_MAX_DENSE_ID {
            let word = (id / 64) as usize;
            if let Some(w) = self.words.get_mut(word) {
                *w &= !(1u64 << (id % 64));
            }
        } else if let Ok(pos) = self.high.binary_search(&id) {
            self.high.remove(pos);
        }
    }

    pub fn contains(&self, id: u32) -> bool {
        if id < JAR_SET_MAX_DENSE_ID {
            let word = (id / 64) as usize;
            self.words
                .get(word)
                .is_some_and(|w| w & (1u64 << (id % 64)) != 0)
        } else {
            self.high.binary_search(&id).is_ok()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0) && self.high.is_empty()
    }

    pub fn len(&self) -> usize {
        self.words
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum::<usize>()
            + self.high.len()
    }

    pub fn extend(&mut self, other: &JarSet) {
        if self.words.len() < other.words.len() {
            self.words.resize(other.words.len(), 0);
        }
        for (dst, src) in self.words.iter_mut().zip(&other.words) {
            *dst |= *src;
        }
        for &id in &other.high {
            if let Err(pos) = self.high.binary_search(&id) {
                self.high.insert(pos, id);
            }
        }
    }

    /// Ascending iterator over every contained id.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.words
            .iter()
            .enumerate()
            .flat_map(|(wi, word)| {
                let base = (wi as u32) * 64;
                (0..64).filter_map(move |bit| (word & (1u64 << bit) != 0).then_some(base + bit))
            })
            .chain(self.high.iter().copied())
    }
}

/// The classpath a query is evaluated against.
///
/// `preferred` is the querying module's own JAR set. `build_script_only` are JARs that only
/// build-logic modules can see: they are the last candidate a regular module considers, but
/// they are never removed from the candidate set (#490).
///
/// The scope is a *preference*, never a filter. A static Gradle classpath is routinely
/// incomplete (compiler plugins, convention plugins, annotation processors, version
/// conflicts), so hiding an out-of-scope JAR makes classes that resolved before the scope
/// existed unresolvable again. Measured on the Metro corpus, a hard build-logic-only filter
/// cost 1.01 pp of `types` (87.47 -> 86.46) with no gain on nowinandroid; ordering alone
/// keeps both corpora at or above their recorded baselines.
#[derive(Clone, Debug, Default)]
pub struct JarScope {
    pub preferred: Arc<JarSet>,
    pub build_script_only: Arc<JarSet>,
}

impl JarScope {
    /// `0` = on this module's classpath, `1` = unknown/out of scope, `2` = build-logic-only,
    /// `3` = synthetic builtin/synthesized fallback.
    ///
    /// Higher ranks sort later; none of them are dropped. An empty `preferred` set means
    /// "module classpath unknown" (single-module or Bazel workspace): preserve the historical
    /// global lookup order.
    ///
    /// Synthetic classes are a last-resort fallback and never outrank a real JAR class, not
    /// even a build-logic-only one (#529): a hand-written stub must not shadow the real
    /// stdlib declaration just because the module classpath omits that JAR.
    fn rank(&self, jar_id: u32) -> u8 {
        if self.preferred.is_empty() {
            return 0;
        }
        if jar_id >= u32::MAX - 1 {
            return 3;
        }
        if self.preferred.contains(jar_id) {
            0
        } else if self.build_script_only.contains(jar_id) {
            2
        } else {
            1
        }
    }
}

thread_local! {
    static ACTIVE_JAR_SCOPE: RefCell<Option<JarScope>> = const { RefCell::new(None) };
    /// Identity of the installed scope; `(0, 0)` means "unknown".
    ///
    /// [`set_jar_scope_if`] compares this *before* touching the scope, so the hot path is one
    /// thread-local read and one comparison, with no `Arc` refcount traffic.
    static ACTIVE_JAR_SCOPE_KEY: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
}

/// Install the classpath scope for subsequent [`BinaryIndex`] lookups on this thread.
///
/// Re-installing an identical scope is a no-op (the common case: every file access during one
/// resolution belongs to the same module).
pub fn set_jar_scope(scope: Option<JarScope>) {
    ACTIVE_JAR_SCOPE.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let (Some(old), Some(new)) = (slot.as_ref(), scope.as_ref()) {
            if Arc::ptr_eq(&old.preferred, &new.preferred)
                && Arc::ptr_eq(&old.build_script_only, &new.build_script_only)
            {
                return;
            }
        }
        *slot = scope;
    });
    // An explicitly installed scope carries no module identity, so the next keyed install must
    // recompute instead of trusting a stale key.
    ACTIVE_JAR_SCOPE_KEY.with(|key| key.set((0, 0)));
}

/// Install `scope` for `key` unless the scope already installed on this thread has that key.
///
/// `key` identifies the *contents* of the scope: callers derive it from the stable addresses
/// of the `Arc`s the scope is built from, so a rebuild that allocates new sets changes the key
/// automatically. A repeated access in the same module then costs one thread-local read and
/// one comparison instead of two `Arc` clones, a `RefCell` borrow and two drops (#503).
#[inline]
pub fn set_jar_scope_if(key: (usize, usize), scope: impl FnOnce() -> Option<JarScope>) {
    if key == (0, 0) || ACTIVE_JAR_SCOPE_KEY.with(|current| current.get()) == key {
        return;
    }
    let scope = scope();
    ACTIVE_JAR_SCOPE.with(|slot| *slot.borrow_mut() = scope);
    ACTIVE_JAR_SCOPE_KEY.with(|current| current.set(key));
}

/// Remove any installed classpath scope (tests and single-shot lookups).
pub fn clear_jar_scope() {
    ACTIVE_JAR_SCOPE.with(|slot| *slot.borrow_mut() = None);
    ACTIVE_JAR_SCOPE_KEY.with(|key| key.set((0, 0)));
}

pub fn current_jar_scope() -> Option<JarScope> {
    ACTIVE_JAR_SCOPE.with(|slot| slot.borrow().clone())
}

/// RAII guard that restores the previously installed classpath scope on drop.
///
/// The implicit (thread-local) path must never leak a scope into the next operation: a binary
/// lookup reached through an unrelated declaration would otherwise be ranked against the last
/// file that happened to be read (#503).
#[must_use = "the scope is only installed while the guard is alive"]
pub struct JarScopeGuard {
    previous: Option<JarScope>,
    previous_key: (usize, usize),
}

impl Drop for JarScopeGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        ACTIVE_JAR_SCOPE.with(|slot| *slot.borrow_mut() = previous);
        ACTIVE_JAR_SCOPE_KEY.with(|key| key.set(self.previous_key));
    }
}

/// Install `scope` for the duration of the returned guard, restoring the previous scope on drop.
pub fn scoped_jar_scope(scope: Option<JarScope>) -> JarScopeGuard {
    let previous = current_jar_scope();
    let previous_key = ACTIVE_JAR_SCOPE_KEY.with(|key| key.get());
    set_jar_scope(scope);
    JarScopeGuard {
        previous,
        previous_key,
    }
}

/// Run `f` with `scope` installed, restoring the previous scope afterwards.
pub fn with_jar_scope_guard<R>(scope: Option<JarScope>, f: impl FnOnce() -> R) -> R {
    let _guard = scoped_jar_scope(scope);
    f()
}

#[derive(Debug, Default)]
pub struct BinaryIndex {
    /// Interned `(jar_or_aar_path, optional_sources_jar)` referenced by `BinaryClass.jar_id`.
    pub jars: Vec<(PathBuf, Option<PathBuf>)>,
    pub classes: Vec<BinaryClass>,
    /// Primary class for an FQN (first indexed version). Kept for callers that only need
    /// existence/first-match; scoped lookups use [`Self::by_fqn_all`].
    pub by_fqn: FxHashMap<String, u32>,
    /// Every retained version of an FQN, one per `jar_id` (deterministic class order).
    pub by_fqn_all: FxHashMap<String, Vec<u32>>,
    pub by_simple_name: FxHashMap<String, Vec<u32>>,
    /// Decoded Kotlin `@Metadata` typealiases (`alias_fqn` -> alias definition)
    pub typealiases: FxHashMap<String, BinaryTypeAlias>,
    /// Derived map: alias simple name -> sorted alias FQNs (deterministic unqualified lookup)
    pub typealiases_by_simple_name: FxHashMap<String, Vec<String>>,
    /// Package-level Kotlin facade functions/properties: (package, member_name) -> (class_idx, member_idx)
    pub facade_members: FxHashMap<(String, String), Vec<(u32, u32)>>,
    /// Top-level facade members by simple name (for wildcard/extension resolution)
    pub facade_by_name: FxHashMap<String, Vec<(u32, u32)>>,
    /// Subtypes map for go-to-implementation across library interfaces (super_fqn -> subtype class indices)
    pub subtypes: FxHashMap<String, Vec<u32>>,
    /// Derived O(1) map: outer class FQN -> direct nested binary class indices (`AlertDialog` -> `AlertDialog.Builder`)
    pub nested_by_outer: FxHashMap<String, Vec<u32>>,
    /// Derived O(1) map: package -> non-FileFacade binary class indices
    pub by_package: FxHashMap<String, Vec<u32>>,
    /// Derived O(1) map: package -> FileFacade `(class_idx, member_idx)` pairs
    pub facade_by_package: FxHashMap<String, Vec<(u32, u32)>>,
    /// Derived O(1) map: receiver simple base name -> FileFacade extension `(class_idx, member_idx)` pairs
    pub facade_ext_by_receiver: FxHashMap<String, Vec<(u32, u32)>>,
    /// Derived O(1) list: generic/Any FileFacade extensions (`T.let`, `T.apply`, ...)
    pub facade_generic_extensions: Vec<(u32, u32)>,
    /// Derived O(1) sorted top-level package names (`android`, `androidx`, `java`, `kotlin`, ...)
    pub top_level_packages: Vec<Box<str>>,
    /// Derived O(1) map: package prefix -> sorted direct child subpackage names
    pub subpackages: FxHashMap<String, Vec<Box<str>>>,
    /// Sorted `(simple_name_lower, class_idx)` for O(log N) autocomplete prefix lookup
    pub sorted_classes: Vec<(Box<str>, u32)>,
    /// Sorted `(member_name_lower, class_idx, member_idx)` for O(log N) FileFacade autocomplete
    pub sorted_facade_members: Vec<(Box<str>, u32, u32)>,
    pub android_sources_dir: Option<PathBuf>,
}

/// Whether two packages can both contribute unqualified top-level declarations to the
/// same implicit-import scope: identical package, or one is a sub-package of the other
/// (`kotlin` vs `kotlin.io`). Unrelated packages (e.g. `com.android.tools.profgen`)
/// never shadow each other's fallback stubs.
fn packages_share_implicit_scope(a: &str, b: &str) -> bool {
    a == b
        || a
            .strip_prefix(b)
            .is_some_and(|rest| rest.starts_with('.'))
        || b
            .strip_prefix(a)
            .is_some_and(|rest| rest.starts_with('.'))
}

impl BinaryIndex {
    /// Index a list of `(jar_or_aar_path, optional_sources_jar)` in parallel, using a persistent on-disk cache.
    pub fn build(
        jars: &[(PathBuf, Option<PathBuf>)],
        cache_dir: Option<&Path>,
        android_sources_dir: Option<PathBuf>,
    ) -> Self {
        let mut idx = Self::build_deferred(jars, cache_dir, android_sources_dir);
        idx.rebuild_maps();
        idx
    }

    /// Same as [`Self::build`] but without the final map rebuild, for callers that append
    /// synthesized classes before the maps are ever queried (warm startup).
    pub fn build_deferred(
        jars: &[(PathBuf, Option<PathBuf>)],
        cache_dir: Option<&Path>,
        android_sources_dir: Option<PathBuf>,
    ) -> Self {
        let jar_cache_dir = cache_dir.map(|d| d.join("jars"));
        if let Some(ref d) = jar_cache_dir {
            let _ = std::fs::create_dir_all(d);
        }

        // First pass: prepare and finalize each archive against its own value-class map.
        // Parsed entries are dropped as soon as their archive is finalized, so the cold
        // peak never holds every archive's intermediate entries at once. A warm per-JAR
        // cache is deserialized exactly once here and carried into the reconciliation pass.
        // The pool is shared by every warm read so one `Arc<str>` backs a spelling used by
        // any archive (#490).
        let string_pool = SharedStringPool::default();
        let locally_finalized: Vec<FinalizedJar> = jars
            .par_iter()
            .map(|(jar_path, sources_jar)| {
                finalize_jar_locally(
                    jar_path,
                    sources_jar.as_ref(),
                    jar_cache_dir.as_deref(),
                    Some(&string_pool),
                )
            })
            .collect();

        // Workspace-wide value-class map: one archive may declare a value class another
        // archive scores against, so an archive-local map is not enough (#378).
        let value_classes = collect_finalized_underlyings(&locally_finalized);
        let value_classes_fingerprint = value_classes_fingerprint(&value_classes);

        // Reconciliation pass: reuse every archive whose local map yields the same
        // overload scores as the workspace map. Only archives that actually consult a
        // differing value class (or a stale cache) are indexed once more, so the common
        // path still reads and parses each archive exactly once (#381, #406).
        let finalized: Vec<FinalizedJar> = locally_finalized
            .into_par_iter()
            .enumerate()
            .map(|(jid, jar)| {
                let (jar_path, sources_jar) = &jars[jid];
                reconcile_jar(
                    jar,
                    jar_path,
                    sources_jar.as_ref(),
                    &value_classes,
                    value_classes_fingerprint,
                    Some(&string_pool),
                )
            })
            .collect();

        let builtins = builtin_kotlin_classes();
        let total: usize = finalized.iter().map(|j| j.classes.len()).sum::<usize>()
            + builtins.len();
        let mut all_classes: Vec<BinaryClass> = Vec::with_capacity(total);
        for (jid, mut jar) in finalized.into_iter().enumerate() {
            for cls in &mut jar.classes {
                cls.jar_id = jid as u32;
            }
            all_classes.extend(jar.classes);
        }
        all_classes.extend(builtins);

        let idx = Self {
            jars: jars.to_vec(),
            classes: all_classes,
            android_sources_dir,
            ..Self::default()
        };
        idx
    }

    pub fn jar_path_for(&self, cls: &BinaryClass) -> Option<&Path> {
        self.jars.get(cls.jar_id as usize).map(|(p, _)| p.as_path())
    }

    pub fn sources_jar_for(&self, cls: &BinaryClass) -> Option<&Path> {
        self.jars
            .get(cls.jar_id as usize)
            .and_then(|(_, s)| s.as_deref())
    }

    pub fn jar_display_name(&self, cls: &BinaryClass) -> &str {
        self.jar_path_for(cls)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("<kotlin-builtins>")
    }

    pub fn rebuild_maps(&mut self) {
        self.by_fqn.clear();
        self.by_fqn_all.clear();
        self.by_simple_name.clear();
        self.typealiases.clear();
        self.typealiases_by_simple_name.clear();
        self.facade_members.clear();
        self.facade_by_name.clear();
        self.subtypes.clear();
        self.nested_by_outer.clear();
        self.by_package.clear();
        self.facade_by_package.clear();
        self.facade_ext_by_receiver.clear();
        self.facade_generic_extensions.clear();
        self.top_level_packages.clear();
        self.subpackages.clear();
        self.sorted_classes.clear();
        self.sorted_facade_members.clear();

        // Deduplicate an FQN *within one JAR* in-place so dead BinaryClass trees are freed from
        // RAM, while keeping one version per `jar_id`: conflicting JAR versions must both stay
        // resolvable and be selected by the querying module's classpath scope (#490).
        // Borrow the FQNs for the duplicate scan instead of cloning every one into the set.
        let keep: Vec<bool> = {
            let mut seen_fqns: rustc_hash::FxHashSet<(u32, &str)> =
                rustc_hash::FxHashSet::with_capacity_and_hasher(
                    self.classes.len(),
                    Default::default(),
                );
            self.classes
                .iter()
                .map(|cls| seen_fqns.insert((cls.jar_id, cls.fqn.as_str())))
                .collect()
        };
        let mut next = 0usize;
        self.classes.retain(|_| {
            let keep = keep[next];
            next += 1;
            keep
        });
        self.classes.shrink_to_fit();

        // Merge members of the real JDK/stdlib classes mapped onto synthetic Kotlin builtins
        // (`kotlin.collections.List` <- `java.util.List`) instead of shadowing them (#47).
        merge_mapped_jvm_members(&mut self.classes);

        let mut top_pkgs: rustc_hash::FxHashSet<String> = rustc_hash::FxHashSet::default();
        let mut sub_pkgs_set: FxHashMap<String, rustc_hash::FxHashSet<String>> =
            FxHashMap::default();

        // Synthetic builtin stubs are a last-resort fallback for workspaces that index no
        // stdlib JAR. They must never shadow a real jar-backed declaration in the same
        // implicit-import scope (#151): the zero-parameter `kotlin.println` stub otherwise
        // wins over `kotlin.io.println(message: Any?)` because `kotlin` is checked before
        // `kotlin.io` in the implicit-import order (same for `print`, `require`, ...).
        //
        // The package matters! A third-party facade such as
        // `com.android.tools.profgen.EncodingKt.byteArrayOf` is NOT in the implicit-import
        // scope of the `kotlin.byteArrayOf` stub, so a name-only match would delete a
        // perfectly valid fallback (follow-up to #151). Only same/sub/super-package facades shadow.
        let jar_backed_facade_packages: FxHashMap<&str, Vec<&str>> = {
            let mut map: FxHashMap<&str, Vec<&str>> = FxHashMap::default();
            for c in &self.classes {
                if c.kind != BinaryClassKind::FileFacade || c.jar_id == BUILTIN_JAR_ID {
                    continue;
                }
                for m in &c.members {
                    map.entry(&*m.name).or_default().push(&*c.package);
                }
            }
            map
        };

        for (ci_usize, cls) in self.classes.iter().enumerate() {
            let ci = ci_usize as u32;
            self.by_fqn.entry(cls.fqn.clone()).or_insert(ci);
            self.by_fqn_all.entry(cls.fqn.clone()).or_default().push(ci);
            self.by_simple_name
                .entry(cls.simple_name.clone())
                .or_default()
                .push(ci);

            if let Some(ref sup) = cls.super_fqn {
                self.subtypes.entry(sup.clone()).or_default().push(ci);
            }
            for iface in &cls.interfaces {
                self.subtypes.entry(iface.clone()).or_default().push(ci);
            }

            // Record package hierarchy (`a`, `a.b`, `a.b.c`) for O(1) import completion
            if !cls.package.is_empty() {
                let mut segs = cls.package.split('.');
                if let Some(first) = segs.next() {
                    if !first.is_empty() {
                        top_pkgs.insert(first.to_string());
                        let mut acc = first.to_string();
                        for next in segs {
                            if !next.is_empty() {
                                sub_pkgs_set
                                    .entry(acc.clone())
                                    .or_default()
                                    .insert(next.to_string());
                                acc.push('.');
                                acc.push_str(next);
                            }
                        }
                    }
                }
            }

            if cls.kind != BinaryClassKind::FileFacade {
                self.sorted_classes
                    .push((cls.simple_name.to_lowercase().into_boxed_str(), ci));
                self.by_package
                    .entry(cls.package.clone())
                    .or_default()
                    .push(ci);
                // Direct nested class (`android.app.AlertDialog.Builder` -> outer `android.app.AlertDialog`)
                if let Some((outer, _rest)) = cls.fqn.rsplit_once('.') {
                    if outer != cls.package {
                        self.nested_by_outer
                            .entry(outer.to_string())
                            .or_default()
                            .push(ci);
                    }
                }
            } else {
                let pkg_facades = self
                    .facade_by_package
                    .entry(cls.package.clone())
                    .or_default();
                for (mi_usize, mem) in cls.members.iter().enumerate() {
                    if cls.jar_id == BUILTIN_JAR_ID
                        && jar_backed_facade_packages
                            .get(&*mem.name)
                            .is_some_and(|pkgs| {
                                pkgs.iter().any(|p| {
                                    packages_share_implicit_scope(&cls.package, p)
                                })
                            })
                    {
                        continue;
                    }
                    let mi = mi_usize as u32;
                    pkg_facades.push((ci, mi));
                    self.facade_members
                        .entry((cls.package.clone(), mem.name.to_string()))
                        .or_default()
                        .push((ci, mi));
                    self.facade_by_name
                        .entry(mem.name.to_string())
                        .or_default()
                        .push((ci, mi));
                    self.sorted_facade_members.push((
                        mem.name.to_lowercase().into_boxed_str(),
                        ci,
                        mi,
                    ));
                    if let Some(rt) = mem.receiver_type.as_deref() {
                        let clean = rt
                            .split('<')
                            .next()
                            .unwrap_or(rt)
                            .trim()
                            .trim_end_matches('?');
                        let base_no_comp = clean.strip_suffix(".Companion").unwrap_or(clean);
                        let simple = base_no_comp.rsplit('.').next().unwrap_or(base_no_comp);
                        if is_single_type_param(simple) || matches!(simple, "Any" | "Object") {
                            self.facade_generic_extensions.push((ci, mi));
                        } else {
                            self.facade_ext_by_receiver
                                .entry(simple.to_string())
                                .or_default()
                                .push((ci, mi));
                        }
                    }
                }
            }
        }
        // Collect Kotlin `@Metadata` typealiases from all classes/facades and wire them into
        // `typealiases`, `by_fqn`, `by_simple_name`, `by_package`, and `sorted_classes`!
        let mut collected_aliases: Vec<(String, BinaryTypeAlias, String, u32)> = Vec::new();
        for cls in &self.classes {
            for ta in &cls.typealiases {
                let aname = &ta.name;
                let (alias_pkg, alias_fqn) = if cls.kind == BinaryClassKind::FileFacade {
                    let fqn = if cls.package.is_empty() {
                        aname.clone()
                    } else {
                        format!("{}.{aname}", cls.package)
                    };
                    (cls.package.clone(), fqn)
                } else {
                    (cls.package.clone(), format!("{}.{aname}", cls.fqn))
                };
                collected_aliases.push((alias_pkg, ta.clone(), alias_fqn, cls.jar_id));
            }
        }
        // Deduplicate alias declarations by `(jar_id, alias_fqn)` exactly like classes: a
        // conflicting JAR version must stay resolvable and be selectable by `JarScope` (#530).
        let mut seen_alias_versions: rustc_hash::FxHashSet<(u32, String)> =
            rustc_hash::FxHashSet::default();
        // Alias FQNs registered by this loop, so a *real* class sharing the FQN keeps owning it.
        let mut registered_alias_fqns: rustc_hash::FxHashSet<String> =
            rustc_hash::FxHashSet::default();
        for (alias_pkg, ta, alias_fqn, jar_id) in collected_aliases {
            if !seen_alias_versions.insert((jar_id, alias_fqn.clone())) {
                continue;
            }
            let aname = ta.name.clone();
            let target_ty = ta.target.clone();
            let target_base = target_ty
                .split('<')
                .next()
                .unwrap_or(&target_ty)
                .trim()
                .trim_end_matches('?');
            let mapped_target = map_jvm_fqn_to_kotlin(target_base);
            self.typealiases
                .entry(alias_fqn.clone())
                .or_insert_with(|| ta.clone());
            let simple_entry = self
                .typealiases_by_simple_name
                .entry(aname.clone())
                .or_default();
            if !simple_entry.contains(&alias_fqn) {
                simple_entry.push(alias_fqn.clone());
            }
            // A real class (not an alias registered above) owns this FQN: never shadow it.
            if self.by_fqn.contains_key(&alias_fqn)
                && !registered_alias_fqns.contains(&alias_fqn)
            {
                continue;
            }
            // Point directly at target BinaryClass if indexed; otherwise synthesize a lightweight alias stub
            let target_ci = self
                .by_fqn
                .get(target_base)
                .or_else(|| self.by_fqn.get(mapped_target.as_str()))
                .copied();
            let ci = if let Some(existing_ci) = target_ci {
                existing_ci
            } else {
                let new_ci = self.classes.len() as u32;
                self.classes.push(BinaryClass {
                    fqn: alias_fqn.clone(),
                    value_class_underlying: None,
                    simple_name: aname.clone(),
                    package: alias_pkg.clone(),
                    kind: BinaryClassKind::Class,
                    super_fqn: Some(mapped_target),
                    interfaces: Vec::new(),
                    members: Vec::new(),
                    ctor_params: Vec::new(),
                    type_params: Vec::new(),
                    type_param_decls: Vec::new(),
                    typealiases: Vec::new(),
                    is_deprecated: false,
                    jar_id,
                });
                new_ci
            };
            self.by_fqn.entry(alias_fqn.clone()).or_insert(ci);
            let versions = self.by_fqn_all.entry(alias_fqn.clone()).or_default();
            let new_target = !versions.contains(&ci);
            versions.push(ci);
            self.by_simple_name
                .entry(aname.clone())
                .or_default()
                .push(ci);
            registered_alias_fqns.insert(alias_fqn.clone());
            // Package/prefix indexes only need one entry per distinct target class.
            if new_target {
                self.by_package
                    .entry(alias_pkg.clone())
                    .or_default()
                    .push(ci);
                self.sorted_classes
                    .push((aname.to_lowercase().into_boxed_str(), ci));
            }
            if !alias_pkg.is_empty() {
                let mut segs = alias_pkg.split('.');
                if let Some(first) = segs.next() {
                    if !first.is_empty() {
                        top_pkgs.insert(first.to_string());
                        let mut acc = first.to_string();
                        for next in segs {
                            if !next.is_empty() {
                                sub_pkgs_set
                                    .entry(acc.clone())
                                    .or_default()
                                    .insert(next.to_string());
                                acc.push('.');
                                acc.push_str(next);
                            }
                        }
                    }
                }
            }
        }

        for aliases in self.typealiases_by_simple_name.values_mut() {
            aliases.sort_unstable();
        }
        self.sorted_classes.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.sorted_facade_members
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        self.top_level_packages = top_pkgs.into_iter().map(String::into_boxed_str).collect();
        self.top_level_packages.sort_unstable();
        for (k, set) in sub_pkgs_set {
            let mut v: Vec<Box<str>> = set.into_iter().map(String::into_boxed_str).collect();
            v.sort_unstable();
            self.subpackages.insert(k, v);
        }
    }

    fn has_active_scope(scope: Option<&JarScope>) -> bool {
        scope.is_some()
    }

    fn class_rank(&self, ci: u32, scope: Option<&JarScope>) -> u8 {
        let jar_id = self.classes[ci as usize].jar_id;
        scope.map_or(0, |scope| scope.rank(jar_id))
    }

    /// Stable ordered view of class indices: preferred JARs first, build-logic-only JARs last.
    ///
    /// Never drops a candidate: a class that is the only definition of an FQN stays
    /// resolvable no matter which JAR it lives in (#490).
    fn order_class_indices(&self, ids: &mut Vec<u32>, scope: Option<&JarScope>) {
        if !Self::has_active_scope(scope) {
            return;
        }
        ids.sort_by_key(|&ci| (self.class_rank(ci, scope), ci));
    }

    /// Same ordering for `(class_idx, member_idx)` pairs.
    fn order_class_pairs(&self, pairs: &mut Vec<(u32, u32)>, scope: Option<&JarScope>) {
        if !Self::has_active_scope(scope) {
            return;
        }
        pairs.sort_by_key(|&(ci, mi)| (self.class_rank(ci, scope), ci, mi));
    }

    /// Order facade `(class_idx, member_idx)` pairs and resolve them to class/member refs.
    fn ordered_facade_pairs(
        &self,
        mut pairs: Vec<(u32, u32)>,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        self.order_class_pairs(&mut pairs, scope);
        pairs
            .into_iter()
            .map(|(ci, mi)| {
                let cls = &self.classes[ci as usize];
                (cls, &cls.members[mi as usize])
            })
            .collect()
    }

    pub fn lookup_typealias(&self, fqn: &str) -> Option<&BinaryTypeAlias> {
        self.typealiases.get(fqn)
    }

    /// Candidate alias FQNs for an unqualified alias name, sorted for determinism.
    pub fn lookup_typealias_simple(&self, name: &str) -> &[String] {
        self.typealiases_by_simple_name
            .get(name)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    pub fn lookup_fqn(&self, fqn: &str) -> Option<&BinaryClass> {
        let scope = current_jar_scope();
        self.lookup_fqn_with_scope(fqn, scope.as_ref())
    }

    /// Explicit-scope [`Self::lookup_fqn`]: the classpath scope is threaded by the caller
    /// instead of read from the thread-local (#503).
    pub fn lookup_fqn_with_scope(
        &self,
        fqn: &str,
        scope: Option<&JarScope>,
    ) -> Option<&BinaryClass> {
        if let Some(versions) = self.by_fqn_all.get(fqn) {
            if !Self::has_active_scope(scope) {
                return versions.first().map(|&i| &self.classes[i as usize]);
            }
            return versions
                .iter()
                .copied()
                .map(|ci| (self.class_rank(ci, scope), ci))
                .min()
                .map(|(_, ci)| &self.classes[ci as usize]);
        }
        self.by_fqn.get(fqn).map(|&i| &self.classes[i as usize])
    }

    pub fn lookup_simple(&self, name: &str) -> Vec<&BinaryClass> {
        let scope = current_jar_scope();
        self.lookup_simple_with_scope(name, scope.as_ref())
    }

    pub fn lookup_simple_with_scope(
        &self,
        name: &str,
        scope: Option<&JarScope>,
    ) -> Vec<&BinaryClass> {
        let Some(ids) = self.by_simple_name.get(name) else {
            return Vec::new();
        };
        let mut ids = ids.clone();
        self.order_class_indices(&mut ids, scope);
        ids.into_iter().map(|i| &self.classes[i as usize]).collect()
    }

    pub fn lookup_nested_classes(&self, outer_fqn: &str) -> Vec<&BinaryClass> {
        let scope = current_jar_scope();
        self.lookup_nested_classes_with_scope(outer_fqn, scope.as_ref())
    }

    pub fn lookup_nested_classes_with_scope(
        &self,
        outer_fqn: &str,
        scope: Option<&JarScope>,
    ) -> Vec<&BinaryClass> {
        let Some(ids) = self.nested_by_outer.get(outer_fqn) else {
            return Vec::new();
        };
        let mut ids = ids.clone();
        self.order_class_indices(&mut ids, scope);
        ids.into_iter().map(|i| &self.classes[i as usize]).collect()
    }

    pub fn lookup_package_classes(&self, pkg: &str) -> Vec<&BinaryClass> {
        let scope = current_jar_scope();
        self.lookup_package_classes_with_scope(pkg, scope.as_ref())
    }

    pub fn lookup_package_classes_with_scope(
        &self,
        pkg: &str,
        scope: Option<&JarScope>,
    ) -> Vec<&BinaryClass> {
        let Some(ids) = self.by_package.get(pkg) else {
            return Vec::new();
        };
        let mut ids = ids.clone();
        self.order_class_indices(&mut ids, scope);
        ids.into_iter().map(|i| &self.classes[i as usize]).collect()
    }

    pub fn lookup_package_facade_members(&self, pkg: &str) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_package_facade_members_with_scope(pkg, scope.as_ref())
    }

    pub fn lookup_package_facade_members_with_scope(
        &self,
        pkg: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let Some(pairs) = self.facade_by_package.get(pkg) else {
            return Vec::new();
        };
        self.ordered_facade_pairs(pairs.clone(), scope)
    }

    pub fn lookup_subpackages(&self, pkg_prefix: &str) -> &[Box<str>] {
        if pkg_prefix.is_empty() {
            &self.top_level_packages
        } else {
            self.subpackages
                .get(pkg_prefix)
                .map(|v| v.as_slice())
                .unwrap_or(&[])
        }
    }

    pub fn lookup_facade_extensions_for_receiver(
        &self,
        recv_simple: &str,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_facade_extensions_for_receiver_with_scope(recv_simple, scope.as_ref())
    }

    pub fn lookup_facade_extensions_for_receiver_with_scope(
        &self,
        recv_simple: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let Some(pairs) = self.facade_ext_by_receiver.get(recv_simple) else {
            return Vec::new();
        };
        self.ordered_facade_pairs(pairs.clone(), scope)
    }

    pub fn generic_facade_extensions(&self) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.generic_facade_extensions_with_scope(scope.as_ref())
    }

    pub fn generic_facade_extensions_with_scope(
        &self,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        self.ordered_facade_pairs(self.facade_generic_extensions.clone(), scope)
    }

    pub fn lookup_facade_member(
        &self,
        pkg: &str,
        name: &str,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_facade_member_with_scope(pkg, name, scope.as_ref())
    }

    pub fn lookup_facade_member_with_scope(
        &self,
        pkg: &str,
        name: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let Some(pairs) = self
            .facade_members
            .get(&(pkg.to_string(), name.to_string()))
        else {
            return Vec::new();
        };
        self.ordered_facade_pairs(pairs.clone(), scope)
    }

    /// Arity-aware facade member lookup: prefers a member that accepts `arg_count`
    /// (vararg parameters accept extra arguments) and a non-vararg overload on exact arity.
    pub fn lookup_facade_member_best(
        &self,
        pkg: &str,
        name: &str,
        arg_count: Option<u16>,
    ) -> Option<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_facade_member_best_with_scope(pkg, name, arg_count, scope.as_ref())
    }

    pub fn lookup_facade_member_best_with_scope(
        &self,
        pkg: &str,
        name: &str,
        arg_count: Option<u16>,
        scope: Option<&JarScope>,
    ) -> Option<(&BinaryClass, &BinaryMember)> {
        let ac = arg_count.map(usize::from);
        self.lookup_facade_member_with_scope(pkg, name, scope)
            .into_iter()
            .min_by_key(|(_, m)| {
                let Some(ac) = ac else {
                    return (0u8, 0u8, 0usize);
                };
                let accepts = u8::from(!m.accepts_arg_count(ac));
                let vararg_penalty = match m.vararg_index() {
                    Some(_) if ac > m.param_types().len() => 0,
                    Some(_) => 1,
                    None => 0,
                };
                (accepts, vararg_penalty, m.param_types().len().abs_diff(ac))
            })
    }

    pub fn lookup_facade_by_name(&self, name: &str) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_facade_by_name_with_scope(name, scope.as_ref())
    }

    pub fn lookup_facade_by_name_with_scope(
        &self,
        name: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let Some(pairs) = self.facade_by_name.get(name) else {
            return Vec::new();
        };
        self.ordered_facade_pairs(pairs.clone(), scope)
    }

    /// Look up non-static member extensions (`receiver_type.is_some()`, e.g. `RowScope.weight`,
    /// `BoxScope.align`, `LazyItemScope.animateItem`) declared on `owner_fqn` or any of its
    /// binary supertypes/interfaces.
    pub fn lookup_member_extensions_on(
        &self,
        owner_fqn: &str,
        name: &str,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_member_extensions_on_with_scope(owner_fqn, name, scope.as_ref())
    }

    pub fn lookup_member_extensions_on_with_scope(
        &self,
        owner_fqn: &str,
        name: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let mut out = Vec::new();
        let mut visited = rustc_hash::FxHashSet::default();
        let mut queue = vec![owner_fqn.to_string()];
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            let Some(cls) = self.lookup_fqn_with_scope(&fqn, scope) else {
                continue;
            };
            for mem in &cls.members {
                if &*mem.name == name && mem.receiver_type.is_some() {
                    out.push((cls, mem));
                }
            }
            if let Some(ref sup) = cls.super_fqn {
                queue.push(sup.clone());
            }
            for iface in &cls.interfaces {
                queue.push(iface.clone());
            }
        }
        out
    }

    /// Collect ALL non-static member extensions (`receiver_type.is_some()`) on `owner_fqn`
    /// and its binary supertypes/interfaces (used by autocomplete inside Compose scopes like `RowScope`).
    pub fn lookup_all_member_extensions_on(
        &self,
        owner_fqn: &str,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_all_member_extensions_on_with_scope(owner_fqn, scope.as_ref())
    }

    pub fn lookup_all_member_extensions_on_with_scope(
        &self,
        owner_fqn: &str,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let mut out = Vec::new();
        let mut visited = rustc_hash::FxHashSet::default();
        let mut queue = vec![owner_fqn.to_string()];
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            let Some(cls) = self.lookup_fqn_with_scope(&fqn, scope) else {
                continue;
            };
            for mem in &cls.members {
                // `<init>` sentinels exist only for named-argument resolution (#283); they are
                // not callable extensions and must never surface as completion candidates (#407).
                if mem.receiver_type.is_some() && &*mem.name != HIDDEN_CTOR_MEMBER {
                    out.push((cls, mem));
                }
            }
            if let Some(ref sup) = cls.super_fqn {
                queue.push(sup.clone());
            }
            for iface in &cls.interfaces {
                queue.push(iface.clone());
            }
        }
        out
    }

    /// O(log N + K) prefix lookup over indexed binary classes (excluding synthetic `FileFacade`s).
    pub fn lookup_classes_by_prefix(&self, prefix_lower: &str, limit: usize) -> Vec<&BinaryClass> {
        let scope = current_jar_scope();
        self.lookup_classes_by_prefix_with_scope(prefix_lower, limit, scope.as_ref())
    }

    pub fn lookup_classes_by_prefix_with_scope(
        &self,
        prefix_lower: &str,
        limit: usize,
        scope: Option<&JarScope>,
    ) -> Vec<&BinaryClass> {
        let start = self
            .sorted_classes
            .partition_point(|(k, _)| k.as_ref() < prefix_lower);
        // With a scope installed, collect a bounded superset first so a preferred JAR's
        // duplicate is never cut off before ordering.
        let cap = if Self::has_active_scope(scope) {
            limit.saturating_mul(8).max(limit)
        } else {
            limit
        };
        let mut ids = Vec::new();
        for (k, ci) in &self.sorted_classes[start..] {
            if !k.starts_with(prefix_lower) {
                break;
            }
            ids.push(*ci);
            if ids.len() >= cap {
                break;
            }
        }
        self.order_class_indices(&mut ids, scope);
        ids.truncate(limit);
        ids.into_iter()
            .map(|ci| &self.classes[ci as usize])
            .collect()
    }

    /// O(log N + K) prefix lookup over indexed Kotlin `FileFacade` top-level/extension functions & properties.
    pub fn lookup_facade_by_prefix(
        &self,
        prefix_lower: &str,
        limit: usize,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let scope = current_jar_scope();
        self.lookup_facade_by_prefix_with_scope(prefix_lower, limit, scope.as_ref())
    }

    pub fn lookup_facade_by_prefix_with_scope(
        &self,
        prefix_lower: &str,
        limit: usize,
        scope: Option<&JarScope>,
    ) -> Vec<(&BinaryClass, &BinaryMember)> {
        let start = self
            .sorted_facade_members
            .partition_point(|(k, _, _)| k.as_ref() < prefix_lower);
        let cap = if Self::has_active_scope(scope) {
            limit.saturating_mul(8).max(limit)
        } else {
            limit
        };
        let mut pairs: Vec<(u32, u32)> = Vec::new();
        for (k, ci, mi) in &self.sorted_facade_members[start..] {
            if !k.starts_with(prefix_lower) {
                break;
            }
            pairs.push((*ci, *mi));
            if pairs.len() >= cap {
                break;
            }
        }
        self.order_class_pairs(&mut pairs, scope);
        pairs.truncate(limit);
        pairs
            .into_iter()
            .map(|(ci, mi)| {
                let cls = &self.classes[ci as usize];
                (cls, &cls.members[mi as usize])
            })
            .collect()
    }

    /// Resolve a binary class (and optional member) to a real extracted source file from `sources.jar`
    /// or Android SDK sources, falling back to a generated readable Kotlin stub file on disk.
    pub fn materialize_definition(
        &self,
        cls: &BinaryClass,
        member_name: Option<&str>,
        member_index: Option<usize>,
        cache_dir: &Path,
    ) -> Option<(PathBuf, u32)> {
        // 1. Try real sources JAR
        if let Some(sjar) = self.sources_jar_for(cls) {
            if let Some(res) = extract_from_sources_jar(
                sjar,
                cls,
                member_name,
                member_index,
                cache_dir,
            ) {
                return Some(res);
            }
        }

        // 2. Try Android SDK sources directory (resolve outer class file for nested classes like `AlertDialog.Builder`)
        if let Some(ref sdk_src) = self.android_sources_dir {
            let pkg_path = cls.package.replace('.', "/");
            let outer = outer_class_name(cls);
            let rel_java = if pkg_path.is_empty() {
                format!("{outer}.java")
            } else {
                format!("{pkg_path}/{outer}.java")
            };
            let p = sdk_src.join(&rel_java);
            if p.is_file() {
                if let Some(line) =
                    find_decl_line_in_file(&p, member_name.unwrap_or(&cls.simple_name))
                {
                    return Some((p, line));
                }
            }
        }

        // 3. Fallback: generate clean Kotlin signature stub in `.knav/cache/stubs/`
        let jar_disp = self
            .jar_path_for(cls)
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "<kotlin-builtins>".to_string());
        generate_kotlin_stub(cls, &jar_disp, member_name, member_index, cache_dir)
    }
}

/// Kotlin builtin FQN -> JVM class it is mapped onto at runtime.
const BUILTIN_JVM_COUNTERPARTS: &[(&str, &str)] = &[
    ("kotlin.collections.Iterable", "java.lang.Iterable"),
    ("kotlin.collections.Collection", "java.util.Collection"),
    ("kotlin.collections.List", "java.util.List"),
    ("kotlin.collections.MutableList", "java.util.List"),
    ("kotlin.collections.Set", "java.util.Set"),
    ("kotlin.collections.MutableSet", "java.util.Set"),
    ("kotlin.collections.Map", "java.util.Map"),
    ("kotlin.collections.MutableMap", "java.util.Map"),
    ("kotlin.Throwable", "java.lang.Throwable"),
    ("kotlin.Exception", "java.lang.Exception"),
    ("kotlin.String", "java.lang.String"),
    ("kotlin.CharSequence", "java.lang.CharSequence"),
];

/// Merge the members of real JVM classes (and their supertypes) into the synthetic Kotlin
/// builtin classes that shadow them. A same-named synthetic member with no parameters is
/// replaced by the real signature when one exists (e.g. `Map.get` -> `get(key)`).
fn merge_mapped_jvm_members(classes: &mut [BinaryClass]) {
    let mut by_fqn: FxHashMap<&str, usize> = FxHashMap::default();
    for (i, c) in classes.iter().enumerate() {
        by_fqn.entry(c.fqn.as_str()).or_insert(i);
    }
    let mut additions: Vec<(usize, Vec<BinaryMember>, bool)> = Vec::new();
    for &(kt_fqn, jvm_fqn) in BUILTIN_JVM_COUNTERPARTS {
        let Some(&builtin_idx) = by_fqn.get(kt_fqn) else {
            continue;
        };
        let mut real_members: Vec<BinaryMember> = Vec::new();
        let mut visited = rustc_hash::FxHashSet::default();
        let mut queue = vec![jvm_fqn.to_string()];
        while let Some(fqn) = queue.pop() {
            if !visited.insert(fqn.clone()) {
                continue;
            }
            let Some(&i) = by_fqn.get(fqn.as_str()) else {
                continue;
            };
            let cls = &classes[i];
            real_members.extend(cls.members.iter().cloned());
            if let Some(ref s) = cls.super_fqn {
                queue.push(s.clone());
            }
            queue.extend(cls.interfaces.iter().cloned());
        }
        if !real_members.is_empty() {
            // Kotlin's read-only builtins must never expose the JDK's mutators or static
            // factories: `List<Int>.add(1)` would otherwise resolve. Only Mutable* keeps them.
            let read_only = matches!(
                kt_fqn,
                "kotlin.collections.Iterable"
                    | "kotlin.collections.Collection"
                    | "kotlin.collections.List"
                    | "kotlin.collections.Set"
                    | "kotlin.collections.Map"
            );
            real_members.retain(|m| {
                !m.is_static() && !(read_only && is_jvm_mutator_member(&m.name))
            });
        }
        if !real_members.is_empty() {
            // #323: `kotlin.String`/`kotlin.CharSequence` own their member names in the Kotlin
            // stdlib, and Kotlin parameter names differ from the JDK's (`startIndex`/`endIndex`
            // vs `beginIndex`/`endIndex`). Replacing a placeholder with the JDK signature makes
            // the member win the callee pick by arity and then lose the named argument, so keep
            // the Kotlin declaration and only merge names the synthetic class does not declare.
            let keep_kotlin_owned = matches!(kt_fqn, "kotlin.String" | "kotlin.CharSequence");
            additions.push((builtin_idx, real_members, keep_kotlin_owned));
        }
    }
    drop(by_fqn);
    for (builtin_idx, real_members, keep_kotlin_owned) in additions {
        let cls = &mut classes[builtin_idx];
        // #413: exactly one JDK overload may take over a zero-argument synthetic
        // placeholder - the arity-equal one when it exists, else the shortest. Deciding
        // this per name (not per visited member) keeps `listIterator()` alive when
        // `listIterator(int)` is merged, and is independent of archive visit order.
        let mut placeholder_replacement: FxHashMap<&str, usize> = FxHashMap::default();
        for (i, rm) in real_members.iter().enumerate() {
            if rm.name.starts_with('<') || rm.name.contains('$') {
                continue;
            }
            if !cls
                .members
                .iter()
                .any(|m| m.name == rm.name && m.param_types().is_empty())
            {
                continue;
            }
            let arity = rm.param_types().len();
            let key = (arity != 0, arity);
            match placeholder_replacement.get(rm.name.as_ref()) {
                Some(&best) => {
                    let best_arity = real_members[best].param_types().len();
                    if key < (best_arity != 0, best_arity) {
                        placeholder_replacement.insert(rm.name.as_ref(), i);
                    }
                }
                None => {
                    placeholder_replacement.insert(rm.name.as_ref(), i);
                }
            }
        }
        for (rm_idx, rm) in real_members.iter().enumerate() {
            if rm.name.starts_with('<') || rm.name.contains('$') {
                continue;
            }
            if keep_kotlin_owned && cls.members.iter().any(|m| m.name == rm.name) {
                continue;
            }
            // Replace the synthetic placeholder (same name, no params) with the chosen
            // real signature, but keep every arity/type-distinct JDK overload: `MutableList`
            // needs both `add(element)` and `add(index, element)`, and both
            // `remove(index)` / `remove(element)`.
            let mut handled = false;
            for existing in cls.members.iter_mut().filter(|m| m.name == rm.name) {
                if existing.param_types().is_empty() {
                    if placeholder_replacement.get(rm.name.as_ref()) == Some(&rm_idx) {
                        *existing = rm.clone();
                        handled = true;
                    } else if rm.param_types().is_empty() {
                        // A further zero-argument overload duplicates the placeholder slot.
                        handled = true;
                    }
                    break;
                }
                if existing.param_types().len() == rm.param_types().len()
                    && existing
                        .param_types()
                        .iter()
                        .zip(rm.param_types().iter())
                        .all(|(a, b)| a == b)
                {
                    handled = true;
                    break;
                }
            }
            if !handled {
                cls.members.push(rm.clone());
            }
        }
    }
}

/// JDK methods that mutate a collection/map and therefore must not leak into Kotlin's
/// read-only `List`/`Set`/`Map`/`Collection`/`Iterable` builtins.
fn is_jvm_mutator_member(name: &str) -> bool {
    matches!(
        name,
        "add" | "addAll"
            | "addFirst"
            | "addLast"
            | "remove"
            | "removeFirst"
            | "removeLast"
            | "removeAll"
            | "removeIf"
            | "retainAll"
            | "clear"
            | "set"
            | "sort"
            | "replaceAll"
            | "put"
            | "putAll"
            | "putIfAbsent"
            | "merge"
            | "compute"
            | "computeIfAbsent"
            | "computeIfPresent"
            | "replace"
    )
}

fn jar_cache_path(jar_path: &Path, jar_cache_dir: Option<&Path>) -> Option<PathBuf> {
    jar_cache_dir.map(|d| {
        let mut h = Sha256::new();
        h.update(jar_path.to_string_lossy().as_bytes());
        let hex = format!("{:x}", h.finalize());
        d.join(format!("{}.bin", &hex[..16]))
    })
}

fn read_cached_jar(
    cf: &Path,
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    stamp: JarStamp,
    string_pool: Option<&SharedStringPool>,
) -> Option<CachedJar> {
    let raw = std::fs::read(cf).ok()?;
    let (header, payload) = JarCacheHeader::decode(&raw)?;
    if header.format_version != CACHE_FORMAT_VERSION
        || header.stamp != stamp
        || header.sources_jar != sources_jar.map(|p| path_digest(p))
    {
        return None;
    }
    if !stamp.is_trusted() && header.content_hash != hash_file(jar_path) {
        return None;
    }
    let (payload, rest): (CachedJarPayload, &[u8]) = postcard::take_from_bytes(payload).ok()?;
    if !rest.is_empty() {
        return None;
    }
    let (strings, underlyings, value_classes_fingerprint, cached_classes) = payload;
    let table = match string_pool {
        Some(pool) => intern_table_into_pool(strings, pool),
        None => strings,
    };
    let classes = cached_classes
        .into_iter()
        .map(|c| c.into_binary(&table))
        .collect::<Option<Vec<_>>>()?;
    #[cfg(test)]
    record_cache_read(cf);
    // An empty index is never authoritative: it is indistinguishable from a previously
    // failed archive read, so re-index instead of trusting it.
    if classes.is_empty() {
        return None;
    }
    Some(CachedJar {
        classes,
        underlyings,
        value_classes_fingerprint,
    })
}

/// Deserialized per-JAR cache entry plus the value-class fingerprint it was finalized with.
struct CachedJar {
    classes: Vec<BinaryClass>,
    underlyings: FxHashMap<String, String>,
    value_classes_fingerprint: u64,
}

/// Test-only counter of per-cache-file deserializations, so a regression that reads the
/// same JAR cache twice in one build is caught without timing assertions (#381).
#[cfg(test)]
static CACHE_READ_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

/// The read counter above is process-global, so the tests that clear and inspect it must
/// not interleave with each other: a concurrent `clear_cache_read_counts` wiped another
/// test's counts and made `warm_build_deserializes_each_jar_cache_once` flake.
#[cfg(test)]
static CACHE_READ_COUNT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
fn record_cache_read(cf: &Path) {
    *CACHE_READ_COUNTS
        .lock()
        .unwrap()
        .entry(cf.to_path_buf())
        .or_insert(0) += 1;
}

#[cfg(test)]
fn take_cache_read_count(cf: &Path) -> usize {
    CACHE_READ_COUNTS.lock().unwrap().remove(cf).unwrap_or(0)
}

#[cfg(test)]
fn clear_cache_read_counts() {
    CACHE_READ_COUNTS.lock().unwrap().clear();
}

/// Test-only counter of archive parses, so a regression that re-reads a JAR during the
/// value-class reconciliation pass is caught without timing assertions.
#[cfg(test)]
static JAR_PARSE_COUNTS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, usize>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

#[cfg(test)]
fn record_jar_parse(path: &Path) {
    *JAR_PARSE_COUNTS
        .lock()
        .unwrap()
        .entry(path.to_path_buf())
        .or_insert(0) += 1;
}

#[cfg(test)]
fn take_jar_parse_count(path: &Path) -> usize {
    JAR_PARSE_COUNTS.lock().unwrap().remove(path).unwrap_or(0)
}

#[cfg(test)]
fn clear_jar_parse_counts() {
    JAR_PARSE_COUNTS.lock().unwrap().clear();
}

#[cfg(test)]
fn load_or_index_jar(
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    jar_cache_dir: Option<&Path>,
    value_classes: &FxHashMap<String, String>,
) -> Vec<BinaryClass> {
    let prepared = prepare_jar(jar_path, sources_jar, jar_cache_dir, None);
    let fingerprint = value_classes_fingerprint(value_classes);
    finish_prepared_jar(prepared, jar_path, sources_jar, value_classes, fingerprint)
}

/// A JAR/AAR after its single cache read or single archive parse.
enum PreparedJar {
    /// Missing/unreadable archive.
    Empty,
    /// Warm per-JAR cache: the deserialized classes, validated by format version, stamp
    /// and (when the stamp is untrusted) content hash.
    Cached {
        classes: Vec<BinaryClass>,
        underlyings: FxHashMap<String, String>,
        stamp: JarStamp,
        cache_file: Option<PathBuf>,
        value_classes_fingerprint: u64,
    },
    /// Cold archive: every class was parsed exactly once; finalization (member decoding)
    /// happens after the workspace-wide value-class map is known.
    Parsed {
        stamp: JarStamp,
        cache_file: Option<PathBuf>,
        underlyings: FxHashMap<String, String>,
        entries: Vec<ParsedClassEntry>,
    },
}

fn prepare_jar(
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    jar_cache_dir: Option<&Path>,
    string_pool: Option<&SharedStringPool>,
) -> PreparedJar {
    let Some(stamp) = jar_stamp(jar_path) else {
        return PreparedJar::Empty;
    };
    let cache_file = jar_cache_path(jar_path, jar_cache_dir);
    if let Some(ref cf) = cache_file {
        if let Some(cached) = read_cached_jar(cf, jar_path, sources_jar, stamp, string_pool) {
            return PreparedJar::Cached {
                classes: cached.classes,
                underlyings: cached.underlyings,
                stamp,
                cache_file: Some(cf.clone()),
                value_classes_fingerprint: cached.value_classes_fingerprint,
            };
        }
    }
    match parse_jar_or_aar(jar_path) {
        Some((underlyings, entries)) => PreparedJar::Parsed {
            stamp,
            cache_file,
            underlyings,
            entries,
        },
        None => PreparedJar::Empty,
    }
}

/// A JAR/AAR after its first finalization pass, before the workspace-wide value-class map
/// is fully reconciled.
struct FinalizedJar {
    classes: Vec<BinaryClass>,
    underlyings: FxHashMap<String, String>,
    /// Classes whose overload scoring consulted a value class this archive does not
    /// declare. They are kept as parsed entries (not whole archives) so the
    /// reconciliation pass can re-finalize just these classes against the
    /// workspace-wide map instead of re-reading and re-parsing the archive.
    deferred: Vec<ParsedClassEntry>,
    /// Value-class keys consulted while locally finalizing this archive.
    looked_up: FxHashSet<String>,
    stamp: Option<JarStamp>,
    cache_file: Option<PathBuf>,
    /// Set when `classes` came from the warm per-JAR cache: the value-class fingerprint
    /// they were indexed with.
    cached_fingerprint: Option<u64>,
}

/// Prepare and finalize one archive against its own value-class map, dropping the parsed
/// entries immediately so they never accumulate across archives.
fn finalize_jar_locally(
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    jar_cache_dir: Option<&Path>,
    string_pool: Option<&SharedStringPool>,
) -> FinalizedJar {
    match prepare_jar(jar_path, sources_jar, jar_cache_dir, string_pool) {
        PreparedJar::Empty => FinalizedJar {
            classes: Vec::new(),
            underlyings: FxHashMap::default(),
            deferred: Vec::new(),
            looked_up: FxHashSet::default(),
            stamp: None,
            cache_file: None,
            cached_fingerprint: None,
        },
        PreparedJar::Cached {
            classes,
            underlyings,
            stamp,
            cache_file,
            value_classes_fingerprint,
        } => FinalizedJar {
            classes,
            underlyings,
            deferred: Vec::new(),
            looked_up: FxHashSet::default(),
            stamp: Some(stamp),
            cache_file,
            cached_fingerprint: Some(value_classes_fingerprint),
        },
        PreparedJar::Parsed {
            stamp,
            cache_file,
            underlyings,
            entries,
        } => {
            // `None` uses the archive-local map, which already knows every value class
            // this archive declares. Classes that consult a value class declared by
            // another archive are deferred as parsed entries instead of being finalized
            // twice.
            let mut deferred = Vec::new();
            let (classes, looked_up) = finalize_classes_recording(
                entries,
                &underlyings,
                None,
                Some(&mut deferred),
            );
            FinalizedJar {
                classes,
                underlyings,
                deferred,
                looked_up,
                stamp: Some(stamp),
                cache_file,
                cached_fingerprint: None,
            }
        }
    }
}

/// Value-class underlyings contributed by every archive.
fn collect_finalized_underlyings(finalized: &[FinalizedJar]) -> FxHashMap<String, String> {
    let mut map = FxHashMap::default();
    for jar in finalized {
        map.extend(jar.underlyings.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    map
}

/// Second finalization pass: keep an archive's classes when its first pass produced the
/// same overload scores as the workspace map, otherwise index it once more.
fn reconcile_jar(
    mut jar: FinalizedJar,
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    value_classes: &FxHashMap<String, String>,
    value_classes_fingerprint: u64,
    string_pool: Option<&SharedStringPool>,
) -> FinalizedJar {
    match jar.cached_fingerprint {
        Some(cached) => {
            if cached != value_classes_fingerprint {
                if let Some(stamp) = jar.stamp {
                    // Reconstruct the warm state so the shared finalizer decides whether
                    // to reuse or re-index, and writes the reconciled cache entry.
                    let prepared = PreparedJar::Cached {
                        classes: std::mem::take(&mut jar.classes),
                        underlyings: std::mem::take(&mut jar.underlyings),
                        stamp,
                        cache_file: jar.cache_file.clone(),
                        value_classes_fingerprint: cached,
                    };
                    jar.classes = finish_prepared_jar(
                        prepared,
                        jar_path,
                        sources_jar,
                        value_classes,
                        value_classes_fingerprint,
                    );
                }
            }
        }
        None => {
            if value_classes_equivalent(&jar.looked_up, &jar.underlyings, value_classes) {
                // Same scores as the workspace map, so the local finalization is valid and
                // can be cached under the workspace fingerprint. Deferred classes consulted
                // a value class declared by another archive, so re-finalize only those
                // already-parsed entries against the workspace map.
                if !jar.deferred.is_empty() {
                    let deferred = std::mem::take(&mut jar.deferred);
                    jar.classes.extend(finalize_classes(
                        deferred,
                        &jar.underlyings,
                        Some(value_classes),
                    ));
                }
                if let (Some(stamp), Some(cache_file)) = (jar.stamp, jar.cache_file.as_ref()) {
                    write_cached_jar(
                        cache_file,
                        jar_path,
                        stamp,
                        sources_jar,
                        &jar.underlyings,
                        &jar.classes,
                        value_classes_fingerprint,
                    );
                }
            } else {
                // The archive was readable during the first pass, so its stale classes
                // can be released before re-indexing; keeping them alive would add a
                // whole archive to the peak for no benefit.
                jar.classes = Vec::new();
                jar.deferred = Vec::new();
                match parse_jar_or_aar(jar_path) {
                    Some((underlyings, entries)) => {
                        let classes =
                            finalize_classes(entries, &underlyings, Some(value_classes));
                        if let (Some(stamp), Some(cache_file)) =
                            (jar.stamp, jar.cache_file.as_ref())
                        {
                            write_cached_jar(
                                cache_file,
                                jar_path,
                                stamp,
                                sources_jar,
                                &underlyings,
                                &classes,
                                value_classes_fingerprint,
                            );
                        }
                        jar.classes = classes;
                        jar.underlyings = underlyings;
                    }
                    // The archive disappeared mid-build: serve the last cache entry rather
                    // than dropping the archive's classes from the index.
                    None => {
                        if let (Some(stamp), Some(cache_file)) =
                            (jar.stamp, jar.cache_file.as_ref())
                        {
                            if let Some(cached) = read_cached_jar(
                                cache_file,
                                jar_path,
                                sources_jar,
                                stamp,
                                string_pool,
                            ) {
                                jar.classes = cached.classes;
                                jar.underlyings = cached.underlyings;
                            }
                        }
                    }
                }
            }
        }
    }
    jar
}

/// Whether the keys this archive consulted during local finalization resolve identically
/// in the workspace-wide map. Every chain step is recorded, so an equal lookup for each
/// recorded key means the local and workspace maps produce the same overload scores.
fn value_classes_equivalent(
    looked_up: &FxHashSet<String>,
    local: &FxHashMap<String, String>,
    global: &FxHashMap<String, String>,
) -> bool {
    looked_up
        .iter()
        .all(|key| local.get(key.as_str()) == global.get(key.as_str()))
}

/// Stable fingerprint of the assembled workspace value-class map, independent of hash-map
/// iteration order.
fn value_classes_fingerprint(map: &FxHashMap<String, String>) -> u64 {
    let mut entries: Vec<(&str, &str)> = map
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    entries.sort_unstable();
    let mut h = Sha256::new();
    for (k, v) in entries {
        h.update(k.as_bytes());
        h.update([0]);
        h.update(v.as_bytes());
        h.update([0]);
    }
    let digest = h.finalize();
    u64::from_be_bytes(digest[..8].try_into().unwrap())
}

fn finish_prepared_jar(
    prepared: PreparedJar,
    jar_path: &Path,
    sources_jar: Option<&PathBuf>,
    value_classes: &FxHashMap<String, String>,
    value_classes_fingerprint: u64,
) -> Vec<BinaryClass> {
    match prepared {
        PreparedJar::Empty => Vec::new(),
        PreparedJar::Cached {
            classes,
            underlyings: _,
            stamp,
            cache_file,
            value_classes_fingerprint: cached_fingerprint,
        } => {
            if cached_fingerprint == value_classes_fingerprint {
                return classes;
            }
            // The workspace-wide map changed since this archive was finalized (a JAR that
            // declares a value class was added/removed), so overload selection may be stale.
            // Re-index this archive once with the assembled map; every mismatching JAR is
            // handled in this same parallel pass, so there is exactly one extra round (#406).
            let Some((underlyings, entries)) = parse_jar_or_aar(jar_path) else {
                return classes;
            };
            let classes = finalize_classes(entries, &underlyings, Some(value_classes));
            if let Some(ref cf) = cache_file {
                write_cached_jar(
                    cf,
                    jar_path,
                    stamp,
                    sources_jar,
                    &underlyings,
                    &classes,
                    value_classes_fingerprint,
                );
            }
            classes
        }
        PreparedJar::Parsed {
            stamp,
            cache_file,
            underlyings,
            entries,
        } => {
            let classes = finalize_classes(entries, &underlyings, Some(value_classes));
            if let Some(ref cf) = cache_file {
                write_cached_jar(
                    cf,
                    jar_path,
                    stamp,
                    sources_jar,
                    &underlyings,
                    &classes,
                    value_classes_fingerprint,
                );
            }
            classes
        }
    }
}

fn write_cached_jar(
    cache_file: &Path,
    jar_path: &Path,
    stamp: JarStamp,
    sources_jar: Option<&PathBuf>,
    underlyings: &FxHashMap<String, String>,
    classes: &[BinaryClass],
    value_classes_fingerprint: u64,
) {
    // A failed or empty archive read must never be cached as an authoritative index.
    if classes.is_empty() {
        return;
    }
    let content_hash = if stamp.is_trusted() {
        None
    } else {
        hash_file(jar_path)
    };
    let header = JarCacheHeader {
        format_version: CACHE_FORMAT_VERSION,
        stamp,
        sources_jar: sources_jar.map(|p| path_digest(p)),
        content_hash,
    };
    if let Some(encoded) = encode_cached_jar_payload(underlyings, value_classes_fingerprint, classes)
    {
        let mut bytes = header.encode();
        bytes.extend_from_slice(&encoded);
        // Unique per process so two concurrent knav instances cannot clobber
        // each other's partially written cache entry.
        let tmp = cache_file.with_extension(format!("bin.{}.tmp", std::process::id()));
        if std::fs::write(&tmp, bytes).is_ok() {
            let _ = std::fs::rename(&tmp, cache_file);
        }
    }
}

fn is_indexable_class_entry(name: &str) -> bool {
    // Multi-release JARs carry JDK-version-specific copies under `META-INF/versions/<N>/`.
    // Their class files declare the same internal name as the base class, so indexing them
    // would let ZIP order (META-INF comes first) evict the base class (#315). Android's D8
    // and a JDK 8 runtime ignore these entries too: always prefer the base class.
    !name.starts_with("META-INF/versions/")
        && name.ends_with(".class")
        && !name.ends_with("module-info.class")
        && !name.contains("$$")
        && !is_anonymous_class_name(name)
        && !is_default_impls_class_name(name)
}

/// Parse every indexable class in a JAR/AAR exactly once, returning the value-class
/// underlyings declared by the archive and the intermediate parsed class entries.
fn parse_jar_or_aar(
    path: &Path,
) -> Option<(FxHashMap<String, String>, Vec<ParsedClassEntry>)> {
    #[cfg(test)]
    record_jar_parse(path);
    let file = std::fs::File::open(path).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;

    let mut underlyings: FxHashMap<String, String> = FxHashMap::default();
    let mut entries: Vec<ParsedClassEntry> = Vec::new();

    if path.extension().and_then(|e| e.to_str()) == Some("aar") {
        // AAR wraps `classes.jar` (and occasionally bundled `libs/*.jar`) inside the zip archive
        let jar_names: Vec<String> = (0..archive.len())
            .filter_map(|i| {
                let n = archive.by_index(i).ok()?.name().to_string();
                if n == "classes.jar" || (n.starts_with("libs/") && n.ends_with(".jar")) {
                    Some(n)
                } else {
                    None
                }
            })
            .collect();
        for jname in jar_names {
            let mut inner_bytes = Vec::new();
            if let Ok(mut entry) = archive.by_name(&jname) {
                if entry.read_to_end(&mut inner_bytes).is_ok() {
                    if let Ok(mut inner) = ZipArchive::new(Cursor::new(inner_bytes)) {
                        let (mut u, mut e) = parse_archive_entries(&mut inner);
                        underlyings.extend(u.drain());
                        entries.append(&mut e);
                    }
                }
            }
        }
        return Some((underlyings, entries));
    }

    let (mut u, mut e) = parse_archive_entries(&mut archive);
    underlyings.extend(u.drain());
    entries.append(&mut e);
    Some((underlyings, entries))
}

#[cfg(test)]
fn read_classes_from_zip<R: Read + std::io::Seek>(archive: &mut ZipArchive<R>) -> Vec<BinaryClass> {
    read_classes_from_zip_with_values(archive, None)
}

type ParsedClassEntry = (ParsedClassFile, Option<kotlin_meta::DecodedKotlinClassMeta>);

#[cfg(test)]
fn read_classes_from_zip_with_values<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    shared_value_classes: Option<&FxHashMap<String, String>>,
) -> Vec<BinaryClass> {
    let (value_class_underlyings, parsed_classes) = parse_archive_entries(archive);
    finalize_classes(
        parsed_classes,
        &value_class_underlyings,
        shared_value_classes,
    )
}

/// Parse every indexable class in the archive exactly once, decoding its Kotlin
/// `@Metadata` once and keeping the intermediate entries for finalization.
fn parse_archive_entries<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> (FxHashMap<String, String>, Vec<ParsedClassEntry>) {
    let mut value_class_underlyings: FxHashMap<String, String> = FxHashMap::default();
    let mut parsed_classes: Vec<ParsedClassEntry> = Vec::new();
    let mut buf = Vec::with_capacity(4096);
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        let name = entry.name().to_string();
        if !is_indexable_class_entry(&name) {
            continue;
        }
        buf.clear();
        if entry.read_to_end(&mut buf).is_err() {
            continue;
        }
        let Some(parsed) = parse_class_file(&buf) else {
            continue;
        };
        // Keep public types AND Kotlin multi-file class parts (k=2, 4, 5) which are often package-private
        let is_kotlin_facade_part = parsed
            .kotlin_metadata
            .as_ref()
            .map_or(false, |m| matches!(m.kind, 2 | 4 | 5));
        // Kotlin `$WhenMappings` / `$EntriesMappings` are public but ACC_SYNTHETIC and
        // cannot be referenced from source (#471).
        let retained = ((parsed.access_flags & ACC_PUBLIC) != 0
            && (parsed.access_flags & ACC_SYNTHETIC) == 0)
            || is_kotlin_facade_part;
        if !retained {
            // Still collect value-class underlyings from package-private helpers, but do not
            // pay for a full member decode of a class we are about to discard.
            if let Some(raw) = parsed.kotlin_metadata.as_ref() {
                if let Some(underlying) = kotlin_meta::decode_value_class_underlying(raw) {
                    let fqn = parsed.internal_name.replace('/', ".").replace('$', ".");
                    value_class_underlyings.insert(fqn, underlying);
                }
            }
            continue;
        }
        // Decode exactly once: the unboxed underlying type needed by overload scoring is
        // part of the same decoded metadata that the member loop consumes.
        let kt_meta = parsed
            .kotlin_metadata
            .as_ref()
            .map(kotlin_meta::decode_metadata);
        // Map value-class FQNs to their unboxed underlying Kotlin type so a parameter typed
        // as `Duration` matches its erased JVM `long`/`J` slot during overload scoring.
        if let Some(underlying) = kt_meta.as_ref().and_then(|m| m.value_class_underlying.as_ref()) {
            let fqn = parsed.internal_name.replace('/', ".").replace('$', ".");
            value_class_underlyings.insert(fqn, underlying.clone());
        }
        parsed_classes.push((parsed, kt_meta));
    }
    (value_class_underlyings, parsed_classes)
}

/// Build the public `BinaryClass` index entries from parsed classes. Overload scoring uses
/// the workspace-wide value-class map when supplied (another JAR may declare the value
/// class), falling back to the archive-local map for direct `read_classes_from_zip` callers.
fn finalize_classes(
    parsed_classes: Vec<ParsedClassEntry>,
    value_class_underlyings: &FxHashMap<String, String>,
    shared_value_classes: Option<&FxHashMap<String, String>>,
) -> Vec<BinaryClass> {
    finalize_classes_recording(
        parsed_classes,
        value_class_underlyings,
        shared_value_classes,
        None,
    )
    .0
}

/// Like [`finalize_classes`], but also returns every value-class key the overload scorer
/// consulted (including misses), so a later pass can tell whether a different
/// workspace-wide map would change any score.
fn finalize_classes_recording(
    parsed_classes: Vec<ParsedClassEntry>,
    value_class_underlyings: &FxHashMap<String, String>,
    shared_value_classes: Option<&FxHashMap<String, String>>,
    mut deferred: Option<&mut Vec<ParsedClassEntry>>,
) -> (Vec<BinaryClass>, FxHashSet<String>) {
    let mut out = Vec::new();
    let mut all_looked_up: FxHashSet<String> = FxHashSet::default();
    let value_classes = shared_value_classes.unwrap_or(value_class_underlyings);

    // A member's generic `Signature` may reference type parameters declared by an
    // enclosing class (`Outer<T>.Inner.get(): T`), so precompute the archive's
    // `internal_name -> type parameter names` map once (#470).
    let mut archive_type_params: FxHashMap<String, Vec<String>> = FxHashMap::default();
    for (parsed, kt_meta) in &parsed_classes {
        let tps = kt_meta
            .as_ref()
            .map(|m| m.type_params.clone())
            .unwrap_or_else(|| parsed.type_params.clone());
        if !tps.is_empty() {
            archive_type_params.insert(parsed.internal_name.clone(), tps);
        }
    }

    for (parsed, kt_meta) in parsed_classes {
        // Per-class lookup log: if this class consults a value class the archive does not
        // declare, keep the parsed entry instead of its finalized form so the
        // reconciliation pass can re-finalize just this class against the workspace map.
        let mut looked_up: FxHashSet<String> = FxHashSet::default();
        // Split package BEFORE converting `$` nested-class separators into `.`
        // so `androidx/compose/ui/Modifier$Companion` keeps package `androidx.compose.ui`!
        let (package, class_part) = match parsed.internal_name.rsplit_once('/') {
            Some((p, c)) => (p.replace('/', "."), c),
            None => (String::new(), parsed.internal_name.as_str()),
        };
        let simple_name = class_part
            .rsplit('$')
            .next()
            .unwrap_or(class_part)
            .to_string();
        let fqn = if package.is_empty() {
            class_part.replace('$', ".")
        } else {
            format!("{package}.{}", class_part.replace('$', "."))
        };


        // Multi-file facade classes (k=4, e.g. `FlowKt`) only contain synthetic JVM forwarders without
        // Kotlin protobuf metadata; keep them as regular `Class` (for explicit Java `FlowKt.foo` calls)
        // while `k=2` (FileFacade) and `k=5` (MultifileClassPart, e.g. `FlowKt__ShareKt`) populate
        // `FileFacade` indices with full receiver types, generics, and suspend/composable metadata!
        let kind = if kt_meta.as_ref().map_or(false, |m| m.is_file_facade) {
            BinaryClassKind::FileFacade
        } else if kt_meta
            .as_ref()
            .map_or(false, |m| m.is_object || m.is_companion)
        {
            BinaryClassKind::Object
        } else if (parsed.access_flags & ACC_ANNOTATION) != 0 {
            BinaryClassKind::Annotation
        } else if (parsed.access_flags & ACC_INTERFACE) != 0 {
            BinaryClassKind::Interface
        } else if (parsed.access_flags & ACC_ENUM) != 0 {
            BinaryClassKind::Enum
        } else {
            BinaryClassKind::Class
        };

        let super_fqn = parsed
            .super_name
            .as_deref()
            .filter(|&s| s != "java/lang/Object")
            .map(map_jvm_internal_to_binary_fqn);
        let interfaces: Vec<String> = parsed
            .interfaces
            .iter()
            .map(|s| map_jvm_internal_to_binary_fqn(s))
            .collect();

        // `@Metadata` is authoritative for generic parameters; the class-level generic
        // `Signature` attribute (JVMS 4.7.9.1) is the only source for JVM-only classes.
        let type_params = match kt_meta.as_ref() {
            Some(km) => km.type_params.clone(),
            None => parsed.type_params.clone(),
        };
        // Extend the signature scope with the type parameters of every enclosing class
        // on the `$` chain, outermost last (#470).
        let mut type_param_scope = type_params.clone();
        let mut enclosing = parsed.internal_name.as_str();
        while let Some((outer, _)) = enclosing.rsplit_once('$') {
            if let Some(outer_tps) = archive_type_params.get(outer) {
                for tp in outer_tps {
                    if !type_param_scope.contains(tp) {
                        type_param_scope.push(tp.clone());
                    }
                }
            }
            enclosing = outer;
        }

        let mut members = Vec::new();

        // Build overload-preserving lookup from Kotlin metadata to enrich receiver types, return types & suspend flags.
        // Index functions by BOTH Kotlin source name and `@JvmName` (`jvm_name`) so `@JvmName`-renamed functions
        // and mangled value-class overloads match deterministically (#9), and filter non-public properties (#11)!
        let mut kt_func_map: FxHashMap<String, Vec<(usize, &kotlin_meta::DecodedKotlinFunction)>> =
            FxHashMap::default();
        let mut kt_prop_map: FxHashMap<String, Vec<&kotlin_meta::DecodedKotlinProperty>> =
            FxHashMap::default();
        let mut used_kt_funcs: rustc_hash::FxHashSet<usize> = rustc_hash::FxHashSet::default();
        if let Some(ref km) = kt_meta {
            for (fi, f) in km.functions.iter().enumerate() {
                kt_func_map.entry(f.name.clone()).or_default().push((fi, f));
                if let Some(ref jn) = f.jvm_name {
                    if jn != &f.name {
                        kt_func_map.entry(jn.clone()).or_default().push((fi, f));
                    }
                    let clean_jn = strip_kotlin_mangle(jn);
                    if clean_jn != jn && clean_jn != f.name {
                        kt_func_map
                            .entry(clean_jn.to_string())
                            .or_default()
                            .push((fi, f));
                    }
                }
            }
            for p in &km.properties {
                let visible =
                    p.is_public || (kind != BinaryClassKind::FileFacade && p.is_protected);
                if visible {
                    kt_prop_map.entry(p.name.clone()).or_default().push(p);
                }
            }
        }

        let mut jvm_ctors: Vec<Vec<BinaryParam>> = Vec::new();

        // Methods
        for m in &parsed.methods {
            let is_protected = (m.access_flags & ACC_PROTECTED) != 0;
            if (m.access_flags & (ACC_PUBLIC | ACC_PROTECTED)) == 0
                || (m.access_flags & ACC_SYNTHETIC) != 0
            {
                continue;
            }
            if m.name == "<init>" {
                // Collect visible JVM constructors as fallback for Java / Android SDK classes (#32)
                if !m.descriptor.contains("DefaultConstructorMarker") {
                    let (mut cparams, _) = parse_method_descriptor(&m.descriptor);
                    // A non-static inner class's JVM constructor starts with its enclosing
                    // instance, which is not a source-level parameter (#471).
                    if let Some((enclosing, _)) = parsed.internal_name.rsplit_once('$') {
                        let enclosing_ty = map_jvm_internal_to_kotlin(enclosing);
                        if cparams.first() == Some(&enclosing_ty) {
                            cparams.remove(0);
                        }
                    }
                    jvm_ctors.push(
                        cparams
                            .into_iter()
                            .map(|ty| BinaryParam {
                                name: String::new(),
                                ty,
                                has_default: false,
                                is_vararg: false,
                            })
                            .collect(),
                    );
                }
                continue;
            }
            if m.name.contains('$') {
                continue;
            }
            let clean_name = strip_kotlin_mangle(&m.name);
            let (mut params, mut ret) = parse_method_descriptor(&m.descriptor);
            let is_static = (m.access_flags & ACC_STATIC) != 0;
            // Without Kotlin metadata the generic `Signature` attribute (JVMS 4.7.9.1) is
            // the only place generic parameter/return types survive. Trust it only when
            // every type variable is a class type parameter and the erased descriptor has
            // no synthetic Compose/continuation parameters, whose trimming keys off the
            // erased spelling.
            if kt_meta.is_none()
                && !m
                    .descriptor
                    .contains("Landroidx/compose/runtime/Composer;")
                && !params
                    .iter()
                    .any(|p| p.ends_with("kotlin.coroutines.Continuation"))
            {
                if let Some((sig_params, sig_ret)) = m
                    .signature
                    .as_deref()
                    .and_then(|s| classfile::method_signature_to_kotlin_in_scope(s, &type_param_scope))
                {
                    if sig_params.len() == params.len() {
                        params = sig_params;
                        ret = sig_ret;
                    }
                }
            }

            let has_continuation = params
                .last()
                .map_or(false, |p| p.ends_with("kotlin.coroutines.Continuation"));
            if has_continuation {
                params.pop();
            }

            // Score Kotlin metadata overloads by:
            //   (exact_jvm_sig, arity_diff, recv_rank, param_type_mismatch, already_used)
            // so same-arity overloads (`Modifier.padding(all: Dp)` vs `padding(paddingValues: PaddingValues)`,
            // `kotlin.math.max(Int, Int)` vs `(Long, Long)` / `(Double, Double)`) and `@JvmName` methods
            // match their exact metadata entry without ever collapsing! (#9)
            let is_composable = m.descriptor.contains("Landroidx/compose/runtime/Composer;");
            let user_jvm_params = if is_composable {
                params
                    .iter()
                    .position(|p| p == "androidx.compose.runtime.Composer")
                    .unwrap_or(params.len())
            } else {
                params.len()
            };
            let mut overload_cands: Vec<(usize, &kotlin_meta::DecodedKotlinFunction)> = Vec::new();
            if let Some(list) = kt_func_map.get(&m.name) {
                overload_cands.extend(list.iter().copied());
            }
            if clean_name != m.name {
                if let Some(list) = kt_func_map.get(clean_name) {
                    for &(fi, f) in list {
                        if !overload_cands.iter().any(|&(efi, _)| efi == fi) {
                            overload_cands.push((fi, f));
                        }
                    }
                }
            }
            let kt_match = {
                overload_cands
                    .into_iter()
                    .min_by_key(|&(fi, f)| {
                        let (a, b, c, d, e) = kotlin_overload_score_with(
                            f,
                            &m.name,
                            &m.descriptor,
                            &params,
                            user_jvm_params,
                            used_kt_funcs.contains(&fi),
                            value_classes,
                            &mut looked_up,
                        );
                        (a, b, c, d, e, fi)
                    })
            };
            if let Some((fi, _)) = kt_match {
                used_kt_funcs.insert(fi);
            }
            let kt_info = kt_match.map(|(_, f)| f);

            let is_suspend = kt_info.map_or(false, |k| k.is_suspend) || has_continuation;
            let receiver_type = kt_info.and_then(|k| k.receiver_type.clone());
            // Strip trailing synthetic Compose `(Composer, Int...)` bytecode params
            if is_composable {
                if let Some(comp_idx) = params
                    .iter()
                    .position(|p| p == "androidx.compose.runtime.Composer")
                {
                    params.truncate(comp_idx);
                }
            }
            // Context receivers/parameters are implicit at Kotlin call sites; the JVM
            // passes them first, so drop them before receiver/parameter alignment.
            let context_arity = kt_info.map_or(0, |k| k.context_arity());
            for _ in 0..context_arity.min(params.len()) {
                params.remove(0);
            }
            // When Kotlin metadata marks an extension function (static OR member), params[0] in JVM bytecode IS the receiver
            let jvm_first_param = params.first().cloned();
            if receiver_type.is_some() && !params.is_empty() {
                params.remove(0);
            }

            // Prefer decoded Kotlin `@Metadata` ValueParameters (preserves parameter names,
            // default-arg flags, and inline/value-class types like `Dp`, `Color`, `TextUnit`!)
            let mut param_names = Vec::new();
            let mut param_defaults = Vec::new();
            let mut vararg_mask = 0u64;
            if let Some(kf) = kt_info {
                if kf.params.len() == kf.param_count && (!kf.params.is_empty() || params.is_empty())
                {
                    let mut kt_types = Vec::with_capacity(kf.params.len());
                    for (i, kp) in kf.params.iter().enumerate() {
                        param_names.push(kp.name.clone());
                        param_defaults.push(kp.has_default);
                        if kp.is_vararg && i < 64 {
                            vararg_mask |= 1u64 << i;
                        }
                        let ty = kp
                            .ty
                            .clone()
                            .or_else(|| params.get(i).cloned())
                            .unwrap_or_else(|| "Any".to_string());
                        kt_types.push(ty);
                    }
                    params = kt_types;
                }
            }

            // JVM `ACC_VARARGS` is the authoritative vararg marker (some Kotlin metadata versions
            // omit `vararg_element_type`), so normalize the last parameter to `vararg <element>`.
            if (m.access_flags & ACC_VARARGS) != 0 && !params.is_empty() {
                let vi = params.len() - 1;
                if vi < 64 {
                    vararg_mask |= 1u64 << vi;
                    if let Some(elem) = vararg_element_type(&params[vi]) {
                        params[vi] = elem;
                    }
                }
            }

            let return_type = kt_info
                .and_then(|k| k.return_type.clone())
                .unwrap_or_else(|| ret.clone());

            // Use Kotlin source name when matched via `@JvmName` (`sumOfInt` -> `sumOf`)
            let member_name = kt_info
                .filter(|kf| {
                    kf.jvm_name.as_deref() == Some(m.name.as_str()) && kf.name != clean_name
                })
                .map(|kf| kf.name.as_str())
                .unwrap_or(clean_name);

            let context_types = kt_info
                .map(|k| decoded_context_types(&k.context_receiver_types, &k.context_params))
                .unwrap_or_default();
            let mut member = BinaryMember::new(
                member_name,
                true,
                is_static,
                is_suspend,
                is_composable,
                false,
                false,
                receiver_type.clone(),
                params,
                param_names,
                &param_defaults,
                return_type.clone(),
            )
            .with_vararg_mask(vararg_mask)
            .with_context_receiver_types(&context_types)
            .with_type_params(kt_info.map_or(&[][..], |k| &k.type_params))
            .with_type_param_decls(kt_info.map_or(&[][..], |k| &k.type_param_decls))
            .with_protected(is_protected || kt_info.map_or(false, |k| k.is_protected))
            .with_deprecated(kt_info.map_or(m.is_deprecated, |k| k.is_deprecated || m.is_deprecated));
            // Record concrete implementations (Java 8+ interface `default` methods and
            // non-abstract class methods) so `Implement missing members` never stubs them (#80).
            if (m.access_flags & classfile::ACC_ABSTRACT) == 0 && !is_static {
                member.flags |= MEMBER_IS_DEFAULT;
            }
            members.push(member);

            // For Kotlin FileFacades (*Kt), extension/top-level properties like `Int.dp`, `Double.dp`,
            // `Float.dp`, `WindowInsets.safeDrawing`, or `ViewModel.viewModelScope` compile to static
            // getters `getDp(int)` / `getSafeDrawing(WindowInsets$Companion, Composer, int)` / etc.
            // When Kotlin metadata is present, ONLY synthesize properties declared in `kt_prop_map`
            // and NEVER fabricate a `Composer` receiver on top-level `@Composable val` properties!
            if kind == BinaryClassKind::FileFacade && is_static {
                if let Some(prop_name) = jvm_getter_to_kotlin_prop(clean_name) {
                    let first_simple = jvm_first_param.as_deref().map(erased_simple_name);
                    let kt_prop = kt_prop_map.get(&prop_name).and_then(|overloads| {
                        overloads
                            .iter()
                            .copied()
                            .find(|p| match (&p.receiver_type, first_simple) {
                                (Some(rt), Some(fs)) => {
                                    let rs = erased_simple_name(rt);
                                    rs == fs
                                        || (rs.len() == 1
                                            && rs.chars().all(|c| c.is_ascii_uppercase())
                                            && matches!(fs, "Object" | "Any"))
                                }
                                (None, None) => true,
                                (None, Some("Composer")) => true,
                                _ => false,
                            })
                            .or_else(|| overloads.first().copied())
                    });
                    let allow_synth = kt_prop.is_some() || kt_meta.is_none();
                    if allow_synth {
                        let prop_recv = if let Some(kp) = kt_prop {
                            kp.receiver_type.clone()
                        } else {
                            receiver_type.or_else(|| {
                                jvm_first_param.filter(|p| p != "androidx.compose.runtime.Composer")
                            })
                        };
                        let prop_ret = kt_prop
                            .and_then(|p| p.return_type.clone())
                            .unwrap_or(return_type);
                        let prop_context = kt_prop
                            .map(|p| {
                                decoded_context_types(
                                    &p.context_receiver_types,
                                    &p.context_params,
                                )
                            })
                            .unwrap_or_default();
                        let already = members.iter().any(|existing| {
                            &*existing.name == prop_name
                                && !existing.is_method()
                                && existing.receiver_type.as_deref() == prop_recv.as_deref()
                        });
                        if !already {
                            members.push(
                                BinaryMember::new(
                                    prop_name,
                                    false,
                                    true,
                                    false,
                                    is_composable,
                                    kt_prop.map_or(false, |p| p.is_var),
                                    false,
                                    prop_recv,
                                    Vec::new(),
                                    Vec::new(),
                                    &[],
                                    prop_ret,
                                )
                                .with_context_receiver_types(&prop_context)
                                .with_deprecated(kt_prop.map_or(false, |p| p.is_deprecated)),
                            );
                        }
                    }
                }
            }
        }

        // Reified/inline-only Kotlin functions are emitted as *private* JVM methods with no
        // public forwarder in the facade class (e.g. `kotlin.test.assertFailsWith`, `assertIs`,
        // `enumValues`). `@Metadata` still describes them, so materialize every metadata function
        // that has no public JVM counterpart, without duplicating already-indexed methods (#40).
        if let Some(ref km) = kt_meta {
            for (fi, kf) in km.functions.iter().enumerate() {
                if used_kt_funcs.contains(&fi) || kf.name.contains('$') || kf.name.starts_with('<') {
                    continue;
                }
                // Only public API (or protected members, never file-facade functions) may be
                // materialized: private/internal implementation helpers are not callable.
                if !(kf.is_public
                    || (kind != BinaryClassKind::FileFacade && kf.is_protected))
                {
                    continue;
                }
                let jvm_name = kf.jvm_name.as_deref().unwrap_or(&kf.name);
                let expected_arity = kf.param_count
                    + usize::from(kf.receiver_type.is_some())
                    + kf.context_arity();
                let jvm_method = parsed.methods.iter().find(|m| {
                    if m.name != jvm_name && strip_kotlin_mangle(&m.name) != kf.name {
                        return false;
                    }
                    if let Some(sig) = kf.jvm_desc.as_deref() {
                        if m.descriptor != sig {
                            return false;
                        }
                    }
                    let (ps, _) = parse_method_descriptor(&m.descriptor);
                    let arity = ps
                        .iter()
                        .filter(|p| !p.ends_with("kotlin.coroutines.Continuation"))
                        .count();
                    arity == expected_arity
                });
                let Some(jm) = jvm_method else { continue };
                // A public non-synthetic JVM method is indexed by the loop above already; a public
                // *synthetic* one (inline/reified stdlib functions like `filterIsInstance`) is not,
                // because that loop skips ACC_SYNTHETIC. Bridges are compiler artifacts, not API.
                if (jm.access_flags & ACC_PUBLIC) != 0 && (jm.access_flags & ACC_SYNTHETIC) == 0 {
                    continue;
                }
                if (jm.access_flags & 0x0040) != 0 {
                    // ACC_BRIDGE
                    continue;
                }
                // Reified inline functions are generic by construction. Requiring an undeclared
                // type variable keeps private non-generic implementation helpers out of the index
                // while still materializing `assertFailsWith<T>`, `assertIs<T>`, `enumValues<T>`.
                // A non-generic `inline` function (`@InlineOnly`, e.g. `Appendable.appendLine`) is
                // public API too and has no JVM forwarder, so `isInline` also admits it (#159).
                let mut sig_parts: Vec<&str> = Vec::new();
                if let Some(r) = kf.receiver_type.as_deref() {
                    sig_parts.push(r);
                }
                sig_parts.extend(kf.params.iter().filter_map(|p| p.ty.as_deref()));
                if let Some(r) = kf.return_type.as_deref() {
                    sig_parts.push(r);
                }
                // Generic by construction (reified inline functions always are): either the
                // function declares type parameters, or its signature mentions a type variable
                // inherited from the enclosing generic scope.
                if kf.type_params.is_empty()
                    && !kf.is_inline
                    && collect_stub_type_params(&sig_parts, &kf.type_params).is_empty()
                {
                    continue;
                }
                let param_types: Vec<String> = kf
                    .params
                    .iter()
                    .map(|p| p.ty.clone().unwrap_or_else(|| "Any".to_string()))
                    .collect();
                let param_names: Vec<String> =
                    kf.params.iter().map(|p| p.name.clone()).collect();
                let param_defaults: Vec<bool> =
                    kf.params.iter().map(|p| p.has_default).collect();
                // Never emit a second member for a Kotlin signature we already indexed.
                if members.iter().any(|m| {
                    &*m.name == kf.name
                        && m.receiver_type.as_deref() == kf.receiver_type.as_deref()
                        && m.param_types().len() == param_types.len()
                        && m.param_types().iter().zip(param_types.iter()).all(|(a, b)| {
                            &**a == b.as_str() || erased_simple_name(a) == erased_simple_name(b)
                        })
                }) {
                    continue;
                }
                members.push(BinaryMember::new(
                    kf.name.clone(),
                    true,
                    (jm.access_flags & ACC_STATIC) != 0,
                    kf.is_suspend,
                    false,
                    false,
                    false,
                    kf.receiver_type.clone(),
                    param_types,
                    param_names,
                    &param_defaults,
                    kf.return_type.clone().unwrap_or_else(|| "Any".to_string()),
                )
                .with_context_receiver_types(&decoded_context_types(
                    &kf.context_receiver_types,
                    &kf.context_params,
                ))
                .with_type_params(&kf.type_params)
                .with_type_param_decls(&kf.type_param_decls)
                .with_deprecated(kf.is_deprecated));
            }
        }

        // Fields
        for f in &parsed.fields {
            if (f.access_flags & (ACC_PUBLIC | ACC_PROTECTED)) == 0 || f.name.contains('$') {
                continue;
            }
            let field_ty = jvm_member_type(
                &f.descriptor,
                f.signature.as_deref(),
                kt_meta.is_none(),
                &type_param_scope,
            );
            members.push(
                BinaryMember::new(
                    f.name.clone(),
                    false,
                    (f.access_flags & ACC_STATIC) != 0,
                    false,
                    false,
                    (f.access_flags & ACC_FINAL) == 0,
                    (f.access_flags & ACC_ENUM) != 0,
                    None,
                    Vec::new(),
                    Vec::new(),
                    &[],
                    field_ty,
                )
                .with_protected((f.access_flags & ACC_PROTECTED) != 0)
                .with_deprecated(
                    f.is_deprecated
                        || kt_prop_map
                            .get(&f.name)
                            .map_or(false, |ps| ps.iter().any(|p| p.is_deprecated)),
                ),
            );
        }

        // Also include public/protected Kotlin metadata properties from FileFacade / Class / Object
        // that only have getters in bytecode — strictly filtering private/internal properties (#11)!
        if let Some(ref km) = kt_meta {
            for p in &km.properties {
                let visible =
                    p.is_public || (kind != BinaryClassKind::FileFacade && p.is_protected);
                if !visible {
                    continue;
                }
                if !members.iter().any(|m| {
                    &*m.name == p.name
                        && !m.is_method()
                        && m.receiver_type.as_deref() == p.receiver_type.as_deref()
                }) {
                    let cap = capitalize_first(&p.name);
                    let getter = format!("get{cap}");
                    let is_composable_prop = members.iter().any(|m| {
                        m.is_method()
                            && m.is_composable()
                            && (&*m.name == getter || &*m.name == p.name)
                    });
                    members.push(
                        BinaryMember::new(
                            p.name.clone(),
                            false,
                            kind == BinaryClassKind::FileFacade,
                            false,
                            is_composable_prop,
                            p.is_var,
                            false,
                            p.receiver_type.clone(),
                            Vec::new(),
                            Vec::new(),
                            &[],
                            p.return_type.clone().unwrap_or_else(|| "Any".to_string()),
                        )
                        .with_context_receiver_types(&decoded_context_types(
                            &p.context_receiver_types,
                            &p.context_params,
                        ))
                        .with_protected(p.is_protected)
                        .with_deprecated(p.is_deprecated),
                    );
                }
            }
        }

        let ctor_params = select_ktor_params(kt_meta.as_ref(), jvm_ctors);

        let typealiases = kt_meta
            .as_ref()
            .map(|km| {
                km.typealiases
                    .iter()
                    .filter(|ta| ta.is_public)
                    .map(|ta| BinaryTypeAlias {
                        name: ta.name.clone(),
                        target: ta.expanded_type.clone(),
                        type_params: ta.type_params.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        members.extend(hidden_ctor_members(kt_meta.as_ref(), &fqn));

        if let Some(deferred) = deferred.as_deref_mut() {
            let needs_workspace_map = looked_up
                .iter()
                .any(|k| !value_class_underlyings.contains_key(k.as_str()));
            if needs_workspace_map {
                deferred.push((parsed, kt_meta));
                continue;
            }
        }
        all_looked_up.extend(looked_up);

        out.push(BinaryClass {
            fqn,
            simple_name,
            package,
            kind,
            super_fqn,
            interfaces,
            members,
            ctor_params,
            type_params,
            type_param_decls: kt_meta
                .as_ref()
                .map(|m| m.type_param_decls.clone())
                .unwrap_or_else(|| parsed.type_param_decls.clone()),
            typealiases,
            value_class_underlying: kt_meta
                .as_ref()
                .and_then(|m| m.value_class_underlying.as_deref())
                .map(Arc::from),
            is_deprecated: parsed.is_deprecated
                || kt_meta.as_ref().map_or(false, |m| m.is_deprecated),
            jar_id: BUILTIN_JAR_ID,
        });
    }

    // Deduplicate the heavily repeated member type/name strings (`Unit`, `Int`, `String`,
    // `Modifier`, `Composer`, parameter names, ...) inside this JAR before handing the
    // classes back to the parallel collector, keeping the cold-index peak footprint low.
    intern_member_strings(&mut out);

    (out, all_looked_up)
}

/// Deduplicate `BinaryMember` strings via reference-counted interning.
///
/// A typical Android/Compose classpath has ~700k parameters but only tens of thousands
/// of distinct type spellings, so sharing one `Arc<str>` per distinct spelling removes
/// millions of duplicate heap allocations without changing any lookup semantics.
/// Build the callable constructor signatures from `@Metadata` (#283).
///
/// Only `PUBLIC` constructors are exposed; the primary constructor (no `IS_SECONDARY`)
/// comes first. When metadata has no public constructor (e.g. `FileTreeWalk`, whose
/// constructors are marked private/internal) the public JVM `<init>` fallback is kept.
fn decoded_context_types(
    receiver_types: &[String],
    context_params: &[kotlin_meta::DecodedKotlinParam],
) -> Vec<String> {
    // Kotlin 2.2 encodes one context element in both views (`context_receiver_type` and
    // `context_parameter`); the receiver view is the canonical spelling. Older metadata has
    // only one of the two, so fall back to the parameter types when the receiver list is empty.
    if !receiver_types.is_empty() {
        return receiver_types.to_vec();
    }
    context_params
        .iter()
        .filter_map(|p| p.ty.clone())
        .collect()
}

fn select_ktor_params(
    km: Option<&kotlin_meta::DecodedKotlinClassMeta>,
    jvm_ctors: Vec<Vec<BinaryParam>>,
) -> Vec<Vec<BinaryParam>> {
    let mut ctors: Vec<(bool, Vec<BinaryParam>)> = km
        .map(|km| {
            km.constructors
                .iter()
                .filter(|c| c.is_public())
                .map(|c| {
                    (
                        c.is_secondary(),
                        c.params
                            .iter()
                            .map(|p| BinaryParam {
                                name: p.name.clone(),
                                ty: p.ty.clone().unwrap_or_else(|| "Any".to_string()),
                                has_default: p.has_default,
                                is_vararg: p.is_vararg,
                            })
                            .collect(),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    // Stable: keeps the metadata order within primary and secondary groups.
    ctors.sort_by_key(|(secondary, _)| *secondary);
    let mut out: Vec<Vec<BinaryParam>> = ctors.into_iter().map(|(_, p)| p).collect();
    if out.is_empty() {
        out = jvm_ctors;
    }
    out
}

/// Resolution-only sentinel member name carrying the parameters of a non-public
/// `@Metadata` constructor (#283).
///
/// `BinaryClass::ctor_params` deliberately contains only *callable* constructors so
/// completion / signature help / hover / stubs never offer an inaccessible signature. Resolution
/// still has to bind named arguments at call sites that legally reach an `internal`/`protected`
/// constructor (friend paths, same module, `super(...)`), so every non-public constructor is also
/// recorded as a member named `<init>` with an extension receiver. Display paths either match a
/// real source name (never `<init>`) or skip receiver-typed members, so it stays invisible.
pub const HIDDEN_CTOR_MEMBER: &str = "<init>";

fn hidden_ctor_members(
    km: Option<&kotlin_meta::DecodedKotlinClassMeta>,
    owner_fqn: &str,
) -> Vec<BinaryMember> {
    let Some(km) = km else {
        return Vec::new();
    };
    km.constructors
        .iter()
        // A zero-parameter constructor has no named arguments to resolve, and an empty
        // hidden member could surface as an annotation attribute in member listings.
        .filter(|c| !c.is_public() && !c.params.is_empty())
        .map(|c| {
            let mut vararg_mask = 0u64;
            let defaults: Vec<bool> = c
                .params
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    if p.is_vararg && i < 64 {
                        vararg_mask |= 1u64 << i;
                    }
                    p.has_default
                })
                .collect();
            BinaryMember::new(
                HIDDEN_CTOR_MEMBER,
                true,
                false,
                false,
                false,
                false,
                false,
                Some(owner_fqn.to_string()),
                c.params
                    .iter()
                    .map(|p| p.ty.clone().unwrap_or_else(|| "Any".to_string()))
                    .collect(),
                c.params.iter().map(|p| p.name.clone()).collect(),
                &defaults,
                "Unit",
            )
            .with_vararg_mask(vararg_mask)
            .with_protected(c.is_protected())
        })
        .collect()
}

fn intern_member_strings(classes: &mut [BinaryClass]) {
    let mut pool: FxHashMap<Arc<str>, Arc<str>> = FxHashMap::default();
    fn intern(pool: &mut FxHashMap<Arc<str>, Arc<str>>, s: &mut Arc<str>) {
        match pool.get(s.as_ref()) {
            Some(existing) => *s = existing.clone(),
            None => {
                pool.insert(s.clone(), s.clone());
            }
        }
    }
    for cls in classes {
        for m in &mut cls.members {
            intern(&mut pool, &mut m.name);
            intern(&mut pool, &mut m.return_type);
            if let Some(tps) = &mut m.type_params {
                for tp in tps.iter_mut() {
                    intern(&mut pool, tp);
                }
            }
            for ctx in m.context_receiver_types.iter_mut() {
                intern(&mut pool, ctx);
            }
            if let Some(recv) = &mut m.receiver_type {
                intern(&mut pool, recv);
            }
            if let Some(params) = &mut m.params {
                for ty in params.types.iter_mut() {
                    intern(&mut pool, ty);
                }
                for name in params.names.iter_mut() {
                    intern(&mut pool, name);
                }
            }
        }
    }
}

fn erased_simple_name(ty: &str) -> &str {
    let no_generic = ty.split('<').next().unwrap_or(ty);
    let clean = no_generic.trim().trim_end_matches('?');
    clean.rsplit('.').next().unwrap_or(clean)
}

fn is_single_type_param(s: &str) -> bool {
    s.len() == 1 && s.chars().all(|c| c.is_ascii_uppercase())
}

fn erased_full_name(ty: &str) -> &str {
    let no_generic = ty.split('<').next().unwrap_or(ty);
    no_generic.trim().trim_end_matches('?')
}

/// Generic `Signature` when trustworthy, else the erased descriptor (JVMS 4.7.9.1).
/// `metadata_absent` is the only case where the signature adds information, and
/// `type_param_scope` keeps an unbound type variable from leaking into a member type.
fn jvm_member_type(
    descriptor: &str,
    signature: Option<&str>,
    metadata_absent: bool,
    type_param_scope: &[String],
) -> String {
    if metadata_absent {
        if let Some(ty) = signature
            .and_then(|s| classfile::signature_to_kotlin_in_scope(s, type_param_scope))
        {
            return ty;
        }
    }
    jvm_descriptor_to_kotlin(descriptor)
}

fn kotlin_recv_matches_jvm_param_direct(kt_recv: &str, jvm_param: &str) -> bool {
    let rs = erased_simple_name(kt_recv);
    let fs = erased_simple_name(jvm_param);
    if rs == fs {
        return true;
    }
    if is_single_type_param(rs) && matches!(fs, "Object" | "Any") {
        return true;
    }
    false
}

/// Match a Kotlin receiver/parameter type against its erased JVM type, unboxing value classes
/// (`kotlin.time.Duration` -> `long`, `kotlin.UInt` -> `int`, `Dp` -> `float`) (#284).
fn kotlin_recv_matches_jvm_param(
    kt_recv: &str,
    jvm_param: &str,
    value_classes: &FxHashMap<String, String>,
    looked_up: &mut FxHashSet<String>,
) -> bool {
    if kotlin_recv_matches_jvm_param_direct(kt_recv, jvm_param) {
        return true;
    }
    let mut cur = erased_full_name(kt_recv);
    for _ in 0..8 {
        // Record every key the scorer consults (hit or miss) so a later pass can tell
        // whether a different workspace-wide map would change the result.
        looked_up.insert(cur.to_string());
        let Some(underlying) = value_classes.get(cur) else {
            break;
        };
        if kotlin_recv_matches_jvm_param_direct(underlying, jvm_param) {
            return true;
        }
        cur = erased_full_name(underlying);
    }
    false
}

fn is_jvm_array_type(jvm_param: &str) -> bool {
    jvm_param.starts_with("Array<")
        || matches!(
            jvm_param,
            "IntArray"
                | "LongArray"
                | "ShortArray"
                | "ByteArray"
                | "FloatArray"
                | "DoubleArray"
                | "BooleanArray"
                | "CharArray"
        )
}

/// Recover the Kotlin element type of a `vararg` parameter from its JVM array type.
fn vararg_element_type(array_ty: &str) -> Option<String> {
    let t = array_ty.trim();
    if let Some(rest) = t.strip_prefix("Array<").or_else(|| t.strip_prefix("kotlin.Array<")) {
        let inner = rest.strip_suffix('>')?.trim();
        let inner = inner.strip_prefix("out ").unwrap_or(inner).trim();
        if !inner.is_empty() {
            return Some(inner.to_string());
        }
        return None;
    }
    // Primitive JVM arrays (`int...` -> `IntArray`) when `@Metadata` omits `vararg_element_type`.
    let elem = match t {
        "IntArray" => "kotlin.Int",
        "LongArray" => "kotlin.Long",
        "ShortArray" => "kotlin.Short",
        "ByteArray" => "kotlin.Byte",
        "FloatArray" => "kotlin.Float",
        "DoubleArray" => "kotlin.Double",
        "BooleanArray" => "kotlin.Boolean",
        "CharArray" => "kotlin.Char",
        _ => return None,
    };
    Some(elem.to_string())
}

fn kotlin_param_matches_jvm_param(
    kt_ty: &str,
    jvm_param: &str,
    value_classes: &FxHashMap<String, String>,
    looked_up: &mut FxHashSet<String>,
) -> bool {
    if kotlin_recv_matches_jvm_param(kt_ty, jvm_param, value_classes, looked_up) {
        return true;
    }
    // Function / extension-lambda types erase to `kotlin.jvm.functions.FunctionN` on JVM
    if kt_ty.contains(" -> ") && jvm_param.contains("Function") {
        return true;
    }
    // Generic array `Array<...>` vs JVM `Array<...>`
    if kt_ty.starts_with("kotlin.Array") && jvm_param.starts_with("Array<") {
        return true;
    }
    false
}

/// Deterministically score a `@Metadata` function against a JVM method.
///
/// Key order: `(jvm_signature_rank, arity_diff, receiver_rank, param_type_mismatches, already_used)`.
/// A plain metadata entry (no `JvmMethodSignature`) whose name matches must NOT lose to a sibling
/// that merely shares the JVM descriptor or the JVM name without one (#128); exact
/// `(jvm_name, jvm_desc)` still wins (#9).
fn kotlin_overload_score_with(
    f: &kotlin_meta::DecodedKotlinFunction,
    jvm_name: &str,
    jvm_desc: &str,
    jvm_params: &[String],
    user_jvm_params: usize,
    already_used: bool,
    value_classes: &FxHashMap<String, String>,
    looked_up: &mut FxHashSet<String>,
) -> (u8, usize, u8, usize, u8) {
    let jvm_signature_rank: u8 = match (f.jvm_name.as_deref(), f.jvm_desc.as_deref()) {
        // Explicit signature that matches the JVM method exactly (including @JvmName).
        (Some(jn), Some(jd)) if jn == jvm_name && jd == jvm_desc => 0,
        // Explicit JVM name match without a descriptor (mangled value-class methods and
        // `@JvmName` siblings usually carry only the name): no stronger than a plain name
        // match, so parameter types decide instead of erasing the plain sibling (#128).
        (Some(jn), None) if jn == jvm_name => 1,
        // Plain metadata entry: name matches, no explicit signature.
        (None, None) if f.name == jvm_name => 1,
        // Only the descriptor matches: weaker than a plain name match, decided by param types.
        (_, Some(jd)) if jd == jvm_desc => 1,
        // Only the JVM name matches but the descriptor differs.
        (Some(jn), Some(_)) if jn == jvm_name => 1,
        _ => 2,
    };

    let has_recv = f.receiver_type.is_some();
    let context_arity = f.context_arity();
    let expected_jvm = f.param_count + usize::from(has_recv) + context_arity;
    let arity_diff = expected_jvm.abs_diff(user_jvm_params);
    let recv_rank: u8 = match (&f.receiver_type, jvm_params.get(context_arity)) {
        (Some(rt), Some(fp)) => {
            if kotlin_recv_matches_jvm_param(rt, fp, value_classes, looked_up) {
                0
            } else if is_single_type_param(erased_simple_name(rt)) {
                1
            } else {
                3
            }
        }
        (None, _) => 2,
        _ => 4,
    };
    let offset = context_arity + usize::from(has_recv);
    let jvm_val_params = &jvm_params[offset.min(user_jvm_params)..user_jvm_params];
    let param_mismatches: usize = f
        .params
        .iter()
        .zip(jvm_val_params.iter())
        .filter(|(kp, jp)| {
            // A vararg parameter is an array on the JVM (`vararg xs: Int` -> `int[]`/`IntArray`).
            if kp.is_vararg && is_jvm_array_type(jp) {
                return false;
            }
            kp.ty
                .as_deref()
                .map_or(false, |kt| {
                    !kotlin_param_matches_jvm_param(kt, jp, value_classes, looked_up)
                })
        })
        .count();
    (
        jvm_signature_rank,
        arity_diff,
        recv_rank,
        param_mismatches,
        u8::from(already_used),
    )
}

#[cfg(test)]
fn kotlin_overload_score(
    f: &kotlin_meta::DecodedKotlinFunction,
    jvm_name: &str,
    jvm_desc: &str,
    jvm_params: &[String],
    user_jvm_params: usize,
    already_used: bool,
) -> (u8, usize, u8, usize, u8) {
    kotlin_overload_score_with(
        f,
        jvm_name,
        jvm_desc,
        jvm_params,
        user_jvm_params,
        already_used,
        &FxHashMap::default(),
        &mut FxHashSet::default(),
    )
}

fn map_jvm_fqn_to_kotlin(fqn: &str) -> String {
    match fqn {
        "java.lang.Object" => "kotlin.Any".to_string(),
        "java.lang.String" => "kotlin.String".to_string(),
        "java.lang.CharSequence" => "kotlin.CharSequence".to_string(),
        "java.lang.Throwable" => "kotlin.Throwable".to_string(),
        "java.lang.Boolean" => "kotlin.Boolean".to_string(),
        "java.lang.Comparable" => "kotlin.Comparable".to_string(),
        "java.lang.Iterable" => "kotlin.collections.Iterable".to_string(),
        "java.util.Collection" => "kotlin.collections.Collection".to_string(),
        "java.util.List" => "kotlin.collections.List".to_string(),
        "java.util.Set" => "kotlin.collections.Set".to_string(),
        "java.util.Map" => "kotlin.collections.Map".to_string(),
        other => other.to_string(),
    }
}

fn is_anonymous_class_name(name: &str) -> bool {
    for part in name.trim_end_matches(".class").split('$').skip(1) {
        if part.chars().all(|c| c.is_ascii_digit()) {
            return true;
        }
    }
    false
}

/// Kotlin's `Foo$DefaultImpls` companion holds interface default-method bridges and is
/// never a user-visible nested type (17 of them in kotlin-stdlib alone).
fn is_default_impls_class_name(name: &str) -> bool {
    name.trim_end_matches(".class")
        .split('$')
        .skip(1)
        .any(|part| part == "DefaultImpls")
}

fn strip_kotlin_mangle(name: &str) -> &str {
    // Kotlin mangles value-class params with `-<7-char-base64url>` suffix, where the 7-char hash
    // itself may contain `-` (e.g. `verticalGradient-8A-3gB4`).
    let bytes = name.as_bytes();
    if bytes.len() > 8 && bytes[bytes.len() - 8] == b'-' {
        let suffix = &bytes[bytes.len() - 7..];
        if suffix
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return &name[..bytes.len() - 8];
        }
    }
    name
}

fn rel_class_name(cls: &BinaryClass) -> &str {
    if cls.package.is_empty() {
        &cls.fqn
    } else {
        cls.fqn
            .strip_prefix(&cls.package)
            .and_then(|s| s.strip_prefix('.'))
            .unwrap_or(&cls.simple_name)
    }
}

fn outer_class_name(cls: &BinaryClass) -> &str {
    rel_class_name(cls)
        .split('.')
        .next()
        .unwrap_or(&cls.simple_name)
}

fn jvm_getter_to_kotlin_prop(method_name: &str) -> Option<String> {
    if let Some(rest) = method_name.strip_prefix("get") {
        let mut chars = rest.chars();
        let first = chars.next()?;
        if !first.is_ascii_uppercase() {
            return None;
        }
        return Some(format!("{}{}", first.to_ascii_lowercase(), chars.as_str()));
    }
    if let Some(rest) = method_name.strip_prefix("is") {
        let first = rest.chars().next()?;
        if first.is_ascii_uppercase() {
            // Kotlin boolean properties named `isFoo` have JVM getter `isFoo()` (keeping the `is` prefix!)
            return Some(method_name.to_string());
        }
    }
    None
}

fn capitalize_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn extract_from_sources_jar(
    sjar: &Path,
    cls: &BinaryClass,
    member_name: Option<&str>,
    member_index: Option<usize>,
    cache_dir: &Path,
) -> Option<(PathBuf, u32)> {
    let file = std::fs::File::open(sjar).ok()?;
    let mut archive = ZipArchive::new(file).ok()?;

    let pkg_path = cls.package.replace('.', "/");
    let pkg_prefix = if pkg_path.is_empty() {
        String::new()
    } else {
        format!("{pkg_path}/")
    };
    let outer = outer_class_name(cls);
    let stem = outer.strip_suffix("Kt").unwrap_or(outer);

    // Candidate entry paths inside sources JAR (preferring outer class file for nested/Companion classes!)
    let mut candidates = vec![
        format!("{pkg_prefix}{outer}.kt"),
        format!("{pkg_prefix}{stem}.kt"),
        format!("{pkg_prefix}{outer}.java"),
        format!("{pkg_prefix}{}.kt", cls.simple_name),
        format!("{pkg_prefix}{}.java", cls.simple_name),
    ];
    // k=5 multi-file facade part: `CollectionsKt___CollectionsKt` lives in `_Collections.kt`.
    if let Some((_, part)) = outer.split_once("__") {
        let part_stem = part.strip_suffix("Kt").unwrap_or(part);
        candidates.push(format!("{pkg_prefix}{part_stem}.kt"));
        candidates.push(format!(
            "{pkg_prefix}{}.kt",
            part_stem.trim_start_matches('_')
        ));
    }

    let target = member_name.unwrap_or(&cls.simple_name);
    // `member_index` identifies one overload; its ordinal among same-named members is the
    // only source-level identity we can match textually (#448).
    let overload_ordinal = member_index.and_then(|mi| {
        let selected = cls.members.get(mi)?;
        Some(
            cls.members[..mi]
                .iter()
                .filter(|m| m.name == selected.name)
                .count(),
        )
    });

    let mut matched: Option<(String, String, u32)> = None;
    for c in &candidates {
        if let Ok(mut entry) = archive.by_name(c) {
            let mut content = String::new();
            if entry.read_to_string(&mut content).is_ok() {
                if let Some(line) = find_decl_line_in_str(&content, target, overload_ordinal) {
                    matched = Some((c.clone(), content, line));
                    break;
                }
            }
        }
    }

    // Fallback scan for multi-platform prefixes like `commonMain/kotlin/pkg/Foo.kt`
    if matched.is_none() {
        let mut suffixes = vec![
            format!("/{stem}.kt"),
            format!("/{outer}.kt"),
            format!("/{outer}.java"),
        ];
        // k=5 multi-file part (`CollectionsKt___CollectionsKt` -> `_Collections.kt`): the KMP
        // source root is a prefix, so the exact-path candidates above never match (#120).
        if let Some((_, part)) = outer.split_once("__") {
            let part_stem = part.strip_suffix("Kt").unwrap_or(part);
            suffixes.push(format!("/{part_stem}.kt"));
            let trimmed = part_stem.trim_start_matches('_');
            if trimmed != part_stem && !trimmed.is_empty() {
                suffixes.push(format!("/{trimmed}.kt"));
            }
            suffixes.push(format!("/{part}.kt"));
        }
        let pkg_guard = format!("/{pkg_path}/");
        for i in 0..archive.len() {
            let Ok(mut entry) = archive.by_index(i) else {
                continue;
            };
            let name = entry.name().to_string();
            let pkg_ok = pkg_path.is_empty()
                || name.contains(&pkg_guard)
                || name.starts_with(&format!("{pkg_path}/"));
            if !pkg_ok || !suffixes.iter().any(|s| name.ends_with(s.as_str())) {
                continue;
            }
            let mut content = String::new();
            if entry.read_to_string(&mut content).is_ok() {
                if let Some(line) = find_decl_line_in_str(&content, target, overload_ordinal) {
                    matched = Some((name, content, line));
                    break;
                }
            }
        }
    }

    let (entry_name, content, line) = matched?;
    // Guard against Zip Slip (`..` or absolute paths inside untrusted JARs)
    let safe_rel = sanitize_zip_rel_path(&entry_name)?;

    // Namespace extracted source files by a hash of `sjar` plus its current stamp, so a
    // sources JAR replaced in place (mavenLocal/SNAPSHOT) refreshes instead of staying stale.
    let mut h = Sha256::new();
    h.update(sjar.to_string_lossy().as_bytes());
    let jar_hash = format!("{:x}", h.finalize());
    let (len, mtime_tag, ctime_tag, inode_tag) = sources_jar_stamp_key(sjar);
    let out_dir = cache_dir.join("sources").join(format!(
        "{}-{len:x}-{mtime_tag:x}-{ctime_tag:x}-{inode_tag:x}",
        &jar_hash[..12]
    ));
    let out_path = out_dir.join(&safe_rel);
    write_if_changed(&out_path, &content).ok()?;
    Some((out_path, line))
}

/// Namespace key for extracted sources: length plus mtime/ctime/inode when the filesystem
/// timestamp is trustworthy, otherwise a content hash. Keying on mtime alone let a same-length
/// replacement with a restored mtime reuse stale extracted source (#448).
fn sources_jar_stamp_key(path: &Path) -> (u64, u128, u128, u64) {
    let Ok(meta) = std::fs::metadata(path) else {
        return (0, 0, 0, 0);
    };
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
    #[cfg(unix)]
    let trusted = {
        use std::os::unix::fs::MetadataExt;
        meta.ctime() != 0
            && meta.ino() != 0
            && mtime.is_some_and(|d| d.subsec_nanos() != 0)
    };
    #[cfg(not(unix))]
    let trusted = false;
    if trusted {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let ctime = (meta.ctime().max(0) as u128) * 1_000_000_000
                + meta.ctime_nsec().max(0) as u128;
            return (
                meta.len(),
                mtime.map(|d| d.as_nanos()).unwrap_or(0),
                ctime,
                meta.ino(),
            );
        }
    }
    (
        meta.len(),
        hash_file(path)
            .map(|h| u128::from_be_bytes(h[..16].try_into().unwrap()))
            .unwrap_or(0),
        0,
        0,
    )
}

/// Write `content` atomically, but only when it differs from the existing file. A failed
/// write must surface as an error: callers must never hand the LSP a path to a missing or
/// truncated file (#448).
fn write_if_changed(path: &Path, content: &str) -> std::io::Result<()> {
    if let Ok(existing) = std::fs::read_to_string(path) {
        if existing == content {
            return Ok(());
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

fn sanitize_zip_rel_path(entry: &str) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for comp in Path::new(entry).components() {
        match comp {
            std::path::Component::Normal(p) => clean.push(p),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    if clean.as_os_str().is_empty() {
        None
    } else {
        Some(clean)
    }
}

fn generate_kotlin_stub(
    cls: &BinaryClass,
    jar_display: &str,
    member_name: Option<&str>,
    member_index: Option<usize>,
    cache_dir: &Path,
) -> Option<(PathBuf, u32)> {
    let stub_dir = cache_dir.join("stubs").join(cls.package.replace('.', "/"));
    let stub_file_stem = rel_class_name(cls).replace('.', "$");
    let stub_path = stub_dir.join(format!("{stub_file_stem}.kt"));

    let mut sb = String::new();
    sb.push_str("// Generated decompiled signature stub by knav\n");
    sb.push_str(&format!("// Source JAR: {jar_display}\n"));
    if !cls.package.is_empty() {
        sb.push_str(&format!("package {}\n\n", cls.package));
    }

    let kw = match cls.kind {
        BinaryClassKind::Interface => "interface",
        BinaryClassKind::Enum => "enum class",
        BinaryClassKind::Annotation => "annotation class",
        BinaryClassKind::Object => "object",
        BinaryClassKind::FileFacade | BinaryClassKind::Class => {
            if cls.value_class_underlying.is_some() {
                "value class"
            } else {
                "class"
            }
        }
    };

    if cls.kind != BinaryClassKind::FileFacade {
        let tps = format_type_params(if cls.type_param_decls.is_empty() {
            &cls.type_params
        } else {
            &cls.type_param_decls
        });
        sb.push_str(&format!("{kw} {}{tps}", cls.simple_name));
        if let Some(ctor) = cls.ctor_params.iter().find(|c| !c.is_empty()) {
            let ps = ctor
                .iter()
                .map(|p| {
                    let ty = format_binary_type_display(&p.ty);
                    let def = if p.has_default { " = ..." } else { "" };
                    let va = if p.is_vararg { "vararg " } else { "" };
                    format!("{va}{}: {ty}{def}", p.name)
                })
                .collect::<Vec<_>>()
                .join(", ");
            sb.push_str(&format!("({ps})"));
        }
        let mut supers = Vec::new();
        if let Some(ref s) = cls.super_fqn {
            supers.push(s.as_str());
        }
        for i in &cls.interfaces {
            supers.push(i.as_str());
        }
        if !supers.is_empty() {
            sb.push_str(" : ");
            sb.push_str(&supers.join(", "));
        }
        sb.push_str(" {\n");
    }

    let indent = if cls.kind == BinaryClassKind::FileFacade {
        ""
    } else {
        "    "
    };

    let mut target_line = 0u32;
    let mut cur_line = sb.lines().count() as u32;

    for (mi, m) in cls.members.iter().enumerate() {
        // Resolution-only non-public constructor parameters are never part of a stub (#283).
        if &*m.name == HIDDEN_CTOR_MEMBER {
            continue;
        }
        // Preserve overload identity (#256): prefer the exact selected member index, falling
        // back to the first same-named member only for name-only targets.
        let selected = match member_index {
            Some(want) => mi == want,
            None => member_name == Some(&*m.name) && target_line == 0,
        };
        if selected && target_line == 0 {
            target_line = cur_line;
        }
        if m.is_method() {
            let susp = if m.is_suspend() { "suspend " } else { "" };
            let recv = m
                .receiver_type
                .as_deref()
                .map(|r| format!("{r}."))
                .unwrap_or_default();
            // Declare every type variable the signature uses but the class does not own,
            // so stubs stay valid Kotlin (`fun <R> CharSequence.map(...): List<R>`). Prefer the
            // names declared by `@Metadata` (they may be `Elem`/`Key`, not just `T`/`T1`), then
            // fall back to scraping the rendered signature for JVM-descriptor-only members.
            let mut sig_parts: Vec<&str> = Vec::new();
            if let Some(r) = m.receiver_type.as_deref() {
                sig_parts.push(r);
            }
            sig_parts.extend(m.param_types().iter().map(|t| &**t));
            sig_parts.push(&m.return_type);
            let mut fn_tps: Vec<String> = m
                .type_param_decls()
                .iter()
                .map(|t| t.to_string())
                .filter(|t| {
                    let bare = type_param_bare_name(t);
                    !cls.type_params.iter().any(|c| c == bare)
                })
                .collect();
            if fn_tps.is_empty() {
                fn_tps = m
                    .type_params()
                    .iter()
                    .filter(|t| !cls.type_params.iter().any(|c| c.as_str() == &***t))
                    .map(|t| t.to_string())
                    .collect();
            }
            for tp in collect_stub_type_params(&sig_parts, &cls.type_params) {
                if !fn_tps.iter().any(|d| type_param_bare_name(d) == tp) {
                    fn_tps.push(tp);
                }
            }
            let tps = format_type_params(&fn_tps);
            let tps_prefix = if tps.is_empty() {
                String::new()
            } else {
                format!("{tps} ")
            };
            sb.push_str(&format!(
                "{indent}{susp}fun {tps_prefix}{recv}{}({}): {}\n",
                m.name,
                m.format_params(),
                m.return_type
            ));
        } else {
            let recv = m
                .receiver_type
                .as_deref()
                .map(|r| format!("{r}."))
                .unwrap_or_default();
            let mutkw = if m.is_mutable() { "var" } else { "val" };
            sb.push_str(&format!(
                "{indent}{mutkw} {recv}{}: {}\n",
                m.name, m.return_type
            ));
        }
        cur_line += 1;
    }

    if cls.kind != BinaryClassKind::FileFacade {
        sb.push_str("}\n");
    }

    write_if_changed(&stub_path, &sb).ok()?;
    let line = if target_line > 0 {
        Some(target_line)
    } else {
        find_decl_line_in_str(&sb, member_name.unwrap_or(&cls.simple_name), None)
    };
    line.map(|line| (stub_path, line))
}

fn format_type_params(tps: &[String]) -> String {
    if tps.is_empty() {
        String::new()
    } else {
        format!("<{}>", tps.join(", "))
    }
}

/// Bare type-variable name of a declaration (`reified out T : Box<Int>` -> `T`).
fn type_param_bare_name(decl: &str) -> &str {
    let mut rest = decl.trim();
    for prefix in ["reified ", "in ", "out "] {
        if let Some(r) = rest.strip_prefix(prefix) {
            rest = r;
        }
    }
    rest.split(':').next().unwrap_or(rest).trim()
}

/// Type-variable heuristic for stub rendering: a single uppercase letter (`T`, `R`, `K`)
/// or an uppercase letter followed by digits (`T1`).
fn is_stub_type_var(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if !bytes.first().map_or(false, |b| b.is_ascii_uppercase()) {
        return false;
    }
    tok.len() == 1 || tok[1..].bytes().all(|b| b.is_ascii_digit())
}

/// Collect undeclared type variables from rendered signature fragments in first-use order.
fn collect_stub_type_params(sig_parts: &[&str], declared: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in sig_parts {
        let mut token = String::new();
        for ch in part.chars().chain(std::iter::once(' ')) {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                token.push(ch);
                continue;
            }
            if !token.is_empty() {
                if is_stub_type_var(&token)
                    && !declared.iter().any(|d| d == &token)
                    && !out.contains(&token)
                {
                    out.push(token.clone());
                }
                token.clear();
            }
        }
    }
    out
}

fn find_decl_line_in_file(path: &Path, symbol: &str) -> Option<u32> {
    let content = std::fs::read_to_string(path).ok()?;
    find_decl_line_in_str(&content, symbol, None)
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Score one occurrence of `symbol` on a source line: `0` Kotlin declaration, `1` Java/JVM
/// declaration, `2` any other occurrence (call, use, ...). `None` when the token is absent
/// or embedded in a longer identifier (`Foo` must not match `FooBar`).
fn symbol_match_score(line: &str, symbol: &str) -> Option<u8> {
    let trimmed = line.trim_start();
    if trimmed.starts_with("//") || trimmed.starts_with('*') || trimmed.starts_with("/*") {
        return None;
    }
    let mut best: Option<u8> = None;
    let mut from = 0usize;
    while let Some(rel) = line[from..].find(symbol) {
        let pos = from + rel;
        from = pos + symbol.len();
        let before = &line[..pos];
        let after = &line[pos + symbol.len()..];
        if after.chars().next().is_some_and(is_ident_char)
            || before.chars().next_back().is_some_and(is_ident_char)
        {
            continue;
        }
        let words: Vec<&str> = before
            .split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|w| !w.is_empty())
            .collect();
        let kotlin_decl = words.iter().any(|w| {
            matches!(
                *w,
                "fun" | "class" | "interface" | "object" | "val" | "var" | "typealias"
            )
        });
        let score = if kotlin_decl {
            0
        } else {
            let first = trimmed.split_whitespace().next().unwrap_or("");
            let control = matches!(
                first,
                "return" | "if" | "while" | "for" | "switch" | "throw" | "else" | "case"
                    | "assert" | "new"
            );
            let prefix = before.trim_end();
            let next = after.chars().next();
            let jvm_decl = !control
                && !prefix.is_empty()
                && !prefix.ends_with('.')
                && !prefix.contains('=')
                && (matches!(next, Some('(') | Some(';') | Some('=') | Some(':'))
                    || matches!(next, Some(c) if c.is_whitespace()));
            if jvm_decl { 1 } else { 2 }
        };
        if best.map_or(true, |b| score < b) {
            best = Some(score);
        }
        if best == Some(0) {
            break;
        }
    }
    best
}

/// Return the source line declaring `symbol`. Declarations are preferred over calls/uses,
/// and `overload_ordinal` selects among same-named declarations (#448).
fn find_decl_line_in_str(
    content: &str,
    symbol: &str,
    overload_ordinal: Option<usize>,
) -> Option<u32> {
    let mut declarations = Vec::new();
    let mut occurrences = Vec::new();
    for (idx, line) in content.lines().enumerate() {
        match symbol_match_score(line, symbol) {
            Some(0) | Some(1) => declarations.push(idx as u32),
            Some(_) => occurrences.push(idx as u32),
            None => {}
        }
    }
    if !declarations.is_empty() {
        let ordinal = overload_ordinal.unwrap_or(0);
        return Some(
            declarations
                .get(ordinal)
                .copied()
                .unwrap_or(declarations[0]),
        );
    }
    occurrences.first().copied()
}

/// Seed Kotlin compiler built-in types & core stdlib extension/top-level functions
/// (which live in `.kotlin_builtins` rather than regular `.class` files).
fn builtin_kotlin_classes() -> Vec<BinaryClass> {
    let mk_mem = |name: &str, is_method: bool, ret: &str| {
        BinaryMember::new(
            name,
            is_method,
            false,
            false,
            false,
            false,
            false,
            None,
            Vec::new(),
            Vec::new(),
            &[],
            ret,
        )
    };
    let mk_mem_params = |name: &str, ret: &str, params: &[(&str, &str)]| {
        BinaryMember::new(
            name,
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            params.iter().map(|(_, t)| t.to_string()).collect(),
            params.iter().map(|(n, _)| n.to_string()).collect(),
            &[],
            ret,
        )
    };
    let mk_class_ext = |pkg: &str,
                        simple: &str,
                        kind: BinaryClassKind,
                        super_fqn: Option<&str>,
                        interfaces: &[&str],
                        members: Vec<BinaryMember>| BinaryClass {
        fqn: format!("{pkg}.{simple}"),
        simple_name: simple.to_string(),
        package: pkg.to_string(),
        kind,
        value_class_underlying: None,
        super_fqn: match super_fqn {
            Some(s) => Some(s.to_string()),
            None if simple == "Any" => None,
            None => Some("kotlin.Any".to_string()),
        },
        interfaces: interfaces.iter().map(|s| s.to_string()).collect(),
        members,
        ctor_params: Vec::new(),
        type_params: Vec::new(),
        type_param_decls: Vec::new(),
        typealiases: Vec::new(),
        jar_id: BUILTIN_JAR_ID,
        is_deprecated: false,
    };
    let mk_class =
        |pkg: &str, simple: &str, kind: BinaryClassKind, members: Vec<BinaryMember>| {
            mk_class_ext(pkg, simple, kind, None, &[], members)
        };

    let any_members = vec![
        mk_mem_params("equals", "Boolean", &[("other", "Any?")]),
        mk_mem("hashCode", true, "Int"),
        mk_mem("toString", true, "String"),
        mk_mem("let", true, "Any"),
        mk_mem("apply", true, "Any"),
        mk_mem("also", true, "Any"),
        mk_mem("run", true, "Any"),
        mk_mem("takeIf", true, "Any?"),
        mk_mem("takeUnless", true, "Any?"),
    ];

    // Keep exactly one member per name: `lookup_member_in_binary_type` selects the first
    // name match, so duplicates only add noise and memory.
    let dedup_members = |mems: Vec<BinaryMember>| -> Vec<BinaryMember> {
        let mut seen = rustc_hash::FxHashSet::default();
        mems.into_iter()
            .filter(|m| seen.insert(m.name.to_string()))
            .collect()
    };

    let iterable_members = vec![
        mk_mem("iterator", true, "Iterator"),
        mk_mem("forEach", true, "Unit"),
        mk_mem("forEachIndexed", true, "Unit"),
        mk_mem("map", true, "List"),
        mk_mem("mapNotNull", true, "List"),
        mk_mem("mapIndexed", true, "List"),
        mk_mem("flatMap", true, "List"),
        mk_mem("filter", true, "List"),
        mk_mem("filterNot", true, "List"),
        mk_mem("filterNotNull", true, "List"),
        mk_mem("any", true, "Boolean"),
        mk_mem("all", true, "Boolean"),
        mk_mem("none", true, "Boolean"),
        mk_mem("find", true, "Any?"),
        mk_mem("findLast", true, "Any?"),
        mk_mem("count", true, "Int"),
        mk_mem("sumOf", true, "Int"),
        mk_mem("sortedBy", true, "List"),
        mk_mem("sortedByDescending", true, "List"),
        mk_mem("sorted", true, "List"),
        mk_mem("sortedDescending", true, "List"),
        mk_mem("distinct", true, "List"),
        mk_mem("distinctBy", true, "List"),
        mk_mem("toList", true, "List"),
        mk_mem("toSet", true, "Set"),
        mk_mem("toMutableList", true, "MutableList"),
        mk_mem("joinToString", true, "String"),
        mk_mem("associateBy", true, "Map"),
        mk_mem("groupBy", true, "Map"),
        mk_mem("first", true, "Any"),
        mk_mem("firstOrNull", true, "Any?"),
        mk_mem("last", true, "Any"),
        mk_mem("lastOrNull", true, "Any?"),
        mk_mem("single", true, "Any"),
        mk_mem("singleOrNull", true, "Any?"),
        mk_mem("elementAt", true, "Any"),
        mk_mem("elementAtOrNull", true, "Any?"),
        mk_mem("indexOf", true, "Int"),
        mk_mem("reduce", true, "Any"),
        mk_mem("fold", true, "Any"),
        mk_mem("maxOrNull", true, "Any?"),
        mk_mem("minOrNull", true, "Any?"),
        mk_mem("maxOf", true, "Any"),
        mk_mem("minOf", true, "Any"),
        mk_mem("chunked", true, "List"),
        mk_mem("windowed", true, "List"),
        mk_mem("zip", true, "List"),
        mk_mem("withIndex", true, "Iterable"),
        mk_mem("asSequence", true, "Sequence"),
        mk_mem("take", true, "List"),
        mk_mem("drop", true, "List"),
        mk_mem("takeWhile", true, "List"),
        mk_mem("dropWhile", true, "List"),
        mk_mem("reversed", true, "List"),
        mk_mem("partition", true, "Pair"),
        mk_mem("requireNoNulls", true, "Iterable"),
    ];

    let collection_members = dedup_members(
        iterable_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem("size", false, "Int"),
                mk_mem("isEmpty", true, "Boolean"),
                mk_mem("isNotEmpty", true, "Boolean"),
                mk_mem_params("contains", "Boolean", &[("element", "Any?")]),
                mk_mem_params("containsAll", "Boolean", &[("elements", "Collection<Any?>")]),
                mk_mem("orEmpty", true, "Collection"),
            ])
            .collect(),
    );

    let list_members = dedup_members(
        collection_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem_params("get", "Any", &[("index", "Int")]),
                mk_mem_params("getOrNull", "Any?", &[("index", "Int")]),
                mk_mem_params("getOrElse", "Any", &[("index", "Int"), ("defaultValue", "() -> Any")]),
                mk_mem_params("lastIndexOf", "Int", &[("element", "Any?")]),
                mk_mem_params("subList", "List", &[("fromIndex", "Int"), ("toIndex", "Int")]),
                mk_mem("listIterator", true, "ListIterator"),
                mk_mem("asReversed", true, "List"),
                mk_mem_params("binarySearch", "Int", &[("element", "Any?")]),
            ])
            .collect(),
    );

    let mutable_list_members = dedup_members(
        list_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem_params("add", "Boolean", &[("element", "Any")]),
                mk_mem_params("addAll", "Boolean", &[("elements", "Collection<Any>")]),
                mk_mem_params("remove", "Boolean", &[("element", "Any")]),
                mk_mem_params("removeAt", "Any", &[("index", "Int")]),
                mk_mem_params("removeAll", "Boolean", &[("elements", "Collection<Any>")]),
                mk_mem_params("retainAll", "Boolean", &[("elements", "Collection<Any>")]),
                mk_mem_params("set", "Any", &[("index", "Int"), ("element", "Any")]),
                mk_mem("clear", true, "Unit"),
                mk_mem("sort", true, "Unit"),
                mk_mem("shuffle", true, "Unit"),
            ])
            .collect(),
    );

    let set_members = dedup_members(
        collection_members
            .iter()
            .cloned()
            .chain(vec![mk_mem("union", true, "Set"), mk_mem("intersect", true, "Set")])
            .collect(),
    );

    let mutable_set_members = dedup_members(
        set_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem("add", true, "Boolean"),
                mk_mem("remove", true, "Boolean"),
                mk_mem("clear", true, "Unit"),
            ])
            .collect(),
    );

    let map_members = vec![
        mk_mem("size", false, "Int"),
        mk_mem("keys", false, "Set"),
        mk_mem("values", false, "Collection"),
        mk_mem("entries", false, "Set"),
        mk_mem_params("get", "Any?", &[("key", "Any")]),
        mk_mem_params("getOrDefault", "Any?", &[("key", "Any"), ("defaultValue", "Any?")]),
        mk_mem_params("getOrElse", "Any", &[("key", "Any"), ("defaultValue", "() -> Any")]),
        mk_mem_params("containsKey", "Boolean", &[("key", "Any")]),
        mk_mem_params("containsValue", "Boolean", &[("value", "Any?")]),
        mk_mem("isEmpty", true, "Boolean"),
        mk_mem("isNotEmpty", true, "Boolean"),
        mk_mem("forEach", true, "Unit"),
        mk_mem("mapKeys", true, "Map"),
        mk_mem("mapValues", true, "Map"),
        mk_mem("filterKeys", true, "Map"),
        mk_mem("filterValues", true, "Map"),
        mk_mem("toList", true, "List"),
        mk_mem("asIterable", true, "Iterable"),
    ];

    let mutable_map_members = dedup_members(
        map_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem_params("put", "Any?", &[("key", "Any"), ("value", "Any")]),
                mk_mem_params("putAll", "Unit", &[("from", "Map<Any, Any>")]),
                mk_mem_params("putIfAbsent", "Any?", &[("key", "Any"), ("value", "Any")]),
                mk_mem_params("remove", "Any?", &[("key", "Any")]),
                mk_mem("clear", true, "Unit"),
                mk_mem_params("getOrPut", "Any", &[("key", "Any"), ("defaultValue", "() -> Any")]),
                mk_mem_params("replace", "Any?", &[("key", "Any"), ("value", "Any")]),
            ])
            .collect(),
    );

    let array_members = dedup_members(
        collection_members
            .iter()
            .cloned()
            .chain(vec![
                mk_mem_params("get", "Any", &[("index", "Int")]),
                mk_mem_params("set", "Unit", &[("index", "Int"), ("element", "Any")]),
                mk_mem_params("indexOf", "Int", &[("element", "Any")]),
                mk_mem("contentToString", true, "String"),
            ])
            .collect(),
    );

    let string_members = vec![
        mk_mem("length", false, "Int"),
        mk_mem("isEmpty", true, "Boolean"),
        mk_mem("isNotEmpty", true, "Boolean"),
        mk_mem("isBlank", true, "Boolean"),
        mk_mem("isNotBlank", true, "Boolean"),
        mk_mem("trim", true, "String"),
        mk_mem("lowercase", true, "String"),
        mk_mem("uppercase", true, "String"),
        mk_mem_params("split", "List<String>", &[("delimiters", "String")]),
        mk_mem_params("contains", "Boolean", &[("other", "CharSequence")]),
        mk_mem_params("startsWith", "Boolean", &[("prefix", "String")]),
        mk_mem_params("endsWith", "Boolean", &[("suffix", "String")]),
        mk_mem_params("replace", "String", &[("oldValue", "String"), ("newValue", "String")]),
        mk_mem_params("substring", "String", &[("startIndex", "Int"), ("endIndex", "Int")]),
        mk_mem_params("get", "Char", &[("index", "Int")]),
        mk_mem_params("plus", "String", &[("other", "Any?")]),
        mk_mem_params("subSequence", "CharSequence", &[("startIndex", "Int"), ("endIndex", "Int")]),
        mk_mem_params("compareTo", "Int", &[("other", "String")]),
        BinaryMember::new(
            "format",
            true,
            true,
            false,
            false,
            false,
            false,
            None,
            Vec::new(),
            Vec::new(),
            &[],
            "String",
        ),
    ];

    let char_sequence_members = vec![
        mk_mem("length", false, "Int"),
        mk_mem_params("get", "Char", &[("index", "Int")]),
        mk_mem_params(
            "subSequence",
            "CharSequence",
            &[("startIndex", "Int"), ("endIndex", "Int")],
        ),
    ];

    let range_members = |elem: &str| {
        vec![
            mk_mem("first", false, elem),
            mk_mem("last", false, elem),
            mk_mem("step", false, "Int"),
            mk_mem_params("contains", "Boolean", &[("value", elem)]),
            mk_mem("isEmpty", true, "Boolean"),
            mk_mem("iterator", true, &format!("Iterator<{elem}")),
        ]
    };

    let mk_static_mem = |name: &str, is_method: bool, ret: &str| {
        BinaryMember::new(
            name,
            is_method,
            true,
            false,
            false,
            false,
            false,
            None,
            Vec::new(),
            Vec::new(),
            &[],
            ret,
        )
    };

    let numeric_consts = |ty: &str| {
        vec![
            mk_static_mem("MAX_VALUE", false, ty),
            mk_static_mem("MIN_VALUE", false, ty),
            mk_static_mem("SIZE_BITS", false, "Int"),
            mk_static_mem("SIZE_BYTES", false, "Int"),
            mk_mem("toByte", true, "Byte"),
            mk_mem("toShort", true, "Short"),
            mk_mem("toInt", true, "Int"),
            mk_mem("toLong", true, "Long"),
            mk_mem("toFloat", true, "Float"),
            mk_mem("toDouble", true, "Double"),
            mk_mem("toString", true, "String"),
        ]
    };

    let numeric_ops = |ty: &str| {
        // `.kotlin_builtins` declares the arithmetic/range/compare members on the primitive
        // value types; no `.class` file carries them (#322, #435).
        if ty == "Char" {
            return vec![
                mk_mem_params("plus", "Char", &[("other", "Int")]),
                mk_mem_params("minus", "Int", &[("other", "Char")]),
                mk_mem_params("minus", "Char", &[("other", "Int")]),
                mk_mem_params("compareTo", "Int", &[("other", "Char")]),
                mk_mem("inc", true, "Char"),
                mk_mem("dec", true, "Char"),
                mk_mem_params("rangeTo", "CharRange", &[("other", "Char")]),
            ];
        }
        let unsigned = matches!(ty, "UByte" | "UShort" | "UInt" | "ULong");
        let rank = |t: &str| -> u8 {
            match t {
                "Byte" | "UByte" => 0,
                "Short" | "UShort" => 1,
                "Int" | "UInt" => 2,
                "Long" | "ULong" => 3,
                "Float" => 4,
                _ => 5,
            }
        };
        let arg_types: &[&str] = if unsigned {
            &["UByte", "UShort", "UInt", "ULong"]
        } else {
            &["Byte", "Short", "Int", "Long", "Float", "Double"]
        };
        // Kotlin numeric promotion: Byte/Short arithmetic is Int, unsigned arithmetic is at
        // least UInt, and the wider operand wins (Int + Long is Long, ...).
        let result = |arg: &str| -> String {
            if unsigned {
                if ty == "ULong" || arg == "ULong" {
                    "ULong".to_string()
                } else {
                    "UInt".to_string()
                }
            } else {
                match rank(ty).max(rank(arg)).max(2) {
                    2 => "Int".to_string(),
                    3 => "Long".to_string(),
                    4 => "Float".to_string(),
                    _ => "Double".to_string(),
                }
            }
        };
        let mut mems = numeric_consts(ty);
        for name in ["plus", "minus", "times", "div", "rem"] {
            for arg in arg_types {
                mems.push(mk_mem_params(name, &result(arg), &[("other", arg)]));
            }
        }
        // Keep the same-receiver overload first: `1 + 2` must stay Int.
        mems.push(mk_mem_params("compareTo", "Int", &[("other", ty)]));
        mems.push(mk_mem("inc", true, ty));
        mems.push(mk_mem("dec", true, ty));
        if !unsigned {
            let unary = if matches!(ty, "Byte" | "Short") { "Int" } else { ty };
            mems.push(mk_mem("unaryPlus", true, unary));
            mems.push(mk_mem("unaryMinus", true, unary));
        }
        if matches!(
            ty,
            "Int" | "Long" | "Short" | "Byte" | "UInt" | "ULong" | "UShort" | "UByte"
        ) {
            // Bitwise/infix surface of the integral types (`flags and MASK`).
            for name in ["and", "or", "xor"] {
                for arg in arg_types {
                    mems.push(mk_mem_params(name, &result(arg), &[("other", arg)]));
                }
            }
            for name in ["shl", "shr", "ushr"] {
                mems.push(mk_mem_params(name, ty, &[("bitCount", "Int")]));
            }
            mems.push(mk_mem("inv", true, ty));
        }
        let range = match ty {
            "Long" => Some("LongRange"),
            "ULong" => Some("ULongRange"),
            "UByte" | "UShort" | "UInt" => Some("UIntRange"),
            "Byte" | "Short" | "Int" => Some("IntRange"),
            _ => None,
        };
        if let Some(range) = range {
            mems.push(mk_mem_params("rangeTo", range, &[("other", ty)]));
        }
        mems
    };
    let numeric_members = |ty: &str| {
        let mut mems = numeric_consts(ty);
        mems.extend(numeric_ops(ty));
        mems
    };

    let mut out = vec![
        mk_class("kotlin", "Any", BinaryClassKind::Class, any_members),
        mk_class("kotlin", "Unit", BinaryClassKind::Object, vec![]),
        mk_class("kotlin", "Nothing", BinaryClassKind::Class, vec![]),
        mk_class(
            "kotlin",
            "Number",
            BinaryClassKind::Class,
            numeric_consts("Number"),
        ),
        mk_class(
            "kotlin",
            "Comparable",
            BinaryClassKind::Interface,
            vec![mk_mem_params("compareTo", "Int", &[("other", "T")])],
        ),
        mk_class("kotlin", "Annotation", BinaryClassKind::Interface, vec![]),
        mk_class(
            "kotlin",
            "Enum",
            BinaryClassKind::Class,
            vec![
                mk_mem("name", false, "String"),
                mk_mem("ordinal", false, "Int"),
            ],
        ),
        mk_class(
            "kotlin",
            "Boolean",
            BinaryClassKind::Class,
            vec![
                mk_mem("not", true, "Boolean"),
                mk_mem_params("and", "Boolean", &[("other", "Boolean")]),
                mk_mem_params("or", "Boolean", &[("other", "Boolean")]),
                mk_mem_params("xor", "Boolean", &[("other", "Boolean")]),
                mk_mem_params("compareTo", "Int", &[("other", "Boolean")]),
                mk_mem("toString", true, "String"),
                mk_mem("hashCode", true, "Int"),
            ],
        ),
        mk_class(
            "kotlin",
            "Byte",
            BinaryClassKind::Class,
            numeric_members("Byte"),
        ),
        mk_class(
            "kotlin",
            "Short",
            BinaryClassKind::Class,
            numeric_members("Short"),
        ),
        mk_class(
            "kotlin",
            "Int",
            BinaryClassKind::Class,
            numeric_members("Int"),
        ),
        mk_class(
            "kotlin",
            "Long",
            BinaryClassKind::Class,
            numeric_members("Long"),
        ),
        mk_class(
            "kotlin",
            "Float",
            BinaryClassKind::Class,
            numeric_members("Float"),
        ),
        mk_class(
            "kotlin",
            "Double",
            BinaryClassKind::Class,
            numeric_members("Double"),
        ),
        mk_class(
            "kotlin",
            "UByte",
            BinaryClassKind::Class,
            numeric_members("UByte"),
        ),
        mk_class(
            "kotlin",
            "UShort",
            BinaryClassKind::Class,
            numeric_members("UShort"),
        ),
        mk_class(
            "kotlin",
            "UInt",
            BinaryClassKind::Class,
            numeric_members("UInt"),
        ),
        mk_class(
            "kotlin",
            "ULong",
            BinaryClassKind::Class,
            numeric_members("ULong"),
        ),
        mk_class(
            "kotlin",
            "Char",
            BinaryClassKind::Class,
            numeric_members("Char"),
        ),
        mk_class(
            "kotlin",
            "CharSequence",
            BinaryClassKind::Interface,
            char_sequence_members,
        ),
        mk_class_ext(
            "kotlin",
            "String",
            BinaryClassKind::Class,
            None,
            &["kotlin.CharSequence", "kotlin.Comparable"],
            string_members,
        ),
        mk_class(
            "kotlin.ranges",
            "IntRange",
            BinaryClassKind::Class,
            range_members("Int"),
        ),
        mk_class(
            "kotlin.ranges",
            "LongRange",
            BinaryClassKind::Class,
            range_members("Long"),
        ),
        mk_class(
            "kotlin.ranges",
            "CharRange",
            BinaryClassKind::Class,
            range_members("Char"),
        ),
        mk_class(
            "kotlin.ranges",
            "UIntRange",
            BinaryClassKind::Class,
            range_members("UInt"),
        ),
        mk_class(
            "kotlin.ranges",
            "ULongRange",
            BinaryClassKind::Class,
            range_members("ULong"),
        ),
        mk_class(
            "kotlin",
            "Throwable",
            BinaryClassKind::Class,
            vec![
                mk_mem("message", false, "String?"),
                mk_mem("cause", false, "Throwable?"),
            ],
        ),
        mk_class_ext(
            "kotlin",
            "Exception",
            BinaryClassKind::Class,
            Some("kotlin.Throwable"),
            &[],
            vec![],
        ),
        mk_class(
            "kotlin",
            "Array",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "ByteArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "ShortArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "IntArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "LongArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "FloatArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "DoubleArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "CharArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "BooleanArray",
            BinaryClassKind::Class,
            array_members.clone(),
        ),
        mk_class(
            "kotlin",
            "Pair",
            BinaryClassKind::Class,
            vec![
                mk_mem("first", false, "Any"),
                mk_mem("second", false, "Any"),
            ],
        ),
        mk_class(
            "kotlin",
            "Triple",
            BinaryClassKind::Class,
            vec![
                mk_mem("first", false, "Any"),
                mk_mem("second", false, "Any"),
                mk_mem("third", false, "Any"),
            ],
        ),
        mk_class(
            "kotlin",
            "Result",
            BinaryClassKind::Class,
            vec![
                mk_mem("isSuccess", false, "Boolean"),
                mk_mem("isFailure", false, "Boolean"),
                mk_mem("getOrNull", true, "Any?"),
            ],
        ),
        mk_class(
            "kotlin",
            "Lazy",
            BinaryClassKind::Interface,
            vec![mk_mem("value", false, "Any")],
        ),
        mk_class(
            "kotlin.collections",
            "Iterable",
            BinaryClassKind::Interface,
            iterable_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "Collection",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.Iterable"],
            collection_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "List",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.Collection"],
            list_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "MutableList",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.List"],
            mutable_list_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "Set",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.Collection"],
            set_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "MutableSet",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.Set"],
            mutable_set_members.clone(),
        ),
        mk_class(
            "kotlin.collections",
            "Map",
            BinaryClassKind::Interface,
            map_members.clone(),
        ),
        mk_class_ext(
            "kotlin.collections",
            "MutableMap",
            BinaryClassKind::Interface,
            None,
            &["kotlin.collections.Map"],
            mutable_map_members.clone(),
        ),
        mk_class(
            "kotlin.sequences",
            "Sequence",
            BinaryClassKind::Interface,
            iterable_members,
        ),
    ];

    // Signed numeric builtins share the `kotlin.Number` supertype so `toInt()`/`toDouble()` etc.
    // declared on Number are reachable from Int/Long/Float/Double. Unsigned types
    // (UInt/ULong/UByte/UShort) are deliberately NOT Numbers in Kotlin: they are value
    // classes extending Comparable/Any, so they keep the default `kotlin.Any` supertype.
    for cls in &mut out {
        if matches!(
            cls.fqn.as_str(),
            "kotlin.Byte"
                | "kotlin.Short"
                | "kotlin.Int"
                | "kotlin.Long"
                | "kotlin.Float"
                | "kotlin.Double"
        ) {
            cls.super_fqn = Some("kotlin.Number".to_string());
        }
        // Primitive value types (signed, unsigned and Char) are Comparable in Kotlin (#322).
        if matches!(
            cls.fqn.as_str(),
            "kotlin.Byte"
                | "kotlin.Short"
                | "kotlin.Int"
                | "kotlin.Long"
                | "kotlin.Float"
                | "kotlin.Double"
                | "kotlin.UByte"
                | "kotlin.UShort"
                | "kotlin.UInt"
                | "kotlin.ULong"
                | "kotlin.Char"
                | "kotlin.Boolean"
        ) && !cls.interfaces.iter().any(|i| i == "kotlin.Comparable")
        {
            cls.interfaces.push("kotlin.Comparable".to_string());
        }
    }

    // Core kotlin.* & kotlin.collections.* top-level facade functions + universal scope extensions
    let stdlib_fns: &[(&str, &str, Option<&str>, &str)] = &[
        ("kotlin", "println", None, "Unit"),
        ("kotlin", "print", None, "Unit"),
        ("kotlin", "require", None, "Unit"),
        ("kotlin", "requireNotNull", None, "Any"),
        ("kotlin", "check", None, "Unit"),
        ("kotlin", "checkNotNull", None, "Any"),
        ("kotlin", "error", None, "Nothing"),
        ("kotlin", "TODO", None, "Nothing"),
        ("kotlin", "lazy", None, "Lazy"),
        ("kotlin", "with", None, "Any"),
        ("kotlin", "run", None, "Any"),
        ("kotlin", "runCatching", None, "Result"),
        ("kotlin", "repeat", None, "Unit"),
        ("kotlin", "arrayOf", None, "Array"),
        ("kotlin", "emptyArray", None, "Array"),
        ("kotlin", "arrayOfNulls", None, "Array"),
        ("kotlin", "byteArrayOf", None, "ByteArray"),
        ("kotlin", "shortArrayOf", None, "ShortArray"),
        ("kotlin", "intArrayOf", None, "IntArray"),
        ("kotlin", "longArrayOf", None, "LongArray"),
        ("kotlin", "floatArrayOf", None, "FloatArray"),
        ("kotlin", "doubleArrayOf", None, "DoubleArray"),
        ("kotlin", "charArrayOf", None, "CharArray"),
        ("kotlin", "booleanArrayOf", None, "BooleanArray"),
        // Universal scope & infix extensions (`T.let`, `T.apply`, `T.also`, `T.run`, `T.takeIf`, `T.to`)
        ("kotlin", "let", Some("T"), "Any"),
        ("kotlin", "apply", Some("T"), "T"),
        ("kotlin", "also", Some("T"), "T"),
        ("kotlin", "run", Some("T"), "Any"),
        ("kotlin", "runCatching", Some("T"), "Result"),
        ("kotlin", "takeIf", Some("T"), "T?"),
        ("kotlin", "takeUnless", Some("T"), "T?"),
        ("kotlin", "to", Some("T"), "Pair"),
        // Text builtins
        ("kotlin.text", "buildString", None, "String"),
        ("kotlin.text", "orEmpty", Some("String"), "String"),
        ("kotlin.text", "trimIndent", Some("String"), "String"),
        ("kotlin.text", "trimMargin", Some("String"), "String"),
        // Collections builtins
        ("kotlin.collections", "listOf", None, "List"),
        ("kotlin.collections", "listOfNotNull", None, "List"),
        ("kotlin.collections", "mutableListOf", None, "MutableList"),
        ("kotlin.collections", "arrayListOf", None, "MutableList"),
        ("kotlin.collections", "emptyList", None, "List"),
        ("kotlin.collections", "setOf", None, "Set"),
        ("kotlin.collections", "mutableSetOf", None, "MutableSet"),
        ("kotlin.collections", "hashSetOf", None, "MutableSet"),
        ("kotlin.collections", "linkedSetOf", None, "MutableSet"),
        ("kotlin.collections", "emptySet", None, "Set"),
        ("kotlin.collections", "mapOf", None, "Map"),
        ("kotlin.collections", "mutableMapOf", None, "MutableMap"),
        ("kotlin.collections", "hashMapOf", None, "MutableMap"),
        ("kotlin.collections", "linkedMapOf", None, "MutableMap"),
        ("kotlin.collections", "emptyMap", None, "Map"),
        ("kotlin.collections", "buildList", None, "List"),
        ("kotlin.collections", "buildSet", None, "Set"),
        ("kotlin.collections", "buildMap", None, "Map"),
        ("kotlin.collections", "orEmpty", Some("Collection"), "List"),
        ("kotlin.collections", "orEmpty", Some("List"), "List"),
        ("kotlin.collections", "orEmpty", Some("Set"), "Set"),
        ("kotlin.collections", "orEmpty", Some("Map"), "Map"),
        ("kotlin.sequences", "sequenceOf", None, "Sequence"),
        ("kotlin.sequences", "emptySequence", None, "Sequence"),
        ("kotlin.sequences", "sequence", None, "Sequence"),
    ];
    let mut by_pkg: FxHashMap<&str, Vec<BinaryMember>> = FxHashMap::default();
    for &(pkg, name, recv, ret) in stdlib_fns {
        by_pkg.entry(pkg).or_default().push(BinaryMember::new(
            name,
            true,
            true,
            false,
            false,
            false,
            false,
            recv.map(|r| r.to_string()),
            Vec::new(),
            Vec::new(),
            &[],
            ret,
        ));
    }
    for (pkg, mems) in by_pkg {
        out.push(mk_class(
            pkg,
            "BuiltinsKt",
            BinaryClassKind::FileFacade,
            mems,
        ));
    }

    // Nested types of the builtin collection interfaces (#54): `Map.Entry`,
    // `MutableMap.MutableEntry`, `Iterator`, and `ListIterator`.
    let mk_nested =
        |outer_fqn: &str, simple: &str, kind: BinaryClassKind, members: Vec<BinaryMember>| {
            let pkg = outer_fqn.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
            BinaryClass {
                fqn: format!("{outer_fqn}.{simple}"),
                value_class_underlying: None,
                simple_name: simple.to_string(),
                package: pkg.to_string(),
                kind,
                super_fqn: Some("kotlin.Any".to_string()),
                interfaces: Vec::new(),
                members,
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                jar_id: BUILTIN_JAR_ID,
                is_deprecated: false,
            }
        };
    let entry_members = vec![
        mk_mem("key", false, "K"),
        mk_mem("value", false, "V"),
    ];
    out.push(mk_nested(
        "kotlin.collections.Map",
        "Entry",
        BinaryClassKind::Interface,
        entry_members.clone(),
    ));
    out.push(mk_nested(
        "kotlin.collections.MutableMap",
        "MutableEntry",
        BinaryClassKind::Interface,
        vec![
            mk_mem("key", false, "K"),
            mk_mem("value", false, "V"),
            mk_mem_params("setValue", "V", &[("newValue", "V")]),
        ],
    ));
    // On the JVM Kotlin's `Map.Entry` is `java.util.Map.Entry`; provide the JVM-named
    // nested type too when the real JDK class is absent (stdlib-only workspaces).
    out.push(mk_nested(
        "java.util.Map",
        "Entry",
        BinaryClassKind::Interface,
        entry_members,
    ));
    out.push(mk_class(
        "kotlin.collections",
        "Iterator",
        BinaryClassKind::Interface,
        vec![mk_mem("next", true, "T"), mk_mem("hasNext", true, "Boolean")],
    ));
    out.push(mk_class(
        "kotlin.collections",
        "ListIterator",
        BinaryClassKind::Interface,
        vec![
            mk_mem("next", true, "T"),
            mk_mem("previous", true, "T"),
            mk_mem("hasNext", true, "Boolean"),
            mk_mem("hasPrevious", true, "Boolean"),
            mk_mem("nextIndex", true, "Int"),
            mk_mem("previousIndex", true, "Int"),
            mk_mem_params("add", "Unit", &[("element", "T")]),
            mk_mem("remove", true, "Unit"),
            mk_mem_params("set", "Unit", &[("element", "T")]),
        ],
    ));

    // Generic type parameters on the synthetic collection interfaces so generated stubs and
    // hover/completion render `List<T>` / `Map<K, V>` instead of raw types (#121).
    for cls in &mut out {
        let tps: &[&str] = match cls.fqn.as_str() {
            "kotlin.collections.Iterable"
            | "kotlin.collections.Collection"
            | "kotlin.collections.List"
            | "kotlin.collections.MutableList"
            | "kotlin.collections.Set"
            | "kotlin.collections.MutableSet"
            | "kotlin.sequences.Sequence"
            | "kotlin.Array" => &["T"],
            "kotlin.collections.Map"
            | "kotlin.collections.MutableMap"
            | "kotlin.collections.Map.Entry"
            | "kotlin.collections.MutableMap.MutableEntry"
            | "java.util.Map.Entry" => &["K", "V"],
            "kotlin.collections.Iterator"
            | "kotlin.collections.ListIterator"
            | "kotlin.Comparable" => &["T"],
            _ => &[],
        };
        cls.type_params = tps.iter().map(|s| s.to_string()).collect();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_method_descriptors() {
        let (params, ret) = parse_method_descriptor("(Ljava/lang/String;I[Ljava/util/List;)Z");
        assert_eq!(params, vec!["String", "Int", "Array<List>"]);
        assert_eq!(ret, "Boolean");
    }

    #[test]
    fn strips_kotlin_value_class_mangling() {
        assert_eq!(strip_kotlin_mangle("padding-3ABfNKs"), "padding");
        assert_eq!(
            strip_kotlin_mangle("verticalGradient-8A-3gB4"),
            "verticalGradient"
        );
        assert_eq!(
            strip_kotlin_mangle("radialGradient-P_Vx-Ks"),
            "radialGradient"
        );
        assert_eq!(strip_kotlin_mangle("normalMethod"), "normalMethod");
    }

    fn kfn(
        name: &str,
        jvm_name: Option<&str>,
        jvm_desc: Option<&str>,
        param_types: &[&str],
    ) -> kotlin_meta::DecodedKotlinFunction {
        kotlin_meta::DecodedKotlinFunction {
            name: name.to_string(),
            jvm_name: jvm_name.map(str::to_string),
            jvm_desc: jvm_desc.map(str::to_string),
            receiver_type: None,
            return_type: None,
            param_count: param_types.len(),
            params: param_types
                .iter()
                .enumerate()
                .map(|(i, ty)| kotlin_meta::DecodedKotlinParam {
                    name: format!("p{i}"),
                    ty: Some((*ty).to_string()),
                    has_default: false,
                    is_vararg: false,
                })
                .collect(),
            context_receiver_types: Vec::new(),
            context_params: Vec::new(),
            is_suspend: false,
            is_inline: false,
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            is_public: true,
            is_protected: false,
            is_deprecated: false,
        }
    }

    #[test]
    fn overload_scoring_does_not_erase_plain_name_sibling() {
        // #128: `fun plain(x: Int)` + `@JvmName("plain") fun renamed(x: String)`.
        let plain = kfn("plain", None, None, &["kotlin.Int"]);
        let renamed = kfn(
            "renamed",
            Some("plain"),
            Some("(Ljava/lang/String;)Ljava/lang/String;"),
            &["kotlin.String"],
        );
        let jvm_params = ["Int".to_string()];
        let plain_score = kotlin_overload_score(
            &plain,
            "plain",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            false,
        );
        let renamed_score = kotlin_overload_score(
            &renamed,
            "plain",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            false,
        );
        assert!(
            plain_score < renamed_score,
            "plain entry must win for plain(int): {plain_score:?} vs {renamed_score:?}"
        );

        // The `@JvmName` sibling still owns its exact JVM signature for plain(String).
        let string_params = ["String".to_string()];
        let plain_score = kotlin_overload_score(
            &plain,
            "plain",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &string_params,
            1,
            false,
        );
        let renamed_score = kotlin_overload_score(
            &renamed,
            "plain",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &string_params,
            1,
            false,
        );
        assert!(
            renamed_score < plain_score,
            "renamed entry must win for plain(String): {renamed_score:?} vs {plain_score:?}"
        );
    }

    #[test]
    fn overload_scoring_jvmname_without_descriptor_keeps_plain_sibling() {
        // #128: real Kotlin metadata for `@JvmName("plain") fun renamed(...)` carries only
        // `jvm_name`, never `jvm_desc`; the plain `fun plain(x: Int)` must still win plain(int).
        let plain = kfn("plain", None, None, &["kotlin.Int"]);
        let renamed = kfn("renamed", Some("plain"), None, &["kotlin.String"]);

        let int_params = ["Int".to_string()];
        let plain_score = kotlin_overload_score(
            &plain,
            "plain",
            "(I)Ljava/lang/String;",
            &int_params,
            1,
            false,
        );
        let renamed_score = kotlin_overload_score(
            &renamed,
            "plain",
            "(I)Ljava/lang/String;",
            &int_params,
            1,
            false,
        );
        assert!(
            plain_score < renamed_score,
            "plain entry must win for plain(int): {plain_score:?} vs {renamed_score:?}"
        );

        let string_params = ["String".to_string()];
        let plain_score = kotlin_overload_score(
            &plain,
            "plain",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &string_params,
            1,
            false,
        );
        let renamed_score = kotlin_overload_score(
            &renamed,
            "plain",
            "(Ljava/lang/String;)Ljava/lang/String;",
            &string_params,
            1,
            false,
        );
        assert!(
            renamed_score < plain_score,
            "@JvmName entry must win for plain(String): {renamed_score:?} vs {plain_score:?}"
        );
    }

    #[test]
    fn overload_scoring_distinguishes_value_class_overloads() {
        // #128: `fun vcOver(x: VC)` (mangled JVM name) vs `fun vcOver(x: Int)`.
        let vc = kfn(
            "vcOver",
            Some("vcOver-Sx82Aco"),
            Some("(I)Ljava/lang/String;"),
            &["VC"],
        );
        let int = kfn("vcOver", None, None, &["kotlin.Int"]);
        let jvm_params = ["Int".to_string()];
        let vc_score = kotlin_overload_score(
            &vc,
            "vcOver-Sx82Aco",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            false,
        );
        let int_score = kotlin_overload_score(
            &int,
            "vcOver-Sx82Aco",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            false,
        );
        assert!(vc_score < int_score, "mangled method must pick VC entry");

        let vc_score = kotlin_overload_score(
            &vc,
            "vcOver",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            true,
        );
        let int_score = kotlin_overload_score(
            &int,
            "vcOver",
            "(I)Ljava/lang/String;",
            &jvm_params,
            1,
            false,
        );
        assert!(
            int_score < vc_score,
            "plain int method must pick the Int entry: {int_score:?} vs {vc_score:?}"
        );
    }

    #[test]
    fn vararg_member_formats_and_accepts_extra_args() {
        // #130: `fun varargPick(vararg xs: Int)` keeps vararg-ness and its element type.
        let vararg = BinaryMember::new(
            "varargPick",
            true,
            true,
            false,
            false,
            false,
            false,
            None,
            vec!["kotlin.Int".to_string()],
            vec!["xs".to_string()],
            &[],
            "kotlin.String",
        )
        .with_vararg_mask(1);
        assert_eq!(vararg.format_params(), "vararg xs: Int");
        assert!(vararg.accepts_arg_count(0));
        assert!(vararg.accepts_arg_count(1));
        assert!(vararg.accepts_arg_count(5));

        let fixed = BinaryMember::new(
            "varargPick",
            true,
            true,
            false,
            false,
            false,
            false,
            None,
            vec!["kotlin.Int".to_string()],
            vec!["x".to_string()],
            &[],
            "kotlin.String",
        );
        assert!(fixed.accepts_arg_count(1));
        assert!(!fixed.accepts_arg_count(2));
        // `listOf(1, 2)` can only be the vararg overload.
        assert!(vararg.accepts_arg_count(2) && !fixed.accepts_arg_count(2));
    }

    #[test]
    fn deprecated_member_flag_round_trips() {
        // #296: consumers read `is_deprecated()` for the semantic-token modifier and the
        // LSP DEPRECATED completion tag; the bit must not collide with the other flags.
        let plain = BinaryMember::new(
            "min",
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
        );
        assert!(!plain.is_deprecated());
        assert_ne!(MEMBER_IS_DEPRECATED & MEMBER_IS_DEFAULT, MEMBER_IS_DEPRECATED);

        let deprecated = plain.clone().with_deprecated(true);
        assert!(deprecated.is_deprecated());
        assert_eq!(deprecated.flags, plain.flags | MEMBER_IS_DEPRECATED);
        assert!(!plain.clone().with_deprecated(false).is_deprecated());
    }

    #[test]
    fn int_array_param_is_not_array_of_int() {
        // #412: `[I` decodes to `IntArray`, so a Kotlin `IntArray` parameter must not
        // match the JVM reference array `Array<Int>` (nor the other way round). The
        // old compensation table made `f(a: IntArray)` indistinguishable from
        // `f(a: Array<Int>)`.
        let values: FxHashMap<String, String> = FxHashMap::default();
        let mut looked_up: FxHashSet<String> = FxHashSet::default();
        assert!(kotlin_param_matches_jvm_param(
            "IntArray",
            "IntArray",
            &values,
            &mut looked_up
        ));
        assert!(!kotlin_param_matches_jvm_param(
            "IntArray",
            "Array<Int>",
            &values,
            &mut looked_up
        ));
        assert!(!kotlin_param_matches_jvm_param(
            "Array<Int>",
            "IntArray",
            &values,
            &mut looked_up
        ));
        assert!(kotlin_param_matches_jvm_param(
            "Array<Int>",
            "Array<Int>",
            &values,
            &mut looked_up
        ));
        assert!(kotlin_param_matches_jvm_param(
            "CharArray",
            "CharArray",
            &values,
            &mut looked_up
        ));
        assert!(kotlin_param_matches_jvm_param(
            "Char?",
            "Char",
            &values,
            &mut looked_up
        ));
    }

    #[test]
    fn vararg_element_type_recovers_primitive_array_elements() {
        // #130: `ACC_VARARGS` normalization must render `vararg xs: Int` even when
        // `@Metadata` omits `vararg_element_type` and only the JVM `int[]` remains.
        assert_eq!(vararg_element_type("IntArray").as_deref(), Some("kotlin.Int"));
        assert_eq!(vararg_element_type("DoubleArray").as_deref(), Some("kotlin.Double"));
        assert_eq!(
            vararg_element_type("Array<out kotlin.String>").as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(vararg_element_type("kotlin.String"), None);
    }

    fn cached_kotlin_jar(artifact: &str) -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        let root = PathBuf::from(home)
            .join(".gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin")
            .join(artifact);
        let vers = std::fs::read_dir(root).ok()?;
        let mut jars: Vec<PathBuf> = vers
            .flatten()
            .filter_map(|v| std::fs::read_dir(v.path()).ok())
            .flatten()
            .flatten()
            .filter_map(|h| std::fs::read_dir(h.path()).ok())
            .flatten()
            .flatten()
            .map(|f| f.path())
            .filter(|p| {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-all.jar")
            })
            .collect();
        jars.sort();
        jars.pop()
    }

    #[test]
    fn indexes_reified_inline_functions_without_public_forwarders() {
        let Some(jar) = cached_kotlin_jar("kotlin-test") else {
            return;
        };
        let idx = BinaryIndex::build(&[(jar, None)], None, None);

        // #40: `assertFailsWith<T>(message, block)` is private+synthetic in JVM bytecode with no
        // forwarder on the facade, so it only exists via its `@Metadata` declaration.
        let fails = idx.lookup_facade_member("kotlin.test", "assertFailsWith");
        assert!(
            fails.iter().any(|(_, m)| {
                m.return_type.contains('T')
                    && m.param_types()
                        .first()
                        .map_or(false, |p| p.contains("String"))
                    && m.param_types()
                        .iter()
                        .any(|p| p.contains("Function0") || p.contains("->"))
            }),
            "expected metadata-only assertFailsWith(String?, () -> Unit): T, got {:?}",
            fails
                .iter()
                .map(|(_, m)| (&m.return_type, m.param_types()))
                .collect::<Vec<_>>()
        );

        // #40: `assertIs<T>(value)` is likewise private+synthetic only.
        let is = idx.lookup_facade_member("kotlin.test", "assertIs");
        assert!(
            is.iter().any(|(_, m)| m.return_type.contains('T')),
            "expected metadata-only assertIs: T, got {:?}",
            is.iter().map(|(_, m)| &m.return_type).collect::<Vec<_>>()
        );
    }

    #[test]
    fn builtin_exception_inherits_throwable_members() {
        let idx = BinaryIndex::build(&[], None, None);
        let exception = idx.lookup_fqn("kotlin.Exception").expect("kotlin.Exception");
        assert_eq!(
            exception.super_fqn.as_deref(),
            Some("kotlin.Throwable"),
            "kotlin.Exception must extend kotlin.Throwable"
        );
        assert!(
            idx.subtypes
                .get("kotlin.Throwable")
                .map_or(false, |v| !v.is_empty()),
            "kotlin.Exception must be registered as a subtype of kotlin.Throwable"
        );
    }

    #[test]
    fn builtin_supertype_edges_are_declared() {
        let idx = BinaryIndex::build(&[], None, None);
        let sup = |fqn: &str| idx.lookup_fqn(fqn).and_then(|c| c.super_fqn.as_deref());
        let ifaces = |fqn: &str| {
            idx.lookup_fqn(fqn)
                .map(|c| c.interfaces.iter().map(|s| s.as_str()).collect::<Vec<_>>())
                .unwrap_or_default()
        };
        assert_eq!(sup("kotlin.Int"), Some("kotlin.Number"));
        assert_eq!(sup("kotlin.Double"), Some("kotlin.Number"));
        assert_eq!(sup("kotlin.Exception"), Some("kotlin.Throwable"));
        assert!(ifaces("kotlin.String").contains(&"kotlin.CharSequence"));
        assert!(ifaces("kotlin.collections.Collection").contains(&"kotlin.collections.Iterable"));
        assert!(ifaces("kotlin.collections.List").contains(&"kotlin.collections.Collection"));
        assert!(ifaces("kotlin.collections.MutableList").contains(&"kotlin.collections.List"));
        assert!(ifaces("kotlin.collections.Set").contains(&"kotlin.collections.Collection"));
        assert!(ifaces("kotlin.collections.MutableSet").contains(&"kotlin.collections.Set"));
        assert!(ifaces("kotlin.collections.MutableMap").contains(&"kotlin.collections.Map"));
    }

    #[test]
    fn numeric_builtins_expose_arithmetic_range_and_compare_members() {
        // #322: `Int.plus`, `Int.rangeTo` and `Int.compareTo` are `.kotlin_builtins` members
        // that no `.class` file can supply, so the synthetic stubs must declare them.
        let idx = BinaryIndex::build(&[], None, None);
        let member = |fqn: &str, name: &str| {
            idx.lookup_fqn(fqn)
                .and_then(|c| c.members.iter().find(|m| &*m.name == name))
                .unwrap_or_else(|| panic!("{fqn}.{name} missing"))
        };
        for ty in ["Int", "Long", "Double"] {
            let cls = idx.lookup_fqn(&format!("kotlin.{ty}")).unwrap();
            for name in ["plus", "compareTo"] {
                assert!(
                    cls.members.iter().any(|m| &*m.name == name),
                    "kotlin.{ty}.{name} missing"
                );
            }
            assert!(
                cls.interfaces.iter().any(|i| i == "kotlin.Comparable"),
                "kotlin.{ty} must implement kotlin.Comparable"
            );
        }
        assert_eq!(member("kotlin.Int", "plus").return_type.as_ref(), "Int");
        assert_eq!(member("kotlin.Int", "plus").param_types().len(), 1);
        assert_eq!(member("kotlin.Int", "compareTo").return_type.as_ref(), "Int");
        assert_eq!(member("kotlin.Int", "rangeTo").return_type.as_ref(), "IntRange");
        assert_eq!(member("kotlin.Long", "rangeTo").return_type.as_ref(), "LongRange");
        assert_eq!(
            idx.lookup_fqn("kotlin.Int").unwrap().super_fqn.as_deref(),
            Some("kotlin.Number"),
            "adding Comparable must not replace the Number supertype"
        );
    }

    #[test]
    fn boolean_builtin_exposes_logical_members_and_is_comparable() {
        // #435: kotlin.Boolean has members and is Comparable in `.kotlin_builtins`.
        let idx = BinaryIndex::build(&[], None, None);
        let boolean = idx.lookup_fqn("kotlin.Boolean").unwrap();
        for name in ["not", "and", "or", "xor", "compareTo", "toString"] {
            assert!(
                boolean.members.iter().any(|m| &*m.name == name),
                "kotlin.Boolean.{name} missing"
            );
        }
        let compare = boolean
            .members
            .iter()
            .find(|m| &*m.name == "compareTo")
            .unwrap();
        assert_eq!(compare.param_types().len(), 1);
        assert!(boolean.interfaces.iter().any(|i| i == "kotlin.Comparable"));
        assert_eq!(map_jvm_fqn_to_kotlin("java.lang.Boolean"), "kotlin.Boolean");
    }

    #[test]
    fn numeric_builtins_expose_convention_operators_and_widen_results() {
        // #435: `*`, `/`, `%`, `-`, `++`, `--` are `.kotlin_builtins` members too, and the
        // arithmetic result follows Kotlin's numeric promotion (Byte+Byte is Int, ...).
        let idx = BinaryIndex::build(&[], None, None);
        let member = |fqn: &str, name: &str| {
            idx.lookup_fqn(fqn)
                .and_then(|c| c.members.iter().find(|m| &*m.name == name))
                .unwrap_or_else(|| panic!("{fqn}.{name} missing"))
        };
        let overload = |fqn: &str, name: &str, param: &str| {
            idx.lookup_fqn(fqn)
                .and_then(|c| {
                    c.members.iter().find(|m| {
                        &*m.name == name
                            && m.param_types().first().map(|p| &**p) == Some(param)
                    })
                })
                .unwrap_or_else(|| panic!("{fqn}.{name}({param}) missing"))
        };
        for ty in [
            "Byte", "Short", "Int", "Long", "Float", "Double", "UByte", "UShort", "UInt",
            "ULong",
        ] {
            let cls = idx.lookup_fqn(&format!("kotlin.{ty}")).unwrap();
            for name in ["minus", "times", "div", "rem", "inc", "dec"] {
                assert!(
                    cls.members.iter().any(|m| &*m.name == name),
                    "kotlin.{ty}.{name} missing"
                );
            }
        }
        for ty in ["Byte", "Short", "Int", "Long", "Float", "Double"] {
            let cls = idx.lookup_fqn(&format!("kotlin.{ty}")).unwrap();
            for name in ["unaryMinus", "unaryPlus"] {
                assert!(
                    cls.members.iter().any(|m| &*m.name == name),
                    "kotlin.{ty}.{name} missing"
                );
            }
        }
        assert_eq!(member("kotlin.Byte", "plus").return_type.as_ref(), "Int");
        assert_eq!(member("kotlin.UByte", "plus").return_type.as_ref(), "UInt");
        assert_eq!(overload("kotlin.Int", "plus", "Long").return_type.as_ref(), "Long");
        assert_eq!(overload("kotlin.UInt", "plus", "ULong").return_type.as_ref(), "ULong");
        assert_eq!(member("kotlin.Byte", "inc").return_type.as_ref(), "Byte");
        assert_eq!(member("kotlin.Byte", "unaryMinus").return_type.as_ref(), "Int");
    }

    #[test]
    fn map_entry_and_iterator_members_keep_element_types() {
        // #435: Entry.key/value are K/V and Iterator.next is T, not Any.
        let idx = BinaryIndex::build(&[], None, None);
        let entry = idx.lookup_fqn("kotlin.collections.Map.Entry").unwrap();
        assert_eq!(entry.type_params, vec!["K".to_string(), "V".to_string()]);
        for (name, ty) in [("key", "K"), ("value", "V")] {
            let m = entry.members.iter().find(|m| &*m.name == name).unwrap();
            assert_eq!(m.return_type.as_ref(), ty);
        }
        let mut_entry = idx
            .lookup_fqn("kotlin.collections.MutableMap.MutableEntry")
            .unwrap();
        assert_eq!(
            mut_entry
                .members
                .iter()
                .find(|m| &*m.name == "setValue")
                .unwrap()
                .return_type
                .as_ref(),
            "V"
        );
        for fqn in [
            "kotlin.collections.Iterator",
            "kotlin.collections.ListIterator",
        ] {
            let cls = idx.lookup_fqn(fqn).unwrap();
            assert_eq!(cls.type_params, vec!["T".to_string()], "{fqn}");
            assert_eq!(
                cls.members
                    .iter()
                    .find(|m| &*m.name == "next")
                    .unwrap()
                    .return_type
                    .as_ref(),
                "T"
            );
        }
    }

    #[test]
    fn any_equals_and_comparable_compare_to_declare_parameters() {
        // #435: zero-arg stubs made `x.equals(y)` bind the stub and `x.equals()` resolve.
        let idx = BinaryIndex::build(&[], None, None);
        let equals = idx
            .lookup_fqn("kotlin.Any")
            .unwrap()
            .members
            .iter()
            .find(|m| &*m.name == "equals")
            .unwrap();
        assert_eq!(equals.param_types().len(), 1);
        assert_eq!(&*equals.param_types()[0], "Any?");
        let comparable = idx.lookup_fqn("kotlin.Comparable").unwrap();
        let compare = comparable
            .members
            .iter()
            .find(|m| &*m.name == "compareTo")
            .unwrap();
        assert_eq!(compare.param_types().len(), 1);
        assert_eq!(&*compare.param_types()[0], "T");
        assert_eq!(comparable.type_params, vec!["T".to_string()]);
    }

    #[test]
    fn numeric_range_types_are_declared() {
        // #436: `rangeTo` must not return classes that the builtin table never declares.
        let idx = BinaryIndex::build(&[], None, None);
        for (ty, range) in [
            ("Int", "IntRange"),
            ("Long", "LongRange"),
            ("Char", "CharRange"),
            ("UInt", "UIntRange"),
            ("ULong", "ULongRange"),
            ("UByte", "UIntRange"),
            ("UShort", "UIntRange"),
        ] {
            let member = idx
                .lookup_fqn(&format!("kotlin.{ty}"))
                .unwrap()
                .members
                .iter()
                .find(|m| &*m.name == "rangeTo")
                .unwrap_or_else(|| panic!("kotlin.{ty}.rangeTo missing"));
            assert_eq!(member.return_type.as_ref(), range, "kotlin.{ty}.rangeTo");
        }
        for (range, elem) in [
            ("IntRange", "Int"),
            ("LongRange", "Long"),
            ("CharRange", "Char"),
            ("UIntRange", "UInt"),
            ("ULongRange", "ULong"),
        ] {
            let cls = idx
                .lookup_fqn(&format!("kotlin.ranges.{range}"))
                .unwrap_or_else(|| panic!("kotlin.ranges.{range} missing"));
            for name in ["first", "last", "step", "contains", "iterator"] {
                assert!(
                    cls.members.iter().any(|m| &*m.name == name),
                    "kotlin.ranges.{range}.{name} missing"
                );
            }
            assert_eq!(
                cls.members
                    .iter()
                    .find(|m| &*m.name == "first")
                    .unwrap()
                    .return_type
                    .as_ref(),
                elem
            );
        }
        assert!(idx.lookup_fqn("kotlin.ranges.UByteRange").is_none());
        assert!(idx.lookup_fqn("kotlin.ranges.UShortRange").is_none());
    }

    #[test]
    fn char_sequence_declares_only_its_own_members() {
        // #436: CharSequence is not String; it has no plus/compareTo/format.
        let idx = BinaryIndex::build(&[], None, None);
        let cs = idx.lookup_fqn("kotlin.CharSequence").unwrap();
        for name in ["length", "get", "subSequence"] {
            assert!(
                cs.members.iter().any(|m| &*m.name == name),
                "kotlin.CharSequence.{name} missing"
            );
        }
        for name in ["plus", "compareTo", "format"] {
            assert!(
                !cs.members.iter().any(|m| &*m.name == name),
                "kotlin.CharSequence must not declare {name}"
            );
        }
        let string = idx.lookup_fqn("kotlin.String").unwrap();
        for name in ["plus", "compareTo", "format"] {
            assert!(
                string.members.iter().any(|m| &*m.name == name),
                "kotlin.String.{name} missing"
            );
        }
    }

    #[test]
    fn string_builtin_exposes_builtin_members_and_comparable() {
        // #323: `plus`/`get`/`subSequence`/`compareTo` are builtin members of kotlin.String.
        let idx = BinaryIndex::build(&[], None, None);
        let string = idx.lookup_fqn("kotlin.String").unwrap();
        let member = |name: &str| {
            string
                .members
                .iter()
                .find(|m| &*m.name == name)
                .unwrap_or_else(|| panic!("kotlin.String.{name} missing"))
        };
        assert_eq!(member("plus").return_type.as_ref(), "String");
        assert_eq!(member("get").return_type.as_ref(), "Char");
        assert_eq!(member("get").param_types().len(), 1);
        assert_eq!(member("subSequence").return_type.as_ref(), "CharSequence");
        assert_eq!(member("compareTo").return_type.as_ref(), "Int");
        assert!(string.interfaces.iter().any(|i| i == "kotlin.CharSequence"));
        assert!(
            string.interfaces.iter().any(|i| i == "kotlin.Comparable"),
            "kotlin.String must implement kotlin.Comparable, got {:?}",
            string.interfaces
        );
    }

    #[test]
    fn string_builtin_merges_with_real_jvm_class_without_duplicate_fqns() {
        // #323: the synthetic kotlin.String shadows java.lang.String for the unqualified
        // name, so the JDK members must be merged into it rather than staying unreachable.
        let mut classes = builtin_kotlin_classes();
        classes.push(BinaryClass {
            fqn: "java.lang.String".to_string(),
            simple_name: "String".to_string(),
            package: "java.lang".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            value_class_underlying: None,
            interfaces: vec!["kotlin.CharSequence".to_string()],
            members: vec![
                BinaryMember::new(
                    "charAt",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Int".to_string()],
                    vec!["index".to_string()],
                    &[],
                    "Char",
                ),
                BinaryMember::new(
                    "length",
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
            ],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        classes.push(BinaryClass {
            fqn: "java.lang.CharSequence".to_string(),
            simple_name: "CharSequence".to_string(),
            package: "java.lang".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            value_class_underlying: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "chars",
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
                "Any",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        let mut idx = BinaryIndex {
            classes,
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();
        let string_count = idx
            .classes
            .iter()
            .filter(|c| c.fqn == "kotlin.String")
            .count();
        assert_eq!(string_count, 1, "kotlin.String must stay a single FQN entry");
        let string = idx.lookup_fqn("kotlin.String").unwrap();
        assert!(
            string.members.iter().any(|m| &*m.name == "charAt"),
            "java.lang.String.charAt must be merged into kotlin.String"
        );
        assert_eq!(
            string.members.iter().filter(|m| &*m.name == "length").count(),
            1,
            "a same-name/same-arity JDK member must replace, not duplicate, the synthetic one"
        );
        assert!(
            idx.lookup_fqn("kotlin.CharSequence")
                .unwrap()
                .members
                .iter()
                .any(|m| &*m.name == "chars"),
            "java.lang.CharSequence.chars must be merged into kotlin.CharSequence"
        );
    }

    #[test]
    fn string_merge_keeps_kotlin_owned_parameter_names() {
        // #323 redo: `heading.substring(startIndex = 0, endIndex = 1)` binds the named argument
        // through the Kotlin stdlib extension because `kotlin.String.substring` is only a
        // parameterless placeholder. Merging the JDK `substring(int beginIndex, int endIndex)`
        // gives the member an exact-arity match, so it wins the callee pick and the named
        // argument (`startIndex`) no longer matches any parameter.
        let mut classes = builtin_kotlin_classes();
        classes.push(BinaryClass {
            fqn: "java.lang.String".to_string(),
            simple_name: "String".to_string(),
            package: "java.lang".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            value_class_underlying: None,
            interfaces: Vec::new(),
            members: vec![
                BinaryMember::new(
                    "substring",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Int".to_string(), "Int".to_string()],
                    vec!["beginIndex".to_string(), "endIndex".to_string()],
                    &[],
                    "String",
                ),
                BinaryMember::new(
                    "charAt",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Int".to_string()],
                    vec!["index".to_string()],
                    &[],
                    "Char",
                ),
            ],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        let mut idx = BinaryIndex {
            classes,
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();
        let string = idx.lookup_fqn("kotlin.String").unwrap();
        let substrings: Vec<&BinaryMember> = string
            .members
            .iter()
            .filter(|m| &*m.name == "substring")
            .collect();
        assert_eq!(
            substrings.len(),
            1,
            "kotlin.String must keep exactly one Kotlin-owned substring, got {:?}",
            substrings
                .iter()
                .map(|m| m.param_names())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            &*substrings[0].param_names()[0],
            "startIndex",
            "the JDK substring(beginIndex, endIndex) signature must not replace the Kotlin\
             placeholder, or `substring(startIndex = ...)` stops binding: {:?}",
            substrings[0].param_names()
        );
        assert!(
            string.members.iter().any(|m| &*m.name == "charAt"),
            "non-Kotlin-owned JDK members must still be merged"
        );
    }

    #[test]
    fn merge_keeps_every_arity_of_a_jdk_overload_family() {
        // #413: `merge_mapped_jvm_members` replaced the zero-argument synthetic
        // placeholder with *any* later same-name JDK overload, so once
        // `listIterator(int)` was merged, `list.listIterator()` matched nothing.
        // Only the arity-equal (or shortest) overload may replace the placeholder;
        // the rest must be pushed as siblings, in either visit order.
        for jdk_order in [false, true] {
            let mk = |params: Vec<&str>| {
                BinaryMember::new(
                    "listIterator",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    params.into_iter().map(str::to_string).collect(),
                    Vec::new(),
                    &[],
                    "ListIterator",
                )
            };
            let mut jdk_members = vec![mk(Vec::new()), mk(vec!["Int"])];
            if jdk_order {
                jdk_members.reverse();
            }
            let mut classes = builtin_kotlin_classes();
            classes.push(BinaryClass {
                fqn: "java.util.List".to_string(),
                simple_name: "List".to_string(),
                package: "java.util".to_string(),
                kind: BinaryClassKind::Interface,
                super_fqn: None,
                value_class_underlying: None,
                interfaces: Vec::new(),
                members: jdk_members,
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                jar_id: 0,
                is_deprecated: false,
            });
            merge_mapped_jvm_members(&mut classes);
            let list = classes
                .iter()
                .find(|c| c.fqn == "kotlin.collections.List")
                .expect("kotlin.collections.List builtin");
            let arities: Vec<usize> = list
                .members
                .iter()
                .filter(|m| &*m.name == "listIterator")
                .map(|m| m.param_types().len())
                .collect();
            assert!(
                arities.contains(&0),
                "listIterator() must survive the merge (visit order reversed: {jdk_order}), got arities {arities:?}"
            );
            assert!(
                arities.contains(&1),
                "listIterator(int) must also be kept (visit order reversed: {jdk_order}), got arities {arities:?}"
            );
        }
    }

    #[test]
    fn unsigned_types_are_not_numbers() {
        let idx = BinaryIndex::build(&[], None, None);
        let number_subtypes = idx
            .subtypes
            .get("kotlin.Number")
            .cloned()
            .unwrap_or_default();
        let fqn_of = |ci: u32| idx.classes[ci as usize].fqn.as_str();
        for unsigned in [
            "kotlin.UInt",
            "kotlin.ULong",
            "kotlin.UByte",
            "kotlin.UShort",
        ] {
            let cls = idx
                .lookup_fqn(unsigned)
                .unwrap_or_else(|| panic!("{unsigned}"));
            assert_ne!(
                cls.super_fqn.as_deref(),
                Some("kotlin.Number"),
                "{unsigned} must not extend kotlin.Number"
            );
            assert!(
                !number_subtypes.iter().any(|&ci| fqn_of(ci) == unsigned),
                "{unsigned} must not be registered as a subtype of kotlin.Number"
            );
        }
        assert!(
            number_subtypes.iter().any(|&ci| fqn_of(ci) == "kotlin.Int"),
            "signed numeric types must remain Number subtypes"
        );
    }

    #[test]
    fn jvm_supertype_names_map_to_binary_fqns_independently() {
        use std::io::{Cursor, Write};

        // Minimal JVM class file: `public class com/example/Child extends java/util/Map$Entry`.
        // The raw supertype name is written literally here (not produced by the mapping helper),
        // so this exercises the production mapping in `read_classes_from_zip` end-to-end.
        let mut class_bytes = Vec::new();
        class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        class_bytes.extend_from_slice(&0u16.to_be_bytes()); // minor
        class_bytes.extend_from_slice(&52u16.to_be_bytes()); // major
        class_bytes.extend_from_slice(&5u16.to_be_bytes()); // constant pool count
        for (class_idx, utf8) in [(1u16, "com/example/Child"), (3, "java/util/Map$Entry")] {
            class_bytes.push(1); // Utf8
            class_bytes.extend_from_slice(&(utf8.len() as u16).to_be_bytes());
            class_bytes.extend_from_slice(utf8.as_bytes());
            class_bytes.push(7); // Class
            class_bytes.extend_from_slice(&class_idx.to_be_bytes());
        }
        class_bytes.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
        class_bytes.extend_from_slice(&2u16.to_be_bytes()); // this_class
        class_bytes.extend_from_slice(&4u16.to_be_bytes()); // super_class
        class_bytes.extend_from_slice(&[0; 8]); // interfaces, fields, methods, attributes

        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Child.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&class_bytes).unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let child = classes
            .iter()
            .find(|c| c.fqn == "com.example.Child")
            .expect("Child class must be indexed");
        assert_eq!(child.super_fqn.as_deref(), Some("java.util.Map.Entry"));
    }

    #[test]
    fn jar_cache_invalidates_same_size_rewrite_with_restored_mtime() {
        // #378: second-granularity mtime + size used to accept a stale cache entry.
        use std::io::{Cursor, Write};
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        let simple_class = |internal_name: &str| {
            let mut class_bytes = Vec::new();
            class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            class_bytes.extend_from_slice(&0u16.to_be_bytes());
            class_bytes.extend_from_slice(&52u16.to_be_bytes());
            class_bytes.extend_from_slice(&5u16.to_be_bytes()); // constant pool count
            for (class_idx, utf8) in [(1u16, internal_name), (3, "java/lang/Object")] {
                class_bytes.push(1); // Utf8
                class_bytes.extend_from_slice(&(utf8.len() as u16).to_be_bytes());
                class_bytes.extend_from_slice(utf8.as_bytes());
                class_bytes.push(7); // Class
                class_bytes.extend_from_slice(&class_idx.to_be_bytes());
            }
            class_bytes.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
            class_bytes.extend_from_slice(&2u16.to_be_bytes()); // this_class
            class_bytes.extend_from_slice(&4u16.to_be_bytes()); // super_class
            class_bytes.extend_from_slice(&[0; 8]); // interfaces, fields, methods, attributes
            class_bytes
        };
        let write_jar = |internal_name: &str| {
            let class = simple_class(internal_name);
            let mut zip_bytes = Vec::new();
            {
                let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
                let opts = zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored);
                zip.start_file(format!("{internal_name}.class"), opts)
                    .unwrap();
                zip.write_all(&class).unwrap();
                zip.finish().unwrap();
            }
            std::fs::write(&jar, zip_bytes).unwrap();
        };

        write_jar("com/example/A");
        let original_len = std::fs::metadata(&jar).unwrap().len();
        let original_mtime = std::fs::metadata(&jar).unwrap().modified().unwrap();
        assert_eq!(
            load_or_index_jar(&jar, None, Some(&cache), &FxHashMap::default())[0].fqn,
            "com.example.A"
        );

        write_jar("com/example/B");
        assert_eq!(std::fs::metadata(&jar).unwrap().len(), original_len);
        std::fs::File::options()
            .write(true)
            .open(&jar)
            .unwrap()
            .set_modified(original_mtime)
            .unwrap();
        assert_eq!(
            load_or_index_jar(&jar, None, Some(&cache), &FxHashMap::default())[0].fqn,
            "com.example.B",
            "same size + restored second-granularity mtime must still invalidate"
        );
    }

    #[test]
    fn stale_jar_cache_header_is_rejected_without_deserializing_payload() {
        let _serial = CACHE_READ_COUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // #446: a version bump used to deserialize every cached JAR before rejecting it.
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        std::fs::write(&jar, b"not a zip").unwrap();
        let stamp = jar_stamp(&jar).unwrap();
        let cf = tmp.path().join("cache.bin");
        let header = JarCacheHeader {
            format_version: CACHE_FORMAT_VERSION - 1,
            stamp,
            sources_jar: None,
            content_hash: if stamp.is_trusted() {
                None
            } else {
                hash_file(&jar)
            },
        };
        let underlyings = FxHashMap::default();
        let data = encode_cached_jar_payload(&underlyings, 0, &[]).unwrap();
        let mut bytes = header.encode();
        bytes.extend_from_slice(&data);
        std::fs::write(&cf, bytes).unwrap();

        clear_cache_read_counts();
        assert!(read_cached_jar(&cf, &jar, None, stamp, None).is_none());
        assert_eq!(
            take_cache_read_count(&cf),
            0,
            "a stale header must be rejected before the payload is decoded"
        );
    }

    #[test]
    fn jar_cache_rejects_trailing_bytes_after_payload() {
        let _serial = CACHE_READ_COUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // #446: `postcard::from_bytes` rejected trailing data, but only after decoding;
        // `take_from_bytes` keeps that guarantee with the new header split.
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        std::fs::write(&jar, b"not a zip").unwrap();
        let stamp = jar_stamp(&jar).unwrap();
        let cf = tmp.path().join("cache.bin");
        let classes = vec![builtin_kotlin_classes().into_iter().next().unwrap()];
        write_cached_jar(
            &cf,
            &jar,
            stamp,
            None,
            &FxHashMap::default(),
            &classes,
            0,
        );
        let mut raw = std::fs::read(&cf).unwrap();
        raw.push(0);
        std::fs::write(&cf, raw).unwrap();

        clear_cache_read_counts();
        assert!(read_cached_jar(&cf, &jar, None, stamp, None).is_none());
        assert_eq!(take_cache_read_count(&cf), 0);
    }

    fn cached_class(fqn: &str, members: Vec<BinaryMember>) -> BinaryClass {
        BinaryClass {
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap().to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: None,
            is_deprecated: false,
            jar_id: 0,
        }
    }

    fn member_returning(name: &str, ty: &str) -> BinaryMember {
        BinaryMember::new(
            name,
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
            ty,
        )
    }

    fn collect_arcs(classes: &[BinaryClass]) -> Vec<Arc<str>> {
        let mut out = Vec::new();
        for cls in classes {
            if let Some(underlying) = &cls.value_class_underlying {
                out.push(underlying.clone());
            }
            for m in &cls.members {
                out.push(m.name.clone());
                out.push(m.return_type.clone());
                if let Some(recv) = &m.receiver_type {
                    out.push(recv.clone());
                }
                if let Some(tps) = &m.type_params {
                    out.extend(tps.iter().cloned());
                }
                out.extend(m.context_receiver_types.iter().cloned());
                if let Some(params) = &m.params {
                    out.extend(params.types.iter().cloned());
                    out.extend(params.names.iter().cloned());
                }
            }
        }
        out
    }

    fn distinct_arc_count(arcs: &[Arc<str>]) -> usize {
        let mut seen = std::collections::HashSet::new();
        for arc in arcs {
            seen.insert(Arc::as_ptr(arc));
        }
        seen.len()
    }

    #[test]
    fn context_types_prefer_receivers_and_fall_back_to_context_parameters() {
        let param = kotlin_meta::DecodedKotlinParam {
            name: "ctx".to_string(),
            ty: Some("kotlin.Int".to_string()),
            has_default: false,
            is_vararg: false,
        };
        assert_eq!(
            decoded_context_types(&[], std::slice::from_ref(&param)),
            vec!["kotlin.Int".to_string()]
        );
        assert_eq!(
            decoded_context_types(&["kotlin.String".to_string()], &[param]),
            vec!["kotlin.String".to_string()],
            "the receiver view is canonical when both proto views are present"
        );
    }

    #[test]
    fn warm_jar_cache_preserves_context_receiver_types() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        std::fs::write(&jar, b"not a zip").unwrap();
        let stamp = jar_stamp(&jar).unwrap();
        let cf = tmp.path().join("cache.bin");
        let mut member = member_returning("log", "kotlin.Unit");
        member.context_receiver_types = vec![
            Arc::<str>::from("com.ex.Logger"),
            Arc::<str>::from("com.ex.Audit"),
        ]
        .into_boxed_slice();
        let mut peer = member_returning("audit", "kotlin.Unit");
        peer.context_receiver_types =
            vec![Arc::<str>::from("com.ex.Logger")].into_boxed_slice();
        let classes = vec![cached_class("com.ex.LogKt", vec![member, peer])];
        write_cached_jar(&cf, &jar, stamp, None, &FxHashMap::default(), &classes, 0);
        let loaded = read_cached_jar(&cf, &jar, None, stamp, None).unwrap();
        let got = &loaded.classes[0].members[0].context_receiver_types;
        let want = &classes[0].members[0].context_receiver_types;
        assert_eq!(
            got.iter().map(|s| &**s).collect::<Vec<_>>(),
            want.iter().map(|s| &**s).collect::<Vec<_>>(),
            "context receiver spellings must survive the warm cache"
        );
        assert!(
            Arc::ptr_eq(&loaded.classes[0].members[0].context_receiver_types[0],
                &loaded.classes[0].members[1].context_receiver_types[0]),
            "identical warm-cache context strings must share one Arc<str>"
        );
    }

    #[test]
    fn warm_jar_cache_shares_identical_member_strings() {
        // #490: postcard used to allocate one `Arc<str>` per member field on every warm
        // read, even when every field spelled the same type.
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        std::fs::write(&jar, b"not a zip").unwrap();
        let stamp = jar_stamp(&jar).unwrap();
        let cf = tmp.path().join("cache.bin");
        // Distinct allocations with identical content, like a cold parse before interning.
        let classes = vec![cached_class(
            "com.ex.Foo",
            vec![
                member_returning("first", "kotlin.String"),
                member_returning("second", "kotlin.String"),
            ],
        )];
        write_cached_jar(&cf, &jar, stamp, None, &FxHashMap::default(), &classes, 0);
        let loaded = read_cached_jar(&cf, &jar, None, stamp, None).unwrap();
        assert!(
            Arc::ptr_eq(
                &loaded.classes[0].members[0].return_type,
                &loaded.classes[0].members[1].return_type,
            ),
            "identical cached strings must share one Arc<str>"
        );
    }

    #[test]
    fn warm_jar_cache_shares_strings_and_matches_cold_index() {
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("lib.jar");
        std::fs::write(&jar, b"not a zip").unwrap();
        let stamp = jar_stamp(&jar).unwrap();
        let cf = tmp.path().join("cache.bin");
        let mut members = Vec::new();
        for i in 0..4 {
            members.push(member_returning(&format!("m{i}"), "kotlin.String"));
            members.push(member_returning(&format!("n{i}"), "kotlin.Int"));
        }
        let mut classes = vec![cached_class("com.ex.Foo", members)];
        // `jar_id` is not serialized; normalize it so the content comparison is meaningful.
        classes[0].jar_id = 0;
        write_cached_jar(&cf, &jar, stamp, None, &FxHashMap::default(), &classes, 0);
        let loaded = read_cached_jar(&cf, &jar, None, stamp, None).unwrap();
        assert_eq!(format!("{:?}", loaded.classes), format!("{:?}", classes));
        let arcs = collect_arcs(&loaded.classes);
        let distinct = distinct_arc_count(&arcs);
        assert!(arcs.len() > 2);
        assert!(
            distinct < arcs.len(),
            "expected sharing, got {distinct} distinct of {} string fields",
            arcs.len()
        );
    }

    #[test]
    fn warm_jar_cache_shares_strings_across_archives() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let jars_dir = cache.join("jars");
        std::fs::create_dir_all(&jars_dir).unwrap();
        let mut jars = Vec::new();
        for i in 0..2 {
            let jar = tmp.path().join(format!("{i}.jar"));
            std::fs::write(&jar, b"not a zip").unwrap();
            let stamp = jar_stamp(&jar).unwrap();
            let cf = jar_cache_path(&jar, Some(&jars_dir)).unwrap();
            let classes = vec![cached_class(
                &format!("com.ex.C{i}"),
                vec![member_returning("m", "kotlin.String")],
            )];
            write_cached_jar(
                &cf,
                &jar,
                stamp,
                None,
                &FxHashMap::default(),
                &classes,
                value_classes_fingerprint(&FxHashMap::default()),
            );
            jars.push((jar, None));
        }

        let idx = BinaryIndex::build(&jars, Some(&cache), None);
        let a = idx.lookup_fqn("com.ex.C0").unwrap();
        let b = idx.lookup_fqn("com.ex.C1").unwrap();
        assert!(Arc::ptr_eq(
            &a.members[0].return_type,
            &b.members[0].return_type,
        ));
    }

    #[test]
    fn protected_jvm_members_are_indexed_and_marked() {
        // #447: `View.onDraw` and friends are protected, so `ACC_PUBLIC`-only indexing
        // dropped every protected Android/Java member.
        use std::io::{Cursor, Write};

        let utf8 = |s: &str| {
            let mut v = vec![1u8];
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s.as_bytes());
            v
        };
        let class_ref = |idx: u16| {
            let mut v = vec![7u8];
            v.extend_from_slice(&idx.to_be_bytes());
            v
        };
        let entries = vec![
            utf8("com/example/View"),
            class_ref(1),
            utf8("java/lang/Object"),
            class_ref(3),
            utf8("onDraw"),
            utf8("(I)V"),
            utf8("mPadding"),
            utf8("I"),
            utf8("secret"),
            utf8("hidden"),
        ];
        let mut b = Vec::new();
        b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes());
        b.extend_from_slice(&52u16.to_be_bytes());
        b.extend_from_slice(&((entries.len() + 1) as u16).to_be_bytes());
        for e in &entries {
            b.extend_from_slice(e);
        }
        b.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
        b.extend_from_slice(&2u16.to_be_bytes()); // this
        b.extend_from_slice(&4u16.to_be_bytes()); // super
        b.extend_from_slice(&0u16.to_be_bytes()); // interfaces
        b.extend_from_slice(&2u16.to_be_bytes()); // fields
        for (flags, name, desc) in [(0x0004u16, 7u16, 8u16), (0x0002, 10, 8)] {
            b.extend_from_slice(&flags.to_be_bytes());
            b.extend_from_slice(&name.to_be_bytes());
            b.extend_from_slice(&desc.to_be_bytes());
            b.extend_from_slice(&0u16.to_be_bytes()); // attributes
        }
        b.extend_from_slice(&2u16.to_be_bytes()); // methods
        for (flags, name) in [(0x0004u16, 5u16), (0x0002, 9)] {
            b.extend_from_slice(&flags.to_be_bytes());
            b.extend_from_slice(&name.to_be_bytes());
            b.extend_from_slice(&6u16.to_be_bytes()); // descriptor
            b.extend_from_slice(&0u16.to_be_bytes()); // attributes
        }
        b.extend_from_slice(&0u16.to_be_bytes()); // class attributes

        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/View.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&b).unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let view = classes.iter().find(|c| c.fqn == "com.example.View").unwrap();
        let on_draw = view.members.iter().find(|m| &*m.name == "onDraw").unwrap();
        assert!(on_draw.is_protected());
        let padding = view.members.iter().find(|m| &*m.name == "mPadding").unwrap();
        assert!(padding.is_protected());
        assert!(!view.members.iter().any(|m| &*m.name == "secret"));
        assert!(!view.members.iter().any(|m| &*m.name == "hidden"));
    }

    #[test]
    fn failed_jar_read_is_never_cached_as_authoritative_empty() {
        // #378: caching the empty result of a failed archive read made the failure sticky.
        let tmp = tempfile::tempdir().unwrap();
        let jar = tmp.path().join("bad.jar");
        let cache = tmp.path().join("cache");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(&jar, b"not a zip archive").unwrap();
        assert!(load_or_index_jar(&jar, None, Some(&cache), &FxHashMap::default()).is_empty());
        assert_eq!(
            std::fs::read_dir(&cache).unwrap().count(),
            0,
            "a failed index must not be persisted"
        );
    }

    #[test]
    fn jvm_deprecated_annotation_marks_binary_member() {
        use std::io::{Cursor, Write};

        let utf8 = |s: &str| {
            let mut v = vec![1u8];
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s.as_bytes());
            v
        };
        let class = |idx: u16| {
            let mut v = vec![7u8];
            v.extend_from_slice(&idx.to_be_bytes());
            v
        };
        let entries = vec![
            utf8("com/example/Legacy"),
            class(1),
            utf8("java/lang/Object"),
            class(3),
            utf8("oldMethod"),
            utf8("()I"),
            utf8("RuntimeVisibleAnnotations"),
            utf8("Ljava/lang/Deprecated;"),
        ];
        let mut ann = Vec::new();
        ann.extend_from_slice(&1u16.to_be_bytes());
        ann.extend_from_slice(&8u16.to_be_bytes());
        ann.extend_from_slice(&0u16.to_be_bytes());

        let mut class_bytes = Vec::new();
        class_bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        class_bytes.extend_from_slice(&0u16.to_be_bytes());
        class_bytes.extend_from_slice(&52u16.to_be_bytes());
        class_bytes.extend_from_slice(&((entries.len() + 1) as u16).to_be_bytes());
        for entry in &entries {
            class_bytes.extend_from_slice(entry);
        }
        class_bytes.extend_from_slice(&0x0021u16.to_be_bytes());
        class_bytes.extend_from_slice(&2u16.to_be_bytes());
        class_bytes.extend_from_slice(&4u16.to_be_bytes());
        class_bytes.extend_from_slice(&[0; 6]); // interfaces, fields, methods placeholder
        // The six zero bytes above cover interfaces + fields + methods; rewrite methods below.
        class_bytes.truncate(class_bytes.len() - 2);
        class_bytes.extend_from_slice(&1u16.to_be_bytes()); // methods
        class_bytes.extend_from_slice(&0x0001u16.to_be_bytes());
        class_bytes.extend_from_slice(&5u16.to_be_bytes());
        class_bytes.extend_from_slice(&6u16.to_be_bytes());
        class_bytes.extend_from_slice(&1u16.to_be_bytes());
        class_bytes.extend_from_slice(&7u16.to_be_bytes());
        class_bytes.extend_from_slice(&(ann.len() as u32).to_be_bytes());
        class_bytes.extend_from_slice(&ann);
        class_bytes.extend_from_slice(&0u16.to_be_bytes()); // class attributes

        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Legacy.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&class_bytes).unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let legacy = classes
            .iter()
            .find(|c| c.fqn == "com.example.Legacy")
            .expect("Legacy indexed");
        let method = legacy
            .members
            .iter()
            .find(|m| &*m.name == "oldMethod")
            .expect("oldMethod indexed");
        assert!(method.is_deprecated(), "JVM @Deprecated must reach BinaryMember");
    }

    #[test]
    fn multi_release_versioned_class_never_evicts_base_class() {
        use std::io::{Cursor, Write};

        // Minimal public JVM class with a chosen internal name and superclass.
        fn class_bytes(internal_name: &str, super_name: &str) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            bytes.extend_from_slice(&0u16.to_be_bytes()); // minor
            bytes.extend_from_slice(&52u16.to_be_bytes()); // major
            bytes.extend_from_slice(&5u16.to_be_bytes()); // constant pool count
            for (class_idx, utf8) in [(1u16, internal_name), (3, super_name)] {
                bytes.push(1); // Utf8
                bytes.extend_from_slice(&(utf8.len() as u16).to_be_bytes());
                bytes.extend_from_slice(utf8.as_bytes());
                bytes.push(7); // Class
                bytes.extend_from_slice(&class_idx.to_be_bytes());
            }
            bytes.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
            bytes.extend_from_slice(&2u16.to_be_bytes()); // this_class
            bytes.extend_from_slice(&4u16.to_be_bytes()); // super_class
            bytes.extend_from_slice(&[0; 8]); // interfaces, fields, methods, attributes
            bytes
        }

        // `META-INF/versions/**` entries come first in ZIP order and declare the same FQN,
        // so without the multi-release filter they would evict the base class (#315).
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            let opts = zip::write::SimpleFileOptions::default();
            for (path, super_name) in [
                (
                    "META-INF/versions/9/com/example/Versioned.class",
                    "java/lang/String",
                ),
                (
                    "META-INF/versions/21/com/example/Versioned.class",
                    "java/lang/Integer",
                ),
                ("com/example/Versioned.class", "java/util/List"),
            ] {
                zip.start_file(path, opts).unwrap();
                zip.write_all(&class_bytes("com/example/Versioned", super_name))
                    .unwrap();
            }
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let versioned: Vec<&BinaryClass> = classes
            .iter()
            .filter(|c| c.fqn == "com.example.Versioned")
            .collect();
        assert_eq!(
            versioned.len(),
            1,
            "only the base class may be indexed, got {versioned:?}"
        );
        assert_eq!(versioned[0].super_fqn.as_deref(), Some("java.util.List"));
    }

    #[test]
    fn binary_supertype_edges_are_fqns_resolvable_by_lookup() {
        let mut classes = builtin_kotlin_classes();
        classes.push(BinaryClass {
            fqn: "java.util.Collection".to_string(),
            value_class_underlying: None,
            simple_name: "Collection".to_string(),
            package: "java.util".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                "stream",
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
                "Any",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        classes.push(BinaryClass {
            fqn: "java.util.List".to_string(),
            simple_name: "List".to_string(),
            package: "java.util".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: Some("java.util.Collection".to_string()),
            value_class_underlying: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        classes.push(BinaryClass {
            fqn: "com.example.MyList".to_string(),
            value_class_underlying: None,
            simple_name: "MyList".to_string(),
            package: "com.example".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: vec![map_jvm_internal_to_binary_fqn("java/util/List")],
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        let mut idx = BinaryIndex {
            classes,
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        // Nested JVM types must use the same `$` -> `.` identity as `BinaryClass.fqn`.
        assert_eq!(
            map_jvm_internal_to_binary_fqn("java/util/Map$Entry"),
            "java.util.Map.Entry"
        );
        // The JDK member merge must walk the now-resolvable JVM supertype chain too.
        assert!(
            idx.lookup_fqn("kotlin.collections.List")
                .expect("kotlin.collections.List")
                .members
                .iter()
                .any(|m| &*m.name == "stream"),
            "Collection.stream must merge into kotlin.collections.List via java.util.List"
        );

        let my_list = idx.lookup_fqn("com.example.MyList").expect("MyList");
        let mut seen = rustc_hash::FxHashSet::default();
        let mut queue: Vec<String> = my_list.interfaces.clone();
        let mut found_stream = false;
        while let Some(fqn) = queue.pop() {
            if !seen.insert(fqn.clone()) {
                continue;
            }
            let Some(cls) = idx.lookup_fqn(&fqn) else {
                continue;
            };
            if cls.members.iter().any(|m| &*m.name == "stream") {
                found_stream = true;
            }
            if let Some(ref s) = cls.super_fqn {
                queue.push(s.clone());
            }
            queue.extend(cls.interfaces.iter().cloned());
        }
        assert!(
            found_stream,
            "Collection.stream unreachable from MyList through {:?}",
            my_list.interfaces
        );
    }

    #[test]
    fn builtin_collections_expose_core_members_and_nested_entry_types() {
        let idx = BinaryIndex::build(&[], None, None);
        let has = |fqn: &str, name: &str| {
            idx.lookup_fqn(fqn)
                .map_or(false, |c| c.members.iter().any(|m| &*m.name == name))
        };
        // #47: the members that the JDK interfaces actually declare are present.
        for name in ["get", "iterator", "size", "contains", "subList"] {
            assert!(has("kotlin.collections.List", name), "List.{name} missing");
        }
        for name in ["add", "remove", "removeAt", "set", "clear"] {
            assert!(
                has("kotlin.collections.MutableList", name),
                "MutableList.{name} missing"
            );
        }
        for name in ["add", "remove"] {
            assert!(has("kotlin.collections.MutableSet", name), "MutableSet.{name}" );
        }
        for name in ["put", "remove", "getOrPut", "containsKey"] {
            assert!(has("kotlin.collections.MutableMap", name), "MutableMap.{name}");
        }

        // #54: nested types of the builtin collection interfaces.
        assert!(idx.lookup_fqn("kotlin.collections.Map.Entry").is_some());
        assert!(
            idx.lookup_fqn("kotlin.collections.MutableMap.MutableEntry")
                .is_some()
        );
        assert!(
            idx.lookup_nested_classes("kotlin.collections.Map")
                .iter()
                .any(|c| c.simple_name == "Entry"),
            "Map.Entry must be registered as a nested type of Map"
        );
        assert!(has("kotlin.collections.Map.Entry", "key"));
        assert!(has("kotlin.collections.Map.Entry", "value"));
    }

    /// #371: synthetic builtin members must declare parameter names, otherwise named
    /// arguments (`l.removeAt(index = 0)`) have nothing to bind to.
    #[test]
    fn builtin_members_declare_parameter_names() {
        let idx = BinaryIndex::build(&[], None, None);
        let param_names = |fqn: &str, name: &str| -> Vec<String> {
            idx.lookup_fqn(fqn)
                .and_then(|c| c.members.iter().find(|m| &*m.name == name))
                .map(|m| m.param_names().iter().map(|n| n.to_string()).collect())
                .unwrap_or_default()
        };
        assert_eq!(
            param_names("kotlin.collections.MutableList", "removeAt"),
            ["index"]
        );
        assert_eq!(
            param_names("kotlin.collections.List", "subList"),
            ["fromIndex", "toIndex"]
        );
        assert_eq!(
            param_names("kotlin.collections.Map", "getOrDefault"),
            ["key", "defaultValue"]
        );
        assert_eq!(param_names("kotlin.String", "substring")[0], "startIndex");
        assert_eq!(param_names("kotlin.String", "get"), ["index"]);
    }

    #[test]
    fn builtin_collection_members_merge_with_real_jvm_class() {
        // #47: when the real JDK class for a mapped FQN is present, its members are merged
        // into the synthetic builtin instead of being shadowed by it.
        let mut classes = builtin_kotlin_classes();
        classes.push(BinaryClass {
            fqn: "java.util.List".to_string(),
            simple_name: "List".to_string(),
            package: "java.util".to_string(),
            kind: BinaryClassKind::Interface,
            super_fqn: None,
            value_class_underlying: None,
            interfaces: Vec::new(),
            members: vec![
                BinaryMember::new(
                    "get",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Int".to_string()],
                    vec!["index".to_string()],
                    &[],
                    "Any",
                ),
                BinaryMember::new(
                    "add",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Any".to_string()],
                    vec!["element".to_string()],
                    &[],
                    "Boolean",
                ),
                BinaryMember::new(
                    "add",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Int".to_string(), "Any".to_string()],
                    vec!["index".to_string(), "element".to_string()],
                    &[],
                    "Unit",
                ),
                BinaryMember::new(
                    "addFirst",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    None,
                    vec!["Any".to_string()],
                    vec!["element".to_string()],
                    &[],
                    "Unit",
                ),
            ],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 0,
            is_deprecated: false,
        });
        let mut idx = BinaryIndex {
            classes,
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();
        let list = idx.lookup_fqn("kotlin.collections.List").unwrap();
        let get = list.members.iter().find(|m| &*m.name == "get").unwrap();
        assert_eq!(
            get.param_types().len(),
            1,
            "real java.util.List.get(index) must replace the 0-arg synthetic member"
        );
        // Read-only List must not gain JDK mutators (including JDK 21 SequencedCollection ones).
        assert!(
            !list.members.iter().any(|m| matches!(&*m.name, "add" | "addFirst")),
            "read-only List exposed a mutator: {:?}",
            list.members.iter().map(|m| &*m.name).collect::<Vec<_>>()
        );
        // MutableList keeps every arity-distinct overload of a merged JDK member.
        let mutable = idx.lookup_fqn("kotlin.collections.MutableList").unwrap();
        let add_arities: Vec<usize> = mutable
            .members
            .iter()
            .filter(|m| &*m.name == "add")
            .map(|m| m.param_types().len())
            .collect();
        assert!(add_arities.contains(&1) && add_arities.contains(&2), "{add_arities:?}");
    }

    #[test]
    fn binary_member_is_compact_and_dedups_classes() {
        assert!(
            std::mem::size_of::<BinaryMember>() <= 96,
            "BinaryMember size {} exceeded 96 bytes",
            std::mem::size_of::<BinaryMember>()
        );
        let mk = |pkg: &str, fqn: &str| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: pkg.to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        };
        let mut idx = BinaryIndex {
            classes: vec![
                mk("com.example", "com.example.Dup"),
                mk("com.example", "com.example.Dup"),
                mk("android.app", "android.app.AlertDialog"),
                mk("android.app", "android.app.AlertDialog.Builder"),
            ],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();
        assert_eq!(
            idx.classes.len(),
            3,
            "duplicate FQN should be evicted in-place"
        );
        assert_eq!(
            idx.lookup_nested_classes("android.app.AlertDialog").len(),
            1
        );
        assert!(idx.lookup_subpackages("").iter().any(|p| &**p == "android"));
        assert!(
            idx.lookup_subpackages("android")
                .iter()
                .any(|p| &**p == "app")
        );
    }

    #[test]
    fn jar_scope_prefers_module_jar_and_keeps_build_logic_only_as_last_resort() {
        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        let mut idx = BinaryIndex {
            jars: vec![
                (PathBuf::from("app-lib.jar"), None),
                (PathBuf::from("build-logic.jar"), None),
            ],
            classes: vec![
                mk("com.example.Foo", 0),
                mk("com.example.Foo", 1),
                mk("com.example.OnlyBuildLogic", 1),
            ],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();
        assert_eq!(
            idx.classes.len(),
            3,
            "one version per JarId must be retained"
        );

        // No scope: historical first-match behavior.
        assert_eq!(idx.lookup_fqn("com.example.Foo").unwrap().jar_id, 0);
        assert!(idx.lookup_fqn("com.example.OnlyBuildLogic").is_some());

        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };

        // :app prefers its own Foo, and a build-logic-only class stays resolvable as the
        // last candidate instead of disappearing (#490).
        let app_scope = JarScope {
            preferred: set(&[0]),
            build_script_only: set(&[1]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Foo", Some(&app_scope))
                .unwrap()
                .jar_id,
            0
        );
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.OnlyBuildLogic", Some(&app_scope))
                .unwrap()
                .jar_id,
            1,
            "the only definition must stay resolvable"
        );

        // :build-logic sees its own Foo version and its own classes.
        let build_logic_scope = JarScope {
            preferred: set(&[1]),
            build_script_only: set(&[1]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Foo", Some(&build_logic_scope))
                .unwrap()
                .jar_id,
            1
        );
        assert!(idx
            .lookup_fqn_with_scope("com.example.OnlyBuildLogic", Some(&build_logic_scope))
            .is_some());

        // Unknown/empty module set falls back to the global lookup unchanged.
        let unknown_scope = JarScope {
            preferred: set(&[]),
            build_script_only: set(&[1]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Foo", Some(&unknown_scope))
                .unwrap()
                .jar_id,
            0
        );
        assert!(idx
            .lookup_fqn_with_scope("com.example.OnlyBuildLogic", Some(&unknown_scope))
            .is_some());
    }

    /// #490: the module scope is a preference, not a filter. A class whose only definition
    /// lives in a JAR the module does not list must still resolve, and an in-scope version
    /// must win when both exist.
    #[test]
    fn jar_scope_never_hides_the_only_definition() {
        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        let mut idx = BinaryIndex {
            jars: vec![(PathBuf::from("app-lib.jar"), None), (PathBuf::from("other.jar"), None)],
            classes: vec![mk("com.example.Foo", 1)],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };
        let scope = JarScope {
            preferred: set(&[0]),
            build_script_only: set(&[1]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Foo", Some(&scope))
                .map(|c| c.jar_id),
            Some(1),
            "an unlisted JAR holding the only definition must stay resolvable"
        );
        assert_eq!(idx.lookup_simple_with_scope("Foo", Some(&scope)).len(), 1);

        // Both JARs define Foo: the in-scope version wins, the other stays as fallback.
        idx.classes.push(mk("com.example.Foo", 0));
        idx.rebuild_maps();
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Foo", Some(&scope))
                .map(|c| c.jar_id),
            Some(0)
        );
        let simple: Vec<u32> = idx
            .lookup_simple_with_scope("Foo", Some(&scope))
            .iter()
            .map(|c| c.jar_id)
            .collect();
        assert_eq!(simple, vec![0, 1]);
    }

    /// #529: a synthetic builtin stub shares its FQN with the real stdlib class. A module
    /// scope that does not list the stdlib JAR only ranks that JAR as out of scope; it must
    /// never make the hand-written stub win. The stub stays as the last-resort fallback.
    #[test]
    fn synthetic_builtin_never_outranks_real_jar_class_under_scope() {
        let mk = |fqn: &str, jar_id: u32| BinaryClass {
            value_class_underlying: None,
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p)
                .unwrap_or("")
                .to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: None,
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id,
            is_deprecated: false,
        };
        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };
        let mut idx = BinaryIndex {
            jars: vec![
                (PathBuf::from("kotlin-stdlib.jar"), None),
                (PathBuf::from("app.jar"), None),
            ],
            classes: vec![
                mk("kotlin.text.Regex", 0),
                mk("kotlin.text.Regex", BUILTIN_JAR_ID),
            ],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        let scope = JarScope {
            preferred: set(&[1]),
            build_script_only: set(&[]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("kotlin.text.Regex", Some(&scope))
                .map(|c| c.jar_id),
            Some(0),
            "the real stdlib class must outrank its synthetic stub"
        );
        let simple: Vec<u32> = idx
            .lookup_simple_with_scope("Regex", Some(&scope))
            .iter()
            .map(|c| c.jar_id)
            .collect();
        assert_eq!(simple, vec![0, BUILTIN_JAR_ID]);

        // A build-logic-only real class is still real code: the stub ranks behind it too.
        let build_logic_scope = JarScope {
            preferred: set(&[1]),
            build_script_only: set(&[0]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("kotlin.text.Regex", Some(&build_logic_scope))
                .map(|c| c.jar_id),
            Some(0)
        );

        // The stub must remain resolvable when it is the only definition.
        idx.classes.remove(0);
        idx.rebuild_maps();
        assert_eq!(
            idx.lookup_fqn_with_scope("kotlin.text.Regex", Some(&scope))
                .map(|c| c.jar_id),
            Some(BUILTIN_JAR_ID),
            "a stub that is the only definition must still resolve"
        );
    }

    #[test]
    fn scoped_jar_scope_restores_previous_scope_on_drop() {
        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            set
        };
        let outer = JarScope {
            preferred: Arc::new(set(&[0])),
            build_script_only: Arc::new(set(&[])),
        };
        let guard = scoped_jar_scope(Some(outer));
        assert!(current_jar_scope()
            .unwrap()
            .preferred
            .contains(0));
        {
            let inner = JarScope {
                preferred: Arc::new(set(&[1])),
                build_script_only: Arc::new(set(&[1])),
            };
            let _inner_guard = scoped_jar_scope(Some(inner));
            let current = current_jar_scope().unwrap();
            assert!(current.preferred.contains(1));
            assert!(!current.preferred.contains(0));
        }
        assert!(
            current_jar_scope().unwrap().preferred.contains(0),
            "dropping the inner guard must restore the outer scope"
        );
        drop(guard);
        assert!(
            current_jar_scope().is_none(),
            "dropping the outer guard must restore the empty scope"
        );
    }

    /// #503 perf follow-up: a keyed install is skipped while the key is unchanged, and every
    /// explicit install (or guard) invalidates the key so a stale scope is never trusted.
    #[test]
    fn keyed_jar_scope_install_skips_only_an_unchanged_scope() {
        let scope = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            JarScope {
                preferred: Arc::new(set),
                build_script_only: Arc::new(JarSet::default()),
            }
        };
        let key_of = |scope: &JarScope| {
            (
                Arc::as_ptr(&scope.preferred) as usize,
                Arc::as_ptr(&scope.build_script_only) as usize,
            )
        };
        clear_jar_scope();
        let a = scope(&[0]);
        let key = key_of(&a);
        let mut builds = 0;

        set_jar_scope_if(key, || {
            builds += 1;
            Some(a.clone())
        });
        assert_eq!(builds, 1);
        assert!(current_jar_scope().unwrap().preferred.contains(0));

        // Same key: the closure must not run and the installed scope must survive.
        set_jar_scope_if(key, || {
            builds += 1;
            None
        });
        assert_eq!(builds, 1, "an unchanged key must not rebuild the scope");
        assert!(current_jar_scope().unwrap().preferred.contains(0));

        // An explicit install has no key, so the next keyed install must recompute.
        set_jar_scope(Some(scope(&[1])));
        assert!(current_jar_scope().unwrap().preferred.contains(1));
        set_jar_scope_if(key, || {
            builds += 1;
            Some(a.clone())
        });
        assert_eq!(builds, 2, "an explicit install must invalidate the key");
        assert!(current_jar_scope().unwrap().preferred.contains(0));

        // A guard restores the key it found on drop, not the key installed inside it.
        let b = scope(&[2]);
        let key_b = key_of(&b);
        let guard = scoped_jar_scope(Some(scope(&[3])));
        set_jar_scope_if(key_b, || {
            builds += 1;
            Some(b.clone())
        });
        assert_eq!(builds, 3, "the guard's explicit scope must block the outer key");
        assert!(current_jar_scope().unwrap().preferred.contains(2));
        drop(guard);
        assert!(current_jar_scope().unwrap().preferred.contains(0));
        set_jar_scope_if(key, || {
            builds += 1;
            None
        });
        assert_eq!(builds, 3, "dropping the guard must restore the outer key");
        clear_jar_scope();
    }

    #[test]
    fn binary_member_strings_are_interned() {
        let member = || {
            BinaryMember::new(
                "padding",
                true,
                false,
                false,
                true,
                false,
                false,
                Some("androidx.compose.ui.Modifier".to_string()),
                vec!["androidx.compose.ui.unit.Dp".to_string()],
                vec!["all".to_string()],
                &[],
                "androidx.compose.ui.Modifier",
            )
        };
        let cls = BinaryClass {
            fqn: "androidx.compose.foundation.layout.PaddingKt".to_string(),
            value_class_underlying: None,
            simple_name: "PaddingKt".to_string(),
            package: "androidx.compose.foundation.layout".to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![member(), member()],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        };
        let mut idx = BinaryIndex {
            classes: vec![cls],
            ..BinaryIndex::default()
        };
        // Interning happens when classes are indexed (`index_jar_or_aar`), not on every
        // `rebuild_maps` (that re-intern was a warm-startup hot spot with no RSS benefit).
        intern_member_strings(&mut idx.classes);
        let (a, b) = (&idx.classes[0].members[0], &idx.classes[0].members[1]);
        assert!(
            Arc::ptr_eq(&a.name, &b.name),
            "member names must share one allocation"
        );
        assert!(
            Arc::ptr_eq(&a.return_type, &b.return_type),
            "member return types must share one allocation"
        );
        assert!(
            Arc::ptr_eq(a.receiver_type.as_ref().unwrap(), b.receiver_type.as_ref().unwrap()),
            "receiver types must share one allocation"
        );
        assert!(
            Arc::ptr_eq(&a.param_types()[0], &b.param_types()[0]),
            "parameter types must share one allocation"
        );
        assert!(
            Arc::ptr_eq(&a.param_names()[0], &b.param_names()[0]),
            "parameter names must share one allocation"
        );
    }

    #[test]
    fn indexes_real_android_jar_if_present() {
        let home = std::env::var("HOME").unwrap_or_default();
        let platforms = PathBuf::from(home).join("Library/Android/sdk/platforms");
        if let Ok(entries) = std::fs::read_dir(&platforms) {
            if let Some(jar) = entries
                .flatten()
                .map(|e| e.path().join("android.jar"))
                .find(|p| p.is_file())
            {
                let idx = BinaryIndex::build(&[(jar, None)], None, None);
                assert!(idx.classes.len() > 1000);
                let act = idx.lookup_fqn("android.app.Activity").expect("Activity");
                assert!(act.members.iter().any(|m| &*m.name == "onCreate"));
                // #32: Java/Android SDK constructors indexed from JVM `<init>`
                let intent = idx.lookup_fqn("android.content.Intent").expect("Intent");
                assert!(
                    intent.ctor_params.len() >= 3,
                    "expected multiple JVM <init> constructors on android.content.Intent, got {}",
                    intent.ctor_params.len()
                );
            }
        }
    }

    #[test]
    fn indexes_real_kotlin_stdlib_if_present() {
        let home = std::env::var("HOME").unwrap_or_default();
        let stdlib_root = PathBuf::from(home)
            .join(".gradle/caches/modules-2/files-2.1/org.jetbrains.kotlin/kotlin-stdlib");
        let Ok(vers) = std::fs::read_dir(&stdlib_root) else {
            return;
        };
        let jar = vers
            .flatten()
            .filter_map(|v| std::fs::read_dir(v.path()).ok())
            .flatten()
            .flatten()
            .filter_map(|h| std::fs::read_dir(h.path()).ok())
            .flatten()
            .flatten()
            .map(|f| f.path())
            .find(|p| {
                let n = p.file_name().and_then(|s| s.to_str()).unwrap_or("");
                n.ends_with(".jar") && !n.ends_with("-sources.jar") && !n.ends_with("-all.jar")
            });
        let Some(jar) = jar else {
            return;
        };
        let idx = BinaryIndex::build(&[(jar, None)], None, None);
        let chunked = idx.lookup_facade_member("kotlin.collections", "chunked");
        assert!(
            chunked.iter().any(|(_, m)| m
                .receiver_type
                .as_deref()
                .map_or(false, |r| r.contains("Iterable"))),
            "expected Iterable.chunked in kotlin-stdlib FileFacade"
        );
        assert!(
            chunked
                .iter()
                .any(|(_, m)| m.param_names().iter().any(|p| &**p == "size")),
            "expected Kotlin @Metadata parameter name `size` on Iterable.chunked"
        );
        let join = idx.lookup_facade_member("kotlin.collections", "joinToString");
        assert!(
            join.iter().any(|(_, m)| {
                m.param_names().iter().any(|p| &**p == "separator") && m.has_any_default()
            }),
            "expected Kotlin @Metadata parameter `separator` with default flag on joinToString"
        );
        let for_each = idx.lookup_facade_member("kotlin.collections", "forEach");
        assert!(
            for_each.iter().any(|(_, m)| m
                .receiver_type
                .as_deref()
                .map_or(false, |r| r.contains("Iterable"))),
            "expected Iterable.forEach in kotlin-stdlib FileFacade"
        );

        // #463: `contextOf()` has a context receiver, so its JVM arity is 1 while its metadata
        // parameter count is 0. It must not be dropped by the materialization arity check.
        let context_of = idx.lookup_facade_member("kotlin", "contextOf");
        assert!(
            context_of
                .iter()
                .any(|(_, m)| !m.return_type.is_empty() && m.param_types().is_empty()),
            "expected contextOf from kotlin-stdlib @Metadata, got {:?}",
            context_of
                .iter()
                .map(|(_, m)| (&m.return_type, m.param_types()))
                .collect::<Vec<_>>()
        );

        // Public *synthetic* generic methods (inline/reified) must not be dropped: the facade
        // loop skips ACC_SYNTHETIC, so the metadata materialization loop has to index them.
        let filter_is_instance = idx.lookup_facade_member("kotlin.collections", "filterIsInstance");
        assert!(
            filter_is_instance.iter().any(|(_, m)| m
                .receiver_type
                .as_deref()
                .map_or(false, |r| r.contains("Iterable"))),
            "expected Iterable.filterIsInstance in kotlin-stdlib FileFacade"
        );

        // #9/#150: `kotlin.math` facade members must be indexed with every primitive overload
        // (never collapse to Int, and never disappear behind a same-named Array extension).
        let math_abs = idx.lookup_facade_member("kotlin.math", "abs");
        let abs_param_types: Vec<&str> = math_abs
            .iter()
            .filter_map(|(_, m)| m.param_types().first().map(|t| &**t))
            .collect();
        for ty in ["Int", "Long", "Double", "Float"] {
            assert!(
                abs_param_types.iter().any(|t| t.contains(ty)),
                "expected kotlin.math.abs({ty}) overload, got {abs_param_types:?}"
            );
        }
        assert!(
            !idx.lookup_facade_member("kotlin.math", "sqrt").is_empty(),
            "expected kotlin.math.sqrt in kotlin-stdlib FileFacade"
        );
        let math_max = idx.lookup_facade_member("kotlin.math", "max");
        let ret_types: Vec<&str> = math_max.iter().map(|(_, m)| &*m.return_type).collect();
        assert!(
            ret_types.iter().any(|t| t.ends_with("Int"))
                && ret_types.iter().any(|t| t.ends_with("Long"))
                && ret_types.iter().any(|t| t.ends_with("Double")),
            "expected distinct Int/Long/Double overloads on kotlin.math.max, got {ret_types:?}"
        );
        let (max_cls, _) = idx
            .lookup_facade_member_best("kotlin.math", "max", Some(2))
            .expect("max(1, 2)");
        assert_eq!(
            max_cls.package, "kotlin.math",
            "max(1, 2) must select a kotlin.math overload, never a collections Array extension"
        );

        // #10: `Iterable.map` decodes real type parameter `R` (`List<R>`), NEVER `"T1"`!
        let iter_map = idx.lookup_facade_member("kotlin.collections", "map");
        assert!(
            iter_map.iter().any(|(_, m)| {
                m.receiver_type
                    .as_deref()
                    .map_or(false, |r| r.contains("Iterable"))
                    && m.return_type.contains("<R>")
                    && !m.return_type.contains("T1")
            }),
            "expected Iterable.map to decode List<R> without T1"
        );

        // #121: metadata-declared function type parameters reach `BinaryMember`, so stubs can
        // declare `R` even though the rendered-signature heuristic only knows `T`/`T1`.
        assert!(
            iter_map.iter().any(|(_, m)| {
                m.receiver_type
                    .as_deref()
                    .map_or(false, |r| r.contains("Iterable"))
                    && m.type_params().iter().any(|t| &**t == "R")
            }),
            "expected Iterable.map to carry its declared type parameter R"
        );

        // #132: class type parameters come from ProtoBuf.Class field 5 (`Pair<out A, out B>`).
        let pair = idx.lookup_fqn("kotlin.Pair").expect("kotlin.Pair");
        assert!(
            pair.type_params.iter().any(|p| p == "A") && pair.type_params.iter().any(|p| p == "B"),
            "expected Pair typeparams A/B, got {:?}",
            pair.type_params
        );
        let second = pair
            .members
            .iter()
            .find(|m| &*m.name == "second")
            .expect("Pair.second");
        assert!(
            second.return_type.contains('B') && !second.return_type.contains("T1"),
            "expected Pair.second: B, got {}",
            second.return_type
        );

        // #130: `listOf(vararg elements: T)` keeps vararg-ness and accepts extra arguments.
        let list_of = idx.lookup_facade_member("kotlin.collections", "listOf");
        assert!(
            list_of.iter().any(|(_, m)| {
                m.vararg_index().is_some()
                    && m.accepts_arg_count(2)
                    && m.format_params().contains("vararg")
            }),
            "expected a vararg listOf overload accepting 2 args"
        );
        let (_, two_args) = idx
            .lookup_facade_member_best("kotlin.collections", "listOf", Some(2))
            .expect("listOf(1, 2)");
        assert!(
            two_args.vararg_index().is_some(),
            "listOf(1, 2) must pick the vararg overload, got {:?}",
            two_args.format_params()
        );
        let (_, one_arg) = idx
            .lookup_facade_member_best("kotlin.collections", "listOf", Some(1))
            .expect("listOf(1)");
        assert!(
            one_arg.vararg_index().is_none(),
            "listOf(1) must prefer the non-vararg overload, got {:?}",
            one_arg.format_params()
        );

        // #11: `ProtoBuf.TypeAlias` resolves `kotlin.collections.HashMap` & `kotlin.IllegalArgumentException`
        assert!(
            idx.lookup_fqn("kotlin.collections.HashMap").is_some(),
            "expected kotlin.collections.HashMap typealias in BinaryIndex"
        );
        assert!(
            idx.lookup_fqn("kotlin.IllegalArgumentException").is_some(),
            "expected kotlin.IllegalArgumentException typealias in BinaryIndex"
        );

        // #10: `format_binary_type_display` formats `@ExtensionFunctionType` cleanly
        assert_eq!(
            format_binary_type_display(
                "androidx.compose.foundation.layout.RowScope.() -> kotlin.Unit"
            ),
            "RowScope.() -> Unit"
        );
    }

    #[test]
    fn internal_stdlib_functions_decode_as_non_public() {
        // #405: `SequencesKt.flatMapIndexed` carries an explicit `flags = 0` (INTERNAL).
        // Its JVM method is public, so it stays callable as a Java facade; what must not
        // happen is that the metadata declares it public.
        let Some(jar) = cached_kotlin_jar("kotlin-stdlib") else {
            return;
        };
        let (_, entries) = parse_jar_or_aar(&jar).expect("stdlib jar parses");
        let km = entries
            .iter()
            .find_map(|(pf, km)| {
                (pf.internal_name == "kotlin/sequences/SequencesKt__SequencesKt")
                    .then_some(km.as_ref())
                    .flatten()
            })
            .expect("SequencesKt__SequencesKt metadata");
        let flat_map_indexed = km
            .functions
            .iter()
            .find(|f| f.name == "flatMapIndexed")
            .expect("flatMapIndexed metadata");
        assert!(
            !flat_map_indexed.is_public,
            "an explicitly internal stdlib function must not decode as public"
        );
    }

    #[test]
    fn indexes_inline_only_facade_members_from_metadata() {
        // #159: `Appendable.appendLine` is `@InlineOnly` - a private static synthetic JVM
        // method with no public forwarder - and it is NOT generic, so the metadata
        // materialization loop must index it from `@Metadata` alone.
        let Some(jar) = cached_kotlin_jar("kotlin-stdlib") else {
            return;
        };
        let idx = BinaryIndex::build(&[(jar, None)], None, None);

        // Guard: `append` from the same facade is generic and already materialized.
        assert!(
            idx.lookup_facade_by_name("append")
                .iter()
                .any(|(c, _)| &*c.fqn == "kotlin.text.StringsKt__AppendableKt"),
            "expected Appendable.append in kotlin-stdlib FileFacade"
        );

        let append_line = idx.lookup_facade_by_name("appendLine");
        let summary: Vec<(&str, Option<&str>)> = append_line
            .iter()
            .map(|(c, m)| (&*c.fqn, m.receiver_type.as_deref()))
            .collect();
        assert!(
            append_line
                .iter()
                .any(|(c, m)| &*c.fqn == "kotlin.text.StringsKt__AppendableKt"
                    && m.receiver_type
                        .as_deref()
                        .map_or(false, |r| r.contains("Appendable"))),
            "expected Appendable.appendLine in kotlin-stdlib FileFacade, got {summary:?}"
        );
        assert!(
            !idx.lookup_facade_member("kotlin.text", "appendLine")
                .is_empty(),
            "expected kotlin.text.appendLine in the package facade index"
        );
    }

    #[test]
    fn synthetic_builtins_never_shadow_jar_backed_facades() {
        // #151: the synthetic `<kotlin-builtins>` stubs are zero-parameter placeholders. Once a
        // real stdlib JAR is indexed they must not be registered at all, otherwise e.g.
        // `kotlin.println` (0 params) wins over `kotlin.io.println(message: Any?)` because
        // `kotlin` precedes `kotlin.io` in the implicit-import order.
        let Some(jar) = cached_kotlin_jar("kotlin-stdlib") else {
            return;
        };
        let idx = BinaryIndex::build(&[(jar, None)], None, None);

        // `println`/`print` live in `kotlin.io`, not `kotlin`: the stub's `kotlin` registration
        // is the one that used to shadow them.
        for name in ["println", "print"] {
            assert!(
                idx.lookup_facade_member("kotlin", name).is_empty(),
                "synthetic kotlin.{name} stub must not be registered when stdlib is indexed"
            );
            assert!(
                !idx.lookup_facade_member("kotlin.io", name).is_empty(),
                "expected the real kotlin.io.{name}"
            );
        }

        for (pkg, name) in [
            ("kotlin", "require"),
            ("kotlin", "check"),
            ("kotlin", "error"),
            ("kotlin", "repeat"),
            ("kotlin", "run"),
            ("kotlin", "lazy"),
            ("kotlin", "with"),
            ("kotlin.collections", "listOf"),
        ] {
            let entries = idx.lookup_facade_member(pkg, name);
            assert!(
                !entries.is_empty(),
                "expected a real jar-backed {pkg}.{name}"
            );
            assert!(
                entries.iter().all(|(c, _)| c.fqn != "kotlin.BuiltinsKt"),
                "synthetic {pkg}.{name} stub shadowed a real jar-backed facade member: {:?}",
                entries
                    .iter()
                    .map(|(c, m)| format!("{}::{}", c.fqn, m.format_params()))
                    .collect::<Vec<_>>()
            );
        }

        // The zero-parameter stub is what used to win for `println("hi")`.
        let (println_cls, println_mem) = idx
            .lookup_facade_member_best("kotlin.io", "println", Some(1))
            .expect("println(message)");
        assert_eq!(println_cls.fqn, "kotlin.io.ConsoleKt");
        assert_eq!(println_mem.param_types().len(), 1);

        // Without any stdlib JAR the stubs are still the fallback (builtins-only workspaces).
        let mut builtins_only = BinaryIndex {
            classes: builtin_kotlin_classes(),
            ..BinaryIndex::default()
        };
        builtins_only.rebuild_maps();
        assert!(
            !builtins_only
                .lookup_facade_member("kotlin", "require")
                .is_empty(),
            "builtin stubs must remain available when no stdlib JAR is indexed"
        );
        assert!(
            !builtins_only
                .lookup_facade_member("kotlin", "println")
                .is_empty(),
            "builtin stubs must remain available when no stdlib JAR is indexed"
        );
    }

    #[test]
    fn unrelated_package_facade_does_not_shadow_builtin_fallback() {
        // Follow-up to #151: `com.android.tools.profgen.EncodingKt.byteArrayOf` is not in the
        // implicit-import scope of the synthetic `kotlin.byteArrayOf` stub. Matching by
        // member name alone deleted the stub and left every `byteArrayOf(...)` call in
        // okhttp unresolved. Facades only shadow stubs in a shared package scope.
        let facade = |pkg: &str, simple: &str, name: &str| BinaryClass {
            value_class_underlying: None,
            fqn: format!("{pkg}.{simple}"),
            simple_name: simple.to_string(),
            package: pkg.to_string(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members: vec![BinaryMember::new(
                name,
                true,
                true,
                false,
                false,
                false,
                false,
                None,
                Vec::new(),
                Vec::new(),
                &[],
                "Unit",
            )],
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: 1,
            is_deprecated: false,
        };

        let mut classes = builtin_kotlin_classes();
        classes.push(facade("com.android.tools.profgen", "EncodingKt", "byteArrayOf"));
        classes.push(facade("kotlin.io", "ConsoleKt", "println"));
        let mut idx = BinaryIndex {
            classes,
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        assert!(
            !idx.lookup_facade_member("kotlin", "byteArrayOf").is_empty(),
            "an unrelated package's byteArrayOf must not delete the kotlin.byteArrayOf fallback"
        );
        assert!(
            idx.lookup_facade_member("kotlin", "println").is_empty(),
            "kotlin.io.println must still shadow the synthetic kotlin.println stub"
        );
        assert!(!idx.lookup_facade_member("kotlin.io", "println").is_empty());
    }

    /// #162: decoded typealiases keep their target and type parameters, and the simple-name
    /// index is deterministic (sorted) so resolution never depends on JAR scan order.
    #[test]
    fn typealias_lookup_exposes_target_and_type_params() {
        fn facade_with_aliases(pkg: &str, aliases: Vec<BinaryTypeAlias>) -> BinaryClass {
            BinaryClass {
                fqn: format!("{pkg}.ContainerKt"),
                simple_name: "ContainerKt".to_string(),
                package: pkg.to_string(),
                kind: BinaryClassKind::FileFacade,
                super_fqn: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: aliases,
                value_class_underlying: None,
                jar_id: BUILTIN_JAR_ID,
                is_deprecated: false,
            }
        }
        let row = BinaryTypeAlias {
            name: "RowContent".to_string(),
            target: "RowScope.() -> Unit".to_string(),
            type_params: Vec::new(),
        };
        let ctx = BinaryTypeAlias {
            name: "CtxContent".to_string(),
            target: "T.() -> Unit".to_string(),
            type_params: vec!["T".to_string()],
        };
        let mut idx = BinaryIndex {
            classes: vec![
                facade_with_aliases("com.other", vec![ctx.clone()]),
                facade_with_aliases("com.example", vec![row.clone(), ctx.clone()]),
            ],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        assert_eq!(idx.lookup_typealias("com.example.RowContent"), Some(&row));
        let decoded = idx
            .lookup_typealias("com.example.CtxContent")
            .expect("com.example.CtxContent");
        assert_eq!(decoded.target, "T.() -> Unit");
        assert_eq!(decoded.type_params, vec!["T".to_string()]);
        assert_eq!(
            idx.lookup_typealias_simple("CtxContent").to_vec(),
            vec![
                "com.example.CtxContent".to_string(),
                "com.other.CtxContent".to_string()
            ]
        );
        assert!(idx.lookup_typealias("com.example.Missing").is_none());
    }

    /// #530: two JARs can ship different versions of the same typealias. Every version must
    /// stay in `by_fqn_all`/`by_simple_name` so a module's `JarScope` selects its own target
    /// instead of the first one indexed.
    #[test]
    fn typealias_versions_from_every_jar_stay_scoped() {
        fn class(fqn: &str, jar_id: u32) -> BinaryClass {
            BinaryClass {
                fqn: fqn.to_string(),
                simple_name: fqn.rsplit('.').next().unwrap_or(fqn).to_string(),
                package: fqn
                    .rsplit_once('.')
                    .map(|(p, _)| p)
                    .unwrap_or("")
                    .to_string(),
                kind: BinaryClassKind::Class,
                super_fqn: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: Vec::new(),
                value_class_underlying: None,
                jar_id,
                is_deprecated: false,
            }
        }
        fn facade(name: &str, alias: &str, target: &str, jar_id: u32) -> BinaryClass {
            BinaryClass {
                fqn: format!("com.example.{name}"),
                simple_name: name.to_string(),
                package: "com.example".to_string(),
                kind: BinaryClassKind::FileFacade,
                super_fqn: None,
                interfaces: Vec::new(),
                members: Vec::new(),
                ctor_params: Vec::new(),
                type_params: Vec::new(),
                type_param_decls: Vec::new(),
                typealiases: vec![BinaryTypeAlias {
                    name: alias.to_string(),
                    target: target.to_string(),
                    type_params: Vec::new(),
                }],
                value_class_underlying: None,
                jar_id,
                is_deprecated: false,
            }
        }

        let mut idx = BinaryIndex {
            jars: vec![
                (PathBuf::from("first.jar"), None),
                (PathBuf::from("second.jar"), None),
            ],
            classes: vec![
                class("com.example.First", 0),
                class("com.example.Second", 1),
                facade("FirstKt", "Shared", "com.example.First", 0),
                facade("SecondKt", "Shared", "com.example.Second", 1),
            ],
            ..BinaryIndex::default()
        };
        idx.rebuild_maps();

        assert_eq!(
            idx.by_fqn_all
                .get("com.example.Shared")
                .map(Vec::len),
            Some(2),
            "both JAR versions of the alias must be retained"
        );
        // No scope keeps the historical first-indexed behavior.
        assert_eq!(
            idx.lookup_fqn("com.example.Shared").unwrap().fqn,
            "com.example.First"
        );

        let set = |ids: &[u32]| {
            let mut set = JarSet::default();
            for &id in ids {
                set.insert(id);
            }
            Arc::new(set)
        };
        let second_scope = JarScope {
            preferred: set(&[1]),
            build_script_only: set(&[]),
        };
        assert_eq!(
            idx.lookup_fqn_with_scope("com.example.Shared", Some(&second_scope))
                .unwrap()
                .fqn,
            "com.example.Second",
            "the scope's JAR version must win over the first-indexed one"
        );
        let simple: Vec<&str> = idx
            .lookup_simple_with_scope("Shared", Some(&second_scope))
            .iter()
            .map(|c| c.fqn.as_str())
            .collect();
        assert_eq!(simple, vec!["com.example.Second", "com.example.First"]);
    }

    #[test]
    fn value_class_parameters_unbox_for_jvm_matching() {
        // #284: `Duration` erases to `long`, `UInt` to `int`; without the map they are counted
        // as definite type mismatches when binding a JVM method to its `@Metadata` overload.
        let mut value_classes = FxHashMap::default();
        value_classes.insert("kotlin.time.Duration".to_string(), "kotlin.Long".to_string());
        value_classes.insert("kotlin.UInt".to_string(), "kotlin.Int".to_string());

        let mut looked_up = FxHashSet::default();
        assert!(kotlin_param_matches_jvm_param(
            "kotlin.time.Duration",
            "Long",
            &value_classes,
            &mut looked_up
        ));
        assert!(kotlin_param_matches_jvm_param(
            "kotlin.UInt",
            "Int",
            &value_classes,
            &mut looked_up
        ));
        assert!(!kotlin_param_matches_jvm_param(
            "kotlin.time.Duration",
            "String",
            &value_classes,
            &mut looked_up
        ));
        assert!(
            !kotlin_param_matches_jvm_param(
                "kotlin.time.Duration",
                "Long",
                &FxHashMap::default(),
                &mut looked_up
            ),
            "unboxing must be driven by decoded value-class metadata"
        );

        // `Duration.plus(other: Duration)` binds to `plus-LRDsOJo(JJ)J` with zero mismatches.
        let plus = kfn(
            "plus",
            Some("plus-LRDsOJo"),
            Some("(JJ)J"),
            &["kotlin.time.Duration"],
        );
        let jvm_params = ["Long".to_string(), "Long".to_string()];
        let unboxed = kotlin_overload_score_with(
            &plus,
            "plus-LRDsOJo",
            "(JJ)J",
            &jvm_params,
            2,
            false,
            &value_classes,
            &mut looked_up,
        );
        let boxed = kotlin_overload_score_with(
            &plus,
            "plus-LRDsOJo",
            "(JJ)J",
            &jvm_params,
            2,
            false,
            &FxHashMap::default(),
            &mut looked_up,
        );
        assert_eq!(unboxed.3, 0);
        assert_eq!(boxed.3, 1);
        assert!(unboxed < boxed);
    }

    #[test]
    fn value_class_reconciliation_only_checks_consulted_keys() {
        let mut local = FxHashMap::default();
        local.insert("com.example.Dp".to_string(), "Float".to_string());
        let mut global = local.clone();
        global.insert("com.example.Unused".to_string(), "Int".to_string());

        let mut looked_up = FxHashSet::default();
        looked_up.insert("com.example.Dp".to_string());
        assert!(
            value_classes_equivalent(&looked_up, &local, &global),
            "a value class this archive never consults must not force a re-index"
        );

        looked_up.insert("com.example.Unused".to_string());
        assert!(
            !value_classes_equivalent(&looked_up, &local, &global),
            "a consulted key that resolves differently must force a re-index"
        );
    }
}

#[cfg(test)]
mod source_and_stub_tests {
    use super::*;
    use std::io::Write;

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn facade(fqn: &str, members: Vec<BinaryMember>) -> BinaryClass {
        BinaryClass {
            fqn: fqn.to_string(),
            simple_name: fqn.rsplit('.').next().unwrap().to_string(),
            value_class_underlying: None,
            package: fqn
                .rsplit_once('.')
                .map(|(p, _)| p.to_string())
                .unwrap_or_default(),
            kind: BinaryClassKind::FileFacade,
            super_fqn: None,
            interfaces: Vec::new(),
            members,
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        }
    }

    #[test]
    fn replaced_sources_jar_refreshes_extracted_source() {
        // #378: the extraction directory was keyed only on the JAR path and an existing
        // file was never rewritten, so an in-place sources JAR replacement stayed stale.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache = root.join("cache");
        let cls = facade("com.ex.Foo", Vec::new());

        write_zip(&sjar, &[("com/ex/Foo.kt", "fun foo() = 1\n")]);
        let (first, _) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache).unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "fun foo() = 1\n");

        write_zip(
            &sjar,
            &[("com/ex/Foo.kt", "fun foo() = 2 // refreshed\n")],
        );
        let (second, _) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache).unwrap();
        assert_eq!(
            std::fs::read_to_string(&second).unwrap(),
            "fun foo() = 2 // refreshed\n",
            "a replaced sources JAR must refresh the extracted file"
        );

        // #406: a same-length replacement at a different second used to collide because the
        // key only kept `subsec_nanos` (and on coarse filesystems just the length).
        std::thread::sleep(std::time::Duration::from_millis(2));
        write_zip(&sjar, &[("com/ex/Foo.kt", "fun foo() = 9\n")]);
        let (third, _) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache).unwrap();
        assert_eq!(
            std::fs::read_to_string(&third).unwrap(),
            "fun foo() = 9\n",
            "a same-length sources JAR replacement must refresh the extracted file"
        );
    }

    #[test]
    fn sources_definition_uses_member_index_for_overloads() {
        // #448: the sources path ignored `member_index`, so every overload returned the first hit.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache = root.join("cache");
        let cls = facade(
            "com.ex.Foo",
            vec![
                BinaryMember::new(
                    "foo", true, false, false, false, false, false, None,
                    Vec::new(), Vec::new(), &[], "Int",
                ),
                BinaryMember::new(
                    "foo", true, false, false, false, false, false, None,
                    vec!["Int".to_string()], vec!["x".to_string()], &[], "Int",
                ),
            ],
        );
        write_zip(
            &sjar,
            &[("com/ex/Foo.kt", "fun foo() = 1\nfun foo(x: Int) = 2\n")],
        );
        let (_, first) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), Some(0), &cache).unwrap();
        let (_, second) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), Some(1), &cache).unwrap();
        assert_eq!(first, 0);
        assert_eq!(second, 1, "member_index must select the second overload");
    }

    #[test]
    fn sources_definition_skips_candidates_that_do_not_declare_the_symbol() {
        // #448: the first existing candidate won even when it did not contain the symbol.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache = root.join("cache");
        let cls = facade(
            "com.ex.Foo",
            vec![BinaryMember::new(
                "bar", true, false, false, false, false, false, None,
                Vec::new(), Vec::new(), &[], "Unit",
            )],
        );
        write_zip(
            &sjar,
            &[
                ("com/ex/Foo.kt", "class Unrelated\n"),
                (
                    "com/ex/Foo.java",
                    "public class Foo {\n  protected void bar() {}\n}\n",
                ),
            ],
        );
        let (path, line) =
            extract_from_sources_jar(&sjar, &cls, Some("bar"), None, &cache).unwrap();
        assert!(path.ends_with("com/ex/Foo.java"), "got {}", path.display());
        assert_eq!(line, 1);
    }

    #[test]
    fn sources_definition_returns_none_instead_of_line_zero() {
        // #448: a miss returned line 0 as success instead of falling back to the stub.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache = root.join("cache");
        let cls = facade(
            "com.ex.Foo",
            vec![BinaryMember::new(
                "missing", true, false, false, false, false, false, None,
                Vec::new(), Vec::new(), &[], "Unit",
            )],
        );
        write_zip(&sjar, &[("com/ex/Foo.kt", "class Unrelated\n")]);
        assert!(
            extract_from_sources_jar(&sjar, &cls, Some("missing"), None, &cache).is_none()
        );
    }

    #[test]
    fn sources_cache_key_includes_ctime_not_only_mtime() {
        // #448: a same-length rewrite with a restored mtime was invisible to the cache key.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache = root.join("cache");
        let cls = facade("com.ex.Foo", Vec::new());

        write_zip(&sjar, &[("com/ex/Foo.kt", "fun foo() = 1\n")]);
        let (first, _) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache).unwrap();
        assert_eq!(std::fs::read_to_string(&first).unwrap(), "fun foo() = 1\n");
        let mtime = std::fs::metadata(&sjar).unwrap().modified().unwrap();

        std::thread::sleep(std::time::Duration::from_millis(5));
        write_zip(&sjar, &[("com/ex/Foo.kt", "fun foo() = 2\n")]);
        std::fs::File::options()
            .write(true)
            .open(&sjar)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let (second, _) =
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache).unwrap();
        assert_ne!(first, second, "ctime/inode must be part of the cache key");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "fun foo() = 2\n");
    }

    #[test]
    fn sources_definition_returns_none_when_extraction_cannot_be_written() {
        // #448: the write error was discarded and a path to a nonexistent file returned.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("foo-sources.jar");
        let cache_file = root.join("cache-is-a-file");
        std::fs::write(&cache_file, b"x").unwrap();
        let cls = facade("com.ex.Foo", Vec::new());
        write_zip(&sjar, &[("com/ex/Foo.kt", "fun foo() = 1\n")]);
        assert!(
            extract_from_sources_jar(&sjar, &cls, Some("foo"), None, &cache_file).is_none()
        );
    }

    #[test]
    fn warm_build_deserializes_each_jar_cache_once() {
        let _serial = CACHE_READ_COUNT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // #381: the value-class pre-pass used to deserialize every JAR cache and the
        // indexing pass then deserialized the same entries again.
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let jars_dir = cache.join("jars");
        std::fs::create_dir_all(&jars_dir).unwrap();
        let mut jars = Vec::new();
        for (i, name) in ["a.jar", "b.jar"].iter().enumerate() {
            let jar = tmp.path().join(name);
            // Warm caches must be used without ever opening the archive.
            std::fs::write(&jar, b"not a zip").unwrap();
            let stamp = jar_stamp(&jar).unwrap();
            let cf = jar_cache_path(&jar, Some(&jars_dir)).unwrap();
            let classes = vec![facade(&format!("com.ex.C{i}"), Vec::new())];
            write_cached_jar(
                &cf,
                &jar,
                stamp,
                None,
                &FxHashMap::default(),
                &classes,
                value_classes_fingerprint(&FxHashMap::default()),
            );
            jars.push((jar, None));
        }

        clear_cache_read_counts();
        let idx = BinaryIndex::build(&jars, Some(&cache), None);
        assert!(idx.lookup_fqn("com.ex.C0").is_some());
        assert!(idx.lookup_fqn("com.ex.C1").is_some());
        for (jar, _) in &jars {
            let cf = jar_cache_path(jar, Some(&jars_dir)).unwrap();
            assert_eq!(
                take_cache_read_count(&cf),
                1,
                "cache {} must be deserialized exactly once per build",
                cf.display()
            );
        }
    }

    #[test]
    fn value_class_underlyings_are_shared_across_jars() {
        // #378: the underlying map used to be per-archive, so `Dp` declared in another JAR
        // could not unbox the `Dp` parameter while scoring `pad(Float)`.
        use std::io::Write;

        fn utf8(s: &str) -> Vec<u8> {
            let mut v = vec![1u8];
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s.as_bytes());
            v
        }
        fn class_ref(idx: u16) -> Vec<u8> {
            let mut v = vec![7u8];
            v.extend_from_slice(&idx.to_be_bytes());
            v
        }
        fn int(v: i32) -> Vec<u8> {
            let mut out = vec![3u8];
            out.extend_from_slice(&v.to_be_bytes());
            out
        }
        fn type_proto(string_idx: u64) -> Vec<u8> {
            let mut ty = Vec::new();
            push_tag(&mut ty, 6, 0);
            push_varint(&mut ty, string_idx);
            ty
        }

        let build_class = |internal_name: &str,
                           access: u16,
                           meta: &classfile::RawKotlinMetadata,
                           methods: &[(&str, &str)]|
         -> Vec<u8> {
            let mut entries: Vec<Vec<u8>> = Vec::new();
            let mut add = |e: Vec<u8>| -> u16 {
                entries.push(e);
                entries.len() as u16
            };
            let this_name = add(utf8(internal_name));
            let this_class = add(class_ref(this_name));
            let super_name = add(utf8("java/lang/Object"));
            let super_class = add(class_ref(super_name));
            let rva_name = add(utf8("RuntimeVisibleAnnotations"));
            let meta_type = add(utf8("Lkotlin/Metadata;"));
            let k_name = add(utf8("k"));
            let k_value = add(int(meta.kind));
            let d1_name = add(utf8("d1"));
            let d1_values: Vec<u16> = meta.d1.iter().map(|s| add(utf8(s))).collect();
            let d2_name = add(utf8("d2"));
            let d2_values: Vec<u16> = meta.d2.iter().map(|s| add(utf8(s))).collect();
            let mut method_cp = Vec::new();
            for (name, desc) in methods {
                let ni = add(utf8(name));
                let di = add(utf8(desc));
                method_cp.push((ni, di));
            }

            let mut ann = Vec::new();
            ann.extend_from_slice(&1u16.to_be_bytes());
            ann.extend_from_slice(&meta_type.to_be_bytes());
            ann.extend_from_slice(&3u16.to_be_bytes());
            ann.extend_from_slice(&k_name.to_be_bytes());
            ann.push(b'I');
            ann.extend_from_slice(&k_value.to_be_bytes());
            for (name, values) in [(d1_name, &d1_values), (d2_name, &d2_values)] {
                ann.extend_from_slice(&name.to_be_bytes());
                ann.push(b'[');
                ann.extend_from_slice(&(values.len() as u16).to_be_bytes());
                for idx in values {
                    ann.push(b's');
                    ann.extend_from_slice(&idx.to_be_bytes());
                }
            }

            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            bytes.extend_from_slice(&0u16.to_be_bytes());
            bytes.extend_from_slice(&52u16.to_be_bytes());
            bytes.extend_from_slice(&((entries.len() + 1) as u16).to_be_bytes());
            for entry in &entries {
                bytes.extend_from_slice(entry);
            }
            bytes.extend_from_slice(&access.to_be_bytes());
            bytes.extend_from_slice(&this_class.to_be_bytes());
            bytes.extend_from_slice(&super_class.to_be_bytes());
            bytes.extend_from_slice(&[0; 2]); // interfaces
            bytes.extend_from_slice(&0u16.to_be_bytes()); // fields
            bytes.extend_from_slice(&(method_cp.len() as u16).to_be_bytes());
            for (name_idx, desc_idx) in method_cp {
                bytes.extend_from_slice(&0x0009u16.to_be_bytes()); // public static
                bytes.extend_from_slice(&name_idx.to_be_bytes());
                bytes.extend_from_slice(&desc_idx.to_be_bytes());
                bytes.extend_from_slice(&0u16.to_be_bytes()); // attributes
            }
            bytes.extend_from_slice(&1u16.to_be_bytes()); // class attributes
            bytes.extend_from_slice(&rva_name.to_be_bytes());
            bytes.extend_from_slice(&(ann.len() as u32).to_be_bytes());
            bytes.extend_from_slice(&ann);
            bytes
        };

        let write_jar = |path: &Path, entries: &[(&str, Vec<u8>)]| {
            let file = std::fs::File::create(path).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            for (name, bytes) in entries {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(bytes).unwrap();
            }
            zip.finish().unwrap();
        };

        // `value class Dp(val value: Float)` in its own JAR.
        let mut dp_payload = Vec::new();
        push_tag(&mut dp_payload, 1, 0);
        push_varint(&mut dp_payload, 1 << 13); // IS_VALUE_CLASS
        let underlying = type_proto(0);
        push_len_delim(&mut dp_payload, 18, &underlying);
        let dp_meta = raw_metadata(1, &dp_payload, &["kotlin/Float"]);

        // `fun pad(x: Foo)` FIRST, then `fun pad(x: Dp)`: without the shared map the
        // `pad(Float)` JVM method ties and picks the earlier Foo overload (#378).
        let strings = ["pad", "dp", "foo", "com/example/Dp", "com/example/Foo"];
        let mut foo_fn = Vec::new();
        push_tag(&mut foo_fn, 2, 0);
        push_varint(&mut foo_fn, 0); // name = pad
        let mut foo_vp = Vec::new();
        push_tag(&mut foo_vp, 2, 0);
        push_varint(&mut foo_vp, 2); // name = foo
        let foo_ty = type_proto(4);
        push_len_delim(&mut foo_vp, 3, &foo_ty);
        push_len_delim(&mut foo_fn, 6, &foo_vp);

        let mut dp_fn = Vec::new();
        push_tag(&mut dp_fn, 2, 0);
        push_varint(&mut dp_fn, 0); // name = pad
        let mut dp_vp = Vec::new();
        push_tag(&mut dp_vp, 2, 0);
        push_varint(&mut dp_vp, 1); // name = dp
        let dp_ty = type_proto(3);
        push_len_delim(&mut dp_vp, 3, &dp_ty);
        push_len_delim(&mut dp_fn, 6, &dp_vp);

        let mut pkg = Vec::new();
        push_len_delim(&mut pkg, 3, &foo_fn);
        push_len_delim(&mut pkg, 3, &dp_fn);
        let pad_meta = raw_metadata(2, &pkg, &strings);

        let tmp = tempfile::tempdir().unwrap();
        let dp_jar = tmp.path().join("ui-unit.jar");
        let pad_jar = tmp.path().join("foundation-layout.jar");
        write_jar(
            &dp_jar,
            &[
                (
                    "com/example/Dp.class",
                    build_class("com/example/Dp", 0x0021, &dp_meta, &[]),
                ),
                // Package-private value-class helper: its underlying feeds the workspace map
                // but the class itself is never retained as a `BinaryClass` (#406).
                (
                    "com/example/HiddenDp.class",
                    build_class("com/example/HiddenDp", 0x0000, &dp_meta, &[]),
                ),
            ],
        );
        write_jar(
            &pad_jar,
            &[(
                "com/example/PadKt.class",
                build_class(
                    "com/example/PadKt",
                    0x0021,
                    &pad_meta,
                    &[("pad", "(F)V"), ("pad", "(Lcom/example/Foo;)V")],
                ),
            )],
        );

        let cache = tmp.path().join("cache");
        clear_jar_parse_counts();
        let idx = BinaryIndex::build(
            &[(dp_jar.clone(), None), (pad_jar.clone(), None)],
            Some(&cache),
            None,
        );
        assert_eq!(
            take_jar_parse_count(&dp_jar),
            1,
            "a cold build must parse each archive once"
        );
        assert_eq!(
            take_jar_parse_count(&pad_jar),
            1,
            "a cross-JAR value-class consumer must not be re-parsed"
        );
        let pad_kt = idx.lookup_fqn("com.example.PadKt").expect("PadKt indexed");
        let first_pad = pad_kt
            .members
            .iter()
            .find(|m| &*m.name == "pad")
            .expect("pad indexed");
        let params = first_pad.params.as_ref().expect("pad params");
        assert_eq!(&*params.names[0], "dp");
        assert_eq!(&*params.types[0], "com.example.Dp");

        // A warm rebuild reuses the per-JAR caches and still shares the cross-JAR map.
        let jars_dir = cache.join("jars");
        let cache_files: Vec<PathBuf> = [&dp_jar, &pad_jar]
            .iter()
            .map(|j| jar_cache_path(j, Some(&jars_dir)).unwrap())
            .collect();
        let cached_mtimes: Vec<_> = cache_files
            .iter()
            .map(|cf| std::fs::metadata(cf).unwrap().modified().unwrap())
            .collect();
        std::thread::sleep(std::time::Duration::from_millis(5));
        let idx = BinaryIndex::build(
            &[(dp_jar.clone(), None), (pad_jar.clone(), None)],
            Some(&cache),
            None,
        );
        let pad_kt = idx.lookup_fqn("com.example.PadKt").expect("PadKt indexed");
        let first_pad = pad_kt
            .members
            .iter()
            .find(|m| &*m.name == "pad")
            .expect("pad indexed");
        let params = first_pad.params.as_ref().expect("pad params");
        assert_eq!(&*params.names[0], "dp");
        assert_eq!(&*params.types[0], "com.example.Dp");
        for (cf, mtime) in cache_files.iter().zip(&cached_mtimes) {
            assert_eq!(
                &std::fs::metadata(cf).unwrap().modified().unwrap(),
                mtime,
                "the first warm run after a cold run must not re-finalize {}",
                cf.display()
            );
        }

        // #406: a JAR cached before `Dp` was known must be re-finalized once the assembled
        // workspace map changes; trusting the per-JAR cache alone would keep the stale choice.
        let cache2 = tmp.path().join("cache2");
        let idx = BinaryIndex::build(&[(pad_jar.clone(), None)], Some(&cache2), None);
        let pad_kt = idx.lookup_fqn("com.example.PadKt").expect("PadKt indexed");
        let first_pad = pad_kt
            .members
            .iter()
            .find(|m| &*m.name == "pad")
            .expect("pad indexed");
        assert_eq!(
            &*first_pad.params.as_ref().expect("pad params").types[0],
            "com.example.Foo",
            "without Dp the earlier overload wins"
        );
        let idx = BinaryIndex::build(
            &[(dp_jar.clone(), None), (pad_jar.clone(), None)],
            Some(&cache2),
            None,
        );
        let pad_kt = idx.lookup_fqn("com.example.PadKt").expect("PadKt indexed");
        let first_pad = pad_kt
            .members
            .iter()
            .find(|m| &*m.name == "pad")
            .expect("pad indexed");
        assert_eq!(
            &*first_pad.params.as_ref().expect("pad params").types[0],
            "com.example.Dp",
            "a newly indexed value class must re-finalize previously cached JARs"
        );

        // A rewritten archive is caught by the normal stamp/content-hash validation.
        let dp_bytes = std::fs::read(&dp_jar).unwrap();
        std::fs::remove_file(&dp_jar).unwrap();
        std::fs::write(&dp_jar, dp_bytes).unwrap();
        let idx = BinaryIndex::build(
            &[(dp_jar, None), (pad_jar, None)],
            Some(&cache),
            None,
        );
        let pad_kt = idx.lookup_fqn("com.example.PadKt").expect("PadKt indexed");
        let first_pad = pad_kt
            .members
            .iter()
            .find(|m| &*m.name == "pad")
            .expect("pad indexed");
        let params = first_pad.params.as_ref().expect("pad params");
        assert_eq!(&*params.names[0], "dp");
        assert_eq!(&*params.types[0], "com.example.Dp");
    }

    #[test]
    fn k5_multifile_part_finds_its_source_file() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("collections-sources.jar");
        write_zip(
            &sjar,
            &[(
                "kotlin/collections/_Collections.kt",
                "public fun <T> Iterable<T>.chunked(size: Int): List<List<T>> = TODO()\n",
            )],
        );
        let cls = facade(
            "kotlin.collections.CollectionsKt___CollectionsKt",
            vec![BinaryMember::new(
                "chunked",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                vec!["Int".to_string()],
                vec!["size".to_string()],
                &[],
                "List<List<T>>",
            )],
        );
        let (path, _line) =
            extract_from_sources_jar(&sjar, &cls, Some("chunked"), None, root)
                .expect("k=5 multi-file part source");
        assert!(
            path.ends_with("kotlin/collections/_Collections.kt"),
            "got {}",
            path.display()
        );
    }

    #[test]
    fn k5_multifile_part_finds_source_under_kmp_source_root() {
        // #120: KMP sources JARs put the file under `commonMain/kotlin/...`, so exact-path
        // candidates never match and the fallback must try the `__` part stem.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let sjar = root.join("stdlib-sources.jar");
        write_zip(
            &sjar,
            &[(
                "commonMain/kotlin/collections/Collections.kt",
                "public fun <T> Iterable<T>.chunked(size: Int): List<List<T>> = TODO()\n",
            )],
        );
        let cls = facade(
            "kotlin.collections.CollectionsKt___CollectionsKt",
            vec![BinaryMember::new(
                "chunked",
                true,
                false,
                false,
                false,
                false,
                false,
                None,
                vec!["Int".to_string()],
                vec!["size".to_string()],
                &[],
                "List<List<T>>",
            )],
        );
        let (path, _line) =
            extract_from_sources_jar(&sjar, &cls, Some("chunked"), None, root)
                .expect("KMP k=5 multi-file part source");
        assert!(
            path.ends_with("commonMain/kotlin/collections/Collections.kt"),
            "got {}",
            path.display()
        );
    }

    #[test]
    fn stub_declares_generic_type_parameters() {
        // #121: every type variable used by a stub must be declared.
        let tmp = tempfile::tempdir().unwrap();
        let cls = facade(
            "kotlin.text.StringsKt",
            vec![BinaryMember::new(
                "map",
                true,
                false,
                false,
                false,
                false,
                false,
                Some("kotlin.CharSequence".to_string()),
                vec!["kotlin.Function1<kotlin.Char, R>".to_string()],
                vec!["transform".to_string()],
                &[],
                "kotlin.collections.List<R>",
            )],
        );
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", Some("map"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("fun <R> kotlin.CharSequence.map("), "{text}");
        assert!(text.contains("): kotlin.collections.List<R>"), "{text}");
    }

    #[test]
    fn stub_renders_reified_variance_and_upper_bound() {
        // #463: TypeParameter metadata (reified/variance/upper bound) must survive into the
        // generated stub while `type_params()` keeps returning the bare names.
        let tmp = tempfile::tempdir().unwrap();
        let member = BinaryMember::new(
            "boxed",
            true,
            false,
            false,
            false,
            false,
            false,
            None,
            vec!["T".to_string()],
            vec!["value".to_string()],
            &[],
            "kotlin.collections.List<T>",
        )
        .with_type_params(&["T".to_string()])
        .with_type_param_decls(&["reified out T : kotlin.Box<kotlin.Int>".to_string()]);
        assert_eq!(member.type_params().iter().map(|t| &**t).collect::<Vec<_>>(), vec!["T"]);
        assert_eq!(
            member
                .type_param_decls()
                .iter()
                .map(|t| &**t)
                .collect::<Vec<_>>(),
            vec!["reified out T : kotlin.Box<kotlin.Int>"]
        );
        let cls = facade("kotlin.collections.BoxesKt", vec![member]);
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", Some("boxed"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(
            text.contains("fun <reified out T : kotlin.Box<kotlin.Int>> boxed("),
            "{text}"
        );
    }

    #[test]
    fn stub_definition_targets_selected_overload() {
        // #256: the selected overload's identity must survive into go-to-definition.
        let tmp = tempfile::tempdir().unwrap();
        let cls = facade(
            "kotlin.text.StringBuilderKt",
            vec![
                BinaryMember::new(
                    "append",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("kotlin.text.StringBuilder".to_string()),
                    vec![
                        "kotlin.CharArray".to_string(),
                        "kotlin.Int".to_string(),
                        "kotlin.Int".to_string(),
                    ],
                    vec!["data".to_string(), "offset".to_string(), "len".to_string()],
                    &[],
                    "kotlin.text.StringBuilder",
                ),
                BinaryMember::new(
                    "append",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("kotlin.text.StringBuilder".to_string()),
                    vec!["kotlin.String".to_string()],
                    vec!["value".to_string()],
                    &[],
                    "kotlin.text.StringBuilder",
                ),
            ],
        );
        let (path, line) =
            generate_kotlin_stub(&cls, "test.jar", Some("append"), Some(1), tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        let target = text.lines().nth(line as usize).unwrap_or_default();
        assert!(
            target.contains("append(value: String)"),
            "line {line} was {target:?}\n{text}"
        );
    }

    #[test]
    fn stub_declares_multi_letter_metadata_type_parameters() {
        // #121: the type-parameter *names* decoded from `@Metadata` must reach the stub. The
        // signature-scraping heuristic only recognizes `T`/`T1`-style names, so a declared
        // `Elem`/`Key` would silently vanish and leave an undeclared type variable behind.
        let tmp = tempfile::tempdir().unwrap();
        let cls = facade(
            "kotlin.sequences.SequencesKt",
            vec![BinaryMember::new(
                "first",
                true,
                false,
                false,
                false,
                false,
                false,
                Some("kotlin.sequences.Sequence".to_string()),
                Vec::new(),
                Vec::new(),
                &[],
                "Elem",
            )
            .with_type_params(&["Elem".to_string()])],
        );
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", Some("first"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("fun <Elem> kotlin.sequences.Sequence.first("), "{text}");
    }

    #[test]
    fn stub_class_header_renders_metadata_type_params() {
        // #121: class-level type parameters are rendered, and members do not redeclare them.
        let tmp = tempfile::tempdir().unwrap();
        let mut cls = facade("com.ex.Holder", vec![
            BinaryMember::new(
                "get",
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
                "V",
            ),
        ]);
        cls.kind = BinaryClassKind::Interface;
        cls.type_params = vec!["K".to_string(), "V".to_string()];
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", Some("get"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("interface Holder<K, V>"), "{text}");
        assert!(text.contains("fun get(): V"), "{text}");
        assert!(!text.contains("fun <V>"), "{text}");
    }

    #[test]
    fn stub_class_header_renders_type_parameter_declarations() {
        // #463: variance/upper bounds are rendered from `type_param_decls` while the bare
        // `type_params` stay available for generic substitution.
        let tmp = tempfile::tempdir().unwrap();
        let mut cls = facade(
            "com.ex.Holder",
            vec![BinaryMember::new(
                "get",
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
                "V",
            )],
        );
        cls.kind = BinaryClassKind::Interface;
        cls.type_params = vec!["K".to_string(), "V".to_string()];
        cls.type_param_decls = vec![
            "out K : kotlin.Any".to_string(),
            "in V".to_string(),
        ];
        let (path, _) =
            generate_kotlin_stub(&cls, "test.jar", Some("get"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(
            text.contains("interface Holder<out K : kotlin.Any, in V>"),
            "{text}"
        );
        assert!(text.contains("fun get(): V"), "{text}");
    }

    #[test]
    fn stub_uses_metadata_param_names_defaults_ctor_and_mutability() {
        let tmp = tempfile::tempdir().unwrap();
        let mut cls = facade(
            "com.ex.WidgetKt",
            vec![
                BinaryMember::new(
                    "ext",
                    true,
                    false,
                    false,
                    false,
                    false,
                    false,
                    Some("String".to_string()),
                    vec!["String".to_string()],
                    vec!["suffix".to_string()],
                    &[true],
                    "Int",
                ),
                BinaryMember::new(
                    "count",
                    false,
                    false,
                    false,
                    false,
                    true,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    &[],
                    "Int",
                ),
            ],
        );
        cls.kind = BinaryClassKind::Class;
        cls.ctor_params = vec![vec![BinaryParam {
            name: "id".to_string(),
            ty: "Int".to_string(),
            has_default: false,
            is_vararg: false,
        }]];
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", Some("ext"), None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("class WidgetKt(id: Int)"), "{text}");
        assert!(
            text.contains("fun String.ext(suffix: String = ...): Int"),
            "{text}"
        );
        assert!(text.contains("var count: Int"), "{text}");
    }

    #[test]
    fn stub_renders_value_class_header() {
        // #284: value classes must not be rendered as ordinary `class` stubs.
        let tmp = tempfile::tempdir().unwrap();
        let cls = BinaryClass {
            fqn: "kotlin.time.Duration".to_string(),
            simple_name: "Duration".to_string(),
            package: "kotlin.time".to_string(),
            kind: BinaryClassKind::Class,
            super_fqn: Some("kotlin.Comparable".to_string()),
            interfaces: Vec::new(),
            members: Vec::new(),
            ctor_params: Vec::new(),
            type_params: Vec::new(),
            type_param_decls: Vec::new(),
            typealiases: Vec::new(),
            value_class_underlying: Some(Arc::from("kotlin.Long")),
            jar_id: BUILTIN_JAR_ID,
            is_deprecated: false,
        };
        let (path, _) = generate_kotlin_stub(&cls, "test.jar", None, None, tmp.path()).unwrap();
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("value class Duration"), "{text}");
    }

    // ---- Kotlin @Metadata protobuf field-number regressions (#187, #188, #189) ----

    fn push_varint(buf: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7F) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            buf.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn push_tag(buf: &mut Vec<u8>, field: u32, wire: u8) {
        push_varint(buf, ((field as u64) << 3) | (wire as u64));
    }

    fn push_len_delim(buf: &mut Vec<u8>, field: u32, data: &[u8]) {
        push_tag(buf, field, 2);
        push_varint(buf, data.len() as u64);
        buf.extend_from_slice(data);
    }

    /// Build `@Metadata` with an empty StringTableTypes and a mode-1 (UTF-8 raw) `d1`
    /// so the protobuf payload round-trips byte-for-byte.
    fn raw_metadata(
        kind: i32,
        payload: &[u8],
        strings: &[&str],
    ) -> classfile::RawKotlinMetadata {
        let mut stream = Vec::new();
        push_varint(&mut stream, 0); // empty StringTableTypes
        stream.extend_from_slice(payload);
        let d1: String = std::iter::once('\0')
            .chain(stream.iter().map(|&b| char::from_u32(b as u32).unwrap()))
            .collect();
        classfile::RawKotlinMetadata {
            kind,
            d1: vec![d1],
            d2: strings.iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Minimal public class file carrying a `@kotlin.Metadata` annotation with `meta`'s
    /// `k`/`d1`/`d2` values, used to exercise the production class reader end-to-end.
    fn class_with_metadata(internal_name: &str, meta: &classfile::RawKotlinMetadata) -> Vec<u8> {
        fn utf8(s: &str) -> Vec<u8> {
            let mut v = vec![1u8];
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s.as_bytes());
            v
        }
        fn class(name_idx: u16) -> Vec<u8> {
            let mut v = vec![7u8];
            v.extend_from_slice(&name_idx.to_be_bytes());
            v
        }
        fn int(v: i32) -> Vec<u8> {
            let mut out = vec![3u8];
            out.extend_from_slice(&v.to_be_bytes());
            out
        }

        let mut entries: Vec<Vec<u8>> = Vec::new();
        let mut add = |e: Vec<u8>| -> u16 {
            entries.push(e);
            entries.len() as u16
        };
        let this_name = add(utf8(internal_name));
        let this_class = add(class(this_name));
        let super_name = add(utf8("java/lang/Object"));
        let super_class = add(class(super_name));
        let rva_name = add(utf8("RuntimeVisibleAnnotations"));
        let meta_type = add(utf8("Lkotlin/Metadata;"));
        let k_name = add(utf8("k"));
        let k_value = add(int(meta.kind));
        let d1_name = add(utf8("d1"));
        let d1_values: Vec<u16> = meta.d1.iter().map(|s| add(utf8(s))).collect();
        let d2_name = add(utf8("d2"));
        let d2_values: Vec<u16> = meta.d2.iter().map(|s| add(utf8(s))).collect();

        let mut ann = Vec::new();
        ann.extend_from_slice(&1u16.to_be_bytes()); // num_annotations
        ann.extend_from_slice(&meta_type.to_be_bytes());
        ann.extend_from_slice(&3u16.to_be_bytes()); // num_element_value_pairs
        ann.extend_from_slice(&k_name.to_be_bytes());
        ann.push(b'I');
        ann.extend_from_slice(&k_value.to_be_bytes());
        for (name, values) in [(d1_name, &d1_values), (d2_name, &d2_values)] {
            ann.extend_from_slice(&name.to_be_bytes());
            ann.push(b'[');
            ann.extend_from_slice(&(values.len() as u16).to_be_bytes());
            for idx in values {
                ann.push(b's');
                ann.extend_from_slice(&idx.to_be_bytes());
            }
        }

        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        bytes.extend_from_slice(&0u16.to_be_bytes()); // minor
        bytes.extend_from_slice(&52u16.to_be_bytes()); // major
        bytes.extend_from_slice(&((entries.len() + 1) as u16).to_be_bytes());
        for entry in &entries {
            bytes.extend_from_slice(entry);
        }
        bytes.extend_from_slice(&0x0021u16.to_be_bytes()); // public | super
        bytes.extend_from_slice(&this_class.to_be_bytes());
        bytes.extend_from_slice(&super_class.to_be_bytes());
        bytes.extend_from_slice(&[0; 6]); // interfaces, fields, methods
        bytes.extend_from_slice(&1u16.to_be_bytes()); // attributes
        bytes.extend_from_slice(&rva_name.to_be_bytes());
        bytes.extend_from_slice(&(ann.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&ann);
        bytes
    }

    #[test]
    fn kotlin_metadata_is_decoded_once_per_class() {
        // #378: `read_classes_from_zip` used to decode the same `@Metadata` twice
        // (a cheap value-class pass, then a full member pass).
        use std::io::{Cursor, Write};
        let raw = raw_metadata(1, &[], &[]);
        let class_bytes = class_with_metadata("com/example/Meta", &raw);
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Meta.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&class_bytes).unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        kotlin_meta::DECODE_METADATA_CALLS.with(|c| c.set(0));
        let classes = read_classes_from_zip(&mut archive);
        assert_eq!(classes.len(), 1);
        kotlin_meta::DECODE_METADATA_CALLS.with(|c| {
            assert_eq!(c.get(), 1, "@Metadata must be decoded exactly once")
        });
    }

    fn type_with_class_name(class_name_idx: u64) -> Vec<u8> {
        let mut ty = Vec::new();
        push_tag(&mut ty, 6, 0);
        push_varint(&mut ty, class_name_idx);
        ty
    }

    #[test]
    fn package_type_table_is_decoded_from_field_30() {
        // #187: ProtoBuf.Package.type_table = 30 (not 7), so Function/Property
        // return_type_id (7/9) and receiver_type_id (8/10) resolve for file facades.
        let strings = ["kotlin/String", "f", "p"];
        let mut tt = Vec::new();
        push_len_delim(&mut tt, 1, &type_with_class_name(0));

        let mut f = Vec::new();
        push_tag(&mut f, 2, 0);
        push_varint(&mut f, 1); // name = "f"
        push_tag(&mut f, 7, 0);
        push_varint(&mut f, 0); // return_type_id
        push_tag(&mut f, 8, 0);
        push_varint(&mut f, 0); // receiver_type_id

        let mut p = Vec::new();
        push_tag(&mut p, 2, 0);
        push_varint(&mut p, 2); // name = "p"
        push_tag(&mut p, 9, 0);
        push_varint(&mut p, 0); // return_type_id
        push_tag(&mut p, 10, 0);
        push_varint(&mut p, 0); // receiver_type_id

        let mut pkg = Vec::new();
        push_len_delim(&mut pkg, 3, &f);
        push_len_delim(&mut pkg, 4, &p);
        push_len_delim(&mut pkg, 30, &tt);

        let meta = kotlin_meta::decode_metadata(&raw_metadata(2, &pkg, &strings));
        assert_eq!(
            meta.functions[0].return_type.as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(
            meta.functions[0].receiver_type.as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(
            meta.properties[0].return_type.as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(
            meta.properties[0].receiver_type.as_deref(),
            Some("kotlin.String")
        );
    }

    #[test]
    fn value_parameter_type_id_and_vararg_element_type_use_proto_field_numbers() {
        // #188: ValueParameter.type_id = 5 (varint) and vararg_element_type = 4 (message).
        let strings = ["kotlin/Int", "x", "xs", "f"];
        let mut tt = Vec::new();
        push_len_delim(&mut tt, 1, &type_with_class_name(0));

        let mut vp_x = Vec::new();
        push_tag(&mut vp_x, 2, 0);
        push_varint(&mut vp_x, 1); // name = "x"
        push_tag(&mut vp_x, 5, 0);
        push_varint(&mut vp_x, 0); // type_id

        let mut vp_xs = Vec::new();
        push_tag(&mut vp_xs, 2, 0);
        push_varint(&mut vp_xs, 2); // name = "xs"
        push_len_delim(&mut vp_xs, 4, &type_with_class_name(0)); // vararg_element_type

        let mut f = Vec::new();
        push_tag(&mut f, 2, 0);
        push_varint(&mut f, 3); // name = "f"
        push_len_delim(&mut f, 6, &vp_x);
        push_len_delim(&mut f, 6, &vp_xs);

        let mut pkg = Vec::new();
        push_len_delim(&mut pkg, 3, &f);
        push_len_delim(&mut pkg, 30, &tt);

        let meta = kotlin_meta::decode_metadata(&raw_metadata(2, &pkg, &strings));
        let params = &meta.functions[0].params;
        assert_eq!(params.len(), 2);
        assert_eq!(params[0].ty.as_deref(), Some("kotlin.Int"));
        assert!(!params[0].is_vararg);
        assert_eq!(params[1].ty.as_deref(), Some("kotlin.Int"));
        assert!(params[1].is_vararg);
    }

    #[test]
    fn property_setter_flags_are_decoded_from_field_8() {
        // #189: Property.setter_flags = 8 (field 14 is `annotation`).
        let strings = ["privateSetVar", "publicSetVar"];

        let mut private_set = Vec::new();
        push_tag(&mut private_set, 11, 0);
        push_varint(&mut private_set, (3 << 1) | (1 << 8)); // PUBLIC var
        push_tag(&mut private_set, 8, 0);
        push_varint(&mut private_set, 1 << 1); // PRIVATE setter
        push_tag(&mut private_set, 2, 0);
        push_varint(&mut private_set, 0);

        let mut public_set = Vec::new();
        push_tag(&mut public_set, 11, 0);
        push_varint(&mut public_set, (3 << 1) | (1 << 8)); // PUBLIC var
        push_tag(&mut public_set, 8, 0);
        push_varint(&mut public_set, 3 << 1); // PUBLIC setter
        push_tag(&mut public_set, 2, 0);
        push_varint(&mut public_set, 1);

        let mut pkg = Vec::new();
        push_len_delim(&mut pkg, 4, &private_set);
        push_len_delim(&mut pkg, 4, &public_set);

        let meta = kotlin_meta::decode_metadata(&raw_metadata(2, &pkg, &strings));
        assert!(
            !meta.properties[0].is_var,
            "var with private set must not be marked publicly mutable"
        );
        assert!(
            meta.properties[1].is_var,
            "var with public set must stay mutable"
        );
    }

    #[test]
    fn non_public_constructors_stay_resolvable_as_hidden_members() {
        // #283: `ctor_params` is display-facing (public only), but named-argument resolution
        // must still bind call sites that legally reach an internal/protected constructor.
        let param = |name: &str, ty: &str| kotlin_meta::DecodedKotlinParam {
            name: name.to_string(),
            ty: Some(ty.to_string()),
            has_default: false,
            is_vararg: false,
        };
        let meta = kotlin_meta::DecodedKotlinClassMeta {
            constructors: vec![
                kotlin_meta::DecodedKotlinConstructor {
                    flags: 6,
                    params: vec![param("visible", "String")],
                },
                kotlin_meta::DecodedKotlinConstructor {
                    flags: 0,
                    params: vec![param("secret", "Int"), param("other", "String")],
                },
            ],
            ..Default::default()
        };

        let selected = select_ktor_params(Some(&meta), Vec::new());
        assert_eq!(selected.len(), 1, "only the public ctor is offered");
        assert_eq!(selected[0][0].name, "visible");

        let hidden = hidden_ctor_members(Some(&meta), "com.example.Foo");
        assert_eq!(hidden.len(), 1);
        assert_eq!(&*hidden[0].name, HIDDEN_CTOR_MEMBER);
        assert_eq!(
            hidden[0]
                .param_names()
                .iter()
                .map(|n| n.to_string())
                .collect::<Vec<_>>(),
            vec!["secret".to_string(), "other".to_string()]
        );
        assert_eq!(hidden[0].receiver_type.as_deref(), Some("com.example.Foo"));
        assert!(hidden[0].is_method());

        // #407: the `<init>` sentinel is resolution-only and must never reach completion.
        let mut cls = facade("com.example.Foo", hidden);
        cls.kind = BinaryClassKind::Class;
        let mut idx = BinaryIndex::default();
        idx.classes.push(cls);
        idx.by_fqn.insert("com.example.Foo".to_string(), 0);
        assert!(
            idx.lookup_all_member_extensions_on("com.example.Foo")
                .iter()
                .all(|(_, m)| &*m.name != HIDDEN_CTOR_MEMBER),
            "hidden constructor sentinels must not be completion candidates"
        );
        assert_eq!(
            idx.lookup_member_extensions_on("com.example.Foo", HIDDEN_CTOR_MEMBER)
                .len(),
            1,
            "named-argument resolution still needs the hidden constructor"
        );
    }

    #[test]
    fn constructor_params_exclude_non_public_and_prefer_primary() {
        // #283: only PUBLIC `@Metadata` constructors may be offered, primary first, and the
        // JVM `<init>` fallback must survive a class whose only metadata ctor is non-public.
        let strings = ["kotlin/String", "pattern", "option", "kotlin/text/RegexOption"];

        let mut vp_pattern = Vec::new();
        push_tag(&mut vp_pattern, 2, 0);
        push_varint(&mut vp_pattern, 1); // pattern
        push_len_delim(&mut vp_pattern, 3, &type_with_class_name(0));
        let mut vp_option = Vec::new();
        push_tag(&mut vp_option, 2, 0);
        push_varint(&mut vp_option, 2); // option
        push_len_delim(&mut vp_option, 3, &type_with_class_name(3));

        let mut internal_primary = Vec::new();
        push_tag(&mut internal_primary, 1, 0);
        push_varint(&mut internal_primary, 1); // INTERNAL
        push_len_delim(&mut internal_primary, 2, &vp_pattern);

        let mut public_primary = Vec::new();
        push_tag(&mut public_primary, 1, 0);
        push_varint(&mut public_primary, 6); // PUBLIC
        push_len_delim(&mut public_primary, 2, &vp_pattern);

        let mut public_secondary = Vec::new();
        push_tag(&mut public_secondary, 1, 0);
        push_varint(&mut public_secondary, 22); // PUBLIC + SECONDARY
        push_len_delim(&mut public_secondary, 2, &vp_pattern);
        push_len_delim(&mut public_secondary, 2, &vp_option);

        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 8, &public_secondary);
        push_len_delim(&mut class_proto, 8, &internal_primary);
        push_len_delim(&mut class_proto, 8, &public_primary);

        let meta = kotlin_meta::decode_metadata(&raw_metadata(1, &class_proto, &strings));
        let selected = select_ktor_params(Some(&meta), Vec::new());
        assert_eq!(selected.len(), 2, "non-public ctor must be dropped");
        assert_eq!(selected[0].len(), 1, "primary constructor must come first");
        assert_eq!(selected[1].len(), 2);

        // Only a non-public metadata ctor: fall back to the public JVM `<init>` signatures.
        let mut only_internal = Vec::new();
        push_len_delim(&mut only_internal, 8, &internal_primary);
        let meta = kotlin_meta::decode_metadata(&raw_metadata(1, &only_internal, &strings));
        let jvm_fallback = vec![vec![BinaryParam {
            name: String::new(),
            ty: "String".to_string(),
            has_default: false,
            is_vararg: false,
        }]];
        let selected = select_ktor_params(Some(&meta), jvm_fallback);
        assert_eq!(selected.len(), 1);
        assert_eq!(&*selected[0][0].ty, "String");
    }

    #[test]
    fn default_impls_classes_are_not_indexed() {
        use std::io::{Cursor, Write};

        // #414: `Foo$DefaultImpls` holds interface default-method bridges, not a nested type.
        assert!(!is_indexable_class_entry(
            "kotlin/collections/List$DefaultImpls.class"
        ));
        assert!(!is_indexable_class_entry("p/Foo$DefaultImpls.class"));
        assert!(is_indexable_class_entry("kotlin/collections/List.class"));
        assert!(is_indexable_class_entry("p/Foo$Bar.class"));

        // End-to-end: the nested helper must never reach the index.
        fn class_bytes(internal_name: &str) -> Vec<u8> {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
            bytes.extend_from_slice(&0u16.to_be_bytes());
            bytes.extend_from_slice(&52u16.to_be_bytes());
            bytes.extend_from_slice(&5u16.to_be_bytes());
            for (class_idx, utf8) in [(1u16, internal_name), (3, "java/lang/Object")] {
                bytes.push(1);
                bytes.extend_from_slice(&(utf8.len() as u16).to_be_bytes());
                bytes.extend_from_slice(utf8.as_bytes());
                bytes.push(7);
                bytes.extend_from_slice(&class_idx.to_be_bytes());
            }
            bytes.extend_from_slice(&0x0021u16.to_be_bytes());
            bytes.extend_from_slice(&2u16.to_be_bytes());
            bytes.extend_from_slice(&4u16.to_be_bytes());
            bytes.extend_from_slice(&[0; 8]);
            bytes
        }
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            let opts = zip::write::SimpleFileOptions::default();
            for name in ["p/Foo", "p/Foo$DefaultImpls"] {
                zip.start_file(format!("{name}.class"), opts).unwrap();
                zip.write_all(&class_bytes(name)).unwrap();
            }
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        assert!(
            classes.iter().any(|c| c.fqn == "p.Foo"),
            "the real class must still be indexed"
        );
        assert!(
            classes.iter().all(|c| !c.fqn.contains("DefaultImpls")),
            "DefaultImpls must not be indexed as a nested type, got {:?}",
            classes.iter().map(|c| &c.fqn).collect::<Vec<_>>()
        );
    }

    #[test]
    fn generic_method_signature_uses_method_type_parameters() {
        use std::io::{Cursor, Write};

        // #470: `<T> T id(T)` declares T on the method itself; rejecting it fell back to
        // the erased descriptor (`Any`).
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Generic.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&crate::classfile::test_support::generic_method_class())
                .unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let generic = classes
            .iter()
            .find(|c| c.fqn == "com.example.Generic")
            .expect("Generic indexed");
        let id = generic
            .members
            .iter()
            .find(|m| &*m.name == "id")
            .expect("id indexed");
        assert_eq!(id.param_types()[0].as_ref(), "T");
        assert_eq!(id.return_type.as_ref(), "T");
    }

    #[test]
    fn member_signatures_see_enclosing_class_type_parameters() {
        use std::io::{Cursor, Write};

        // #470: `Outer<T>.Inner.get(): T` references T declared by the enclosing class,
        // which is not in Inner's own class signature.
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            for (i, class) in crate::classfile::test_support::enclosing_type_param_classes()
                .into_iter()
                .enumerate()
            {
                let name = if i == 0 {
                    "com/example/Outer.class"
                } else {
                    "com/example/Outer$Inner.class"
                };
                zip.start_file(name, zip::write::SimpleFileOptions::default())
                    .unwrap();
                zip.write_all(&class).unwrap();
            }
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let inner = classes
            .iter()
            .find(|c| c.fqn == "com.example.Outer.Inner")
            .expect("Inner indexed");
        let get = inner
            .members
            .iter()
            .find(|m| &*m.name == "get")
            .expect("get indexed");
        assert_eq!(get.return_type.as_ref(), "T");
        let value = inner
            .members
            .iter()
            .find(|m| &*m.name == "value")
            .expect("value indexed");
        assert_eq!(value.return_type.as_ref(), "T");
    }

    #[test]
    fn synthetic_when_mappings_classes_are_not_indexed() {
        use std::io::{Cursor, Write};

        // #471: Kotlin `$WhenMappings` is public but ACC_SYNTHETIC and unreferenceable.
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Foo$WhenMappings.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&crate::classfile::test_support::synthetic_when_mappings_class())
                .unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        assert!(
            classes.iter().all(|c| !c.fqn.contains("WhenMappings")),
            "synthetic when-mappings class must not be indexed: {:?}",
            classes.iter().map(|c| &c.fqn).collect::<Vec<_>>()
        );
    }

    #[test]
    fn inner_class_constructor_drops_enclosing_instance_parameter() {
        use std::io::{Cursor, Write};

        // #471: the JVM <init> of a non-static inner class starts with the enclosing
        // instance, which is not part of the source constructor.
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Outer$Inner.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&crate::classfile::test_support::inner_class_with_enclosing_ctor())
                .unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let inner = classes
            .iter()
            .find(|c| c.fqn == "com.example.Outer.Inner")
            .expect("Inner indexed");
        let ctor = inner
            .ctor_params
            .iter()
            .find(|c| !c.is_empty())
            .expect("constructor parameters indexed");
        assert_eq!(ctor.len(), 1);
        assert_eq!(ctor[0].ty, "Int");
    }

    #[test]
    fn class_metadata_deprecation_reaches_binary_class() {
        use std::io::{Cursor, Write};

        // #471: `@Metadata` class annotations were decoded but never ORed into
        // `BinaryClass::is_deprecated`.
        let mut payload = Vec::new();
        let mut annotation = Vec::new();
        push_tag(&mut annotation, 1, 0);
        push_varint(&mut annotation, 0);
        push_len_delim(&mut payload, 25, &annotation);
        let meta = raw_metadata(1, &payload, &["kotlin/Deprecated"]);
        let class = class_with_metadata("com/example/LegacyMeta", &meta);

        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/LegacyMeta.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&class).unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let legacy = classes
            .iter()
            .find(|c| c.fqn == "com.example.LegacyMeta")
            .expect("LegacyMeta indexed");
        assert!(legacy.is_deprecated);
    }

    #[test]
    fn generic_signatures_are_consumed_when_kotlin_metadata_is_absent() {
        use std::io::{Cursor, Write};

        // #414: JVM-only classes have no `@Metadata`, so the generic `Signature`
        // attribute (JVMS 4.7.9.1) is the only source of type parameters and generic
        // field types, and the class-level `@Deprecated` must reach `BinaryClass`.
        let mut zip_bytes = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_bytes));
            zip.start_file(
                "com/example/Signed.class",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(&crate::classfile::test_support::signed_deprecated_class())
                .unwrap();
            zip.finish().unwrap();
        }
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let classes = read_classes_from_zip(&mut archive);
        let signed = classes
            .iter()
            .find(|c| c.fqn == "com.example.Signed")
            .expect("Signed indexed");
        assert_eq!(
            signed.type_params,
            vec!["T".to_string()],
            "class-level Signature must supply type params when @Metadata is absent"
        );
        assert!(
            signed.is_deprecated,
            "class-level @Deprecated must reach BinaryClass"
        );
        let items = signed
            .members
            .iter()
            .find(|m| &*m.name == "items")
            .expect("items field indexed");
        assert_eq!(
            items.return_type.as_ref(),
            "List<String>",
            "field Signature must beat the erased descriptor"
        );
    }
}

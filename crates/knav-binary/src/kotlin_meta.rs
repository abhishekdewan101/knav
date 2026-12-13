/// Kotlin `@Metadata` decoder (BitEncoding + JvmNameResolverBase + protobuf wire reader).
/// Decodes `d1`/`d2` string tables, `TypeTable`, class/package functions & properties,
/// extension receivers, and `suspend` / `object` / `sealed` / `data` flags without a JVM.
use crate::classfile::RawKotlinMetadata;
use rustc_hash::FxHashMap;

#[derive(Debug, Clone, Default)]
pub struct DecodedKotlinClassMeta {
    pub is_file_facade: bool,
    pub is_object: bool,
    pub is_companion: bool,
    pub is_data: bool,
    pub is_sealed: bool,
    /// `Class.flags & IS_VALUE_CLASS` (bit 13).
    pub is_value_class: bool,
    /// Unboxed underlying type of a value class (`kotlin.time.Duration` -> `kotlin.Long`).
    pub value_class_underlying: Option<String>,
    pub type_params: Vec<String>,
    /// Source-like declarations for `type_params` (`out E : Comparable<in E>`).
    pub type_param_decls: Vec<String>,
    /// `Class.context_receiver_type(_id)` (fields 20/21), resolved to type strings.
    pub context_receiver_types: Vec<String>,
    /// `Class.annotation` (field 25) contains `kotlin.Deprecated` / `java.lang.Deprecated`.
    pub is_deprecated: bool,
    pub constructors: Vec<DecodedKotlinConstructor>,
    pub functions: Vec<DecodedKotlinFunction>,
    pub properties: Vec<DecodedKotlinProperty>,
    pub typealiases: Vec<DecodedKotlinTypeAlias>,
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinConstructor {
    /// `ProtoBuf.Constructor.flags`: visibility in bits 1..=3, `IS_SECONDARY` in bit 4.
    pub flags: u64,
    pub params: Vec<DecodedKotlinParam>,
}

impl DecodedKotlinConstructor {
    pub fn is_public(&self) -> bool {
        ((self.flags >> 1) & 0x7) == 3
    }

    pub fn is_protected(&self) -> bool {
        ((self.flags >> 1) & 0x7) == 2
    }

    pub fn is_secondary(&self) -> bool {
        ((self.flags >> 4) & 1) == 1
    }
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinParam {
    pub name: String,
    pub ty: Option<String>,
    pub has_default: bool,
    pub is_vararg: bool,
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinFunction {
    pub name: String,
    pub jvm_name: Option<String>,
    pub jvm_desc: Option<String>,
    pub receiver_type: Option<String>,
    pub return_type: Option<String>,
    pub param_count: usize,
    pub params: Vec<DecodedKotlinParam>,
    /// `Function.context_receiver_type(_id)` (fields 10/11).
    pub context_receiver_types: Vec<String>,
    /// `Function.context_parameter` (field 13).
    pub context_params: Vec<DecodedKotlinParam>,
    pub is_suspend: bool,
    /// `Function.isInline` (flags bit 10): `@InlineOnly` functions have no public JVM forwarder.
    pub is_inline: bool,
    /// Function-level type parameters (needed to tell reified inline generics from helpers).
    pub type_params: Vec<String>,
    /// Source-like declarations for `type_params` (`reified out T : Box<Int>`).
    pub type_param_decls: Vec<String>,
    pub is_public: bool,
    pub is_protected: bool,
    /// `Function.annotation` (field 12) contains `kotlin.Deprecated` / `java.lang.Deprecated`.
    pub is_deprecated: bool,
}

impl DecodedKotlinFunction {
    /// Number of extra JVM parameters introduced by context receivers/parameters.
    ///
    /// Recent metadata encodes the same context element both as a legacy
    /// `context_receiver_type` and as a `context_parameter`, so the two views are never
    /// additive; a declaration uses one syntax or the other.
    pub fn context_arity(&self) -> usize {
        self.context_receiver_types.len().max(self.context_params.len())
    }
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinProperty {
    pub name: String,
    pub receiver_type: Option<String>,
    pub return_type: Option<String>,
    /// `Property.context_receiver_type(_id)` (fields 12/13).
    pub context_receiver_types: Vec<String>,
    /// `Property.context_parameter` (field 17).
    pub context_params: Vec<DecodedKotlinParam>,
    pub is_var: bool,
    pub is_public: bool,
    pub is_protected: bool,
    /// `Property.annotation` (field 14) or `getter_annotation` (field 15) contains
    /// `kotlin.Deprecated` / `java.lang.Deprecated`.
    pub is_deprecated: bool,
}

impl DecodedKotlinProperty {
    /// Number of extra JVM parameters introduced by context receivers/parameters.
    pub fn context_arity(&self) -> usize {
        self.context_receiver_types.len().max(self.context_params.len())
    }
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinTypeAlias {
    pub name: String,
    /// Declared type parameter names, in order (`typealias CtxContent<T> = T.() -> Unit`).
    pub type_params: Vec<String>,
    pub expanded_type: String,
    pub is_public: bool,
}

/// Decode Kotlin `BitEncoding` from `d1` strings into raw protobuf bytes.
pub fn decode_bit_encoding(d1: &[String]) -> Option<Vec<u8>> {
    if d1.is_empty() {
        return None;
    }
    if d1.len() == 1 && d1[0].is_empty() {
        return Some(Vec::new());
    }

    // Mode 1: UTF-8 raw mode marked by leading NUL char
    if d1[0].starts_with('\0') {
        let mut out = Vec::new();
        for (i, s) in d1.iter().enumerate() {
            for (j, c) in s.chars().enumerate() {
                if i == 0 && j == 0 {
                    continue;
                }
                out.push((c as u32 & 0xFF) as u8);
            }
        }
        return Some(out);
    }

    // Mode 2: Standard 7-to-8 bit encoding where each codepoint was incremented by +1.
    // A leading U+FFFF is a mode marker (the 7-bit counterpart of the NUL marker above),
    // not data: the reference `BitEncoding.decodeBytes` drops it before `decode7to8`.
    let has_marker = d1
        .first()
        .and_then(|s| s.chars().next())
        .map_or(false, |c| c == '\u{FFFF}');
    let mut seven_bit = Vec::new();
    for (i, s) in d1.iter().enumerate() {
        for (j, c) in s.chars().enumerate() {
            if i == 0 && j == 0 && has_marker {
                continue;
            }
            let b = (c as u32).wrapping_sub(1) & 0x7F;
            seven_bit.push(b as u8);
        }
    }
    Some(decode_7to8(&seven_bit))
}

fn decode_7to8(data: &[u8]) -> Vec<u8> {
    let result_len = (7 * data.len()) / 8;
    let mut result = Vec::with_capacity(result_len);
    let mut byte_index = 0usize;
    let mut bit = 0u8;
    for _ in 0..result_len {
        let b0 = data[byte_index] >> bit;
        byte_index += 1;
        let b1 = if byte_index < data.len() {
            data[byte_index] << (7 - bit)
        } else {
            0
        };
        result.push((b0 | b1) & 0xFF);
        if bit == 6 {
            byte_index += 1;
            bit = 0;
        } else {
            bit += 1;
        }
    }
    result
}

#[cfg(test)]
thread_local! {
    /// Counts full `@Metadata` decodes on the current test thread so `read_classes_from_zip`
    /// can assert that a Kotlin class is decoded exactly once (#378).
    pub static DECODE_METADATA_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn decode_metadata(raw: &RawKotlinMetadata) -> DecodedKotlinClassMeta {
    #[cfg(test)]
    DECODE_METADATA_CALLS.with(|c| c.set(c.get() + 1));
    let mut meta = DecodedKotlinClassMeta {
        is_file_facade: raw.kind == 2 || raw.kind == 5,
        ..Default::default()
    };

    let Some(bytes) = decode_bit_encoding(&raw.d1) else {
        return meta;
    };
    if bytes.is_empty() {
        return meta;
    }

    // Stream layout: [varint len][StringTableTypes][ProtoBuf.Class or ProtoBuf.Package]
    let mut pos = 0usize;
    let Some(st_len) = read_varint(&bytes, &mut pos) else {
        return meta;
    };
    let Some(st_end) = pos.checked_add(st_len as usize) else {
        return meta;
    };
    if st_end > bytes.len() {
        return meta;
    }
    let string_table = build_string_table(&bytes[pos..st_end], &raw.d2);
    let payload = &bytes[st_end..];

    match raw.kind {
        1 => parse_class_proto(payload, &string_table, &mut meta),
        2 | 5 => parse_package_proto(payload, &string_table, &mut meta),
        _ => {}
    }

    meta
}

/// Cheaply decode only the value-class bit and unboxed underlying type from `ProtoBuf.Class`.
///
/// Used by the jar indexer's pre-pass to build an FQN -> underlying-type map without decoding
/// every function and property of every dependency class.
pub fn decode_value_class_underlying(raw: &RawKotlinMetadata) -> Option<String> {
    if raw.kind != 1 {
        return None;
    }
    let bytes = decode_bit_encoding(&raw.d1)?;
    if bytes.is_empty() {
        return None;
    }
    let mut pos = 0usize;
    let st_len = read_varint(&bytes, &mut pos)? as usize;
    let st_end = pos.checked_add(st_len)?;
    if st_end > bytes.len() {
        return None;
    }
    let strings = build_string_table(&bytes[pos..st_end], &raw.d2);
    let payload = &bytes[st_end..];

    let empty_tps: FxHashMap<u32, String> = FxHashMap::default();
    let mut type_table = RawTypeTable::empty();
    let mut flags = 0u64;
    let mut direct: Option<String> = None;
    let mut type_id: Option<usize> = None;
    let mut p = 0usize;
    while p < payload.len() {
        let (field, wire) = read_tag(payload, &mut p)?;
        match (field, wire) {
            (1, 0) => flags = read_varint(payload, &mut p)?,
            (18, 2) => {
                let tb = read_len_delim(payload, &mut p)?;
                if direct.is_none() {
                    direct = parse_type_proto(tb, &strings, &type_table, &empty_tps, 0);
                }
            }
            (19, 0) => type_id = Some(read_varint(payload, &mut p)? as usize),
            (30, 2) => {
                let tt = read_len_delim(payload, &mut p)?;
                type_table = parse_raw_type_table(tt);
            }
            _ => skip_field(payload, &mut p, wire)?,
        }
    }
    if ((flags >> 13) & 1) == 0 {
        return None;
    }
    direct.or_else(|| type_id.and_then(|id| type_table.resolve(id, &strings, &empty_tps, 0)))
}

#[derive(Debug, Clone)]
struct StringRecord {
    range: usize,
    predefined_index: Option<usize>,
    string_val: Option<String>,
    operation: u64,
    substring_indices: Vec<usize>,
    replace_chars: Vec<u32>,
}

/// Convert a UTF-16 code-unit index (Kotlin `String` index) into a UTF-8 byte offset.
/// Returns `None` when the index falls inside a surrogate pair or past the end.
fn utf16_index_to_byte_offset(text: &str, utf16_idx: usize) -> Option<usize> {
    if utf16_idx == 0 {
        return Some(0);
    }
    let mut units = 0usize;
    for (byte_idx, ch) in text.char_indices() {
        if units == utf16_idx {
            return Some(byte_idx);
        }
        units += ch.len_utf16();
        if units > utf16_idx {
            return None;
        }
    }
    (units == utf16_idx).then_some(text.len())
}

/// Build the resolved string table following Kotlin's `JvmNameResolverBase`:
/// expands `Record`s by `range`, falling back to `d2[idx]` whenever neither `string`
/// nor `predefined_index` is set, then applies `substring_index`, `replace_char`, and `operation`.
fn build_string_table(st_bytes: &[u8], d2: &[String]) -> Vec<String> {
    let mut records: Vec<StringRecord> = Vec::new();
    let mut pos = 0;
    while pos < st_bytes.len() {
        let Some((field, wire)) = read_tag(st_bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 2) => {
                if let Some(rec_bytes) = read_len_delim(st_bytes, &mut pos) {
                    if let Some(rec) = parse_string_record(rec_bytes) {
                        records.push(rec);
                    }
                } else {
                    break;
                }
            }
            _ => {
                if skip_field(st_bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }

    if records.is_empty() {
        return d2.to_vec();
    }

    let mut out = Vec::with_capacity(d2.len().max(records.len()));
    let mut idx = 0usize;
    for rec in records {
        let count = rec.range.max(1);
        for _ in 0..count {
            let mut text = if let Some(ref s) = rec.string_val {
                s.clone()
            } else if let Some(pidx) = rec.predefined_index {
                PREDEFINED_STRINGS
                    .get(pidx)
                    .copied()
                    .unwrap_or("")
                    .to_string()
            } else {
                d2.get(idx).cloned().unwrap_or_default()
            };

            if rec.substring_indices.len() >= 2 {
                // Kotlin's `JvmNameResolverBase.getString` applies `String.substring(II)`, whose
                // indices are UTF-16 code units, not UTF-8 bytes (#407).
                let start = rec.substring_indices[0];
                let end = rec.substring_indices[1];
                if start <= end {
                    if let (Some(sb), Some(eb)) = (
                        utf16_index_to_byte_offset(&text, start),
                        utf16_index_to_byte_offset(&text, end),
                    ) {
                        text = text[sb..eb].to_string();
                    }
                }
            }
            if rec.replace_chars.len() >= 2 {
                if let (Some(from_c), Some(to_c)) = (
                    char::from_u32(rec.replace_chars[0]),
                    char::from_u32(rec.replace_chars[1]),
                ) {
                    text = text.replace(from_c, &to_c.to_string());
                }
            }
            if rec.operation == 1 {
                text = text.replace('$', ".");
            } else if rec.operation == 2 {
                if text.starts_with('L') && text.ends_with(';') && text.len() > 2 {
                    text = text[1..text.len() - 1].to_string();
                }
                text = text.replace('$', ".");
            }

            out.push(text);
            idx += 1;
        }
    }

    // If d2 had trailing entries beyond records, preserve them
    while idx < d2.len() {
        out.push(d2[idx].clone());
        idx += 1;
    }

    out
}

fn parse_string_record(rec: &[u8]) -> Option<StringRecord> {
    let mut pos = 0;
    let mut range = 1usize;
    let mut predefined_index: Option<usize> = None;
    let mut string_val: Option<String> = None;
    let mut operation = 0u64;
    let mut substring_indices = Vec::new();
    let mut replace_chars = Vec::new();

    while pos < rec.len() {
        let (field, wire) = read_tag(rec, &mut pos)?;
        match (field, wire) {
            (1, 0) => range = read_varint(rec, &mut pos)? as usize,
            (2, 0) => predefined_index = Some(read_varint(rec, &mut pos)? as usize),
            (3, 0) => operation = read_varint(rec, &mut pos)?,
            (4, 0) => substring_indices.push(read_varint(rec, &mut pos)? as usize),
            (4, 2) => {
                let packed = read_len_delim(rec, &mut pos)?;
                let mut pp = 0;
                while pp < packed.len() {
                    if let Some(v) = read_varint(packed, &mut pp) {
                        substring_indices.push(v as usize);
                    } else {
                        break;
                    }
                }
            }
            (5, 0) => replace_chars.push(read_varint(rec, &mut pos)? as u32),
            (5, 2) => {
                let packed = read_len_delim(rec, &mut pos)?;
                let mut pp = 0;
                while pp < packed.len() {
                    if let Some(v) = read_varint(packed, &mut pp) {
                        replace_chars.push(v as u32);
                    } else {
                        break;
                    }
                }
            }
            (6, 2) => {
                let s = read_len_delim(rec, &mut pos)?;
                string_val = Some(String::from_utf8_lossy(s).to_string());
            }
            _ => skip_field(rec, &mut pos, wire)?,
        }
    }

    Some(StringRecord {
        range,
        predefined_index,
        string_val,
        operation,
        substring_indices,
        replace_chars,
    })
}

/// Raw `ProtoBuf.TypeTable` slices retained so `type_id` lookups parse on demand with the
/// active `(class + declaration)` `TypeParameter` ID -> name map!
struct RawTypeTable<'a> {
    slices: Vec<&'a [u8]>,
    /// `ProtoBuf.TypeTable.first_nullable` (field 2). When present, every type at or after
    /// this index is nullable, exactly like the reference `TypeTable.get(index)`.
    first_nullable: Option<usize>,
}

impl<'a> RawTypeTable<'a> {
    fn empty() -> Self {
        Self {
            slices: Vec::new(),
            first_nullable: None,
        }
    }

    fn resolve(
        &self,
        tid: usize,
        strings: &[String],
        type_params: &FxHashMap<u32, String>,
        depth: u8,
    ) -> Option<String> {
        let tb = self.slices.get(tid)?;
        let force_nullable = self.first_nullable.map_or(false, |first| tid >= first);
        parse_type_proto_impl(tb, strings, self, type_params, depth, force_nullable)
    }
}

fn parse_raw_type_table<'a>(bytes: &'a [u8]) -> RawTypeTable<'a> {
    let mut slices = Vec::new();
    let mut first_nullable = None;
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 2) => {
                if let Some(tb) = read_len_delim(bytes, &mut pos) {
                    slices.push(tb);
                } else {
                    break;
                }
            }
            (2, 0) => {
                if let Some(v) = read_varint(bytes, &mut pos) {
                    first_nullable = Some(v as usize);
                } else {
                    break;
                }
            }
            _ => {
                if skip_field(bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }
    RawTypeTable {
        slices,
        first_nullable,
    }
}

/// Fully decoded `ProtoBuf.TypeParameter`.
#[derive(Debug, Clone, Default)]
pub struct DecodedTypeParam {
    pub id: u32,
    pub name: String,
    /// `TypeParameter.reified` (field 3).
    pub reified: bool,
    /// `TypeParameter.variance` (field 4): 0 = IN, 1 = OUT, 2 = INV.
    pub variance: u64,
    /// `TypeParameter.upper_bound(_id)` (fields 5/6).
    pub upper_bound: Option<String>,
}

impl DecodedTypeParam {
    /// Source-like declaration (`reified out T : Box<Int>`), omitting the implicit
    /// `Any?` upper bound.
    pub fn declaration(&self) -> String {
        let mut out = String::new();
        if self.reified {
            out.push_str("reified ");
        }
        match self.variance {
            0 => out.push_str("in "),
            1 => out.push_str("out "),
            _ => {}
        }
        out.push_str(&self.name);
        if let Some(ub) = &self.upper_bound {
            if !matches!(ub.as_str(), "kotlin.Any?" | "Any?" | "kotlin.Any" | "Any") {
                out.push_str(" : ");
                out.push_str(ub);
            }
        }
        out
    }
}

/// Parse `ProtoBuf.TypeParameter` (fields 1 id, 2 name, 3 reified, 4 variance,
/// 5 upper_bound / 6 upper_bound_id).
fn parse_type_parameter_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
) -> Option<DecodedTypeParam> {
    let mut pos = 0;
    let mut tp = DecodedTypeParam::default();
    let mut has_id = false;
    let mut upper_bound_id: Option<usize> = None;
    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => {
                tp.id = read_varint(bytes, &mut pos)? as u32;
                has_id = true;
            }
            (2, 0) => {
                tp.name = strings
                    .get(read_varint(bytes, &mut pos)? as usize)
                    .cloned()
                    .unwrap_or_default()
            }
            (3, 0) => tp.reified = read_varint(bytes, &mut pos)? != 0,
            (4, 0) => tp.variance = read_varint(bytes, &mut pos)?,
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                tp.upper_bound = parse_type_proto(tb, strings, type_table, &FxHashMap::default(), 0);
            }
            (6, 0) => upper_bound_id = Some(read_varint(bytes, &mut pos)? as usize),
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    if !has_id || tp.name.is_empty() {
        return None;
    }
    if tp.upper_bound.is_none() {
        if let Some(id) = upper_bound_id {
            tp.upper_bound =
                type_table.resolve(id, strings, &FxHashMap::default(), 0);
        }
    }
    Some(tp)
}

/// Collect `repeated TypeParameter` at field `tp_field` from a protobuf message before parsing its types.
fn collect_type_params(
    bytes: &[u8],
    tp_field: u32,
    strings: &[String],
    base: &FxHashMap<u32, String>,
    type_table: &RawTypeTable<'_>,
) -> (FxHashMap<u32, String>, Vec<String>, Vec<String>) {
    let mut map = base.clone();
    let mut names = Vec::new();
    let mut decls = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        if field == tp_field && wire == 2 {
            if let Some(tpb) = read_len_delim(bytes, &mut pos) {
                if let Some(tp) = parse_type_parameter_proto(tpb, strings, type_table) {
                    map.insert(tp.id, tp.name.clone());
                    decls.push(tp.declaration());
                    names.push(tp.name);
                }
            } else {
                break;
            }
        } else if skip_field(bytes, &mut pos, wire).is_none() {
            break;
        }
    }
    (map, names, decls)
}

/// Parse `JvmProtoBuf.JvmMethodSignature` (field 1: name, field 2: desc).
fn parse_jvm_method_signature(bytes: &[u8], strings: &[String]) -> (Option<String>, Option<String>) {
    let mut pos = 0;
    let mut name = None;
    let mut desc = None;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 0) => {
                if let Some(idx) = read_varint(bytes, &mut pos) {
                    name = strings.get(idx as usize).cloned().filter(|s| !s.is_empty());
                }
            }
            (2, 0) => {
                if let Some(idx) = read_varint(bytes, &mut pos) {
                    desc = strings.get(idx as usize).cloned().filter(|s| !s.is_empty());
                }
            }
            _ => {
                if skip_field(bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }
    (name, desc)
}

/// Parse `ProtoBuf.Annotation` (field 1: id) to extract annotation class name.
fn parse_annotation_id(bytes: &[u8], strings: &[String]) -> Option<String> {
    let mut pos = 0;
    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => {
                let idx = read_varint(bytes, &mut pos)? as usize;
                return strings.get(idx).cloned();
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    None
}

/// Parse `ProtoBuf.Class` (metadata.proto):
/// - field 1: flags
/// - field 4: companion_object_name (varint; NOT a TypeParameter!)
/// - field 5: repeated TypeParameter
/// - field 8: repeated Constructor
/// - field 9: repeated Function
/// - field 10: repeated Property
/// - field 11: repeated TypeAlias
/// - field 30: TypeTable
fn parse_class_proto(bytes: &[u8], strings: &[String], meta: &mut DecodedKotlinClassMeta) {
    // First pass: extract TypeTable (field 30) and class TypeParameters (field 5).
    // metadata.proto: `Class.companion_object_name = 4`, `Class.type_parameter = 5`.
    let mut type_table = RawTypeTable::empty();
    let mut class_tps: FxHashMap<u32, String> = FxHashMap::default();
    let mut tp_slices: Vec<&[u8]> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        if field == 30 && wire == 2 {
            if let Some(tt) = read_len_delim(bytes, &mut pos) {
                type_table = parse_raw_type_table(tt);
            }
        } else if field == 5 && wire == 2 {
            if let Some(tpb) = read_len_delim(bytes, &mut pos) {
                tp_slices.push(tpb);
            }
        } else if skip_field(bytes, &mut pos, wire).is_none() {
            break;
        }
    }
    // TypeParameter upper bounds may reference the TypeTable, so decode them only after it.
    for tpb in tp_slices {
        if let Some(tp) = parse_type_parameter_proto(tpb, strings, &type_table) {
            let decl = tp.declaration();
            class_tps.insert(tp.id, tp.name.clone());
            meta.type_params.push(tp.name);
            meta.type_param_decls.push(decl);
        }
    }

    pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 0) => {
                if let Some(flags) = read_varint(bytes, &mut pos) {
                    let class_kind = (flags >> 6) & 0x7;
                    meta.is_object = class_kind == 5;
                    meta.is_companion = class_kind == 6;
                    let modality = (flags >> 4) & 0x3;
                    meta.is_sealed = modality == 3;
                    meta.is_data = ((flags >> 10) & 1) == 1;
                    meta.is_value_class = ((flags >> 13) & 1) == 1;
                }
            }
            (18, 2) => {
                if let Some(tb) = read_len_delim(bytes, &mut pos) {
                    if meta.value_class_underlying.is_none() {
                        meta.value_class_underlying =
                            parse_type_proto(tb, strings, &type_table, &class_tps, 0);
                    }
                } else {
                    break;
                }
            }
            (19, 0) => {
                let tid = read_varint(bytes, &mut pos).unwrap_or(0) as usize;
                if meta.value_class_underlying.is_none() {
                    meta.value_class_underlying =
                        type_table.resolve(tid, strings, &class_tps, 0);
                }
            }
            (20, 2) => {
                if let Some(tb) = read_len_delim(bytes, &mut pos) {
                    if let Some(ty) = parse_type_proto(tb, strings, &type_table, &class_tps, 0) {
                        meta.context_receiver_types.push(ty);
                    }
                } else {
                    break;
                }
            }
            (21, 0) => {
                let tid = read_varint(bytes, &mut pos).unwrap_or(0) as usize;
                if let Some(ty) = type_table.resolve(tid, strings, &class_tps, 0) {
                    meta.context_receiver_types.push(ty);
                }
            }
            (25, 2) => {
                if let Some(ab) = read_len_delim(bytes, &mut pos) {
                    if let Some(name) = parse_annotation_id(ab, strings) {
                        meta.is_deprecated |= annotation_is_deprecated(&name);
                    }
                } else {
                    break;
                }
            }
            (8, 2) => {
                if let Some(cbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(ctor) =
                        parse_constructor_proto(cbytes, strings, &type_table, &class_tps)
                    {
                        // Keep zero-parameter constructors too: `ArrayDeque`'s metadata has a
                        // public no-arg constructor that must not be lost, and dropping only
                        // some entries would also suppress the JVM `<init>` fallback (#405).
                        meta.constructors.push(ctor);
                    }
                } else {
                    break;
                }
            }
            (9, 2) => {
                if let Some(fbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(f) = parse_function_proto(fbytes, strings, &type_table, &class_tps)
                    {
                        meta.functions.push(f);
                    }
                } else {
                    break;
                }
            }
            (10, 2) => {
                if let Some(pbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(p) = parse_property_proto(pbytes, strings, &type_table, &class_tps)
                    {
                        meta.properties.push(p);
                    }
                } else {
                    break;
                }
            }
            (11, 2) => {
                if let Some(tbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(ta) =
                        parse_type_alias_proto(tbytes, strings, &type_table, &class_tps)
                    {
                        meta.typealiases.push(ta);
                    }
                } else {
                    break;
                }
            }
            _ => {
                if skip_field(bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }
}

/// Parse `ProtoBuf.Package` (metadata.proto):
/// - field 3: repeated Function
/// - field 4: repeated Property
/// - field 5: repeated TypeAlias
/// - field 30: TypeTable
fn parse_package_proto(bytes: &[u8], strings: &[String], meta: &mut DecodedKotlinClassMeta) {
    let mut type_table = RawTypeTable::empty();
    let empty_tps: FxHashMap<u32, String> = FxHashMap::default();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        if field == 30 && wire == 2 {
            if let Some(tt) = read_len_delim(bytes, &mut pos) {
                type_table = parse_raw_type_table(tt);
            }
        } else if skip_field(bytes, &mut pos, wire).is_none() {
            break;
        }
    }

    pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (3, 2) => {
                if let Some(fbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(f) = parse_function_proto(fbytes, strings, &type_table, &empty_tps)
                    {
                        meta.functions.push(f);
                    }
                } else {
                    break;
                }
            }
            (4, 2) => {
                if let Some(pbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(p) = parse_property_proto(pbytes, strings, &type_table, &empty_tps)
                    {
                        meta.properties.push(p);
                    }
                } else {
                    break;
                }
            }
            (5, 2) => {
                if let Some(tbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(ta) =
                        parse_type_alias_proto(tbytes, strings, &type_table, &empty_tps)
                    {
                        meta.typealiases.push(ta);
                    }
                } else {
                    break;
                }
            }
            _ => {
                if skip_field(bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }
}

/// Parse `ProtoBuf.Function` (Kotlin `metadata.proto`):
/// - field 1: old_flags / field 9: flags (varint; IS_SUSPEND = bit 13)
/// - field 2: name (varint string index)
/// - field 3: return_type (Type) / field 7: return_type_id
/// - field 4: repeated TypeParameter
/// - field 5: receiver_type (Type) / field 8: receiver_type_id
/// - field 6: repeated ValueParameter
/// - field 100: JvmProtoBuf.methodSignature
fn parse_function_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    outer_tps: &FxHashMap<u32, String>,
) -> Option<DecodedKotlinFunction> {
    let (tps, tp_names, tp_decls) = collect_type_params(bytes, 4, strings, outer_tps, type_table);
    let mut pos = 0;
    let mut flags: Option<u64> = None;
    let mut name_idx: Option<usize> = None;
    let mut jvm_name: Option<String> = None;
    let mut jvm_desc: Option<String> = None;
    let mut ret_type: Option<String> = None;
    let mut recv_type: Option<String> = None;
    let mut param_count = 0usize;
    let mut params: Vec<DecodedKotlinParam> = Vec::new();
    let mut context_receiver_types: Vec<String> = Vec::new();
    let mut context_receiver_type_ids: Vec<usize> = Vec::new();
    let mut context_params: Vec<DecodedKotlinParam> = Vec::new();
    let mut is_deprecated = false;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) if flags.is_none() => flags = Some(read_varint(bytes, &mut pos)?),
            (9, 0) => flags = Some(read_varint(bytes, &mut pos)?),
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (12, 2) => {
                let ab = read_len_delim(bytes, &mut pos)?;
                if let Some(name) = parse_annotation_id(ab, strings) {
                    is_deprecated |= annotation_is_deprecated(&name);
                }
            }
            (3, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ret_type = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (7, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ret_type.is_none() {
                    ret_type = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                recv_type = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (8, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if recv_type.is_none() {
                    recv_type = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            (6, 2) => {
                let pb = read_len_delim(bytes, &mut pos)?;
                param_count += 1;
                if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table, &tps) {
                    params.push(vp);
                }
            }
            (10, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                if let Some(ty) = parse_type_proto(tb, strings, type_table, &tps, 0) {
                    context_receiver_types.push(ty);
                }
            }
            (11, 0) => context_receiver_type_ids.push(read_varint(bytes, &mut pos)? as usize),
            (13, 2) => {
                let pb = read_len_delim(bytes, &mut pos)?;
                if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table, &tps) {
                    context_params.push(vp);
                }
            }
            (100, 2) => {
                let sb = read_len_delim(bytes, &mut pos)?;
                let (jn, jd) = parse_jvm_method_signature(sb, strings);
                if jn.is_some() {
                    jvm_name = jn;
                }
                if jd.is_some() {
                    jvm_desc = jd;
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx.and_then(|i| strings.get(i)).cloned()?;
    if name.is_empty() {
        return None;
    }
    // `metadata.proto`: `optional int32 flags = 9 [default = 6]` (PUBLIC). An explicitly
    // encoded `0` is a real value (INTERNAL), not "absent" (#405).
    let flags = flags.unwrap_or(6);
    let is_suspend = ((flags >> 13) & 1) == 1;
    let is_inline = ((flags >> 10) & 1) == 1;
    // Visibility lives in bits 1..3 (metadata.proto: INTERNAL=0, PRIVATE=1, PROTECTED=2,
    // PUBLIC=3).
    let vis = (flags >> 1) & 0x7;
    let is_public = vis == 3;
    let is_protected = vis == 2;
    if context_receiver_types.is_empty() {
        for id in context_receiver_type_ids {
            if let Some(ty) = type_table.resolve(id, strings, &tps, 0) {
                context_receiver_types.push(ty);
            }
        }
    }
    Some(DecodedKotlinFunction {
        name,
        jvm_name,
        jvm_desc,
        receiver_type: recv_type,
        return_type: ret_type,
        param_count,
        params,
        context_receiver_types,
        context_params,
        is_suspend,
        is_inline,
        type_params: tp_names,
        type_param_decls: tp_decls,
        is_public,
        is_protected,
        is_deprecated,
    })
}

/// Parse `ProtoBuf.Constructor` (Kotlin `metadata.proto`):
/// - field 1: flags (`VISIBILITY` = bits 1..=3, `IS_SECONDARY` = bit 4)
/// - field 2: repeated `ProtoBuf.ValueParameter`
fn parse_constructor_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    outer_tps: &FxHashMap<u32, String>,
) -> Option<DecodedKotlinConstructor> {
    let mut pos = 0;
    let mut flags: Option<u64> = None;
    let mut params = Vec::new();
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 0) => {
                flags = Some(read_varint(bytes, &mut pos)?);
            }
            (2, 2) => {
                if let Some(pb) = read_len_delim(bytes, &mut pos) {
                    if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table, outer_tps)
                    {
                        params.push(vp);
                    }
                } else {
                    break;
                }
            }
            _ => {
                if skip_field(bytes, &mut pos, wire).is_none() {
                    break;
                }
            }
        }
    }
    // `metadata.proto`: `optional int32 flags = 1 [default = 6]` (PUBLIC primary).
    Some(DecodedKotlinConstructor {
        flags: flags.unwrap_or(6),
        params,
    })
}

/// Parse `ProtoBuf.ValueParameter` (Kotlin `metadata.proto`):
/// - field 1: flags (`DECLARES_DEFAULT_VALUE` = bit 1)
/// - field 2: name (varint string index)
/// - field 3: type (`ProtoBuf.Type`) / field 5: type_id (index into `TypeTable`)
/// - field 4: vararg_element_type / field 6: vararg_element_type_id
fn parse_value_parameter_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    type_params: &FxHashMap<u32, String>,
) -> Option<DecodedKotlinParam> {
    let mut pos = 0;
    let mut flags = 0u64;
    let mut name_idx: Option<usize> = None;
    let mut ty: Option<String> = None;
    let mut vararg_ty: Option<String> = None;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => flags = read_varint(bytes, &mut pos)?,
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (3, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ty = parse_type_proto(tb, strings, type_table, type_params, 0);
            }
            (5, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ty.is_none() {
                    ty = type_table.resolve(tid, strings, type_params, 0);
                }
            }
            (4, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                vararg_ty = parse_type_proto(tb, strings, type_table, type_params, 0);
            }
            (6, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if vararg_ty.is_none() {
                    vararg_ty = type_table.resolve(tid, strings, type_params, 0);
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx
        .and_then(|i| strings.get(i))
        .cloned()
        .unwrap_or_default();
    let is_vararg = vararg_ty.is_some();
    let effective_ty = vararg_ty.or(ty);
    let has_default = ((flags >> 1) & 1) == 1;
    Some(DecodedKotlinParam {
        name,
        ty: effective_ty,
        has_default,
        is_vararg,
    })
}

/// Parse `ProtoBuf.Property` (Kotlin `metadata.proto`):
/// - field 1: old_flags / field 11: flags (`VISIBILITY` = bits 1..=3, `IS_VAR` = bit 8; default 2054 = PUBLIC)
/// - field 2: name (varint string index)
/// - field 3: return_type (Type) / field 9: return_type_id
/// - field 4: repeated TypeParameter
/// - field 5: receiver_type (Type) / field 10: receiver_type_id
/// - field 8: setter_flags (visibility of setter for `var ... private set`; field 7 is getter_flags)
fn parse_property_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    outer_tps: &FxHashMap<u32, String>,
) -> Option<DecodedKotlinProperty> {
    let (tps, _, _) = collect_type_params(bytes, 4, strings, outer_tps, type_table);
    let mut pos = 0;
    let mut flags: Option<u64> = None;
    let mut setter_flags: Option<u64> = None;
    let mut name_idx: Option<usize> = None;
    let mut ret_type: Option<String> = None;
    let mut recv_type: Option<String> = None;
    let mut context_receiver_types: Vec<String> = Vec::new();
    let mut context_receiver_type_ids: Vec<usize> = Vec::new();
    let mut context_params: Vec<DecodedKotlinParam> = Vec::new();
    let mut is_deprecated = false;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) if flags.is_none() => flags = Some(read_varint(bytes, &mut pos)?),
            (11, 0) => flags = Some(read_varint(bytes, &mut pos)?),
            (8, 0) => setter_flags = Some(read_varint(bytes, &mut pos)?),
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (14, 2) | (15, 2) => {
                let ab = read_len_delim(bytes, &mut pos)?;
                if let Some(name) = parse_annotation_id(ab, strings) {
                    is_deprecated |= annotation_is_deprecated(&name);
                }
            }
            (3, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ret_type = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (9, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ret_type.is_none() {
                    ret_type = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                recv_type = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (10, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if recv_type.is_none() {
                    recv_type = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            (12, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                if let Some(ty) = parse_type_proto(tb, strings, type_table, &tps, 0) {
                    context_receiver_types.push(ty);
                }
            }
            (13, 0) => context_receiver_type_ids.push(read_varint(bytes, &mut pos)? as usize),
            (17, 2) => {
                let pb = read_len_delim(bytes, &mut pos)?;
                if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table, &tps) {
                    context_params.push(vp);
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx.and_then(|i| strings.get(i)).cloned()?;
    if name.is_empty() {
        return None;
    }
    let eff_flags = flags.unwrap_or(2054); // metadata.proto default = 2054 (PUBLIC, val)
    let vis = (eff_flags >> 1) & 0x7;
    let is_public = vis == 3;
    let is_protected = vis == 2;
    let mut is_var = ((eff_flags >> 8) & 1) == 1;
    if is_var {
        if let Some(sf) = setter_flags {
            let svis = (sf >> 1) & 0x7;
            // `private set` (1), `internal set` (0), `private_to_this` (4), `local` (5) are not publicly mutable!
            if !matches!(svis, 2 | 3) {
                is_var = false;
            }
        }
    }
    if context_receiver_types.is_empty() {
        for id in context_receiver_type_ids {
            if let Some(ty) = type_table.resolve(id, strings, &tps, 0) {
                context_receiver_types.push(ty);
            }
        }
    }
    Some(DecodedKotlinProperty {
        name,
        receiver_type: recv_type,
        return_type: ret_type,
        context_receiver_types,
        context_params,
        is_var,
        is_public,
        is_protected,
        is_deprecated,
    })
}

/// Parse `ProtoBuf.TypeAlias` (Kotlin `metadata.proto`):
/// - field 1: flags (default 6 = PUBLIC)
/// - field 2: name (varint string index)
/// - field 3: repeated TypeParameter
/// - field 4/5: underlying_type / underlying_type_id
/// - field 6/7: expanded_type / expanded_type_id
fn parse_type_alias_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    outer_tps: &FxHashMap<u32, String>,
) -> Option<DecodedKotlinTypeAlias> {
    let (tps, type_params, _) = collect_type_params(bytes, 3, strings, outer_tps, type_table);
    let mut pos = 0;
    let mut flags: Option<u64> = None;
    let mut name_idx: Option<usize> = None;
    let mut underlying: Option<String> = None;
    let mut expanded: Option<String> = None;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => flags = Some(read_varint(bytes, &mut pos)?),
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (4, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                underlying = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (5, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if underlying.is_none() {
                    underlying = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            (6, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                expanded = parse_type_proto(tb, strings, type_table, &tps, 0);
            }
            (7, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if expanded.is_none() {
                    expanded = type_table.resolve(tid, strings, &tps, 0);
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx.and_then(|i| strings.get(i)).cloned()?;
    let target = expanded.or(underlying)?;
    if name.is_empty() || target.is_empty() {
        return None;
    }
    let eff_flags = flags.unwrap_or(6); // metadata.proto default = 6 (PUBLIC)
    let is_public = ((eff_flags >> 1) & 0x7) == 3;
    Some(DecodedKotlinTypeAlias {
        name,
        type_params,
        expanded_type: target,
        is_public,
    })
}

/// Parse `ProtoBuf.Type` (Kotlin `metadata.proto`):
/// - field 1: flags (`SUSPEND_TYPE` = bit 0)
/// - field 2: argument (repeated `ProtoBuf.Type.Argument`: field 1=projection, field 2=type, field 3=type_id)
/// - field 3: nullable (bool)
/// - field 6: class_name (varint string index)
/// - field 7: type_parameter (varint ID)
/// - field 9: type_parameter_name (varint string index)
/// - field 100: JvmProtoBuf.typeAnnotation (detects `@kotlin.ExtensionFunctionType`)
fn parse_type_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    type_params: &FxHashMap<u32, String>,
    depth: u8,
) -> Option<String> {
    parse_type_proto_impl(bytes, strings, type_table, type_params, depth, false)
}

fn parse_type_proto_impl(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    type_params: &FxHashMap<u32, String>,
    depth: u8,
    force_nullable: bool,
) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let mut pos = 0;
    let mut nullable = force_nullable;
    let mut suspend_type = false;
    let mut definitely_not_null = false;
    let mut class_name: Option<String> = None;
    let mut type_param_id: Option<u32> = None;
    let mut is_type_param = false;
    let mut args: Vec<String> = Vec::new();
    let mut is_extension_fn = false;
    let mut context_param_count = 0usize;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => {
                let flags = read_varint(bytes, &mut pos)?;
                // Flags.SUSPEND_TYPE: offset 0; Flags.DEFINITELY_NOT_NULL_TYPE: offset 1.
                suspend_type = (flags & 1) != 0;
                definitely_not_null = (flags & 2) != 0;
            }
            (2, 2) => {
                let ab = read_len_delim(bytes, &mut pos)?;
                if let Some(arg_str) =
                    parse_type_argument_proto(ab, strings, type_table, type_params, depth + 1)
                {
                    args.push(arg_str);
                }
            }
            (3, 0) => nullable |= read_varint(bytes, &mut pos)? != 0,
            (6, 0) | (9, 0) => {
                let idx = read_varint(bytes, &mut pos)? as usize;
                if field == 9 {
                    is_type_param = true;
                }
                if let Some(s) = strings.get(idx) {
                    if !s.is_empty() {
                        class_name = Some(s.replace('/', "."));
                    }
                }
            }
            (7, 0) => {
                is_type_param = true;
                type_param_id = Some(read_varint(bytes, &mut pos)? as u32);
            }
            (100, 2) => {
                let ab = read_len_delim(bytes, &mut pos)?;
                if let Some(ann_name) = parse_annotation_id(ab, strings) {
                    if ann_name == "kotlin/ExtensionFunctionType"
                        || ann_name == "kotlin.ExtensionFunctionType"
                    {
                        is_extension_fn = true;
                    }
                    if ann_name.ends_with("ContextFunctionTypeParams") {
                        context_param_count =
                            parse_annotation_int_argument(ab, strings, "count").unwrap_or(0);
                    }
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let mut base = match class_name {
        Some(cn) => cn,
        None => {
            if let Some(id) = type_param_id {
                if let Some(tp_name) = type_params.get(&id) {
                    tp_name.clone()
                } else if id == 0 {
                    "T".to_string()
                } else {
                    format!("T{id}")
                }
            } else {
                return None;
            }
        }
    };

    // Format `@ExtensionFunctionType FunctionN<Recv, A, B, Ret>` as `Recv.(A, B) -> Ret`
    // (and `SuspendFunctionN` as `suspend Recv.(A, B) -> Ret`) so downstream DSL receiver
    // resolution (`TypeExpr::function_receiver_type()`) works automatically for ALL AAR/JAR DSLs!
    // `@ContextFunctionTypeParams(n)` marks the first `n` arguments as context parameters.
    if !args.is_empty() {
        let simple = base.rsplit('.').next().unwrap_or(&base);
        let is_suspend_fn = simple.starts_with("SuspendFunction")
            && simple["SuspendFunction".len()..].chars().all(|c| c.is_ascii_digit());
        let is_plain_fn = simple.starts_with("Function")
            && simple["Function".len()..].chars().all(|c| c.is_ascii_digit());
        let susp = is_suspend_fn || suspend_type;
        // A plain `kotlin.FunctionN<A, R>` callback (no extension receiver, not suspend, no
        // context parameters) is a lambda too: render it as `(A) -> R` so lambda parameter
        // types survive binary decoding (#484). Guard the argument list so a malformed proto
        // can never panic.
        if (is_suspend_fn || is_plain_fn) && args.len() >= 1 {
            let mut fn_args = args.clone();
            let mut suspend_ret: Option<String> = None;
            if susp {
                // A suspend lambda is desugared to `FunctionN<..., Continuation<X>, Any?>`:
                // drop the synthetic Continuation parameter and recover the real return type `X`.
                if let Some(cont_idx) = fn_args
                    .iter()
                    .rposition(|a| continuation_inner_type(a).is_some())
                {
                    let cont = fn_args.remove(cont_idx);
                    suspend_ret = continuation_inner_type(&cont).map(str::to_string);
                }
            }
            let ctx_count = context_param_count.min(fn_args.len().saturating_sub(1));
            let context_args: Vec<String> = fn_args.drain(..ctx_count).collect();
            let recv = if is_extension_fn && fn_args.len() >= 2 {
                Some(fn_args.remove(0))
            } else {
                None
            };
            let last_arg = fn_args.pop();
            let ret = suspend_ret
                .or(last_arg)
                .unwrap_or_else(|| "kotlin.Unit".to_string());
            let params = fn_args.join(", ");
            let ctx = if context_args.is_empty() {
                String::new()
            } else {
                format!("context({}) ", context_args.join(", "))
            };
            let susp = if susp { "suspend " } else { "" };
            let recv = recv.map(|r| format!("{r}.")).unwrap_or_default();
            let fn_str = format!("{ctx}{susp}{recv}({params}) -> {ret}");
            return Some(if nullable {
                format!("({fn_str})?")
            } else {
                fn_str
            });
        }
    }

    if !args.is_empty() {
        base.push('<');
        base.push_str(&args.join(", "));
        base.push('>');
    }
    // `DEFINITELY_NOT_NULL_TYPE` is `T & Any` for a type parameter and plain non-null for a
    // class type; it always wins over the nullable bit.
    if definitely_not_null {
        nullable = false;
        if is_type_param {
            base.push_str(" & Any");
        }
    }
    if nullable {
        base.push('?');
    }
    Some(base)
}

fn continuation_inner_type(ty: &str) -> Option<&str> {
    let trimmed = ty.trim().trim_end_matches('?');
    let trimmed = trimmed
        .strip_prefix("in ")
        .or_else(|| trimmed.strip_prefix("out "))
        .unwrap_or(trimmed);
    let inner = trimmed
        .strip_prefix("kotlin.coroutines.Continuation<")
        .or_else(|| trimmed.strip_prefix("kotlin.Continuation<"))
        .or_else(|| trimmed.strip_prefix("Continuation<"))?;
    inner.strip_suffix('>')
}

/// Read an integer argument (`count`) from a `ProtoBuf.Annotation` payload.
fn parse_annotation_int_argument(bytes: &[u8], strings: &[String], wanted: &str) -> Option<usize> {
    let mut pos = 0;
    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (2, 2) => {
                let arg = read_len_delim(bytes, &mut pos)?;
                let mut p = 0;
                let mut name: Option<String> = None;
                let mut int_value: Option<usize> = None;
                while p < arg.len() {
                    let (f, w) = read_tag(arg, &mut p)?;
                    match (f, w) {
                        (1, 0) => {
                            name = strings.get(read_varint(arg, &mut p)? as usize).cloned();
                        }
                        (2, 2) => {
                            let value = read_len_delim(arg, &mut p)?;
                            let mut vp = 0;
                            while vp < value.len() {
                                let (vf, vw) = read_tag(value, &mut vp)?;
                                match (vf, vw) {
                                    (2, 0) => int_value = Some(read_varint(value, &mut vp)? as usize),
                                    _ => skip_field(value, &mut vp, vw)?,
                                }
                            }
                        }
                        _ => skip_field(arg, &mut p, w)?,
                    }
                }
                if name.as_deref() == Some(wanted) {
                    return int_value;
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    None
}

fn parse_type_argument_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &RawTypeTable<'_>,
    type_params: &FxHashMap<u32, String>,
    depth: u8,
) -> Option<String> {
    let mut pos = 0;
    let mut projection: Option<u64> = None;
    let mut ty: Option<String> = None;
    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) => projection = Some(read_varint(bytes, &mut pos)?),
            (2, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ty = parse_type_proto(tb, strings, type_table, type_params, depth);
            }
            (3, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ty.is_none() {
                    ty = type_table.resolve(tid, strings, type_params, depth);
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    match projection {
        Some(3) => Some("*".to_string()),
        Some(0) => ty.map(|t| format!("in {t}")),
        Some(1) => ty.map(|t| format!("out {t}")),
        _ => ty,
    }
}

/// Whether an annotation name from the `@Metadata` string table is a deprecation marker.
///
/// Kotlin writes `@Deprecated` as `kotlin/Deprecated`; Java declarations use
/// `java/lang/Deprecated`. Dotted spellings are accepted defensively.
fn annotation_is_deprecated(name: &str) -> bool {
    matches!(
        name.trim_end_matches('?'),
        "kotlin/Deprecated" | "java/lang/Deprecated" | "kotlin.Deprecated" | "java.lang.Deprecated"
    )
}

fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        result |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn read_tag(bytes: &[u8], pos: &mut usize) -> Option<(u32, u8)> {
    let v = read_varint(bytes, pos)?;
    Some(((v >> 3) as u32, (v & 0x7) as u8))
}

fn read_len_delim<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let len = read_varint(bytes, pos)? as usize;
    let end = pos.checked_add(len)?;
    if end > bytes.len() {
        return None;
    }
    let slice = &bytes[*pos..end];
    *pos = end;
    Some(slice)
}

fn skip_field(bytes: &[u8], pos: &mut usize, wire: u8) -> Option<()> {
    match wire {
        0 => {
            read_varint(bytes, pos)?;
        }
        1 => {
            *pos = pos.checked_add(8)?;
            if *pos > bytes.len() {
                return None;
            }
        }
        2 => {
            read_len_delim(bytes, pos)?;
        }
        5 => {
            *pos = pos.checked_add(4)?;
            if *pos > bytes.len() {
                return None;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Kotlin's standard `JvmNameResolverBase.PREDEFINED_STRINGS` table (45 entries).
const PREDEFINED_STRINGS: &[&str] = &[
    "kotlin/Any",
    "kotlin/Nothing",
    "kotlin/Unit",
    "kotlin/Throwable",
    "kotlin/Number",
    "kotlin/Byte",
    "kotlin/Double",
    "kotlin/Float",
    "kotlin/Int",
    "kotlin/Long",
    "kotlin/Short",
    "kotlin/Boolean",
    "kotlin/Char",
    "kotlin/CharSequence",
    "kotlin/String",
    "kotlin/Comparable",
    "kotlin/Enum",
    "kotlin/Array",
    "kotlin/ByteArray",
    "kotlin/DoubleArray",
    "kotlin/FloatArray",
    "kotlin/IntArray",
    "kotlin/LongArray",
    "kotlin/ShortArray",
    "kotlin/BooleanArray",
    "kotlin/CharArray",
    "kotlin/Cloneable",
    "kotlin/Annotation",
    "kotlin/collections/Iterable",
    "kotlin/collections/MutableIterable",
    "kotlin/collections/Collection",
    "kotlin/collections/MutableCollection",
    "kotlin/collections/List",
    "kotlin/collections/MutableList",
    "kotlin/collections/Set",
    "kotlin/collections/MutableSet",
    "kotlin/collections/Map",
    "kotlin/collections/MutableMap",
    "kotlin/collections/Map.Entry",
    "kotlin/collections/MutableMap.MutableEntry",
    "kotlin/collections/Iterator",
    "kotlin/collections/MutableIterator",
    "kotlin/collections/ListIterator",
    "kotlin/collections/MutableListIterator",
    "kotlin/Function",
];

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn decodes_class_type_parameter_from_field_5_not_companion_object_name() {
        // ProtoBuf.Class: field 4 = companion_object_name (varint), field 5 = repeated TypeParameter.
        let strings = vec![
            "Companion".to_string(),
            "A".to_string(),
            "B".to_string(),
        ];
        let mut tp_a = Vec::new();
        push_tag(&mut tp_a, 1, 0);
        push_varint(&mut tp_a, 0); // id = 0
        push_tag(&mut tp_a, 2, 0);
        push_varint(&mut tp_a, 1); // name = "A"
        let mut tp_b = Vec::new();
        push_tag(&mut tp_b, 1, 0);
        push_varint(&mut tp_b, 1); // id = 1
        push_tag(&mut tp_b, 2, 0);
        push_varint(&mut tp_b, 2); // name = "B"

        let mut class_proto = Vec::new();
        push_tag(&mut class_proto, 4, 0);
        push_varint(&mut class_proto, 0); // companion_object_name = "Companion"
        push_len_delim(&mut class_proto, 5, &tp_a);
        push_len_delim(&mut class_proto, 5, &tp_b);

        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.type_params, vec!["A".to_string(), "B".to_string()]);
    }

    #[test]
    fn decodes_suspend_extension_function_type() {
        // `@ExtensionFunctionType Function2<FlowCollector<T>, Continuation<Unit>, Any?>` with
        // `Type.flags & SUSPEND_TYPE` must format as `suspend FlowCollector<T>.() -> Unit`.
        let strings = vec![
            "kotlin/Function2".to_string(),
            "kotlinx/coroutines/flow/FlowCollector".to_string(),
            "T".to_string(),
            "kotlin/coroutines/Continuation".to_string(),
            "kotlin/Unit".to_string(),
            "kotlin/Any".to_string(),
            "kotlin/ExtensionFunctionType".to_string(),
        ];

        let mut t_ty = Vec::new();
        push_tag(&mut t_ty, 9, 0);
        push_varint(&mut t_ty, 2); // type_parameter_name = "T"
        let mut t_arg = Vec::new();
        push_len_delim(&mut t_arg, 2, &t_ty);
        let mut recv_ty = Vec::new();
        push_tag(&mut recv_ty, 6, 0);
        push_varint(&mut recv_ty, 1); // FlowCollector
        push_len_delim(&mut recv_ty, 2, &t_arg);

        let mut unit_ty = Vec::new();
        push_tag(&mut unit_ty, 6, 0);
        push_varint(&mut unit_ty, 4); // Unit
        let mut unit_arg = Vec::new();
        push_len_delim(&mut unit_arg, 2, &unit_ty);
        let mut cont_ty = Vec::new();
        push_tag(&mut cont_ty, 6, 0);
        push_varint(&mut cont_ty, 3); // Continuation
        push_len_delim(&mut cont_ty, 2, &unit_arg);

        let mut any_ty = Vec::new();
        push_tag(&mut any_ty, 6, 0);
        push_varint(&mut any_ty, 5); // Any
        push_tag(&mut any_ty, 3, 0);
        push_varint(&mut any_ty, 1); // nullable

        let mut ann = Vec::new();
        push_tag(&mut ann, 1, 0);
        push_varint(&mut ann, 6); // kotlin/ExtensionFunctionType

        let mut fn_ty = Vec::new();
        push_tag(&mut fn_ty, 1, 0);
        push_varint(&mut fn_ty, 1); // SUSPEND_TYPE
        push_tag(&mut fn_ty, 6, 0);
        push_varint(&mut fn_ty, 0); // Function2
        for arg in [&recv_ty, &cont_ty, &any_ty] {
            let mut arg_wrapper = Vec::new();
            push_len_delim(&mut arg_wrapper, 2, arg);
            push_len_delim(&mut fn_ty, 2, &arg_wrapper);
        }
        push_len_delim(&mut fn_ty, 100, &ann);

        let decoded = parse_type_proto(
            &fn_ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded suspend extension type");
        assert_eq!(
            decoded,
            "suspend kotlinx.coroutines.flow.FlowCollector<T>.() -> kotlin.Unit"
        );
    }

    #[test]
    fn class_type_parameters_resolve_member_and_constructor_types() {
        // #132: field 5 type parameters must feed the id -> name map used by every member type,
        // while field 4 stays `companion_object_name` (a varint, never a TypeParameter).
        let strings = vec![
            "Companion".to_string(),
            "A".to_string(),
            "B".to_string(),
            "member".to_string(),
            "p".to_string(),
        ];
        let mut tp_a = Vec::new();
        push_tag(&mut tp_a, 1, 0);
        push_varint(&mut tp_a, 0);
        push_tag(&mut tp_a, 2, 0);
        push_varint(&mut tp_a, 1); // A
        let mut tp_b = Vec::new();
        push_tag(&mut tp_b, 1, 0);
        push_varint(&mut tp_b, 1);
        push_tag(&mut tp_b, 2, 0);
        push_varint(&mut tp_b, 2); // B

        // fun member(): B  (return type refers to type_parameter id 1)
        let mut ret_ty = Vec::new();
        push_tag(&mut ret_ty, 7, 0);
        push_varint(&mut ret_ty, 1);
        let mut fun = Vec::new();
        push_tag(&mut fun, 2, 0);
        push_varint(&mut fun, 3); // member
        push_len_delim(&mut fun, 3, &ret_ty);

        // constructor(p: A)  (value parameter type refers to type_parameter id 0)
        let mut param_ty = Vec::new();
        push_tag(&mut param_ty, 7, 0);
        push_varint(&mut param_ty, 0);
        let mut vp = Vec::new();
        push_tag(&mut vp, 2, 0);
        push_varint(&mut vp, 4); // p
        push_len_delim(&mut vp, 3, &param_ty);
        let mut ctor = Vec::new();
        push_len_delim(&mut ctor, 2, &vp);

        let mut class_proto = Vec::new();
        push_tag(&mut class_proto, 4, 0);
        push_varint(&mut class_proto, 0); // companion_object_name
        push_len_delim(&mut class_proto, 5, &tp_a);
        push_len_delim(&mut class_proto, 5, &tp_b);
        push_len_delim(&mut class_proto, 8, &ctor);
        push_len_delim(&mut class_proto, 9, &fun);

        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.type_params, vec!["A".to_string(), "B".to_string()]);
        assert_eq!(meta.functions.len(), 1);
        assert_eq!(meta.functions[0].return_type.as_deref(), Some("B"));
        assert_eq!(meta.constructors.len(), 1);
        assert_eq!(meta.constructors[0].params[0].ty.as_deref(), Some("A"));
    }

    #[test]
    fn decodes_constructor_visibility_and_secondary_flags() {
        // #283: ProtoBuf.Constructor.flags = 1 carries VISIBILITY (bits 1..=3) and
        // IS_SECONDARY (bit 4). Ground truth from kotlin-stdlib 2.2.10: Regex's primary ctor
        // is INTERNAL (flags = 1) while its public overloads are SECONDARY (flags = 22);
        // Pair's primary ctor is PUBLIC (flags = 6).
        let strings = vec!["p".to_string()];
        let mut vp = Vec::new();
        push_tag(&mut vp, 2, 0);
        push_varint(&mut vp, 0); // name = "p"

        let mut internal_primary = Vec::new();
        push_tag(&mut internal_primary, 1, 0);
        push_varint(&mut internal_primary, 1);
        push_len_delim(&mut internal_primary, 2, &vp);

        let mut public_secondary = Vec::new();
        push_tag(&mut public_secondary, 1, 0);
        push_varint(&mut public_secondary, 22);
        push_len_delim(&mut public_secondary, 2, &vp);

        let mut public_primary = Vec::new();
        push_tag(&mut public_primary, 1, 0);
        push_varint(&mut public_primary, 6);
        push_len_delim(&mut public_primary, 2, &vp);

        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 8, &internal_primary);
        push_len_delim(&mut class_proto, 8, &public_secondary);
        push_len_delim(&mut class_proto, 8, &public_primary);

        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.constructors.len(), 3);
        assert!(!meta.constructors[0].is_public());
        assert!(!meta.constructors[0].is_secondary());
        assert!(meta.constructors[1].is_public());
        assert!(meta.constructors[1].is_secondary());
        assert!(meta.constructors[2].is_public());
        assert!(!meta.constructors[2].is_secondary());
    }

    #[test]
    fn explicit_zero_function_flags_is_internal_not_public() {
        // #405: field 9 = 0 is an explicitly encoded INTERNAL visibility (96 stdlib functions,
        // e.g. `SequencesKt.flatMapIndexed`), not an absent field.
        let strings = vec!["f".to_string()];
        let mut f = Vec::new();
        push_tag(&mut f, 2, 0);
        push_varint(&mut f, 0); // name = "f"
        push_tag(&mut f, 9, 0);
        push_varint(&mut f, 0); // flags = 0 (INTERNAL)
        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 9, &f);
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.functions.len(), 1);
        assert!(
            !meta.functions[0].is_public,
            "an explicit flags = 0 must stay INTERNAL"
        );

        // Omitted field 9 defaults to 6 (PUBLIC), as metadata.proto declares.
        let mut omitted = Vec::new();
        push_tag(&mut omitted, 2, 0);
        push_varint(&mut omitted, 0);
        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 9, &omitted);
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert!(meta.functions[0].is_public);
    }

    #[test]
    fn zero_parameter_constructor_is_kept() {
        // #405: `kotlin.collections.ArrayDeque` has a public no-arg constructor in metadata;
        // dropping it also suppressed the JVM `<init>` fallback.
        let mut ctor = Vec::new();
        push_tag(&mut ctor, 1, 0);
        push_varint(&mut ctor, 6); // PUBLIC primary
        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 8, &ctor);
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &[], &mut meta);
        assert_eq!(meta.constructors.len(), 1);
        assert!(meta.constructors[0].params.is_empty());
        assert!(meta.constructors[0].is_public());
    }

    #[test]
    fn decodes_value_class_flag_and_underlying_type() {
        // #284: Class.flags bit 13 = IS_VALUE_CLASS; field 18 = inline_class_underlying_type,
        // field 19 = inline_class_underlying_type_id. Ground truth for `kotlin.time.Duration`:
        // flags = 8199 (0x2007), underlying `kotlin/Long`.
        let strings = vec!["kotlin/Long".to_string()];
        let mut underlying = Vec::new();
        push_tag(&mut underlying, 6, 0);
        push_varint(&mut underlying, 0); // kotlin/Long
        let mut class_proto = Vec::new();
        push_tag(&mut class_proto, 1, 0);
        push_varint(&mut class_proto, 8199);
        push_len_delim(&mut class_proto, 18, &underlying);

        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert!(meta.is_value_class);
        assert_eq!(meta.value_class_underlying.as_deref(), Some("kotlin.Long"));

        // The underlying type may also be referenced through the TypeTable (field 19).
        let mut tt = Vec::new();
        push_len_delim(&mut tt, 1, &underlying);
        let mut class_proto = Vec::new();
        push_tag(&mut class_proto, 1, 0);
        push_varint(&mut class_proto, 8199);
        push_tag(&mut class_proto, 19, 0);
        push_varint(&mut class_proto, 0);
        push_len_delim(&mut class_proto, 30, &tt);
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert!(meta.is_value_class);
        assert_eq!(meta.value_class_underlying.as_deref(), Some("kotlin.Long"));

        // A plain class (Pair, flags = 1030) is not a value class.
        let mut class_proto = Vec::new();
        push_tag(&mut class_proto, 1, 0);
        push_varint(&mut class_proto, 1030);
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert!(!meta.is_value_class);
        assert!(meta.value_class_underlying.is_none());
    }

    #[test]
    fn function_type_parameters_are_exposed_and_resolved() {
        // #121: decoded function type parameters must be kept on `DecodedKotlinFunction`
        // (not just used locally for id resolution) so stubs can declare them.
        let strings = vec!["first".to_string(), "Elem".to_string()];
        let mut tp = Vec::new();
        push_tag(&mut tp, 1, 0);
        push_varint(&mut tp, 0); // id 0
        push_tag(&mut tp, 2, 0);
        push_varint(&mut tp, 1); // Elem

        let mut elem_ty = Vec::new();
        push_tag(&mut elem_ty, 7, 0);
        push_varint(&mut elem_ty, 0);
        let mut vp = Vec::new();
        push_tag(&mut vp, 2, 0);
        push_varint(&mut vp, 1); // Elem (param name)
        push_len_delim(&mut vp, 3, &elem_ty);

        let mut fun = Vec::new();
        push_tag(&mut fun, 2, 0);
        push_varint(&mut fun, 0); // first
        push_len_delim(&mut fun, 4, &tp);
        push_len_delim(&mut fun, 3, &elem_ty);
        push_len_delim(&mut fun, 6, &vp);

        let f = parse_function_proto(
            &fun,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded fn");
        assert_eq!(f.type_params, vec!["Elem".to_string()]);
        assert_eq!(f.return_type.as_deref(), Some("Elem"));
        assert_eq!(f.params[0].ty.as_deref(), Some("Elem"));
    }

    #[test]
    fn decodes_suspend_extension_function_type_with_real_parameter() {
        // #133: `Function3<FlowCollector<T>, Int, Continuation<Unit>, Any?>` + SUSPEND_TYPE and
        // `@ExtensionFunctionType` must keep the real `Int` parameter, drop the synthetic
        // Continuation, and recover `Unit` as the return type.
        let strings = vec![
            "kotlin/Function3".to_string(),
            "kotlinx/coroutines/flow/FlowCollector".to_string(),
            "T".to_string(),
            "kotlin/coroutines/Continuation".to_string(),
            "kotlin/Unit".to_string(),
            "kotlin/Any".to_string(),
            "kotlin/Int".to_string(),
            "kotlin/ExtensionFunctionType".to_string(),
        ];

        let mut recv_ty = Vec::new();
        push_tag(&mut recv_ty, 6, 0);
        push_varint(&mut recv_ty, 1); // FlowCollector
        let mut t_ty = Vec::new();
        push_tag(&mut t_ty, 9, 0);
        push_varint(&mut t_ty, 2); // T
        let mut t_arg = Vec::new();
        push_len_delim(&mut t_arg, 2, &t_ty);
        push_len_delim(&mut recv_ty, 2, &t_arg);

        let mut int_ty = Vec::new();
        push_tag(&mut int_ty, 6, 0);
        push_varint(&mut int_ty, 6); // Int

        let mut unit_ty = Vec::new();
        push_tag(&mut unit_ty, 6, 0);
        push_varint(&mut unit_ty, 4); // Unit
        let mut unit_arg = Vec::new();
        push_len_delim(&mut unit_arg, 2, &unit_ty);
        let mut cont_ty = Vec::new();
        push_tag(&mut cont_ty, 6, 0);
        push_varint(&mut cont_ty, 3); // Continuation
        push_len_delim(&mut cont_ty, 2, &unit_arg);

        let mut any_ty = Vec::new();
        push_tag(&mut any_ty, 6, 0);
        push_varint(&mut any_ty, 5); // Any
        push_tag(&mut any_ty, 3, 0);
        push_varint(&mut any_ty, 1); // nullable

        let mut ann = Vec::new();
        push_tag(&mut ann, 1, 0);
        push_varint(&mut ann, 7); // kotlin/ExtensionFunctionType

        let mut fn_ty = Vec::new();
        push_tag(&mut fn_ty, 1, 0);
        push_varint(&mut fn_ty, 1); // SUSPEND_TYPE
        push_tag(&mut fn_ty, 6, 0);
        push_varint(&mut fn_ty, 0); // Function3
        for arg in [&recv_ty, &int_ty, &cont_ty, &any_ty] {
            let mut wrapper = Vec::new();
            push_len_delim(&mut wrapper, 2, arg);
            push_len_delim(&mut fn_ty, 2, &wrapper);
        }
        push_len_delim(&mut fn_ty, 100, &ann);

        let decoded = parse_type_proto(
            &fn_ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded suspend extension type");
        assert_eq!(
            decoded,
            "suspend kotlinx.coroutines.flow.FlowCollector<T>.(kotlin.Int) -> kotlin.Unit"
        );
    }

    #[test]
    fn decodes_extension_function_type_annotation_and_private_property_visibility() {
        let strings = vec![
            "kotlin/Function1".to_string(),
            "androidx/compose/foundation/layout/RowScope".to_string(),
            "kotlin/Unit".to_string(),
            "kotlin/ExtensionFunctionType".to_string(),
            "secretVal".to_string(),
            "readOnlyVar".to_string(),
        ];

        // Build ProtoBuf.Type for `@ExtensionFunctionType Function1<RowScope, Unit>`
        let mut recv_ty = Vec::new();
        push_tag(&mut recv_ty, 6, 0);
        push_varint(&mut recv_ty, 1); // RowScope
        let mut arg0 = Vec::new();
        push_len_delim(&mut arg0, 2, &recv_ty);

        let mut ret_ty = Vec::new();
        push_tag(&mut ret_ty, 6, 0);
        push_varint(&mut ret_ty, 2); // Unit
        let mut arg1 = Vec::new();
        push_len_delim(&mut arg1, 2, &ret_ty);

        let mut ann = Vec::new();
        push_tag(&mut ann, 1, 0);
        push_varint(&mut ann, 3); // kotlin/ExtensionFunctionType

        let mut fn_ty = Vec::new();
        push_tag(&mut fn_ty, 6, 0);
        push_varint(&mut fn_ty, 0); // kotlin/Function1
        push_len_delim(&mut fn_ty, 2, &arg0);
        push_len_delim(&mut fn_ty, 2, &arg1);
        push_len_delim(&mut fn_ty, 100, &ann);

        let decoded_ty = parse_type_proto(
            &fn_ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded type");
        assert_eq!(
            decoded_ty,
            "androidx.compose.foundation.layout.RowScope.() -> kotlin.Unit"
        );

        // Build ProtoBuf.Property with PRIVATE visibility ((1 << 1) = 2)
        let mut priv_prop = Vec::new();
        push_tag(&mut priv_prop, 11, 0);
        push_varint(&mut priv_prop, 1 << 1); // PRIVATE
        push_tag(&mut priv_prop, 2, 0);
        push_varint(&mut priv_prop, 4); // secretVal
        let p1 = parse_property_proto(
            &priv_prop,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded prop");
        assert!(!p1.is_public && !p1.is_protected);

        // Build ProtoBuf.Property with PUBLIC `var` ((3 << 1) | (1 << 8)) + `private set` (setter_flags = 1 << 1)
        let mut priv_set_prop = Vec::new();
        push_tag(&mut priv_set_prop, 11, 0);
        push_varint(&mut priv_set_prop, (3 << 1) | (1 << 8));
        push_tag(&mut priv_set_prop, 8, 0);
        push_varint(&mut priv_set_prop, 1 << 1); // private set
        push_tag(&mut priv_set_prop, 2, 0);
        push_varint(&mut priv_set_prop, 5); // readOnlyVar
        let p2 = parse_property_proto(
            &priv_set_prop,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded prop");
        assert!(p2.is_public);
        assert!(!p2.is_var, "var with private set must not be marked publicly mutable");
    }

    #[test]
    fn decodes_inline_function_flag_from_bit_10() {
        // metadata.proto Function flags: hasAnnotations(1) + visibility(3) + modality(2) +
        // memberKind(2) + isOperator + isInfix + isInline -> isInline is bit 10.
        let strings = vec!["appendLine".to_string()];
        let mut inline_fn = Vec::new();
        push_tag(&mut inline_fn, 1, 0);
        push_varint(&mut inline_fn, (3 << 1) | (1 << 10)); // PUBLIC + isInline
        push_tag(&mut inline_fn, 2, 0);
        push_varint(&mut inline_fn, 0);
        let meta = parse_function_proto(
            &inline_fn,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded fn");
        assert!(meta.is_public);
        assert!(meta.is_inline, "bit 10 must decode as Function.isInline");
        assert!(!meta.is_suspend, "bit 13 alone is IS_SUSPEND");
    }

    fn annotation(id: u64) -> Vec<u8> {
        let mut ann = Vec::new();
        push_tag(&mut ann, 1, 0);
        push_varint(&mut ann, id);
        // `Annotation.argument` (field 2): message field, skipped by the id reader.
        push_len_delim(&mut ann, 2, &[0x08, 0x01]);
        ann
    }

    #[test]
    fn decodes_deprecated_annotation_on_function_property_and_class() {
        // #296: metadata.proto Function.annotation = 12, Property.annotation = 14,
        // Class.annotation = 25; the annotation id indexes the string table and holds the
        // annotation's JVM internal name. Only deprecation markers must set the flag.
        let cases = [
            ("kotlin/Deprecated", true),
            ("java/lang/Deprecated", true),
            ("kotlin.Deprecated", true),
            ("java.lang.Deprecated", true),
            ("kotlin/Suppress", false),
            ("androidx/compose/runtime/Composable", false),
            ("kotlin/DeprecatedSinceKotlin", false),
        ];
        for (annotation_name, expected) in cases {
            let strings = vec![annotation_name.to_string(), "f".to_string(), "p".to_string()];
            let ann = annotation(0);

            let mut f = Vec::new();
            push_tag(&mut f, 2, 0);
            push_varint(&mut f, 1); // name = "f"
            push_len_delim(&mut f, 12, &ann);
            let decoded_fn = parse_function_proto(
                &f,
                &strings,
                &RawTypeTable::empty(),
                &FxHashMap::default(),
            )
            .expect("decoded function");
            assert_eq!(
                decoded_fn.is_deprecated, expected,
                "function annotation {annotation_name}"
            );

            let mut p = Vec::new();
            push_tag(&mut p, 2, 0);
            push_varint(&mut p, 2); // name = "p"
            push_len_delim(&mut p, 14, &ann);
            let decoded_prop = parse_property_proto(
                &p,
                &strings,
                &RawTypeTable::empty(),
                &FxHashMap::default(),
            )
            .expect("decoded property");
            assert_eq!(
                decoded_prop.is_deprecated, expected,
                "property annotation {annotation_name}"
            );

            let mut c = Vec::new();
            push_len_delim(&mut c, 25, &ann);
            let mut class_meta = DecodedKotlinClassMeta::default();
            parse_class_proto(&c, &strings, &mut class_meta);
            assert_eq!(
                class_meta.is_deprecated, expected,
                "class annotation {annotation_name}"
            );
        }
    }

    #[test]
    fn decodes_deprecated_getter_annotation_on_property() {
        // `@get:Deprecated` lives in `Property.getter_annotation` (field 15), not field 14.
        let strings = vec!["kotlin/Deprecated".to_string(), "p".to_string()];
        let mut p = Vec::new();
        push_tag(&mut p, 2, 0);
        push_varint(&mut p, 1);
        push_len_delim(&mut p, 15, &annotation(0));
        let decoded = parse_property_proto(
            &p,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded property");
        assert!(decoded.is_deprecated);
    }

    fn encode_bit_encoding(data: &[u8]) -> String {
        // Inverse of `decode_7to8`: pack bits LSB-first into 7-bit groups, then apply
        // the +1 modulo 128 transform used by Kotlin's `BitEncoding.encodeBytes`.
        let out_len = (data.len() * 8 + 6) / 7;
        let mut packed = vec![0u8; out_len];
        let mut bitpos = 0usize;
        for &b in data {
            for k in 0..8 {
                if (b >> k) & 1 == 1 {
                    packed[bitpos / 7] |= 1 << (bitpos % 7);
                }
                bitpos += 1;
            }
        }
        packed
            .iter()
            .map(|&b| char::from_u32((b as u32 + 1) & 0x7F).unwrap())
            .collect()
    }

    #[test]
    fn strips_ffff_mode_marker_before_7to8_decoding() {
        // #378: `\uFFFF` is a mode marker, exactly like the leading NUL raw-mode marker.
        // Decoding it as data shifts the whole stream and corrupts the protobuf payload.
        let payload = b"\x00\x01\x02Hello, Kotlin metadata!\xFF\x10";
        let encoded = encode_bit_encoding(payload);
        assert_eq!(
            decode_bit_encoding(&[encoded.clone()]).as_deref(),
            Some(&payload[..])
        );
        let with_marker = format!("\u{FFFF}{encoded}");
        assert_eq!(
            decode_bit_encoding(&[with_marker]).as_deref(),
            Some(&payload[..])
        );
    }
    #[test]
    fn type_parameter_metadata_keeps_reified_variance_and_upper_bound() {
        // ProtoBuf.TypeParameter: 3 = reified, 4 = variance (OUT = 1), 5/6 = upper_bound(_id).
        let strings = vec![
            "T".to_string(),
            "kotlin/Box".to_string(),
            "kotlin/Int".to_string(),
        ];
        let mut int_ty = Vec::new();
        push_tag(&mut int_ty, 6, 0);
        push_varint(&mut int_ty, 2);
        let mut int_arg = Vec::new();
        push_len_delim(&mut int_arg, 2, &int_ty);
        let mut box_ty = Vec::new();
        push_tag(&mut box_ty, 6, 0);
        push_varint(&mut box_ty, 1);
        push_len_delim(&mut box_ty, 2, &int_arg);

        let mut tp = Vec::new();
        push_tag(&mut tp, 1, 0);
        push_varint(&mut tp, 0); // id
        push_tag(&mut tp, 2, 0);
        push_varint(&mut tp, 0); // T
        push_tag(&mut tp, 3, 0);
        push_varint(&mut tp, 1); // reified
        push_tag(&mut tp, 4, 0);
        push_varint(&mut tp, 1); // OUT
        push_tag(&mut tp, 6, 0);
        push_varint(&mut tp, 0); // upper_bound_id -> TypeTable[0]

        let mut tt = Vec::new();
        push_len_delim(&mut tt, 1, &box_ty);
        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 5, &tp);
        push_len_delim(&mut class_proto, 30, &tt);

        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.type_params, vec!["T".to_string()]);
        assert_eq!(
            meta.type_param_decls,
            vec!["reified out T : kotlin.Box<kotlin.Int>".to_string()]
        );

        // The same TypeParameter inside a function (direct upper_bound field 5).
        let mut tp = Vec::new();
        push_tag(&mut tp, 1, 0);
        push_varint(&mut tp, 0);
        push_tag(&mut tp, 2, 0);
        push_varint(&mut tp, 0);
        push_tag(&mut tp, 4, 0);
        push_varint(&mut tp, 0); // IN
        push_len_delim(&mut tp, 5, &box_ty);
        let mut fun = Vec::new();
        push_tag(&mut fun, 2, 0);
        push_varint(&mut fun, 0);
        push_len_delim(&mut fun, 4, &tp);
        let f = parse_function_proto(
            &fun,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded function");
        assert_eq!(f.type_params, vec!["T".to_string()]);
        assert_eq!(
            f.type_param_decls,
            vec!["in T : kotlin.Box<kotlin.Int>".to_string()]
        );
    }

    #[test]
    fn decodes_context_receivers_and_context_parameters() {
        // ProtoBuf.Function fields 10/11 = context_receiver_type(_id), field 13 = context_parameter;
        // Property fields 12/13/17 and Class fields 20/21 use the same shapes (#463).
        let strings = vec![
            "foo".to_string(),
            "ctx".to_string(),
            "p".to_string(),
            "kotlin/String".to_string(),
            "kotlin/Int".to_string(),
            "kotlin/Double".to_string(),
        ];
        let ty = |idx: u64| {
            let mut t = Vec::new();
            push_tag(&mut t, 6, 0);
            push_varint(&mut t, idx);
            t
        };
        let vp = |name: u64, type_idx: u64| {
            let mut v = Vec::new();
            push_tag(&mut v, 2, 0);
            push_varint(&mut v, name);
            push_len_delim(&mut v, 3, &ty(type_idx));
            v
        };

        let mut fun = Vec::new();
        push_tag(&mut fun, 2, 0);
        push_varint(&mut fun, 0); // foo
        push_len_delim(&mut fun, 10, &ty(3)); // context receiver kotlin.String
        push_len_delim(&mut fun, 13, &vp(1, 4)); // context parameter ctx: kotlin.Int
        push_len_delim(&mut fun, 6, &vp(2, 5)); // regular p: kotlin.Double
        let f = parse_function_proto(
            &fun,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded function");
        assert_eq!(f.context_receiver_types, vec!["kotlin.String"]);
        assert_eq!(f.context_params.len(), 1);
        assert_eq!(f.context_params[0].name, "ctx");
        assert_eq!(f.context_params[0].ty.as_deref(), Some("kotlin.Int"));
        assert_eq!(f.context_arity(), 1); // the receiver/parameter views mirror one element
        assert_eq!(f.param_count, 1);

        let mut prop = Vec::new();
        push_tag(&mut prop, 2, 0);
        push_varint(&mut prop, 0); // foo
        push_len_delim(&mut prop, 12, &ty(3));
        push_len_delim(&mut prop, 17, &vp(1, 4));
        let p = parse_property_proto(
            &prop,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
        )
        .expect("decoded property");
        assert_eq!(p.context_receiver_types, vec!["kotlin.String"]);
        assert_eq!(p.context_arity(), 1);

        let mut class_proto = Vec::new();
        push_len_delim(&mut class_proto, 20, &ty(3));
        let mut meta = DecodedKotlinClassMeta::default();
        parse_class_proto(&class_proto, &strings, &mut meta);
        assert_eq!(meta.context_receiver_types, vec!["kotlin.String"]);
    }

    #[test]
    fn normalizes_plain_suspend_function_types() {
        // Every suspend function type is desugared to `FunctionN<..., Continuation<T>, Any?>`
        // with SUSPEND_TYPE, not only extension function types (#463).
        let strings = vec![
            "kotlin/Function1".to_string(),
            "kotlin/coroutines/Continuation".to_string(),
            "kotlin/Unit".to_string(),
            "kotlin/Any".to_string(),
        ];
        let mut unit_ty = Vec::new();
        push_tag(&mut unit_ty, 6, 0);
        push_varint(&mut unit_ty, 2); // Unit
        let mut unit_arg = Vec::new();
        push_len_delim(&mut unit_arg, 2, &unit_ty);
        let mut cont_ty = Vec::new();
        push_tag(&mut cont_ty, 6, 0);
        push_varint(&mut cont_ty, 1); // Continuation
        push_len_delim(&mut cont_ty, 2, &unit_arg);
        let mut any_ty = Vec::new();
        push_tag(&mut any_ty, 6, 0);
        push_varint(&mut any_ty, 3); // Any
        push_tag(&mut any_ty, 3, 0);
        push_varint(&mut any_ty, 1);

        let mut fn_ty = Vec::new();
        push_tag(&mut fn_ty, 1, 0);
        push_varint(&mut fn_ty, 1); // SUSPEND_TYPE
        push_tag(&mut fn_ty, 6, 0);
        push_varint(&mut fn_ty, 0); // Function1
        for arg in [&cont_ty, &any_ty] {
            let mut wrapper = Vec::new();
            push_len_delim(&mut wrapper, 2, arg);
            push_len_delim(&mut fn_ty, 2, &wrapper);
        }
        let decoded = parse_type_proto(
            &fn_ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded suspend type");
        assert_eq!(decoded, "suspend () -> kotlin.Unit");
    }

    #[test]
    fn formats_plain_function_callback_types() {
        // #484: a plain `kotlin.Function1<String, Unit>` callback (non-extension,
        // non-suspend, 0 context params) is a lambda: it must render as
        // `(kotlin.String) -> kotlin.Unit` so lambda parameter types survive decoding.
        let strings = vec![
            "kotlin/Function1".to_string(),
            "kotlin/String".to_string(),
            "kotlin/Unit".to_string(),
        ];
        let ty = |idx: u64| {
            let mut t = Vec::new();
            push_tag(&mut t, 6, 0);
            push_varint(&mut t, idx);
            t
        };
        let build = |nullable: bool, args: &[&Vec<u8>]| {
            let mut fn_ty = Vec::new();
            push_tag(&mut fn_ty, 6, 0);
            push_varint(&mut fn_ty, 0); // kotlin/Function1
            if nullable {
                push_tag(&mut fn_ty, 3, 0);
                push_varint(&mut fn_ty, 1);
            }
            for arg in args {
                let mut wrapper = Vec::new();
                push_len_delim(&mut wrapper, 2, arg);
                push_len_delim(&mut fn_ty, 2, &wrapper);
            }
            fn_ty
        };

        let string_ty = ty(1);
        let unit_ty = ty(2);
        let decoded = parse_type_proto(
            &build(false, &[&string_ty, &unit_ty]),
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded plain function type");
        assert_eq!(decoded, "(kotlin.String) -> kotlin.Unit");

        let nullable = parse_type_proto(
            &build(true, &[&string_ty, &unit_ty]),
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded nullable plain function type");
        assert_eq!(nullable, "((kotlin.String) -> kotlin.Unit)?");

        // A malformed `Function1` with no argument must not panic and stays verbatim.
        let malformed = parse_type_proto(
            &build(false, &[]),
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded malformed function type");
        assert_eq!(malformed, "kotlin.Function1");
    }

    #[test]
    fn context_function_type_params_count_is_honoured() {
        // `context(String, Int) Double.(Byte) -> Unit` is encoded as
        // `@ExtensionFunctionType @ContextFunctionTypeParams(2) Function4<...>`; the first
        // two arguments are context parameters, not receiver/parameters (#463).
        let strings = vec![
            "kotlin/Function4".to_string(),
            "kotlin/String".to_string(),
            "kotlin/Int".to_string(),
            "kotlin/Double".to_string(),
            "kotlin/Byte".to_string(),
            "kotlin/Unit".to_string(),
            "kotlin/ExtensionFunctionType".to_string(),
            "kotlin/ContextFunctionTypeParams".to_string(),
            "count".to_string(),
        ];
        let ty = |idx: u64| {
            let mut t = Vec::new();
            push_tag(&mut t, 6, 0);
            push_varint(&mut t, idx);
            t
        };
        let mut ext_ann = Vec::new();
        push_tag(&mut ext_ann, 1, 0);
        push_varint(&mut ext_ann, 6); // ExtensionFunctionType
        let mut count_value = Vec::new();
        push_tag(&mut count_value, 2, 0);
        push_varint(&mut count_value, 2); // int_value = 2
        let mut count_arg = Vec::new();
        push_tag(&mut count_arg, 1, 0);
        push_varint(&mut count_arg, 8); // name = "count"
        push_len_delim(&mut count_arg, 2, &count_value);
        let mut ctx_ann = Vec::new();
        push_tag(&mut ctx_ann, 1, 0);
        push_varint(&mut ctx_ann, 7); // ContextFunctionTypeParams
        push_len_delim(&mut ctx_ann, 2, &count_arg);

        let mut fn_ty = Vec::new();
        push_tag(&mut fn_ty, 6, 0);
        push_varint(&mut fn_ty, 0); // Function4
        for arg in [ty(1), ty(2), ty(3), ty(4), ty(5)] {
            let mut wrapper = Vec::new();
            push_len_delim(&mut wrapper, 2, &arg);
            push_len_delim(&mut fn_ty, 2, &wrapper);
        }
        push_len_delim(&mut fn_ty, 100, &ext_ann);
        push_len_delim(&mut fn_ty, 100, &ctx_ann);

        let decoded = parse_type_proto(
            &fn_ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded context function type");
        assert_eq!(
            decoded,
            "context(kotlin.String, kotlin.Int) kotlin.Double.(kotlin.Byte) -> kotlin.Unit"
        );
    }

    #[test]
    fn type_table_first_nullable_forces_nullable_suffix() {
        // ProtoBuf.TypeTable field 2 = first_nullable: every TypeTable entry at or after
        // that index must be rendered nullable, exactly like the reference `TypeTable`.
        let strings = vec!["kotlin/String".to_string(), "kotlin/Int".to_string()];
        let mut t0 = Vec::new();
        push_tag(&mut t0, 6, 0);
        push_varint(&mut t0, 0);
        let mut t1 = Vec::new();
        push_tag(&mut t1, 6, 0);
        push_varint(&mut t1, 1);

        let mut bytes = Vec::new();
        push_len_delim(&mut bytes, 1, &t0);
        push_len_delim(&mut bytes, 1, &t1);
        push_tag(&mut bytes, 2, 0);
        push_varint(&mut bytes, 1);
        let tt = parse_raw_type_table(&bytes);
        assert_eq!(
            tt.resolve(0, &strings, &FxHashMap::default(), 0).as_deref(),
            Some("kotlin.String")
        );
        assert_eq!(
            tt.resolve(1, &strings, &FxHashMap::default(), 0).as_deref(),
            Some("kotlin.Int?")
        );

        // Without the optional field nothing is forced nullable.
        let mut bytes = Vec::new();
        push_len_delim(&mut bytes, 1, &t1);
        let tt = parse_raw_type_table(&bytes);
        assert_eq!(
            tt.resolve(0, &strings, &FxHashMap::default(), 0).as_deref(),
            Some("kotlin.Int")
        );
    }

    #[test]
    fn type_arguments_keep_use_site_variance() {
        // ProtoBuf.Type.Argument.Projection: IN=0, OUT=1, INV=2, STAR=3.
        let strings = vec!["kotlin/List".to_string(), "T".to_string()];
        for (projection, expected) in [
            (0u64, "kotlin.List<in T>"),
            (1, "kotlin.List<out T>"),
            (2, "kotlin.List<T>"),
            (3, "kotlin.List<*>"),
        ] {
            let mut t_arg = Vec::new();
            push_tag(&mut t_arg, 9, 0);
            push_varint(&mut t_arg, 1); // T
            let mut arg = Vec::new();
            push_tag(&mut arg, 1, 0);
            push_varint(&mut arg, projection);
            if projection != 3 {
                push_len_delim(&mut arg, 2, &t_arg);
            }
            let mut ty = Vec::new();
            push_tag(&mut ty, 6, 0);
            push_varint(&mut ty, 0); // List
            push_len_delim(&mut ty, 2, &arg);
            let decoded = parse_type_proto(
                &ty,
                &strings,
                &RawTypeTable::empty(),
                &FxHashMap::default(),
                0,
            )
            .expect("decoded type");
            assert_eq!(decoded, expected, "projection {projection}");
        }
    }

    #[test]
    fn definitely_non_null_type_is_t_and_any() {
        // ProtoBuf.Type flags bit 1 = DEFINITELY_NOT_NULL_TYPE (`T & Any`).
        let strings = vec!["T".to_string()];
        let mut ty = Vec::new();
        push_tag(&mut ty, 1, 0);
        push_varint(&mut ty, 2); // DEFINITELY_NOT_NULL_TYPE
        push_tag(&mut ty, 9, 0);
        push_varint(&mut ty, 0); // T
        push_tag(&mut ty, 3, 0);
        push_varint(&mut ty, 1); // nullable (must be overridden)
        let decoded = parse_type_proto(
            &ty,
            &strings,
            &RawTypeTable::empty(),
            &FxHashMap::default(),
            0,
        )
        .expect("decoded type");
        assert_eq!(decoded, "T & Any");
    }

    #[test]
    fn substring_indices_are_utf16_code_units() {
        // #407: `JvmNameResolverBase.getString` uses `String.substring(II)` (UTF-16 indices),
        // so byte offsets would either mis-slice or silently keep the whole string.
        let mut rec = Vec::new();
        push_tag(&mut rec, 4, 0);
        push_varint(&mut rec, 1); // substring start (UTF-16)
        push_tag(&mut rec, 4, 0);
        push_varint(&mut rec, 3); // substring end (UTF-16) -> the emoji's surrogate pair
        let mut st = Vec::new();
        push_len_delim(&mut st, 1, &rec);
        let table = build_string_table(&st, &["a😀b".to_string()]);
        assert_eq!(table, vec!["😀".to_string()]);
    }

}


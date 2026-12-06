/// Kotlin `@Metadata` decoder (BitEncoding + JvmNameResolverBase + protobuf wire reader).
/// Decodes `d1`/`d2` string tables, `TypeTable`, class/package functions & properties,
/// extension receivers, and `suspend` / `object` / `sealed` / `data` flags without a JVM.
use crate::classfile::RawKotlinMetadata;

#[derive(Debug, Clone, Default)]
pub struct DecodedKotlinClassMeta {
    pub is_file_facade: bool,
    pub is_object: bool,
    pub is_companion: bool,
    pub is_data: bool,
    pub is_sealed: bool,
    pub constructors: Vec<Vec<DecodedKotlinParam>>,
    pub functions: Vec<DecodedKotlinFunction>,
    pub properties: Vec<DecodedKotlinProperty>,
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
    pub receiver_type: Option<String>,
    pub return_type: Option<String>,
    pub param_count: usize,
    pub params: Vec<DecodedKotlinParam>,
    pub is_suspend: bool,
}

#[derive(Debug, Clone)]
pub struct DecodedKotlinProperty {
    pub name: String,
    pub receiver_type: Option<String>,
    pub return_type: Option<String>,
    pub is_var: bool,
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

    // Mode 2: Standard 7-to-8 bit encoding where each codepoint was incremented by +1
    let mut seven_bit = Vec::new();
    for s in d1 {
        for c in s.chars() {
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

pub fn decode_metadata(raw: &RawKotlinMetadata) -> DecodedKotlinClassMeta {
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

#[derive(Debug, Clone)]
struct StringRecord {
    range: usize,
    predefined_index: Option<usize>,
    string_val: Option<String>,
    operation: u64,
    substring_indices: Vec<usize>,
    replace_chars: Vec<u32>,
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
                let start = rec.substring_indices[0];
                let end = rec.substring_indices[1];
                if start <= end && end <= text.len() && text.is_char_boundary(start) && text.is_char_boundary(end) {
                    text = text[start..end].to_string();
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

/// Extract `ProtoBuf.TypeTable` (field 1: repeated Type) in two passes so nested `Argument.type_id`
/// references to other entries in the same table resolve cleanly.
fn parse_type_table(bytes: &[u8], strings: &[String]) -> Vec<Option<String>> {
    let mut raw_slices = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (1, 2) => {
                if let Some(tb) = read_len_delim(bytes, &mut pos) {
                    raw_slices.push(tb);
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
    let mut table: Vec<Option<String>> = vec![None; raw_slices.len()];
    for _ in 0..6 {
        let next: Vec<Option<String>> = raw_slices
            .iter()
            .map(|tb| parse_type_proto(tb, strings, &table, 0))
            .collect();
        if next == table {
            break;
        }
        table = next;
    }
    table
}

/// Parse `ProtoBuf.Class` (metadata.proto):
/// - field 1: flags
/// - field 9: repeated Function
/// - field 10: repeated Property
/// - field 30: TypeTable
fn parse_class_proto(bytes: &[u8], strings: &[String], meta: &mut DecodedKotlinClassMeta) {
    // First pass: extract TypeTable (field 30) so function/property type_ids resolve cleanly
    let mut type_table: Vec<Option<String>> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        if field == 30 && wire == 2 {
            if let Some(tt) = read_len_delim(bytes, &mut pos) {
                type_table = parse_type_table(tt, strings);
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
            (1, 0) => {
                if let Some(flags) = read_varint(bytes, &mut pos) {
                    let class_kind = (flags >> 6) & 0x7;
                    meta.is_object = class_kind == 5;
                    meta.is_companion = class_kind == 6;
                    let modality = (flags >> 4) & 0x3;
                    meta.is_sealed = modality == 3;
                    meta.is_data = ((flags >> 10) & 1) == 1;
                }
            }
            (8, 2) => {
                if let Some(cbytes) = read_len_delim(bytes, &mut pos) {
                    let cparams = parse_constructor_proto(cbytes, strings, &type_table);
                    if !cparams.is_empty() {
                        meta.constructors.push(cparams);
                    }
                } else {
                    break;
                }
            }
            (9, 2) => {
                if let Some(fbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(f) = parse_function_proto(fbytes, strings, &type_table) {
                        meta.functions.push(f);
                    }
                } else {
                    break;
                }
            }
            (10, 2) => {
                if let Some(pbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(p) = parse_property_proto(pbytes, strings, &type_table) {
                        meta.properties.push(p);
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
/// - field 7: TypeTable
fn parse_package_proto(bytes: &[u8], strings: &[String], meta: &mut DecodedKotlinClassMeta) {
    let mut type_table: Vec<Option<String>> = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        if field == 7 && wire == 2 {
            if let Some(tt) = read_len_delim(bytes, &mut pos) {
                type_table = parse_type_table(tt, strings);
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
                    if let Some(f) = parse_function_proto(fbytes, strings, &type_table) {
                        meta.functions.push(f);
                    }
                } else {
                    break;
                }
            }
            (4, 2) => {
                if let Some(pbytes) = read_len_delim(bytes, &mut pos) {
                    if let Some(p) = parse_property_proto(pbytes, strings, &type_table) {
                        meta.properties.push(p);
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
/// - field 3: return_type (Type) / field 7: return_type_id (index into TypeTable)
/// - field 5: receiver_type (Type) / field 8: receiver_type_id (index into TypeTable)
fn parse_function_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
) -> Option<DecodedKotlinFunction> {
    let mut pos = 0;
    let mut flags = 0u64;
    let mut name_idx: Option<usize> = None;
    let mut ret_type: Option<String> = None;
    let mut recv_type: Option<String> = None;
    let mut param_count = 0usize;
    let mut params: Vec<DecodedKotlinParam> = Vec::new();

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) if flags == 0 => flags = read_varint(bytes, &mut pos)?,
            (9, 0) => flags = read_varint(bytes, &mut pos)?,
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (3, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ret_type = parse_type_proto(tb, strings, type_table, 0);
            }
            (7, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ret_type.is_none() {
                    ret_type = type_table.get(tid).cloned().flatten();
                }
            }
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                recv_type = parse_type_proto(tb, strings, type_table, 0);
            }
            (8, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if recv_type.is_none() {
                    recv_type = type_table.get(tid).cloned().flatten();
                }
            }
            (6, 2) => {
                let pb = read_len_delim(bytes, &mut pos)?;
                param_count += 1;
                if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table) {
                    params.push(vp);
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx.and_then(|i| strings.get(i)).cloned()?;
    if name.is_empty() {
        return None;
    }
    let is_suspend = ((flags >> 13) & 1) == 1;
    Some(DecodedKotlinFunction {
        name,
        receiver_type: recv_type,
        return_type: ret_type,
        param_count,
        params,
        is_suspend,
    })
}

/// Parse `ProtoBuf.Constructor` (Kotlin `metadata.proto`):
/// - field 2: repeated `ProtoBuf.ValueParameter`
fn parse_constructor_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
) -> Vec<DecodedKotlinParam> {
    let mut pos = 0;
    let mut params = Vec::new();
    while pos < bytes.len() {
        let Some((field, wire)) = read_tag(bytes, &mut pos) else {
            break;
        };
        match (field, wire) {
            (2, 2) => {
                if let Some(pb) = read_len_delim(bytes, &mut pos) {
                    if let Some(vp) = parse_value_parameter_proto(pb, strings, type_table) {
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
    params
}

/// Parse `ProtoBuf.ValueParameter` (Kotlin `metadata.proto`):
/// - field 1: flags (`DECLARES_DEFAULT_VALUE` = bit 1)
/// - field 2: name (varint string index)
/// - field 3: type (`ProtoBuf.Type`) / field 4: type_id (index into `TypeTable`)
/// - field 5: vararg_element_type / field 6: vararg_element_type_id
fn parse_value_parameter_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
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
                ty = parse_type_proto(tb, strings, type_table, 0);
            }
            (4, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ty.is_none() {
                    ty = type_table.get(tid).cloned().flatten();
                }
            }
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                vararg_ty = parse_type_proto(tb, strings, type_table, 0);
            }
            (6, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if vararg_ty.is_none() {
                    vararg_ty = type_table.get(tid).cloned().flatten();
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
/// - field 1: old_flags / field 11: flags (`IS_VAR` = bit 8)
/// - field 2: name (varint string index)
/// - field 3: return_type (Type) / field 9: return_type_id
/// - field 5: receiver_type (Type) / field 10: receiver_type_id
fn parse_property_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
) -> Option<DecodedKotlinProperty> {
    let mut pos = 0;
    let mut flags = 0u64;
    let mut name_idx: Option<usize> = None;
    let mut ret_type: Option<String> = None;
    let mut recv_type: Option<String> = None;

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (1, 0) if flags == 0 => flags = read_varint(bytes, &mut pos)?,
            (11, 0) => flags = read_varint(bytes, &mut pos)?,
            (2, 0) => name_idx = Some(read_varint(bytes, &mut pos)? as usize),
            (3, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                ret_type = parse_type_proto(tb, strings, type_table, 0);
            }
            (9, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ret_type.is_none() {
                    ret_type = type_table.get(tid).cloned().flatten();
                }
            }
            (5, 2) => {
                let tb = read_len_delim(bytes, &mut pos)?;
                recv_type = parse_type_proto(tb, strings, type_table, 0);
            }
            (10, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if recv_type.is_none() {
                    recv_type = type_table.get(tid).cloned().flatten();
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let name = name_idx.and_then(|i| strings.get(i)).cloned()?;
    if name.is_empty() {
        return None;
    }
    let is_var = ((flags >> 8) & 1) == 1;
    Some(DecodedKotlinProperty {
        name,
        receiver_type: recv_type,
        return_type: ret_type,
        is_var,
    })
}

/// Parse `ProtoBuf.Type` (Kotlin `metadata.proto`):
/// - field 2: argument (repeated `ProtoBuf.Type.Argument`: field 1=projection, field 2=type, field 3=type_id)
/// - field 3: nullable (bool)
/// - field 6: class_name (varint string index)
/// - field 7: type_parameter (varint ID)
/// - field 9: type_parameter_name (varint string index)
fn parse_type_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
    depth: u8,
) -> Option<String> {
    if depth > 6 {
        return None;
    }
    let mut pos = 0;
    let mut nullable = false;
    let mut class_name: Option<String> = None;
    let mut type_param_id: Option<u64> = None;
    let mut args: Vec<String> = Vec::new();

    while pos < bytes.len() {
        let (field, wire) = read_tag(bytes, &mut pos)?;
        match (field, wire) {
            (2, 2) => {
                let ab = read_len_delim(bytes, &mut pos)?;
                if let Some(arg_str) = parse_type_argument_proto(ab, strings, type_table, depth + 1)
                {
                    args.push(arg_str);
                }
            }
            (3, 0) => nullable = read_varint(bytes, &mut pos)? != 0,
            (6, 0) | (9, 0) => {
                let idx = read_varint(bytes, &mut pos)? as usize;
                if let Some(s) = strings.get(idx) {
                    if !s.is_empty() {
                        class_name = Some(s.replace('/', "."));
                    }
                }
            }
            (7, 0) => {
                type_param_id = Some(read_varint(bytes, &mut pos)?);
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }

    let mut base = match class_name {
        Some(cn) => cn,
        None => {
            if let Some(id) = type_param_id {
                if id == 0 {
                    "T".to_string()
                } else {
                    format!("T{id}")
                }
            } else {
                return None;
            }
        }
    };

    if !args.is_empty() {
        base.push('<');
        base.push_str(&args.join(", "));
        base.push('>');
    }
    if nullable {
        base.push('?');
    }
    Some(base)
}

fn parse_type_argument_proto(
    bytes: &[u8],
    strings: &[String],
    type_table: &[Option<String>],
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
                ty = parse_type_proto(tb, strings, type_table, depth);
            }
            (3, 0) => {
                let tid = read_varint(bytes, &mut pos)? as usize;
                if ty.is_none() {
                    ty = type_table.get(tid).cloned().flatten();
                }
            }
            _ => skip_field(bytes, &mut pos, wire)?,
        }
    }
    if projection == Some(3) {
        return Some("*".to_string());
    }
    ty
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

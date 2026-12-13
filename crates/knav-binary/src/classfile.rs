/// Pure-Rust JVM `.class` reader (JVMS Chapter 4) with `Lkotlin/Metadata;` extraction.
/// Zero JVM required.

#[derive(Debug, Clone)]
pub struct ParsedClassFile {
    pub internal_name: String, // e.g. "androidx/compose/ui/Modifier"
    pub super_name: Option<String>,
    pub interfaces: Vec<String>,
    pub access_flags: u16,
    pub fields: Vec<ClassField>,
    pub methods: Vec<ClassMethod>,
    pub kotlin_metadata: Option<RawKotlinMetadata>,
    /// Type parameter names declared by the class-level generic `Signature` attribute
    /// (JVMS 4.7.9.1). `@Metadata` is authoritative when present.
    pub type_params: Vec<String>,
    /// Source-like declarations for `type_params` (JVMS bounds: `T : Number`).
    pub type_param_decls: Vec<String>,
    /// `@Deprecated` / `Deprecated` attribute on the class itself.
    pub is_deprecated: bool,
}

#[derive(Debug, Clone)]
pub struct ClassField {
    pub name: String,
    pub descriptor: String,
    pub signature: Option<String>,
    pub access_flags: u16,
    /// `@Deprecated` / `Deprecated` attribute (JVM-only classes carry no Kotlin metadata).
    pub is_deprecated: bool,
}

#[derive(Debug, Clone)]
pub struct ClassMethod {
    pub name: String,
    pub descriptor: String,
    pub signature: Option<String>,
    pub access_flags: u16,
    /// `@Deprecated` / `Deprecated` attribute (JVM-only classes carry no Kotlin metadata).
    pub is_deprecated: bool,
}

#[derive(Debug, Clone)]
pub struct RawKotlinMetadata {
    pub kind: i32,
    pub d1: Vec<String>,
    pub d2: Vec<String>,
}

pub const ACC_PUBLIC: u16 = 0x0001;
pub const ACC_PROTECTED: u16 = 0x0004;
pub const ACC_STATIC: u16 = 0x0008;
pub const ACC_VARARGS: u16 = 0x0080;
pub const ACC_FINAL: u16 = 0x0010;
pub const ACC_INTERFACE: u16 = 0x0200;
pub const ACC_ABSTRACT: u16 = 0x0400;
pub const ACC_SYNTHETIC: u16 = 0x1000;
pub const ACC_ANNOTATION: u16 = 0x2000;
pub const ACC_ENUM: u16 = 0x4000;

#[derive(Debug, Clone)]
enum CpEntry {
    Empty,
    Utf8(String),
    Class(u16),
    Int(i32),
    Other,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u1(&mut self) -> Option<u8> {
        let b = *self.data.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    fn u2(&mut self) -> Option<u16> {
        let end = self.pos.checked_add(2)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(u16::from_be_bytes([slice[0], slice[1]]))
    }

    fn u4(&mut self) -> Option<u32> {
        let end = self.pos.checked_add(4)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
    }

    fn bytes(&mut self, len: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(len)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn skip(&mut self, len: usize) -> Option<()> {
        let end = self.pos.checked_add(len)?;
        if end > self.data.len() {
            return None;
        }
        self.pos = end;
        Some(())
    }
}

pub fn parse_class_file(data: &[u8]) -> Option<ParsedClassFile> {
    let mut r = Reader::new(data);
    let magic = r.u4()?;
    if magic != 0xCAFEBABE {
        return None;
    }
    let _minor = r.u2()?;
    let _major = r.u2()?;
    let cp_count = r.u2()? as usize;

    let mut cp = vec![CpEntry::Empty; cp_count];
    let mut i = 1;
    while i < cp_count {
        let tag = r.u1()?;
        match tag {
            1 => {
                // Utf8 (modified UTF-8)
                let len = r.u2()? as usize;
                let raw = r.bytes(len)?;
                cp[i] = CpEntry::Utf8(decode_mutf8(raw));
            }
            3 => {
                let v = r.u4()? as i32;
                cp[i] = CpEntry::Int(v);
            }
            4 => {
                r.skip(4)?;
                cp[i] = CpEntry::Other;
            }
            5 | 6 => {
                // Long / Double occupy two constant pool slots
                r.skip(8)?;
                cp[i] = CpEntry::Other;
                i += 1;
            }
            7 => {
                let name_idx = r.u2()?;
                cp[i] = CpEntry::Class(name_idx);
            }
            8 | 16 | 19 | 20 => {
                r.skip(2)?;
                cp[i] = CpEntry::Other;
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                r.skip(4)?;
                cp[i] = CpEntry::Other;
            }
            15 => {
                r.skip(3)?;
                cp[i] = CpEntry::Other;
            }
            _ => return None,
        }
        i += 1;
    }

    let access_flags = r.u2()?;
    let this_class_idx = r.u2()?;
    let super_class_idx = r.u2()?;

    let internal_name = cp_class_name(&cp, this_class_idx)?.to_string();
    let super_name = if super_class_idx == 0 {
        None
    } else {
        cp_class_name(&cp, super_class_idx).map(|s| s.to_string())
    };

    let if_count = r.u2()? as usize;
    let mut interfaces = Vec::with_capacity(if_count);
    for _ in 0..if_count {
        let idx = r.u2()?;
        if let Some(name) = cp_class_name(&cp, idx) {
            interfaces.push(name.to_string());
        }
    }

    // Fields
    let field_count = r.u2()? as usize;
    let mut fields = Vec::with_capacity(field_count);
    for _ in 0..field_count {
        let flags = r.u2()?;
        let name_idx = r.u2()?;
        let desc_idx = r.u2()?;
        let attr_count = r.u2()? as usize;
        let mut sig = None;
        let mut deprecated = false;
        for _ in 0..attr_count {
            let aname_idx = r.u2()?;
            let alen = r.u4()? as usize;
            let aname = cp_utf8(&cp, aname_idx);
            if aname == Some("Signature") && alen == 2 {
                let sidx = r.u2()?;
                sig = cp_utf8(&cp, sidx).map(|s| s.to_string());
            } else if aname == Some("RuntimeVisibleAnnotations") {
                let raw = r.bytes(alen)?;
                deprecated |= annotations_contain(raw, &cp, "Ljava/lang/Deprecated;");
            } else if aname == Some("Deprecated") {
                deprecated = true;
                r.skip(alen)?;
            } else {
                r.skip(alen)?;
            }
        }
        if (flags & ACC_SYNTHETIC) == 0 {
            if let (Some(name), Some(desc)) = (cp_utf8(&cp, name_idx), cp_utf8(&cp, desc_idx)) {
                fields.push(ClassField {
                    name: name.to_string(),
                    descriptor: desc.to_string(),
                    signature: sig,
                    access_flags: flags,
                    is_deprecated: deprecated,
                });
            }
        }
    }

    // Methods
    let method_count = r.u2()? as usize;
    let mut methods = Vec::with_capacity(method_count);
    for _ in 0..method_count {
        let flags = r.u2()?;
        let name_idx = r.u2()?;
        let desc_idx = r.u2()?;
        let attr_count = r.u2()? as usize;
        let mut sig = None;
        let mut deprecated = false;
        for _ in 0..attr_count {
            let aname_idx = r.u2()?;
            let alen = r.u4()? as usize;
            let aname = cp_utf8(&cp, aname_idx);
            if aname == Some("Signature") && alen == 2 {
                let sidx = r.u2()?;
                sig = cp_utf8(&cp, sidx).map(|s| s.to_string());
            } else if aname == Some("RuntimeVisibleAnnotations") {
                let raw = r.bytes(alen)?;
                deprecated |= annotations_contain(raw, &cp, "Ljava/lang/Deprecated;");
            } else if aname == Some("Deprecated") {
                deprecated = true;
                r.skip(alen)?;
            } else {
                r.skip(alen)?;
            }
        }
        // Keep synthetic methods too: reified/inline-only Kotlin functions are emitted as
        // ACC_PRIVATE|ACC_SYNTHETIC with no facade forwarder, and `knav-binary` needs to match
        // them against `@Metadata` (callers filter plain synthetic bridges themselves).
        if let (Some(name), Some(desc)) = (cp_utf8(&cp, name_idx), cp_utf8(&cp, desc_idx)) {
            if name != "<clinit>" {
                methods.push(ClassMethod {
                    name: name.to_string(),
                    descriptor: desc.to_string(),
                    signature: sig,
                    access_flags: flags,
                    is_deprecated: deprecated,
                });
            }
        }
    }

    // Class attributes: `RuntimeVisibleAnnotations` carries `Lkotlin/Metadata;` and
    // `@Deprecated`, `Signature` carries the generic supertype/type-parameter signature
    // (JVMS 4.7.9.1), and `Deprecated` is the pre-annotation form.
    let attr_count = r.u2()? as usize;
    let mut kotlin_metadata = None;
    let mut type_params = Vec::new();
    let mut type_param_decls = Vec::new();
    let mut is_deprecated = false;
    for _ in 0..attr_count {
        let aname_idx = r.u2()?;
        let alen = r.u4()? as usize;
        match cp_utf8(&cp, aname_idx) {
            Some("RuntimeVisibleAnnotations") => {
                let raw = r.bytes(alen)?;
                if let Some(meta) = parse_kotlin_metadata_attr(raw, &cp) {
                    kotlin_metadata = Some(meta);
                }
                is_deprecated |= annotations_contain(raw, &cp, "Ljava/lang/Deprecated;");
            }
            Some("Signature") if alen == 2 => {
                let sidx = r.u2()?;
                if let Some(sig) = cp_utf8(&cp, sidx) {
                    (type_params, type_param_decls) = class_signature_type_params_and_decls(sig);
                }
            }
            Some("Deprecated") => {
                is_deprecated = true;
                r.skip(alen)?;
            }
            _ => r.skip(alen)?,
        }
    }

    Some(ParsedClassFile {
        internal_name,
        super_name,
        interfaces,
        access_flags,
        fields,
        methods,
        kotlin_metadata,
        type_params,
        type_param_decls,
        is_deprecated,
    })
}

fn cp_utf8(cp: &[CpEntry], idx: u16) -> Option<&str> {
    match cp.get(idx as usize) {
        Some(CpEntry::Utf8(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn cp_int(cp: &[CpEntry], idx: u16) -> Option<i32> {
    match cp.get(idx as usize) {
        Some(CpEntry::Int(v)) => Some(*v),
        _ => None,
    }
}

fn cp_class_name(cp: &[CpEntry], idx: u16) -> Option<&str> {
    match cp.get(idx as usize) {
        Some(CpEntry::Class(name_idx)) => cp_utf8(cp, *name_idx),
        _ => None,
    }
}

/// Walk a `RuntimeVisibleAnnotations` attribute and return whether any annotation
/// has the given JVM descriptor (e.g. `Ljava/lang/Deprecated;`).
fn annotations_contain(raw: &[u8], cp: &[CpEntry], target: &str) -> bool {
    let mut r = Reader::new(raw);
    let Some(num_annotations) = r.u2() else {
        return false;
    };
    for _ in 0..num_annotations {
        let Some(type_idx) = r.u2() else {
            return false;
        };
        let Some(num_pairs) = r.u2() else {
            return false;
        };
        if cp_utf8(cp, type_idx) == Some(target) {
            return true;
        }
        for _ in 0..num_pairs {
            if r.u2().is_none() || skip_element_value(&mut r).is_none() {
                return false;
            }
        }
    }
    false
}

fn parse_kotlin_metadata_attr(raw: &[u8], cp: &[CpEntry]) -> Option<RawKotlinMetadata> {
    let mut r = Reader::new(raw);
    let num_annotations = r.u2()? as usize;
    for _ in 0..num_annotations {
        let type_idx = r.u2()?;
        let num_pairs = r.u2()? as usize;
        let is_kotlin_meta = cp_utf8(cp, type_idx) == Some("Lkotlin/Metadata;");
        if is_kotlin_meta {
            let mut kind = 1i32;
            let mut d1 = Vec::new();
            let mut d2 = Vec::new();
            for _ in 0..num_pairs {
                let elem_name_idx = r.u2()?;
                let elem_name = cp_utf8(cp, elem_name_idx).unwrap_or("");
                match elem_name {
                    "k" => {
                        let tag = r.u1()?;
                        if tag == b'I' {
                            let v_idx = r.u2()?;
                            if let Some(v) = cp_int(cp, v_idx) {
                                kind = v;
                            }
                        } else {
                            skip_element_value_after_tag(&mut r, tag)?;
                        }
                    }
                    "d1" => {
                        d1 = read_string_array_value(&mut r, cp)?;
                    }
                    "d2" => {
                        d2 = read_string_array_value(&mut r, cp)?;
                    }
                    _ => {
                        skip_element_value(&mut r)?;
                    }
                }
            }
            return Some(RawKotlinMetadata { kind, d1, d2 });
        } else {
            for _ in 0..num_pairs {
                let _ = r.u2()?;
                skip_element_value(&mut r)?;
            }
        }
    }
    None
}

fn read_string_array_value(r: &mut Reader, cp: &[CpEntry]) -> Option<Vec<String>> {
    let tag = r.u1()?;
    if tag != b'[' {
        skip_element_value_after_tag(r, tag)?;
        return Some(Vec::new());
    }
    let count = r.u2()? as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let etag = r.u1()?;
        if etag == b's' {
            let idx = r.u2()?;
            if let Some(s) = cp_utf8(cp, idx) {
                out.push(s.to_string());
            }
        } else {
            skip_element_value_after_tag(r, etag)?;
        }
    }
    Some(out)
}

fn skip_element_value(r: &mut Reader) -> Option<()> {
    let tag = r.u1()?;
    skip_element_value_after_tag(r, tag)
}

fn skip_element_value_after_tag(r: &mut Reader, tag: u8) -> Option<()> {
    match tag {
        b'B' | b'C' | b'D' | b'F' | b'I' | b'J' | b'S' | b'Z' | b's' | b'c' => {
            r.skip(2)?;
        }
        b'e' => {
            r.skip(4)?;
        }
        b'@' => {
            let _type_idx = r.u2()?;
            let num_pairs = r.u2()? as usize;
            for _ in 0..num_pairs {
                let _ = r.u2()?;
                skip_element_value(r)?;
            }
        }
        b'[' => {
            let count = r.u2()? as usize;
            for _ in 0..count {
                skip_element_value(r)?;
            }
        }
        _ => return None,
    }
    Some(())
}

/// Decode JVM Modified UTF-8 (which represents U+0000 as 0xC0 0x80 and encodes
/// supplementary codepoints as CESU-8 surrogate pairs — critical for Kotlin `d1`!).
fn decode_mutf8(bytes: &[u8]) -> String {
    // Fast path for plain valid UTF-8 with no 0xC0 0x80
    if !bytes.contains(&0xC0) && !bytes.contains(&0xED) {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
    }
    let mut units: Vec<u16> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b0 = bytes[i];
        if b0 < 0x80 {
            units.push(b0 as u16);
            i += 1;
        } else if (b0 & 0xE0) == 0xC0 && i + 1 < bytes.len() {
            let b1 = bytes[i + 1];
            let ch = (((b0 & 0x1F) as u16) << 6) | ((b1 & 0x3F) as u16);
            units.push(ch);
            i += 2;
        } else if (b0 & 0xF0) == 0xE0 && i + 2 < bytes.len() {
            let b1 = bytes[i + 1];
            let b2 = bytes[i + 2];
            let ch = (((b0 & 0x0F) as u16) << 12)
                | (((b1 & 0x3F) as u16) << 6)
                | ((b2 & 0x3F) as u16);
            units.push(ch);
            i += 3;
        } else {
            units.push(b0 as u16);
            i += 1;
        }
    }
    String::from_utf16_lossy(&units)
}

/// Convert a JVM type descriptor (e.g. `Ljava/util/List;`, `I`, `[Ljava/lang/String;`) to Kotlin type syntax.
pub fn jvm_descriptor_to_kotlin(desc: &str) -> String {
    let mut pos = 0;
    parse_type_desc(desc.as_bytes(), &mut pos)
}

pub fn parse_method_descriptor(desc: &str) -> (Vec<String>, String) {
    let bytes = desc.as_bytes();
    let mut pos = 0;
    let mut params = Vec::new();
    if bytes.get(pos) == Some(&b'(') {
        pos += 1;
        while pos < bytes.len() && bytes[pos] != b')' {
            params.push(parse_type_desc(bytes, &mut pos));
        }
        if pos < bytes.len() && bytes[pos] == b')' {
            pos += 1;
        }
    }
    let ret = if pos < bytes.len() {
        parse_type_desc(bytes, &mut pos)
    } else {
        "Unit".to_string()
    };
    (params, ret)
}

fn parse_type_desc(bytes: &[u8], pos: &mut usize) -> String {
    if *pos >= bytes.len() {
        return "Any".to_string();
    }
    let b = bytes[*pos];
    *pos += 1;
    match b {
        b'V' => "Unit".to_string(),
        b'Z' => "Boolean".to_string(),
        b'B' => "Byte".to_string(),
        b'C' => "Char".to_string(),
        b'S' => "Short".to_string(),
        b'I' => "Int".to_string(),
        b'J' => "Long".to_string(),
        b'F' => "Float".to_string(),
        b'D' => "Double".to_string(),
        b'[' => {
            // JVMS 4.3.2: a one-dimensional array of a primitive element is Kotlin's
            // dedicated primitive array (`int[]` is `IntArray`), never `Array<Int>`.
            // Only reference (`[Ljava/lang/Integer;`) and nested (`[[I`) arrays are
            // `Array<E>`. Decoding both to `Array<Int>` made `f(a: IntArray)`
            // indistinguishable from `f(a: Array<Int>)`.
            let primitive = match bytes.get(*pos) {
                Some(b'Z') => Some("BooleanArray"),
                Some(b'B') => Some("ByteArray"),
                Some(b'C') => Some("CharArray"),
                Some(b'S') => Some("ShortArray"),
                Some(b'I') => Some("IntArray"),
                Some(b'J') => Some("LongArray"),
                Some(b'F') => Some("FloatArray"),
                Some(b'D') => Some("DoubleArray"),
                _ => None,
            };
            if let Some(name) = primitive {
                *pos += 1;
                name.to_string()
            } else {
                let elem = parse_type_desc(bytes, pos);
                format!("Array<{elem}>")
            }
        }
        b'L' => {
            let start = *pos;
            while *pos < bytes.len() && bytes[*pos] != b';' {
                *pos += 1;
            }
            let raw = std::str::from_utf8(&bytes[start..*pos]).unwrap_or("Any");
            if *pos < bytes.len() && bytes[*pos] == b';' {
                *pos += 1;
            }
            map_jvm_internal_to_kotlin(raw)
        }
        _ => "Any".to_string(),
    }
}

pub fn map_jvm_internal_to_kotlin(internal: &str) -> String {
    match internal {
        "java/lang/Object" => "Any".to_string(),
        "java/lang/String" => "String".to_string(),
        "java/lang/CharSequence" => "CharSequence".to_string(),
        "java/lang/Integer" => "Int".to_string(),
        "java/lang/Long" => "Long".to_string(),
        "java/lang/Boolean" => "Boolean".to_string(),
        "java/lang/Float" => "Float".to_string(),
        "java/lang/Double" => "Double".to_string(),
        // All eight boxed primitives must map: a Kotlin `fun f(c: Char?)` is JVM
        // `(Ljava/lang/Character;)V` and mismatched its own `@Metadata` otherwise.
        "java/lang/Character" => "Char".to_string(),
        "java/lang/Short" => "Short".to_string(),
        "java/lang/Byte" => "Byte".to_string(),
        "java/util/List" => "List".to_string(),
        "java/util/Set" => "Set".to_string(),
        "java/util/Map" => "Map".to_string(),
        "java/util/Collection" => "Collection".to_string(),
        "kotlin/Unit" => "Unit".to_string(),
        other => other.replace('/', ".").replace('$', "."),
    }
}

/// Map a JVM internal class name to the fully-qualified identity used for binary
/// supertype/interface edges (#194). Unlike [`map_jvm_internal_to_kotlin`], which produces
/// short display names for member types, supertype edges must stay resolvable through
/// `BinaryIndex::by_fqn` (e.g. `java/util/List` -> `java.util.List`, never bare `List`).
pub fn map_jvm_internal_to_binary_fqn(internal: &str) -> String {
    internal.replace('/', ".").replace('$', ".")
}

/// Parse a JVM generic `Signature` (JVMS 4.7.9.1) for a field or return type into Kotlin
/// type syntax (`Ljava/util/List<Ljava/lang/String;>;` -> `List<String>`). Returns `None`
/// for a malformed or unsupported signature so callers fall back to the erased descriptor.
pub fn signature_to_kotlin(sig: &str) -> Option<String> {
    let mut p = SigParser::new(sig);
    let ty = p.parse_type()?;
    (p.pos == p.bytes.len()).then_some(ty)
}

/// Like [`signature_to_kotlin`], but rejects signatures mentioning a type variable that is
/// not declared in `scope` (class type parameters): an unbound `TT;` is worse than the
/// erased descriptor.
pub fn signature_to_kotlin_in_scope(sig: &str, scope: &[String]) -> Option<String> {
    let mut p = SigParser::new(sig);
    let ty = p.parse_type()?;
    if p.pos != p.bytes.len() || !p.type_vars.iter().all(|v| scope.contains(v)) {
        return None;
    }
    Some(ty)
}

/// Parse a method `Signature` into `(parameter types, return type)`.
pub fn method_signature_to_kotlin(sig: &str) -> Option<(Vec<String>, String)> {
    let mut p = SigParser::new(sig);
    p.parse_type_params();
    p.eat(b'(')?;
    let mut params = Vec::new();
    while p.peek() != Some(b')') {
        params.push(p.parse_type()?);
    }
    p.eat(b')')?;
    let ret = p.parse_type()?;
    Some((params, ret))
}

/// Like [`method_signature_to_kotlin`], but rejects signatures mentioning a type variable
/// outside `scope` (e.g. a method-level `<T>` the member does not declare).
pub fn method_signature_to_kotlin_in_scope(
    sig: &str,
    scope: &[String],
) -> Option<(Vec<String>, String)> {
    let mut p = SigParser::new(sig);
    // A method may declare its own type parameters (`<T> T id(T)`), which are in scope
    // for its parameter and return types in addition to the enclosing class parameters.
    let method_type_params = p.parse_type_params();
    p.eat(b'(')?;
    let mut params = Vec::new();
    while p.peek() != Some(b')') {
        params.push(p.parse_type()?);
    }
    p.eat(b')')?;
    let ret = p.parse_type()?;
    if !p
        .type_vars
        .iter()
        .all(|v| scope.contains(v) || method_type_params.contains(v))
    {
        return None;
    }
    Some((params, ret))
}

/// Declared type parameter names and source-like declarations of a class `Signature`
/// (`<T:Ljava/lang/Number;>Ljava/lang/Object;` -> `(["T"], ["T : Number"])`).
pub fn class_signature_type_params_and_decls(sig: &str) -> (Vec<String>, Vec<String>) {
    let mut p = SigParser::new(sig);
    let names = p.parse_type_params();
    (names, p.type_param_decls)
}

/// Declared type parameter names of a class `Signature`
/// (`<T:Ljava/lang/Object;U:Ljava/lang/Number;>Ljava/lang/Object;` -> `["T", "U"]`).
pub fn class_signature_type_params(sig: &str) -> Vec<String> {
    class_signature_type_params_and_decls(sig).0
}

struct SigParser<'a> {
    bytes: &'a [u8],
    pos: usize,
    /// Every `TT;` type variable the parsed signature references.
    type_vars: Vec<String>,
    /// Source-like declarations collected from `<...>` type parameter sections.
    type_param_decls: Vec<String>,
}

impl<'a> SigParser<'a> {
    fn new(sig: &'a str) -> Self {
        Self {
            bytes: sig.as_bytes(),
            pos: 0,
            type_vars: Vec::new(),
            type_param_decls: Vec::new(),
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, b: u8) -> Option<()> {
        if self.peek() == Some(b) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    /// Read an identifier, stopping at signature punctuation.
    fn ident(&mut self) -> Option<&'a str> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if matches!(b, b'.' | b'<' | b'>' | b';' | b':') {
                break;
            }
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.bytes[start..self.pos]).ok()
    }

    fn parse_type(&mut self) -> Option<String> {
        let ty = match self.peek()? {
            b'Z' => {
                self.pos += 1;
                "Boolean".to_string()
            }
            b'B' => {
                self.pos += 1;
                "Byte".to_string()
            }
            b'C' => {
                self.pos += 1;
                "Char".to_string()
            }
            b'S' => {
                self.pos += 1;
                "Short".to_string()
            }
            b'I' => {
                self.pos += 1;
                "Int".to_string()
            }
            b'J' => {
                self.pos += 1;
                "Long".to_string()
            }
            b'F' => {
                self.pos += 1;
                "Float".to_string()
            }
            b'D' => {
                self.pos += 1;
                "Double".to_string()
            }
            b'V' => {
                self.pos += 1;
                "Unit".to_string()
            }
            b'[' => {
                self.pos += 1;
                let primitive = match self.peek() {
                    Some(b'Z') => Some("BooleanArray"),
                    Some(b'B') => Some("ByteArray"),
                    Some(b'C') => Some("CharArray"),
                    Some(b'S') => Some("ShortArray"),
                    Some(b'I') => Some("IntArray"),
                    Some(b'J') => Some("LongArray"),
                    Some(b'F') => Some("FloatArray"),
                    Some(b'D') => Some("DoubleArray"),
                    _ => None,
                };
                if let Some(name) = primitive {
                    self.pos += 1;
                    name.to_string()
                } else {
                    format!("Array<{}>", self.parse_type()?)
                }
            }
            b'T' => {
                self.pos += 1;
                let name = self.ident()?.to_string();
                self.eat(b';')?;
                if !self.type_vars.contains(&name) {
                    self.type_vars.push(name.clone());
                }
                name
            }
            b'L' => self.parse_class_type()?,
            _ => return None,
        };
        Some(ty)
    }

    fn parse_class_type(&mut self) -> Option<String> {
        self.eat(b'L')?;
        let mut out = map_jvm_internal_to_kotlin(self.ident()?);
        out.push_str(&self.parse_type_args()?);
        while self.eat(b'.').is_some() {
            out.push('.');
            out.push_str(&map_jvm_internal_to_kotlin(self.ident()?));
            out.push_str(&self.parse_type_args()?);
        }
        self.eat(b';')?;
        Some(out)
    }

    fn parse_type_args(&mut self) -> Option<String> {
        if self.eat(b'<').is_none() {
            return Some(String::new());
        }
        let mut args = Vec::new();
        while self.peek() != Some(b'>') {
            let prefix = match self.peek()? {
                b'+' => {
                    self.pos += 1;
                    "out "
                }
                b'-' => {
                    self.pos += 1;
                    "in "
                }
                b'*' => {
                    self.pos += 1;
                    args.push("*".to_string());
                    continue;
                }
                _ => "",
            };
            let ty = self.parse_type()?;
            args.push(format!("{prefix}{ty}"));
        }
        self.eat(b'>')?;
        Some(format!("<{}>", args.join(", ")))
    }

    fn parse_type_params(&mut self) -> Vec<String> {
        let mut names = Vec::new();
        if self.eat(b'<').is_none() {
            return names;
        }
        while self.peek() != Some(b'>') {
            let Some(name) = self.ident() else { break };
            names.push(name.to_string());
            let mut bounds = Vec::new();
            let _ = self.eat(b':');
            // Optional class bound, then zero or more interface bounds.
            if self.peek() != Some(b':') {
                if let Some(bound) = self.parse_type() {
                    bounds.push(bound);
                }
            }
            while self.eat(b':').is_some() {
                if let Some(bound) = self.parse_type() {
                    bounds.push(bound);
                }
            }
            if bounds.is_empty() {
                self.type_param_decls.push(name.to_string());
            } else {
                self.type_param_decls
                    .push(format!("{name} : {}", bounds.join(" & ")));
            }
        }
        let _ = self.eat(b'>');
        names
    }
}

/// Class-file fixtures shared with the `lib.rs` tests.
#[cfg(test)]
pub(crate) mod test_support {
    use super::{ACC_PUBLIC, ACC_SYNTHETIC};

    /// `public class Signed<T> { public List<String> items; }`, carrying a class-level
    /// generic `Signature`, a field `Signature`, and a class-level `@Deprecated`.
    pub fn signed_deprecated_class() -> Vec<u8> {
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
            utf8("com/example/Signed"),                              // 1
            class(1),                                               // 2
            utf8("java/lang/Object"),                               // 3
            class(3),                                               // 4
            utf8("items"),                                          // 5
            utf8("Ljava/util/List;"),                               // 6
            utf8("Signature"),                                      // 7
            utf8("Ljava/util/List<Ljava/lang/String;>;"),           // 8
            utf8("RuntimeVisibleAnnotations"),                      // 9
            utf8("Ljava/lang/Deprecated;"),                         // 10
            utf8("<T:Ljava/lang/Object;>Ljava/lang/Object;"),        // 11
        ];
        let mut ann = Vec::new();
        ann.extend_from_slice(&1u16.to_be_bytes());
        ann.extend_from_slice(&10u16.to_be_bytes());
        ann.extend_from_slice(&0u16.to_be_bytes());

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
        b.extend_from_slice(&[0; 2]); // interfaces
        b.extend_from_slice(&1u16.to_be_bytes()); // fields
        b.extend_from_slice(&0x0001u16.to_be_bytes()); // public
        b.extend_from_slice(&5u16.to_be_bytes()); // name
        b.extend_from_slice(&6u16.to_be_bytes()); // descriptor
        b.extend_from_slice(&1u16.to_be_bytes()); // attributes
        b.extend_from_slice(&7u16.to_be_bytes()); // Signature
        b.extend_from_slice(&2u32.to_be_bytes());
        b.extend_from_slice(&8u16.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes()); // methods
        b.extend_from_slice(&2u16.to_be_bytes()); // class attributes
        b.extend_from_slice(&9u16.to_be_bytes());
        b.extend_from_slice(&(ann.len() as u32).to_be_bytes());
        b.extend_from_slice(&ann);
        b.extend_from_slice(&7u16.to_be_bytes()); // Signature
        b.extend_from_slice(&2u32.to_be_bytes());
        b.extend_from_slice(&11u16.to_be_bytes());
        b
    }

    #[derive(Default)]
    struct CpBuilder {
        entries: Vec<Vec<u8>>,
    }

    impl CpBuilder {
        fn push(&mut self, entry: Vec<u8>) -> u16 {
            self.entries.push(entry);
            self.entries.len() as u16
        }

        fn utf8(&mut self, s: &str) -> u16 {
            let mut v = vec![1u8];
            v.extend_from_slice(&(s.len() as u16).to_be_bytes());
            v.extend_from_slice(s.as_bytes());
            self.push(v)
        }

        fn class(&mut self, name_idx: u16) -> u16 {
            let mut v = vec![7u8];
            v.extend_from_slice(&name_idx.to_be_bytes());
            self.push(v)
        }
    }

    /// Minimal class-file fixture: one superclass, no interfaces, public fields/methods.
    pub fn class_file(
        internal_name: &str,
        access_flags: u16,
        super_internal: &str,
        class_signature: Option<&str>,
        fields: &[(&str, &str, Option<&str>)],
        methods: &[(&str, &str, Option<&str>)],
    ) -> Vec<u8> {
        let mut cp = CpBuilder::default();
        let this_name = cp.utf8(internal_name);
        let this_class = cp.class(this_name);
        let super_name = cp.utf8(super_internal);
        let super_class = cp.class(super_name);
        let signature_name = cp.utf8("Signature");
        let class_sig = class_signature.map(|s| cp.utf8(s));
        let mut field_entries = Vec::new();
        for (name, desc, sig) in fields {
            field_entries.push((
                cp.utf8(name),
                cp.utf8(desc),
                sig.map(|s| cp.utf8(s)),
            ));
        }
        let mut method_entries = Vec::new();
        for (name, desc, sig) in methods {
            method_entries.push((
                cp.utf8(name),
                cp.utf8(desc),
                sig.map(|s| cp.utf8(s)),
            ));
        }

        let mut b = Vec::new();
        b.extend_from_slice(&0xCAFE_BABEu32.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes()); // minor
        b.extend_from_slice(&52u16.to_be_bytes()); // major
        b.extend_from_slice(&((cp.entries.len() + 1) as u16).to_be_bytes());
        for entry in &cp.entries {
            b.extend_from_slice(entry);
        }
        b.extend_from_slice(&access_flags.to_be_bytes());
        b.extend_from_slice(&this_class.to_be_bytes());
        b.extend_from_slice(&super_class.to_be_bytes());
        b.extend_from_slice(&0u16.to_be_bytes()); // interfaces
        b.extend_from_slice(&(field_entries.len() as u16).to_be_bytes());
        for (name, desc, sig) in &field_entries {
            b.extend_from_slice(&0x0001u16.to_be_bytes()); // public
            b.extend_from_slice(&name.to_be_bytes());
            b.extend_from_slice(&desc.to_be_bytes());
            b.extend_from_slice(&u16::from(sig.is_some()).to_be_bytes());
            if let Some(sig) = sig {
                b.extend_from_slice(&signature_name.to_be_bytes());
                b.extend_from_slice(&2u32.to_be_bytes());
                b.extend_from_slice(&sig.to_be_bytes());
            }
        }
        b.extend_from_slice(&(method_entries.len() as u16).to_be_bytes());
        for (name, desc, sig) in &method_entries {
            b.extend_from_slice(&0x0001u16.to_be_bytes()); // public
            b.extend_from_slice(&name.to_be_bytes());
            b.extend_from_slice(&desc.to_be_bytes());
            b.extend_from_slice(&u16::from(sig.is_some()).to_be_bytes());
            if let Some(sig) = sig {
                b.extend_from_slice(&signature_name.to_be_bytes());
                b.extend_from_slice(&2u32.to_be_bytes());
                b.extend_from_slice(&sig.to_be_bytes());
            }
        }
        b.extend_from_slice(&u16::from(class_sig.is_some()).to_be_bytes());
        if let Some(sig) = class_sig {
            b.extend_from_slice(&signature_name.to_be_bytes());
            b.extend_from_slice(&2u32.to_be_bytes());
            b.extend_from_slice(&sig.to_be_bytes());
        }
        b
    }

    /// `public class Box<T extends Number>` with a JVM-only class-level `Signature`.
    pub fn bounded_class() -> Vec<u8> {
        class_file(
            "com/example/Box",
            ACC_PUBLIC | ACC_SUPER_FLAG,
            "java/lang/Object",
            Some("<T:Ljava/lang/Number;>Ljava/lang/Object;"),
            &[],
            &[],
        )
    }

    /// `public class Generic { public <T> T id(T value); }` with no Kotlin metadata.
    pub fn generic_method_class() -> Vec<u8> {
        class_file(
            "com/example/Generic",
            ACC_PUBLIC | ACC_SUPER_FLAG,
            "java/lang/Object",
            None,
            &[],
            &[(
                "id",
                "(Ljava/lang/Object;)Ljava/lang/Object;",
                Some("<T:Ljava/lang/Object;>(TT;)TT;"),
            )],
        )
    }

    /// `public class Outer<T> { public class Inner { public T get(); } }`, JVM-only.
    pub fn enclosing_type_param_classes() -> Vec<Vec<u8>> {
        vec![
            class_file(
                "com/example/Outer",
                ACC_PUBLIC | ACC_SUPER_FLAG,
                "java/lang/Object",
                Some("<T:Ljava/lang/Object;>Ljava/lang/Object;"),
                &[],
                &[],
            ),
            class_file(
                "com/example/Outer$Inner",
                ACC_PUBLIC | ACC_SUPER_FLAG,
                "java/lang/Object",
                None,
                &[("value", "Ljava/lang/Object;", Some("TT;"))],
                &[("get", "()Ljava/lang/Object;", Some("()TT;"))],
            ),
        ]
    }

    /// `public synthetic class Foo$WhenMappings` as emitted for Kotlin `when` tables.
    pub fn synthetic_when_mappings_class() -> Vec<u8> {
        class_file(
            "com/example/Foo$WhenMappings",
            ACC_PUBLIC | ACC_SUPER_FLAG | ACC_SYNTHETIC,
            "java/lang/Object",
            None,
            &[],
            &[],
        )
    }

    /// `public class Outer { public class Inner { public Inner(int maxLength); } }`.
    pub fn inner_class_with_enclosing_ctor() -> Vec<u8> {
        class_file(
            "com/example/Outer$Inner",
            ACC_PUBLIC | ACC_SUPER_FLAG,
            "java/lang/Object",
            None,
            &[],
            &[("<init>", "(Lcom/example/Outer;I)V", None)],
        )
    }

    const ACC_SUPER_FLAG: u16 = 0x0020;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deprecated_member_class() -> Vec<u8> {
        // public class Legacy {
        //     @Deprecated public int old;
        //     @Deprecated public int oldMethod();
        // }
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
            utf8("com/example/Legacy"),  // 1
            class(1),                   // 2
            utf8("java/lang/Object"),   // 3
            class(3),                   // 4
            utf8("old"),                // 5
            utf8("I"),                  // 6
            utf8("oldMethod"),          // 7
            utf8("()I"),                // 8
            utf8("RuntimeVisibleAnnotations"), // 9
            utf8("Ljava/lang/Deprecated;"), // 10
        ];
        let mut ann = Vec::new();
        ann.extend_from_slice(&1u16.to_be_bytes());
        ann.extend_from_slice(&10u16.to_be_bytes());
        ann.extend_from_slice(&0u16.to_be_bytes());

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
        b.extend_from_slice(&[0; 2]); // interfaces
        b.extend_from_slice(&1u16.to_be_bytes()); // fields
        b.extend_from_slice(&0x0001u16.to_be_bytes()); // public
        b.extend_from_slice(&5u16.to_be_bytes()); // name
        b.extend_from_slice(&6u16.to_be_bytes()); // descriptor
        b.extend_from_slice(&1u16.to_be_bytes()); // attributes
        b.extend_from_slice(&9u16.to_be_bytes());
        b.extend_from_slice(&(ann.len() as u32).to_be_bytes());
        b.extend_from_slice(&ann);
        b.extend_from_slice(&1u16.to_be_bytes()); // methods
        b.extend_from_slice(&0x0001u16.to_be_bytes());
        b.extend_from_slice(&7u16.to_be_bytes());
        b.extend_from_slice(&8u16.to_be_bytes());
        b.extend_from_slice(&1u16.to_be_bytes());
        b.extend_from_slice(&9u16.to_be_bytes());
        b.extend_from_slice(&(ann.len() as u32).to_be_bytes());
        b.extend_from_slice(&ann);
        b.extend_from_slice(&0u16.to_be_bytes()); // class attributes
        b
    }

    #[test]
    fn primitive_arrays_decode_by_element_descriptor() {
        // #412: `[I` is Kotlin `IntArray`; `[Ljava/lang/Integer;` is `Array<Int>`.
        assert_eq!(jvm_descriptor_to_kotlin("[I"), "IntArray");
        assert_eq!(jvm_descriptor_to_kotlin("[Ljava/lang/Integer;"), "Array<Int>");
        assert_eq!(jvm_descriptor_to_kotlin("[J"), "LongArray");
        assert_eq!(jvm_descriptor_to_kotlin("[C"), "CharArray");
        assert_eq!(jvm_descriptor_to_kotlin("[Z"), "BooleanArray");
        assert_eq!(jvm_descriptor_to_kotlin("[B"), "ByteArray");
        assert_eq!(jvm_descriptor_to_kotlin("[S"), "ShortArray");
        assert_eq!(jvm_descriptor_to_kotlin("[F"), "FloatArray");
        assert_eq!(jvm_descriptor_to_kotlin("[D"), "DoubleArray");
        // Nested arrays keep their element type: `[[I` is `Array<IntArray>`.
        assert_eq!(jvm_descriptor_to_kotlin("[[I"), "Array<IntArray>");
        assert_eq!(
            jvm_descriptor_to_kotlin("[Ljava/lang/String;"),
            "Array<String>"
        );
        // The two are not interchangeable in a parameter list.
        assert_eq!(
            parse_method_descriptor("([I[Ljava/lang/Integer;)V").0,
            vec!["IntArray".to_string(), "Array<Int>".to_string()]
        );
    }

    #[test]
    fn all_eight_boxed_primitives_map_to_kotlin_types() {
        // #412: Character/Short/Byte were missing, so `f(c: Char?)` (JVM `Character`)
        // mismatched its own Kotlin metadata.
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Character;"), "Char");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Short;"), "Short");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Byte;"), "Byte");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Integer;"), "Int");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Long;"), "Long");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Boolean;"), "Boolean");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Float;"), "Float");
        assert_eq!(jvm_descriptor_to_kotlin("Ljava/lang/Double;"), "Double");
    }

    #[test]
    fn retains_deprecated_annotation_for_jvm_fields_and_methods() {
        // #378 / #296 follow-up: JVM-only classes have no Kotlin metadata, so
        // `RuntimeVisibleAnnotations` is the only source of the deprecated flag.
        let parsed = parse_class_file(&deprecated_member_class()).expect("valid class");
        assert!(parsed.fields[0].is_deprecated);
        assert!(parsed.methods[0].is_deprecated);
    }

    #[test]
    fn generic_signatures_decode_to_kotlin_types() {
        // #414: the `Signature` attribute (JVMS 4.7.9.1) carries the generic type the
        // erased descriptor lost.
        assert_eq!(
            signature_to_kotlin("Ljava/util/List<Ljava/lang/String;>;").as_deref(),
            Some("List<String>")
        );
        assert_eq!(
            signature_to_kotlin(
                "Ljava/util/Map<Ljava/lang/String;Ljava/util/List<Ljava/lang/Integer;>;>;"
            )
            .as_deref(),
            Some("Map<String, List<Int>>")
        );
        assert_eq!(signature_to_kotlin("[I").as_deref(), Some("IntArray"));
        assert_eq!(
            signature_to_kotlin("[Ljava/lang/String;").as_deref(),
            Some("Array<String>")
        );
        assert_eq!(signature_to_kotlin("TT;").as_deref(), Some("T"));
        assert_eq!(
            signature_to_kotlin("Ljava/util/Map.Entry<Ljava/lang/String;Ljava/lang/Integer;>;")
                .as_deref(),
            Some("Map.Entry<String, Int>")
        );
        assert_eq!(
            signature_to_kotlin("Ljava/util/List<+Ljava/lang/Integer;>;").as_deref(),
            Some("List<out Int>")
        );
        assert_eq!(signature_to_kotlin("not a signature"), None);
        assert_eq!(signature_to_kotlin("Ljava/util/List<"), None);
    }

    #[test]
    fn method_signatures_decode_params_and_return() {
        let (params, ret) = method_signature_to_kotlin(
            "(Ljava/util/List<Ljava/lang/String;>;I)Ljava/util/Map<Ljava/lang/String;Ljava/lang/Integer;>;",
        )
        .expect("valid method signature");
        assert_eq!(params, vec!["List<String>", "Int"]);
        assert_eq!(ret, "Map<String, Int>");
        // A type variable declared by the method itself is in scope (#470).
        assert_eq!(
            method_signature_to_kotlin_in_scope("<T:Ljava/lang/Throwable;>(TT;)TT;", &[]),
            Some((vec!["T".to_string()], "T".to_string()))
        );
        assert_eq!(method_signature_to_kotlin_in_scope("(TT;)TT;", &[]), None);
        assert!(
            method_signature_to_kotlin_in_scope("(TT;)TT;", &["T".to_string()]).is_some()
        );
    }

    #[test]
    fn class_signature_exposes_type_params() {
        assert_eq!(
            class_signature_type_params(
                "<T:Ljava/lang/Object;U::Ljava/lang/Comparable<TT;>;>Ljava/lang/Object;"
            ),
            vec!["T".to_string(), "U".to_string()]
        );
        assert!(class_signature_type_params("Ljava/lang/Object;").is_empty());
    }

    #[test]
    fn class_signature_keeps_type_parameter_bounds() {
        // #470: `class Box<T extends Number>` used to stub as `class Box<T>`.
        assert_eq!(
            class_signature_type_params_and_decls("<T:Ljava/lang/Number;>Ljava/lang/Object;"),
            (
                vec!["T".to_string()],
                vec!["T : java.lang.Number".to_string()]
            )
        );
        let parsed = parse_class_file(&test_support::bounded_class()).expect("valid class");
        assert_eq!(parsed.type_params, vec!["T".to_string()]);
        assert_eq!(parsed.type_param_decls, vec!["T : java.lang.Number".to_string()]);
    }

    #[test]
    fn class_level_signature_and_deprecated_are_consumed() {
        // #414: the class-level `Signature` and `@Deprecated` annotation used to be
        // skipped entirely, and the field `Signature` was parsed into a dead field.
        let parsed =
            parse_class_file(&test_support::signed_deprecated_class()).expect("valid class");
        assert!(parsed.is_deprecated);
        assert_eq!(parsed.type_params, vec!["T".to_string()]);
        assert_eq!(
            parsed.fields[0].signature.as_deref(),
            Some("Ljava/util/List<Ljava/lang/String;>;")
        );
        assert_eq!(
            signature_to_kotlin(parsed.fields[0].signature.as_deref().unwrap()).as_deref(),
            Some("List<String>")
        );
    }
}

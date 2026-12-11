/// Bidirectional conversion between LSP UTF-16 code-unit columns and Tree-sitter UTF-8 byte columns.
/// Fast-paths ASCII lines in O(1) with zero allocation.

pub fn utf16_to_utf8_col(line_text: &str, utf16_col: u32) -> u32 {
    if line_text.is_ascii() {
        return utf16_col.min(line_text.len() as u32);
    }
    let mut cur_utf16 = 0u32;
    for (byte_idx, ch) in line_text.char_indices() {
        if cur_utf16 >= utf16_col {
            return byte_idx as u32;
        }
        cur_utf16 += ch.len_utf16() as u32;
    }
    line_text.len() as u32
}

pub fn utf8_to_utf16_col(line_text: &str, utf8_byte_col: u32) -> u32 {
    if line_text.is_ascii() {
        return utf8_byte_col.min(line_text.len() as u32);
    }
    let target = (utf8_byte_col as usize).min(line_text.len());
    let mut cur_utf16 = 0u32;
    for (byte_idx, ch) in line_text.char_indices() {
        if byte_idx >= target {
            break;
        }
        cur_utf16 += ch.len_utf16() as u32;
    }
    cur_utf16
}

pub fn nth_line(content: &str, line: u32) -> Option<&str> {
    content.split('\n').nth(line as usize).map(|l| l.trim_end_matches('\r'))
}

/// Convert an LSP UTF-16 `(line, character)` position into a UTF-8 byte offset in `text`.
/// Positions past the end of the document clamp to `text.len()`; columns past the end of a
/// line clamp to that line's end. Always returns a char boundary.
pub fn position_to_byte_offset(text: &str, line: u32, utf16_col: u32) -> usize {
    let mut line_start = 0usize;
    let mut current = 0u32;
    while current < line {
        match text[line_start..].find('\n') {
            Some(rel) => {
                line_start += rel + 1;
                current += 1;
            }
            None => return text.len(),
        }
    }
    let line_end = text[line_start..]
        .find('\n')
        .map(|rel| line_start + rel)
        .unwrap_or(text.len());
    let raw = &text[line_start..line_end];
    let line_text = raw.strip_suffix('\r').unwrap_or(raw);
    line_start + utf16_to_utf8_col(line_text, utf16_col) as usize
}

/// Precomputed line-start table for O(1) line lookup in non-ASCII files during batch LSP responses
/// (`documentSymbol`, `references`, `workspace/symbol`, `inlayHint`, `rename`).
pub struct LineIndex {
    text: String,
    line_starts: Vec<usize>,
}

impl LineIndex {
    pub fn new(text: String) -> Self {
        let mut line_starts = Vec::with_capacity(text.len() / 40 + 1);
        line_starts.push(0);
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        Self { text, line_starts }
    }

    pub fn line(&self, line: u32) -> Option<&str> {
        let idx = line as usize;
        let &start = self.line_starts.get(idx)?;
        let end = self
            .line_starts
            .get(idx + 1)
            .map(|&next| next.saturating_sub(1))
            .unwrap_or(self.text.len());
        let slice = self.text.get(start..end)?;
        Some(slice.trim_end_matches('\r'))
    }

    pub fn utf8_to_utf16(&self, line: u32, utf8_col: u32) -> u32 {
        self.line(line)
            .map(|l| utf8_to_utf16_col(l, utf8_col))
            .unwrap_or(utf8_col)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_emoji_and_cjk_columns_roundtrip() {
        // "🚀" is 4 UTF-8 bytes, 2 UTF-16 code units; "你" is 3 UTF-8 bytes, 1 UTF-16 unit
        let line = r#"fun f() { val s = "🚀你好"; val target = 1 }"#;
        let byte_col = line.find("target").unwrap() as u32;
        let utf16_col = utf8_to_utf16_col(line, byte_col);
        assert_ne!(byte_col, utf16_col);
        assert_eq!(utf16_to_utf8_col(line, utf16_col), byte_col);
    }

    #[test]
    fn position_to_byte_offset_handles_utf16_and_clamping() {
        let text = "package p\nval s = \"🚀你好\"\nfun target() {}\n";
        // `🚀` occupies UTF-16 columns 9..11, `你` 11..12, `好` 12..13.
        let start = position_to_byte_offset(text, 1, 9);
        let end = position_to_byte_offset(text, 1, 13);
        assert_eq!(&text[start..end], "🚀你好");
        assert_eq!(position_to_byte_offset(text, 1, 0), "package p\n".len());
        assert_eq!(position_to_byte_offset(text, 99, 0), text.len());
        assert_eq!(position_to_byte_offset(text, 0, 999), "package p".len());
    }
}

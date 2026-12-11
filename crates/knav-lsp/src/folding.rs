//! Code folding for `textDocument/foldingRange`.
//!
//! Folds are derived from data the index already keeps: declaration spans and the import
//! block come from the Tree-sitter `ParsedFileSummary`, while multi-line comments, raw
//! strings and `// region` markers are recovered by a small line-oriented scan of the
//! document text. Nothing new is persisted, so no cache version bump is required.

use knav_syntax::{DeclKind, ParsedFileSummary};
use lsp_types::{FoldingRange, FoldingRangeKind};

/// Compute non-empty folding ranges for one document, sorted by `(start_line, end_line)`.
pub fn folding_ranges(summary: &ParsedFileSummary, text: Option<&str>) -> Vec<FoldingRange> {
    let mut folds = Vec::new();

    // Contiguous import block (clients fold it as a single `Imports` region).
    if let (Some(first), Some(last)) = (summary.imports.first(), summary.imports.last()) {
        push(
            &mut folds,
            first.span.start_line,
            last.span.end_line,
            Some(FoldingRangeKind::Imports),
        );
    }

    // Type bodies, functions/constructors and multi-line properties. Nested declarations
    // yield nested folds, which is exactly what editors expect.
    for decl in &summary.decls {
        let foldable = decl.kind.is_type()
            || decl.kind.is_callable()
            || matches!(
                decl.kind,
                DeclKind::Property | DeclKind::Field | DeclKind::EnumEntry
            );
        if foldable {
            push(
                &mut folds,
                decl.full_span.start_line,
                decl.full_span.end_line,
                None,
            );
        }
    }

    if let Some(text) = text {
        scan_comments_regions_and_strings(text, &mut folds);
    }

    folds.sort_by_key(|f| (f.start_line, f.end_line));
    folds.dedup_by(|a, b| a.start_line == b.start_line && a.end_line == b.end_line);
    folds
}

fn push(
    folds: &mut Vec<FoldingRange>,
    start_line: u32,
    end_line: u32,
    kind: Option<FoldingRangeKind>,
) {
    if end_line > start_line {
        folds.push(FoldingRange {
            start_line,
            end_line,
            kind,
            ..Default::default()
        });
    }
}

#[derive(Clone, Copy)]
enum ScanState {
    /// Nested `/* ... */` comment: Kotlin allows nesting, so track the depth.
    BlockComment { start_line: u32, depth: u32 },
    /// Triple-quoted raw string.
    RawString { start_line: u32 },
}

enum RegionMarker {
    Start,
    End,
}

/// `// region Foo` / `//endregion` (also `// #region`, case-insensitive), the IntelliJ
/// convention consumed by Zed and Neovim.
fn region_marker(line: &str) -> Option<RegionMarker> {
    let rest = line.trim().strip_prefix("//")?.trim_start();
    let rest = rest.strip_prefix('#').map(str::trim_start).unwrap_or(rest);
    let lower = rest.to_ascii_lowercase();
    if lower.starts_with("endregion") {
        Some(RegionMarker::End)
    } else if lower.starts_with("region") {
        Some(RegionMarker::Start)
    } else {
        None
    }
}

/// Line-oriented scanner for structures that the CST summary does not persist: multi-line
/// block comments, raw strings and region markers. It is intentionally conservative: line
/// comments (`//`) and plain string/char literals stop the scan for the rest of the line so
/// `/*` inside `"a /* b"` is not mistaken for a comment.
fn scan_comments_regions_and_strings(text: &str, folds: &mut Vec<FoldingRange>) {
    let mut state: Option<ScanState> = None;
    let mut region_stack: Vec<u32> = Vec::new();

    for (line_no, line) in text.lines().enumerate() {
        let line_no = line_no as u32;

        // Region markers are line comments: only meaningful outside comments/strings.
        if state.is_none() {
            match region_marker(line) {
                Some(RegionMarker::Start) => region_stack.push(line_no),
                Some(RegionMarker::End) => {
                    if let Some(start) = region_stack.pop() {
                        push(folds, start, line_no, Some(FoldingRangeKind::Region));
                    }
                }
                None => {}
            }
        }

        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            match state {
                None => {
                    if bytes[i..].starts_with(b"//") {
                        break;
                    }
                    if bytes[i..].starts_with(b"/*") {
                        state = Some(ScanState::BlockComment {
                            start_line: line_no,
                            depth: 1,
                        });
                        i += 2;
                    } else if bytes[i..].starts_with(b"\"\"\"") {
                        state = Some(ScanState::RawString {
                            start_line: line_no,
                        });
                        i += 3;
                    } else if bytes[i] == b'"' || bytes[i] == b'\'' {
                        // Skip a single-line string/char literal, honouring escapes.
                        let quote = bytes[i];
                        i += 1;
                        while i < bytes.len() {
                            if bytes[i] == b'\\' {
                                i += 2;
                            } else if bytes[i] == quote {
                                i += 1;
                                break;
                            } else {
                                i += 1;
                            }
                        }
                    } else {
                        i += 1;
                    }
                }
                Some(ScanState::BlockComment { start_line, depth }) => {
                    if bytes[i..].starts_with(b"/*") {
                        state = Some(ScanState::BlockComment {
                            start_line,
                            depth: depth + 1,
                        });
                        i += 2;
                    } else if bytes[i..].starts_with(b"*/") {
                        if depth == 1 {
                            push(folds, start_line, line_no, Some(FoldingRangeKind::Comment));
                            state = None;
                        } else {
                            state = Some(ScanState::BlockComment {
                                start_line,
                                depth: depth - 1,
                            });
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                Some(ScanState::RawString { start_line }) => {
                    if bytes[i..].starts_with(b"\"\"\"") {
                        push(folds, start_line, line_no, None);
                        state = None;
                        i += 3;
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }
}

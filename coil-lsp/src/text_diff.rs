//! Minimal line edits between two versions of a buffer.
//!
//! Formatting used to answer with one edit that replaced the whole buffer.
//! Editors drop everything attached to replaced text (semantic highlights,
//! marks, folds), so the file flashed unhighlighted until the next tokens
//! arrived. These edits touch only the lines that changed.

use lsp_types::{Position, Range as LspRange, TextEdit};

/// Above this many line pairs in the changed middle, one edit covers it all.
const MAX_DIFF_CELLS: usize = 4_000_000;

/// Edits that turn `old` into `new`, one per run of changed lines, in
/// document order and non-overlapping (as LSP requires). Empty when equal.
pub(crate) fn line_edits(old: &str, new: &str) -> Vec<TextEdit> {
    if old == new {
        return Vec::new();
    }
    let a: Vec<&str> = old.split_inclusive('\n').collect();
    let b: Vec<&str> = new.split_inclusive('\n').collect();
    let mut prefix = 0;
    while prefix < a.len() && prefix < b.len() && a[prefix] == b[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < a.len() - prefix
        && suffix < b.len() - prefix
        && a[a.len() - 1 - suffix] == b[b.len() - 1 - suffix]
    {
        suffix += 1;
    }
    let a_mid = &a[prefix..a.len() - suffix];
    let b_mid = &b[prefix..b.len() - suffix];
    let hunks = if a_mid.len().saturating_mul(b_mid.len()) <= MAX_DIFF_CELLS {
        diff_hunks(a_mid, b_mid)
    } else {
        vec![Hunk { a: 0..a_mid.len(), b: 0..b_mid.len() }]
    };
    let positions = LinePositions::new(old, a.len());
    hunks
        .into_iter()
        .map(|hunk| TextEdit {
            range: LspRange {
                start: positions.line_start(prefix + hunk.a.start),
                end: positions.line_start(prefix + hunk.a.end),
            },
            new_text: b_mid[hunk.b].concat(),
        })
        .collect()
}

/// Changed lines `a` of the old middle become lines `b` of the new one.
struct Hunk {
    a: std::ops::Range<usize>,
    b: std::ops::Range<usize>,
}

/// Longest-common-subsequence diff of two line lists, as hunks.
fn diff_hunks(a: &[&str], b: &[&str]) -> Vec<Hunk> {
    let (n, m) = (a.len(), b.len());
    // lcs[i][j]: LCS length of a[i..] and b[j..].
    let width = m + 1;
    let mut lcs = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i * width + j] = if a[i] == b[j] {
                lcs[(i + 1) * width + j + 1] + 1
            } else {
                lcs[(i + 1) * width + j].max(lcs[i * width + j + 1])
            };
        }
    }
    let mut hunks = Vec::new();
    let (mut i, mut j) = (0, 0);
    let mut open: Option<(usize, usize)> = None;
    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            if let Some((ai, bj)) = open.take() {
                hunks.push(Hunk { a: ai..i, b: bj..j });
            }
            i += 1;
            j += 1;
            continue;
        }
        open.get_or_insert((i, j));
        if j < m && (i == n || lcs[i * width + j + 1] >= lcs[(i + 1) * width + j]) {
            j += 1;
        } else {
            i += 1;
        }
    }
    if let Some((ai, bj)) = open {
        hunks.push(Hunk { a: ai..n, b: bj..m });
    }
    hunks
}

/// LSP position of the start of each line of a text, and of its end.
struct LinePositions {
    lines: usize,
    end: Position,
}

impl LinePositions {
    fn new(text: &str, lines: usize) -> Self {
        let last_start = text.rfind('\n').map_or(0, |at| at + 1);
        let newlines = text.matches('\n').count() as u32;
        let end = Position {
            line: newlines,
            character: text[last_start..].encode_utf16().count() as u32,
        };
        Self { lines, end }
    }

    /// Start of line `line`; the end of the text past the last line.
    fn line_start(&self, line: usize) -> Position {
        if line >= self.lines {
            self.end
        } else {
            Position { line: line as u32, character: 0 }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apply LSP edits (non-overlapping, any order) to `text`.
    fn apply(text: &str, edits: &[TextEdit]) -> String {
        let offset = |p: Position| -> usize {
            let mut at = 0;
            for _ in 0..p.line {
                at += text[at..].find('\n').map_or(text.len() - at, |i| i + 1);
            }
            let line = &text[at..];
            let mut units = 0;
            for (i, c) in line.char_indices() {
                if units >= p.character {
                    return at + i;
                }
                units += c.len_utf16() as u32;
            }
            at + line.len()
        };
        let mut sorted: Vec<_> = edits.iter().collect();
        sorted.sort_by_key(|e| std::cmp::Reverse(offset(e.range.start)));
        let mut out = text.to_string();
        for edit in sorted {
            out.replace_range(offset(edit.range.start)..offset(edit.range.end), &edit.new_text);
        }
        out
    }

    fn check(old: &str, new: &str) -> Vec<TextEdit> {
        let edits = line_edits(old, new);
        assert_eq!(apply(old, &edits), new, "edits {edits:?}");
        edits
    }

    #[test]
    fn equal_texts_need_no_edits() {
        assert!(check("a\nb\n", "a\nb\n").is_empty());
    }

    #[test]
    fn only_changed_lines_are_replaced() {
        let old = "fn a() {\nlet x=1;\n}\n\nfn b() {\n  return 2;\n}\n";
        let new = "fn a() {\n    let x = 1;\n}\n\nfn b() {\n    return 2;\n}\n";
        let edits = check(old, new);
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].range.start, Position { line: 1, character: 0 });
        assert_eq!(edits[0].range.end, Position { line: 2, character: 0 });
        assert_eq!(edits[1].new_text, "    return 2;\n");
    }

    #[test]
    fn insertions_deletions_and_missing_final_newline() {
        check("a\nb\nc", "a\nc\n");
        check("a\nc\n", "a\nb\nc\n");
        check("x", "y");
        check("", "fn main() {}\n");
        check("a\n\n\nb\n", "a\n\nb\n");
        check("é\nb", "é\nb\n");
    }
}

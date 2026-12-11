//! Semantic tokens per document: computed once per version, kept stable
//! while the buffer does not parse, and sent as deltas.
//!
//! Identifier classes (function, type, namespace) come from a parse and a
//! check of the buffer. Mid-edit, when the buffer does not parse, only the
//! lexical classes were left, so every function and type name changed colour
//! until the next keystroke that made the file parse again. The classes of
//! the last buffer that parsed are kept instead, moved along with the edits
//! since, and used for any identifier whose text is still the same.

use std::ops::Range;
use std::path::PathBuf;

use lsp_types::{SemanticToken, SemanticTokensEdit};

use super::{
    SpannedToken, ast_semantic_tokens, encode_semantic_tokens, merge_spanned_tokens,
    range_intersects, scan_lexical_tokens, typed_semantic_tokens,
};

/// An identifier class from the last buffer that parsed.
#[derive(Clone)]
struct Remembered {
    token: SpannedToken,
    /// The identifier's text, so a moved token is used only where it still
    /// names the same thing.
    name: Box<str>,
}

/// The tokens of one document.
#[derive(Default)]
pub(crate) struct DocumentTokens {
    remembered: Vec<Remembered>,
    /// The tokens last computed, for `current.version` (document versions
    /// only grow, so an older one is never reused for new text).
    current: Option<Computed>,
    /// Ids for `result_id`, unique within this document.
    next_result: u64,
}

struct Computed {
    version: i32,
    result_id: String,
    spanned: Vec<SpannedToken>,
    data: Vec<SemanticToken>,
}

impl DocumentTokens {
    /// Move the remembered classes along an edit that replaced `range` of
    /// the old text with `inserted` bytes. Classes inside the edit are gone.
    /// The last computed tokens stay as the base of the next delta.
    pub(crate) fn edited(&mut self, range: Range<usize>, inserted: usize) {
        let removed = range.end - range.start;
        self.remembered.retain_mut(|entry| {
            let token = &mut entry.token.range;
            if token.end <= range.start {
                true
            } else if token.start >= range.end {
                *token = token.start - removed + inserted..token.end - removed + inserted;
                true
            } else {
                false
            }
        });
    }

    /// The whole text was replaced: the classes stay, and the identifier
    /// check drops those that no longer fit.
    pub(crate) fn replaced(&mut self) {}

    /// Tokens of `source` (at `version`), with their `result_id`.
    pub(crate) fn full(&mut self, source: &str, version: i32, file: Option<PathBuf>) -> (String, &[SemanticToken]) {
        self.compute(source, version, file);
        let current = self.current.as_ref().expect("computed");
        (current.result_id.clone(), &current.data)
    }

    /// Tokens of `source` that touch `filter`.
    pub(crate) fn range(
        &mut self,
        source: &str,
        version: i32,
        file: Option<PathBuf>,
        filter: Range<usize>,
    ) -> Vec<SemanticToken> {
        self.compute(source, version, file);
        let current = self.current.as_ref().expect("computed");
        let inside: Vec<SpannedToken> = current
            .spanned
            .iter()
            .filter(|token| range_intersects(&filter, &token.range))
            .cloned()
            .collect();
        encode_semantic_tokens(source, &inside)
    }

    /// Edits from the tokens sent as `previous` to the current ones; `None`
    /// when `previous` is not the last result (send the full tokens then).
    pub(crate) fn delta(
        &mut self,
        source: &str,
        version: i32,
        file: Option<PathBuf>,
        previous: &str,
    ) -> Result<(String, Vec<SemanticTokensEdit>), (String, Vec<SemanticToken>)> {
        let old = self
            .current
            .take()
            .filter(|current| current.result_id == previous)
            .map(|current| current.data);
        self.compute(source, version, file);
        let current = self.current.as_ref().expect("computed");
        match old {
            Some(old) => Ok((current.result_id.clone(), token_edits(&old, &current.data))),
            None => Err((current.result_id.clone(), current.data.clone())),
        }
    }

    fn compute(&mut self, source: &str, version: i32, file: Option<PathBuf>) {
        if self.current.as_ref().is_some_and(|current| current.version == version) {
            return;
        }
        let file = file.unwrap_or_else(|| PathBuf::from("untitled.coil"));
        let mut tokens = scan_lexical_tokens(source);
        let classes = typed_semantic_tokens(source, &file).or_else(|| {
            parser::Pratt::default()
                .parse(source)
                .is_ok()
                .then(|| ast_semantic_tokens(source, &file))
        });
        match classes {
            Some(classes) => {
                self.remembered = classes
                    .iter()
                    .filter_map(|token| {
                        Some(Remembered {
                            name: source.get(token.range.clone())?.into(),
                            token: token.clone(),
                        })
                    })
                    .collect();
                tokens.extend(classes);
            }
            None => {
                self.remembered.retain(|entry| source.get(entry.token.range.clone()) == Some(&*entry.name));
                tokens.extend(self.remembered.iter().map(|entry| entry.token.clone()));
            }
        }
        let spanned = merge_spanned_tokens(tokens);
        let data = encode_semantic_tokens(source, &spanned);
        self.next_result += 1;
        self.current = Some(Computed {
            version,
            result_id: format!("{version}.{}", self.next_result),
            spanned,
            data,
        });
    }
}

/// One edit (in units of `u32`, five per token) from `old` to `new`: the
/// tokens between their common head and tail.
fn token_edits(old: &[SemanticToken], new: &[SemanticToken]) -> Vec<SemanticTokensEdit> {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..]
        .iter()
        .rev()
        .zip(new[head..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if head == old.len() && head == new.len() {
        return Vec::new();
    }
    vec![SemanticTokensEdit {
        start: (head * 5) as u32,
        delete_count: ((old.len() - head - tail) * 5) as u32,
        data: Some(new[head..new.len() - tail].to_vec()),
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TOKEN_FUNCTION;

    /// Token types of the tokens that start at byte `at` of `source`.
    fn types_at(source: &str, data: &[SemanticToken], at: usize) -> Vec<u32> {
        let want_line = source[..at].matches('\n').count() as u32;
        let want_col = (at - source[..at].rfind('\n').map_or(0, |i| i + 1)) as u32;
        let (mut line, mut col) = (0, 0);
        let mut found = Vec::new();
        for token in data {
            if token.delta_line > 0 {
                line += token.delta_line;
                col = token.delta_start;
            } else {
                col += token.delta_start;
            }
            if (line, col) == (want_line, want_col) {
                found.push(token.token_type);
            }
        }
        found
    }

    #[test]
    fn classes_survive_a_buffer_that_does_not_parse() {
        let good = "fn helper(int n) -> int { return n; }\nfn main() {\n    let x = helper(1);\n}\n";
        let mut tokens = DocumentTokens::default();
        let call = good.find("helper(1)").unwrap();
        let (_, data) = tokens.full(good, 1, None);
        assert_eq!(types_at(good, data, call), vec![TOKEN_FUNCTION]);
        // An unfinished call typed before `let`: the buffer no longer parses.
        let at = good.find("    let").unwrap();
        let typed = "    helper(\n";
        let broken = format!("{}{typed}{}", &good[..at], &good[at..]);
        assert!(parser::Pratt::default().parse(&broken).is_err());
        tokens.edited(at..at, typed.len());
        let (_, data) = tokens.full(&broken, 2, None);
        // The call after the edit is still a function, not a plain variable.
        assert_eq!(types_at(&broken, data, call + typed.len()), vec![TOKEN_FUNCTION]);
    }

    #[test]
    fn same_version_is_computed_once_and_deltas_are_small() {
        let source = "fn a() -> int { return 1; }\nfn b() -> int { return 2; }\n";
        let mut tokens = DocumentTokens::default();
        let (first, data) = tokens.full(source, 1, None);
        let count = data.len();
        let (again, _) = tokens.full(source, 1, None);
        assert_eq!(first, again);
        let edited = "fn a() -> int { return 1; }\nfn bb() -> int { return 2; }\n";
        let at = source.find("b()").unwrap();
        tokens.edited(at..at + 1, 2);
        let Ok((_, edits)) = tokens.delta(edited, 2, None, &first) else {
            panic!("expected a delta");
        };
        assert_eq!(edits.len(), 1);
        assert!(edits[0].data.as_ref().unwrap().len() < count);
        // A stale id gets the full tokens.
        assert!(tokens.delta(edited, 3, None, "nope").is_err());
    }

    #[test]
    fn token_edits_cover_the_changed_middle() {
        let t = |n: u32| SemanticToken {
            delta_line: n,
            delta_start: 0,
            length: 1,
            token_type: 0,
            token_modifiers_bitset: 0,
        };
        let old = vec![t(0), t(1), t(2), t(3)];
        let new = vec![t(0), t(1), t(9), t(3)];
        let edits = token_edits(&old, &new);
        assert_eq!(edits[0].start, 10);
        assert_eq!(edits[0].delete_count, 5);
        assert!(token_edits(&old, &old).is_empty());
        let edits = token_edits(&old, &[]);
        assert_eq!(edits[0].delete_count, 20);
    }

    #[test]
    fn the_range_is_filtered() {
        let source = "fn a() {}\nfn b() {}\n";
        let mut tokens = DocumentTokens::default();
        let all = tokens.full(source, 1, None).1.len();
        let first_line = tokens.range(source, 1, None, 0..9);
        assert!(!first_line.is_empty() && first_line.len() < all);
    }
}

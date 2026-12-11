//! Parses of recent buffer texts, shared by every request on that text.
//!
//! The parser is the largest cost in the server: a hover parsed the buffer
//! three or four times, and the tokens, completion and symbol requests after
//! an edit each parsed it again. A parse is now kept with its text and handed
//! out to every caller that asks for the same text.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::pin::Pin;
use std::rc::Rc;

use parser::{Pratt, ast::Output};
use reporting::Message;

/// Texts kept: the open buffers and a sanitized variant or two.
const KEPT: usize = 8;

/// One text and its parse.
pub(crate) struct Parsed {
    /// Borrows `text`. Declared first, so it is dropped first.
    ast: Result<Output<'static>, Message>,
    text: Pin<Box<str>>,
}

impl Parsed {
    /// The tree, borrowed no longer than this parse is.
    pub(crate) fn ast(&self) -> Result<&Output<'_>, &Message> {
        self.ast.as_ref()
    }

    /// The text the tree's strings point into. Equal to the text asked for,
    /// but another copy: offsets taken by pointer (`name.as_ptr() -
    /// text.as_ptr()`) must use this one.
    pub(crate) fn text(&self) -> &str {
        &self.text
    }
}

thread_local! {
    static RECENT: RefCell<VecDeque<Rc<Parsed>>> = const { RefCell::new(VecDeque::new()) };
}

/// The parse of `text`, from the recent ones when it was parsed before.
pub(crate) fn parse(text: &str) -> Rc<Parsed> {
    if let Some(found) = RECENT.with_borrow_mut(|recent| {
        let at = recent.iter().position(|parsed| &*parsed.text == text)?;
        let parsed = recent.remove(at)?;
        recent.push_front(parsed.clone());
        Some(parsed)
    }) {
        return found;
    }
    let text: Pin<Box<str>> = Pin::from(Box::<str>::from(text));
    let ast = Pratt::default().parse(&text);
    // SAFETY: `ast` borrows the pinned heap text, which never moves and is
    // dropped after `ast` (field order). `ast()` hands the tree out only for
    // as long as the `Parsed` is borrowed.
    let ast = unsafe { std::mem::transmute::<Result<Output<'_>, Message>, Result<Output<'static>, Message>>(ast) };
    let parsed = Rc::new(Parsed { ast, text });
    RECENT.with_borrow_mut(|recent| {
        recent.push_front(parsed.clone());
        recent.truncate(KEPT);
    });
    parsed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_text_is_parsed_once() {
        let first = parse("fn main() {}\n");
        let again = parse(&String::from("fn main() {}\n"));
        assert!(Rc::ptr_eq(&first, &again));
        assert!(first.ast().is_ok());
        assert!(parse("fn main( {").ast().is_err());
    }

    #[test]
    fn a_parse_outlives_its_eviction() {
        let kept = parse("fn kept() {}\n");
        for n in 0..KEPT * 2 {
            let _ = parse(&format!("fn f{n}() {{}}\n"));
        }
        let (_, root) = kept.ast().expect("parses");
        assert!(format!("{root:?}").contains("kept"));
    }
}

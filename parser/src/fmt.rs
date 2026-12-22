//! Source pretty-printer for coil `.coil` files.
//!
//! Comments are parser trivia, so the formatter reads them from
//! [`crate::comments::collect`] and reattaches them by byte position:
//! a comment on its own line leads the next item, a comment after code on
//! the same line trails it. Single blank lines between items are kept.
//! `///` docs are part of the AST and are emitted with their declaration.

use crate::ast::{
    AdjustOp, AssignOp, Attribute, QuotePart, EnumConstructPayload, EnumVariantPayload, Expression,
    ExternFunction, ExternStructDecl, FieldModifier, FnTypeSpelling, LetPattern, Output, Pattern, PatternField,
    PatternPayload, RecordFieldDecl,
    RecordFieldValue, TypeParam, Visibility, WhereConstraint,
};
use crate::comments::{self, Comment};
use crate::Pratt;
use chumsky::span::SimpleSpan;
use reporting::Message;

const INDENT: &str = "    ";
/// Soft line-wrap budget (characters from start of line).
const MAX_WIDTH: usize = 100;

pub fn format_source(src: &str) -> Result<String, Message> {
    let ast = Pratt::default().parse(src)?;
    let comments = comments::collect(src);
    let expected = comments.len();
    let mut f = Formatter::new(src, comments);
    f.fmt_expression(ast.1.as_ref());
    f.flush_comments(usize::MAX);
    let out = restore_int_spellings(src, f.finish());
    // Never hand back code that lost a comment or no longer parses.
    let kept = comments::collect(&out).len();
    let reparse = Pratt::default().parse(&out).err();
    if kept != expected || reparse.is_some() {
        let why = match reparse {
            Some(err) => {
                let line = out[..err.range().start.min(out.len())].matches('\n').count() + 1;
                format!("output line {line} does not parse: {}", err.message())
            }
            None => format!("{expected} comments became {kept}"),
        };
        return Err(Message::error(
            reporting::ErrorCode::ParseError,
            format!("coil fmt bug, file left unchanged: {why}"),
            0..0,
        ));
    }
    Ok(out)
}

/// Format a source range while preserving the formatter's whole-file parse
/// guarantees. The current formatter returns the complete formatted document;
/// callers can diff it against the requested range.
pub fn format_range(src: &str, _range: std::ops::Range<usize>) -> Result<String, Message> {
    format_source(src)
}

/// Format an AST without its source text (no comments, no blank-line
/// preservation). Prefer [`format_source`].
pub fn format_program(expr: &Expression<'_>) -> String {
    format_program_noted(expr, Vec::new())
}

/// [`format_program`] with a `//` comment line before some top-level
/// items: `notes[i]` leads item `i` of the program (`coil dissect --expand`
/// names the macro or `comptime` block an item came from).
pub fn format_program_noted(expr: &Expression<'_>, notes: Vec<Option<String>>) -> String {
    let mut f = Formatter::new("", Vec::new());
    f.item_notes = notes;
    f.fmt_expression(expr);
    f.finish()
}

/// The formatter prints an integer from its value; put back each literal's
/// own spelling (`0xff`, `1_000`, #1849). The output keeps the source's
/// literals in order, so the n-th integer of each is the same literal; when
/// the two lists differ the output stays decimal.
fn restore_int_spellings(src: &str, out: String) -> String {
    let theirs = int_tokens(src);
    if theirs.iter().all(|r| src[r.clone()].bytes().all(|b| b.is_ascii_digit())) {
        return out;
    }
    let ours = int_tokens(&out);
    let same = ours.len() == theirs.len()
        && ours.iter().zip(&theirs).all(|(o, t)| {
            let value = crate::int_literal_value(&src[t.clone()]);
            value.is_some() && value == crate::int_literal_value(&out[o.clone()])
        });
    if !same {
        return out;
    }
    let mut restored = String::with_capacity(out.len());
    let mut last = 0;
    for (o, t) in ours.iter().zip(&theirs) {
        restored.push_str(&out[last..o.start]);
        restored.push_str(&src[t.clone()]);
        last = o.end;
    }
    restored.push_str(&out[last..]);
    restored
}

/// Byte ranges of the integer literals in `text`, outside comments and
/// strings. A float (`1.5`) is not one; a tuple index (`t.0`) is, on both
/// sides alike.
fn int_tokens(text: &str) -> Vec<std::ops::Range<usize>> {
    let comments = comments::collect(text);
    let bytes = text.as_bytes();
    let mut next_comment = comments.iter().peekable();
    let mut found = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while next_comment.peek().is_some_and(|c| c.span.end <= i) {
            next_comment.next();
        }
        if let Some(c) = next_comment.peek()
            && c.span.start == i
        {
            i = c.span.end;
            continue;
        }
        let b = bytes[i];
        if b == b'"' {
            i += 1;
            while i < bytes.len() && bytes[i] != b'"' {
                i += if bytes[i] == b'\\' { 2 } else { 1 };
            }
            i += 1;
        } else if b == b'/' && bytes[i..].starts_with(b"///") {
            i = text[i..].find('\n').map_or(text.len(), |n| i + n);
        } else if b.is_ascii_alphabetic() || b == b'_' {
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
        } else if b.is_ascii_digit() {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            } else {
                found.push(start..i);
            }
        } else {
            i += 1;
        }
    }
    found
}

struct Formatter<'s> {
    indent: usize,
    out: String,
    /// When true, never insert soft wraps (used to measure flat width).
    flat: bool,
    src: &'s str,
    comments: Vec<Comment<'s>>,
    /// First comment not yet emitted.
    next_comment: usize,
    /// End of the last source element emitted (blank-line detection).
    last_end: usize,
    /// Inside a type annotation (`[T; N]` vs the array literal `[a, b]`).
    type_ctx: bool,
    /// Scratch formatter from [`Self::measure`]: patterns measure flat, so a
    /// broken pattern does not change how the code around it is laid out.
    measuring: bool,
    /// Columns the line still gets after the construct being laid out (a
    /// statement's `;`), counted by [`Self::fits_flat`] (#1795).
    trailing: usize,
    /// See [`format_program_noted`].
    item_notes: Vec<Option<String>>,
}

impl<'s> Formatter<'s> {
    fn new(src: &'s str, comments: Vec<Comment<'s>>) -> Self {
        Self {
            indent: 0,
            out: String::new(),
            flat: false,
            src,
            comments,
            next_comment: 0,
            last_end: 0,
            type_ctx: false,
            measuring: false,
            trailing: 0,
            item_notes: Vec::new(),
        }
    }

    /// Scratch formatter for measuring flat width. It has no comments, so
    /// callers must not choose a flat layout that spans pending comments
    /// (see [`Self::has_comment_in`]).
    fn measure(indent: usize) -> Formatter<'static> {
        Formatter {
            indent,
            flat: true,
            measuring: true,
            ..Formatter::new("", Vec::new())
        }
    }

    fn finish(mut self) -> String {
        while self.out.ends_with("\n\n") {
            self.out.pop();
        }
        if !self.out.ends_with('\n') {
            self.out.push('\n');
        }
        self.out
    }

    // ---- comments and blank lines -------------------------------------

    /// Comments are sorted and disjoint, so both starts and ends are sorted.
    fn comment_starting_at(&self, pos: usize) -> Option<&Comment<'s>> {
        let i = self.comments.binary_search_by_key(&pos, |c| c.span.start).ok()?;
        self.comments.get(i)
    }

    fn comment_ending_at(&self, pos: usize) -> Option<&Comment<'s>> {
        let i = self.comments.binary_search_by_key(&pos, |c| c.span.end).ok()?;
        self.comments.get(i)
    }

    fn pending(&self) -> Option<&Comment<'s>> {
        self.comments.get(self.next_comment)
    }

    /// First byte of real code in `span`: node spans can start or end with
    /// the whitespace and comments the parser skipped as padding.
    fn content_start(&self, span: SimpleSpan) -> usize {
        let bytes = self.src.as_bytes();
        let mut pos = span.start.min(bytes.len());
        loop {
            while pos < span.end && bytes.get(pos).is_some_and(u8::is_ascii_whitespace) {
                pos += 1;
            }
            match self.comment_starting_at(pos) {
                Some(c) if pos < span.end => pos = c.span.end,
                _ => return pos,
            }
        }
    }

    /// End of real code in `span` (see [`Self::content_start`]).
    fn content_end(&self, span: SimpleSpan) -> usize {
        let bytes = self.src.as_bytes();
        let mut pos = span.end.min(bytes.len());
        loop {
            while pos > span.start && bytes.get(pos - 1).is_some_and(u8::is_ascii_whitespace) {
                pos -= 1;
            }
            match self.comment_ending_at(pos) {
                Some(c) if pos > span.start => pos = c.span.start,
                _ => return pos,
            }
        }
    }

    /// Byte offset of a `&str` borrowed from the source.
    fn offset_of(&self, text: &str) -> Option<usize> {
        let base = self.src.as_ptr() as usize;
        let ptr = text.as_ptr() as usize;
        (ptr >= base && ptr + text.len() <= base + self.src.len()).then(|| ptr - base)
    }

    /// Position of the `close` delimiter after `from`, skipping whitespace,
    /// comments and a trailing comma.
    fn closing_after(&self, from: usize, close: u8) -> Option<usize> {
        let bytes = self.src.as_bytes();
        let mut pos = from;
        loop {
            match bytes.get(pos) {
                Some(b) if *b == close => return Some(pos),
                Some(b) if b.is_ascii_whitespace() || *b == b',' || *b == b';' => pos += 1,
                Some(_) => pos = self.comment_starting_at(pos)?.span.end,
                None => return None,
            }
        }
    }

    /// Position of the `open` delimiter before `to`, skipping whitespace and
    /// comments.
    fn opening_before(&self, to: usize, open: u8) -> Option<usize> {
        let bytes = self.src.as_bytes();
        let mut pos = to;
        while pos > 0 {
            let b = bytes[pos - 1];
            if b.is_ascii_whitespace() {
                pos -= 1;
            } else if b == open {
                return Some(pos - 1);
            } else {
                pos = self.comment_ending_at(pos)?.span.start;
            }
        }
        None
    }

    /// End of a node, including the closing brace of a bare block (block
    /// spans cover only their statements).
    fn node_end(&self, node: &Output<'_>) -> usize {
        let end = self.content_end(node.0);
        match node.1.as_ref() {
            Expression::Block(_) => self.closing_after(end, b'}').map_or(end, |close| close + 1),
            _ => end,
        }
    }

    fn has_comment_in(&self, start: usize, end: usize) -> bool {
        self.comments[self.next_comment..]
            .iter()
            .any(|c| c.span.start >= start && c.span.start < end)
    }

    /// Whether the output is at the start of a block / list (no blank line
    /// belongs there).
    fn at_open(&self) -> bool {
        let trimmed = self.out.trim_end_matches(' ');
        trimmed.is_empty()
            || trimmed.ends_with("\n\n")
            || trimmed.ends_with("{\n")
            || trimmed.ends_with("(\n")
            || trimmed.ends_with("[\n")
            || trimmed.ends_with("<\n")
    }

    /// Keep one blank line where the source had at least one between the last
    /// emitted element and `start`.
    fn blank_line_before(&mut self, start: usize) {
        let gap = self.src.get(self.last_end..start).unwrap_or("");
        if gap.matches('\n').count() >= 2 && !self.at_open() {
            self.out.push('\n');
        }
    }

    /// Emit every pending comment that starts before `pos`, each on its own
    /// line at the current indent. Call at the start of a line.
    fn leading_comments(&mut self, pos: usize) {
        while let Some(c) = self.pending() {
            if c.span.start >= pos {
                break;
            }
            let (start, end, text) = (c.span.start, c.span.end, c.text);
            if !self.out.is_empty() && !self.out.ends_with('\n') {
                self.out.push('\n');
            }
            self.blank_line_before(start);
            self.write_indent();
            self.push_str(text);
            self.newline();
            self.last_end = end;
            self.next_comment += 1;
        }
    }

    /// Append the comment that follows `end` on the same source line.
    fn trailing_comment(&mut self, end: usize) {
        let Some(c) = self.pending() else {
            return;
        };
        // Same source line, past nothing but separators, and last on its
        // line: `return 1; }, // c` belongs to the arm, not to the statement
        // inside its block, and `a, /* x */ b` to `b`.
        let same_line = c.span.start >= end
            && self
                .src
                .get(end..c.span.start)
                .is_some_and(|gap| gap.chars().all(|ch| matches!(ch, ' ' | '\t' | ',' | ';')))
            && self.src[c.span.end..]
                .split('\n')
                .next()
                .is_some_and(|rest| rest.trim().is_empty());
        if same_line {
            let (end, text) = (c.span.end, c.text);
            self.push_str(" ");
            self.push_str(text);
            self.last_end = end;
            self.next_comment += 1;
        }
    }

    /// Emit all remaining comments before `pos` (end of a body or the file).
    fn flush_comments(&mut self, pos: usize) {
        self.leading_comments(pos);
    }

    /// One element of a multi-line body: leading comments and blank line,
    /// indent, `emit`, trailing comment, newline.
    fn body_item(&mut self, span: SimpleSpan, emit: impl FnOnce(&mut Self)) {
        let start = self.content_start(span);
        let end = self.content_end(span);
        self.leading_comments(start);
        self.blank_line_before(start);
        self.write_indent();
        self.with_trailing(0, emit);
        self.last_end = end.max(self.last_end);
        self.trailing_comment(end);
        self.newline();
    }

    /// Comments between the last body element and its closing delimiter.
    fn body_close(&mut self, last: Option<SimpleSpan>, close: u8) {
        if let Some(last) = last
            && let Some(pos) = self.closing_after(self.content_end(last), close)
        {
            self.leading_comments(pos);
        }
    }

    fn push_str(&mut self, s: &str) {
        self.out.push_str(s);
    }

    fn newline(&mut self) {
        self.out.push('\n');
    }

    fn write_indent(&mut self) {
        for _ in 0..self.indent {
            self.out.push_str(INDENT);
        }
    }

    fn current_col(&self) -> usize {
        match self.out.rfind('\n') {
            Some(i) => self.out.len() - i - 1,
            None => self.out.len(),
        }
    }

    fn pad_to_col(&mut self, col: usize) {
        let cur = self.current_col();
        if col > cur {
            for _ in 0..(col - cur) {
                self.out.push(' ');
            }
        }
    }

    fn with_indent(&mut self, f: impl FnOnce(&mut Self)) {
        self.indent += 1;
        f(self);
        self.indent -= 1;
    }

    /// Render `expr` with soft wraps disabled (single-line preference).
    fn render_flat(&self, expr: &Expression<'_>) -> String {
        let mut f = Formatter::measure(self.indent);
        f.fmt_expression(expr);
        f.out
    }

    fn fits_flat(&self, flat: &str) -> bool {
        // A flat form that holds a block (`f(fn () { … })`) ends on a line of
        // its own; the trailing columns land there, not on this line.
        let trailing = if flat.contains('\n') { 0 } else { self.trailing };
        self.flat
            || self.current_col().saturating_add(flat.len()).saturating_add(trailing) <= MAX_WIDTH
    }

    /// Lay out `f` with `cols` columns still to follow on its last line.
    fn with_trailing(&mut self, cols: usize, f: impl FnOnce(&mut Self)) {
        let was = std::mem::replace(&mut self.trailing, cols);
        f(self);
        self.trailing = was;
    }

    /// A type annotation.
    fn fmt_type(&mut self, ty: &Output<'_>) {
        let was = std::mem::replace(&mut self.type_ctx, true);
        self.fmt_output(ty);
        self.type_ctx = was;
    }

    /// An expression in a slot that holds a whole expression (initializer,
    /// return value, argument, element): outer parens are redundant.
    fn fmt_value(&mut self, value: &Output<'_>) {
        self.fmt_output(strip_groups(value));
    }

    /// `if` / `while` / `match` heads: outer parens are redundant unless the
    /// inner expression is a `{` record, which would read as the body.
    fn fmt_condition(&mut self, cond: &Output<'_>) {
        let inner = strip_groups(cond);
        if matches!(inner.1.as_ref(), Expression::Dict(_)) {
            self.fmt_output(cond);
        } else {
            self.fmt_output(inner);
        }
    }

    fn fmt_output(&mut self, output: &Output<'_>) {
        self.fmt_expression(output.1.as_ref());
    }

    /// Comma-separated list inside `open`/`close`, soft-wrapping with trailing commas.
    ///
    /// - Flat when the whole list fits in [`MAX_WIDTH`].
    /// - Broken form puts each item on its own indented line with a trailing `,`
    ///   (including after the last item) for cleaner diffs.
    /// - `single_item_trailing`: always keep a trailing comma when there is exactly
    ///   one item (needed for 1-tuples: `(x,)`).
    fn fmt_delimited_outputs(
        &mut self,
        open: &str,
        close: &str,
        items: &[Output<'_>],
        single_item_trailing: bool,
    ) {
        self.fmt_delimited_outputs_before(open, close, items, single_item_trailing, "");
    }

    /// [`Self::fmt_delimited_outputs`] for a list that `rest` follows on the
    /// same line (a signature's `-> Ret {`): flat only when both fit.
    fn fmt_delimited_outputs_before(
        &mut self,
        open: &str,
        close: &str,
        items: &[Output<'_>],
        single_item_trailing: bool,
        rest: &str,
    ) {
        if items.is_empty() {
            self.push_str(open);
            self.push_str(close);
            return;
        }

        let flat = {
            let mut f = Formatter::measure(self.indent);
            f.push_str(open);
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    f.push_str(", ");
                }
                f.fmt_value(item);
            }
            if single_item_trailing && items.len() == 1 {
                f.push_str(",");
            }
            f.push_str(close);
            f.push_str(rest);
            f.out
        };

        let has_docs = items.iter().any(|item| {
            matches!(
                item.1.as_ref(),
                Expression::Argument { docs, .. } if !docs.is_empty()
            )
        });
        let first = self.content_start(items[0].0);
        let close_at = self
            .closing_after(self.content_end(items[items.len() - 1].0), close.as_bytes()[0])
            .unwrap_or(first);
        let has_comments = self.has_comment_in(first, close_at);

        if !has_docs && !has_comments && self.fits_flat(&flat) {
            self.push_str(open);
            let was = self.flat;
            self.flat = true;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    self.push_str(", ");
                }
                self.fmt_value(item);
            }
            if single_item_trailing && items.len() == 1 {
                self.push_str(",");
            }
            self.flat = was;
            self.push_str(close);
            return;
        }

        self.push_str(open);
        self.newline();
        if !has_comments && !has_docs && items.iter().all(|item| is_short_literal(item.1.as_ref())) {
            // Many short literals (`[0, 1, 2, …]`): fill lines instead of one
            // item per line.
            self.with_indent(|f| {
                f.write_indent();
                for (i, item) in items.iter().enumerate() {
                    let text = f.render_flat(strip_groups(item).1.as_ref());
                    if i > 0 {
                        if f.current_col() + 1 + text.len() + 1 > MAX_WIDTH {
                            f.newline();
                            f.write_indent();
                        } else {
                            f.push_str(" ");
                        }
                    }
                    f.push_str(&text);
                    f.push_str(",");
                }
                f.newline();
            });
            self.write_indent();
            self.push_str(close);
            return;
        }
        self.with_indent(|f| {
            for item in items {
                f.body_item(item.0, |f| {
                    f.fmt_value(item);
                    f.push_str(",");
                });
            }
            f.body_close(items.last().map(|i| i.0), close.as_bytes()[0]);
        });
        self.write_indent();
        self.push_str(close);
    }

    fn fmt_delimited_strings(
        &mut self,
        open: &str,
        close: &str,
        items: &[String],
        single_item_trailing: bool,
    ) {
        if items.is_empty() {
            self.push_str(open);
            self.push_str(close);
            return;
        }
        let mut flat = String::from(open);
        for (i, item) in items.iter().enumerate() {
            if i > 0 {
                flat.push_str(", ");
            }
            flat.push_str(item);
        }
        if single_item_trailing && items.len() == 1 {
            flat.push(',');
        }
        flat.push_str(close);
        if self.fits_flat(&flat) {
            self.push_str(&flat);
            return;
        }
        self.push_str(open);
        self.newline();
        self.with_indent(|f| {
            for item in items {
                f.write_indent();
                f.push_str(item);
                f.push_str(",");
                f.newline();
            }
        });
        self.write_indent();
        self.push_str(close);
    }

    fn fmt_record_list(&mut self, items: &[RecordFieldValue<'_>]) {
        if items.is_empty() {
            self.push_str("{}");
            return;
        }
        let flat = {
            let mut f = Formatter::measure(self.indent);
            f.push_str("{ ");
            for (i, field) in items.iter().enumerate() {
                if i > 0 {
                    f.push_str(", ");
                }
                f.push_str(field.name);
                f.push_str(": ");
                f.fmt_output(&field.value);
            }
            f.push_str(" }");
            f.out
        };
        let spans: Vec<SimpleSpan> = items
            .iter()
            .map(|field| self.field_span(field.name, field.value.0))
            .collect();
        let has_comments = self.has_comment_in(
            self.content_start(spans[0]),
            self.closing_after(self.content_end(spans[spans.len() - 1]), b'}')
                .unwrap_or(0),
        );
        if !has_comments && self.fits_flat(&flat) {
            self.push_str("{ ");
            let was = self.flat;
            self.flat = true;
            for (i, field) in items.iter().enumerate() {
                if i > 0 {
                    self.push_str(", ");
                }
                self.push_str(field.name);
                self.push_str(": ");
                self.fmt_output(&field.value);
            }
            self.flat = was;
            self.push_str(" }");
            return;
        }
        self.push_str("{");
        self.newline();
        self.with_indent(|f| {
            for (field, span) in items.iter().zip(&spans) {
                f.body_item(*span, |f| {
                    f.push_str(field.name);
                    f.push_str(": ");
                    f.fmt_output(&field.value);
                    f.push_str(",");
                });
            }
            f.body_close(spans.last().copied(), b'}');
        });
        self.write_indent();
        self.push_str("}");
    }

    /// Span of `name: value` from the name's source slice (falls back to the
    /// value alone for synthetic names).
    fn field_span(&self, name: &str, value: SimpleSpan) -> SimpleSpan {
        let start = self.offset_of(name).map_or(value.start, |o| o.min(value.start));
        SimpleSpan::from(start..value.end)
    }

    /// Class / enum-style body: always multiline when non-empty, trailing commas.
    fn fmt_comma_body(&mut self, items: &[Output<'_>]) {
        if items.is_empty() {
            self.push_str(" {}");
            return;
        }
        self.push_str(" {");
        self.newline();
        self.with_indent(|f| {
            for item in items {
                f.body_item(item.0, |f| {
                    f.fmt_expression(item.1.as_ref());
                    f.push_str(",");
                });
            }
            f.body_close(items.last().map(|i| i.0), b'}');
        });
        self.write_indent();
        self.push_str("}");
    }

    fn fmt_paren_arg_list(&mut self, args: &Output<'_>) {
        self.fmt_paren_arg_list_before(args, "");
    }

    /// A parameter list that `rest` follows on the same line.
    fn fmt_paren_arg_list_before(&mut self, args: &Output<'_>, rest: &str) {
        match args.1.as_ref() {
            Expression::Fragment(items) => {
                self.fmt_delimited_outputs_before("(", ")", items, false, rest);
            }
            other => {
                self.push_str("(");
                self.fmt_expression(other);
                self.push_str(")");
            }
        }
    }

    fn fmt_expression(&mut self, expr: &Expression<'_>) {
        // Walks recurse through here once per level of the tree.
        common::deep_stack(|| self.fmt_expression_level(expr))
    }

    fn fmt_expression_level(&mut self, expr: &Expression<'_>) {
        match expr {
            Expression::Integer(n) => self.push_str(&n.to_string()),
            // Display never uses an exponent, which Coil cannot parse
            // (`{:?}` writes `1e16`, #1142); keep a fraction so it stays a float.
            Expression::Float(n) => {
                let mut text = format!("{n}");
                if n.is_finite() && !text.contains('.') {
                    text.push_str(".0");
                }
                self.push_str(&text)
            }
            Expression::Bool(b) => self.push_str(if *b { "true" } else { "false" }),
            Expression::String(s) => {
                self.push_str("\"");
                self.push_str(s);
                self.push_str("\"");
            }
            Expression::Identifier(id) => self.push_str(id),
            Expression::Type(n) => self.push_str(n),
            Expression::Break => self.push_str("break"),
            Expression::Continue => self.push_str("continue"),
            Expression::Noop(n) => {
                self.push_str("@{ ");
                self.fmt_output(n);
                self.push_str(" }@");
            }
            Expression::Default(name) => self.push_str(name),
            Expression::Module(name, _) => {
                self.push_str("mod ");
                self.push_str(name);
                self.push_str(";");
            }

            Expression::Expr(inner) | Expression::ImplicitReturn(inner) => self.fmt_output(inner),
            // Parens around an atom never change the parse.
            Expression::Group(g) if is_atom(strip_groups(g).1.as_ref()) => {
                self.fmt_output(strip_groups(g))
            }
            Expression::Group(g) => {
                self.push_str("(");
                self.fmt_output(g);
                self.push_str(")");
            }
            Expression::ExprStatement(e) => {
                // A statement `match` ends at its `}`; no `;`.
                let semi = !matches!(strip_groups(e).1.as_ref(), Expression::Match { .. });
                self.with_trailing(usize::from(semi), |f| f.fmt_value(e));
                if semi {
                    self.push_str(";");
                }
            }
            Expression::Statement(s) => self.fmt_statement_line(s),

            Expression::Fragment(items) => self.fmt_fragment(items),
            Expression::Block(items) => self.fmt_block_braced(items),
            Expression::Program(items) => self.fmt_program(items),

            Expression::If(branches) => self.fmt_if(branches),
            Expression::ComptimeIf(branches) => {
                self.push_str("comptime ");
                self.fmt_if(branches);
            }
            Expression::Branch(cond, body) => {
                if let Some(c) = cond {
                    self.push_str("if ");
                    self.fmt_condition(c);
                    self.push_str(" ");
                } else {
                    self.push_str("else ");
                }
                self.fmt_block_or_inline(body);
            }

            Expression::Return(e) => {
                self.push_str("return");
                if !is_bare_return(e.1.as_ref()) {
                    self.push_str(" ");
                    self.fmt_value(e);
                }
            }
            Expression::Raise(inner) => {
                self.push_str("raise ");
                self.fmt_output(inner);
            }
            Expression::Panic(inner) => {
                self.push_str("panic ");
                self.fmt_output(inner);
            }
            Expression::Yield(inner) => {
                self.push_str("yield ");
                self.fmt_output(inner);
            }
            Expression::YieldFrom(inner) => {
                self.push_str("yield from ");
                self.fmt_output(inner);
            }
            Expression::Resume(target, arg) => {
                self.push_str("resume ");
                self.fmt_output(target);
                if let Some(a) = arg {
                    self.push_str(" with ");
                    self.fmt_output(a);
                }
            }

            Expression::Negate(n) => self.fmt_prefix("-", |f| f.fmt_operand(n, PREC_UNARY)),
            Expression::Positive(n) => self.fmt_prefix("+", |f| f.fmt_operand(n, PREC_UNARY)),
            Expression::Not(n) => {
                self.push_str("~");
                self.fmt_operand(n, PREC_UNARY);
            }
            Expression::LogicalNot(n) => {
                self.push_str("!");
                self.fmt_operand(n, PREC_UNARY);
            }
            Expression::Try(inner) => {
                self.fmt_output(inner);
                self.push_str("?");
            }
            Expression::Readonly(inner) => {
                self.push_str("readonly ");
                // `readonly` qualifies one type atom: a function type keeps
                // its parens, `readonly (int -> int)`.
                let fn_type = matches!(
                    inner.1.as_ref(),
                    Expression::TypeFn { spelling: FnTypeSpelling::Arrow, .. } | Expression::Forall { .. }
                );
                if fn_type {
                    self.push_str("(");
                    self.fmt_output(inner);
                    self.push_str(")");
                } else {
                    self.fmt_operand(inner, PREC_UNARY);
                }
            }
            Expression::TypeOf(inner) => {
                // A unary prefix (#1773): `typeof x == "T"` compares the name.
                self.push_str("typeof ");
                self.fmt_operand(inner, PREC_UNARY);
            }
            Expression::Comptime(inner) => {
                self.push_str("comptime ");
                self.fmt_operand(inner, PREC_UNARY);
            }

            Expression::And(lhs, rhs) => self.fmt_logic_chain(expr, lhs, rhs, "&&"),
            Expression::Or(lhs, rhs) => self.fmt_logic_chain(expr, lhs, rhs, "||"),
            Expression::Coalesce(lhs, rhs) => self.fmt_logic_chain(expr, lhs, rhs, "??"),

            Expression::Add(lhs, rhs)
            | Expression::Sub(lhs, rhs)
            | Expression::Mul(lhs, rhs)
            | Expression::Div(lhs, rhs)
            | Expression::Mod(lhs, rhs)
            | Expression::Pow(lhs, rhs)
            | Expression::Shl(lhs, rhs)
            | Expression::Shr(lhs, rhs)
            | Expression::Xor(lhs, rhs)
            | Expression::BitAnd(lhs, rhs)
            | Expression::BitOr(lhs, rhs)
            | Expression::Eq(lhs, rhs)
            | Expression::Neq(lhs, rhs)
            | Expression::Le(lhs, rhs)
            | Expression::Gt(lhs, rhs)
            | Expression::Leq(lhs, rhs)
            | Expression::Geq(lhs, rhs) => {
                // `**` associates right, every other binary operator left
                // (mirrors the parser's operator table).
                let prec = expr_prec(expr);
                let left_assoc = !matches!(expr, Expression::Pow(..));
                if left_assoc && !self.flat {
                    // Only a long single-line chain wraps; one ending in a
                    // block (`acc + match x { … }`) keeps its inline shape.
                    let flat = self.render_flat(expr);
                    if !flat.contains('\n') && !self.fits_flat(&flat) {
                        self.fmt_binary_chain(expr, prec);
                        return;
                    }
                }
                let (lhs_min, rhs_min) = if left_assoc { (prec, prec + 1) } else { (prec + 1, prec) };
                self.fmt_operand(lhs, lhs_min);
                self.push_str(" ");
                self.push_str(binary_op(expr));
                self.push_str(" ");
                self.fmt_operand(rhs, rhs_min);
            }
            Expression::Cast(expr, ty) => {
                self.fmt_operand(expr, PREC_CAST);
                self.push_str(" as ");
                self.fmt_type(ty);
            }
            Expression::CompoundAssign(lhs, op, rhs) => {
                self.fmt_output(lhs);
                self.push_str(" ");
                self.push_str(compound_op(*op));
                self.push_str(" ");
                self.fmt_output(rhs);
            }
            Expression::Adjust { op, prefix, target } => {
                let sym = match op {
                    AdjustOp::Inc => "++",
                    AdjustOp::Dec => "--",
                };
                if *prefix {
                    self.fmt_prefix(sym, |f| f.fmt_output(target));
                } else {
                    self.fmt_output(target);
                    self.push_str(sym);
                }
            }
            Expression::Range {
                start,
                end,
                inclusive,
            } => {
                self.fmt_output(start);
                if *inclusive {
                    self.push_str("..=");
                } else {
                    self.push_str("..");
                }
                self.fmt_output(end);
            }
            Expression::Assignment(lhs, rhs) => {
                self.fmt_output(lhs);
                self.push_str(" = ");
                self.fmt_value(rhs);
            }

            // `[T; N]` in a type position shares the value array node.
            Expression::Array(items) if self.type_ctx && items.len() == 2 => {
                self.push_str("[");
                self.fmt_output(&items[0]);
                self.push_str("; ");
                self.fmt_output(&items[1]);
                self.push_str("]");
            }
            Expression::Array(items) => {
                self.fmt_delimited_outputs("[", "]", items, false);
            }
            Expression::Tuple(items) => {
                self.fmt_delimited_outputs("(", ")", items, items.len() == 1);
            }
            Expression::Dict(items) => self.fmt_record_list(items),
            Expression::Index(target, index) => {
                self.fmt_output(target);
                self.push_str("[");
                if let Some(idx) = index {
                    self.fmt_output(idx);
                }
                self.push_str("]");
            }
            Expression::Access(_, _)
            | Expression::OptionalAccess(_, _)
            | Expression::Call { .. } => {
                if let Some(parts) = collect_member_chain(expr) {
                    self.fmt_member_chain(&parts);
                } else {
                    self.fmt_member_or_call_atom(expr);
                }
            }
            Expression::QualifiedAccess { owner, member } => {
                self.push_str(owner);
                self.push_str("::");
                // `m::f()` parses as `Call`, which prints its own parens.
                self.push_str(member);
            }
            Expression::Member(inner) => self.fmt_output(inner),

            Expression::NamedArg(name, value) => {
                self.push_str(name);
                self.push_str(": ");
                self.fmt_output(value);
            }
            Expression::Spread(inner) => {
                self.push_str("...");
                self.fmt_output(inner);
            }
            Expression::Argument {
                docs,
                ty,
                name,
                is_rest,
            } => {
                self.fmt_docs(docs);
                if *is_rest {
                    match ty {
                        None => {
                            self.push_str("... ");
                            self.push_str(name);
                        }
                        Some(t) => {
                            self.fmt_type(t);
                            self.push_str("... ");
                            self.push_str(name);
                        }
                    }
                } else {
                    self.fmt_type(ty.as_ref().expect("fixed param"));
                    // Unnamed `fn(int) -> R` type parameter.
                    if !name.is_empty() {
                        self.push_str(" ");
                        self.push_str(name);
                    }
                }
            }

            Expression::Instantiate(class, args) => {
                self.push_str("new ");
                self.fmt_output(class);
                self.fmt_delimited_outputs("(", ")", args.as_deref().unwrap_or(&[]), false);
            }

            Expression::Done(handle) => {
                self.push_str("done(");
                self.fmt_output(handle);
                self.push_str(")");
            }

            Expression::Use { path, name, alias, public, written } => {
                let (path, name, alias) =
                    written.as_deref().map_or((path, name, alias), |(p, n, a)| (p, n, a));
                self.fmt_use(*public, path, name, alias.as_ref());
            }

            Expression::Variable(name, ty) => {
                self.push_str("let ");
                self.push_str(name);
                if let Some(t) = ty {
                    self.push_str(": ");
                    self.fmt_type(t);
                }
            }
            Expression::Constant(name, ty, docs, attrs) => {
                self.fmt_docs(docs);
                self.fmt_member_attrs(attrs);
                self.push_str("const ");
                self.fmt_output(name);
                if let Some(t) = ty {
                    self.push_str(": ");
                    self.fmt_type(t);
                }
            }
            Expression::LetDestructure { pattern, rhs } => {
                self.push_str("let ");
                self.fmt_let_pattern(pattern);
                self.push_str(" = ");
                self.fmt_value(rhs);
            }
            Expression::StaticDecl {
                docs,
                attrs,
                is_const,
                name,
                ty,
                init,
                ..
            } => {
                self.fmt_docs(docs);
                self.fmt_attrs(attrs);
                // `static const` is spelled `const` (#1558): a module
                // `const` that does not fold is set once at startup.
                if *is_const {
                    self.push_str("const ");
                } else {
                    self.push_str("static let ");
                }
                self.push_str(name);
                if let Some(t) = ty {
                    self.push_str(": ");
                    self.fmt_type(t);
                }
                self.push_str(" = ");
                self.with_trailing(1, |f| f.fmt_value(init));
                self.push_str(";");
            }

            Expression::Defer { captures, borrows, body } => {
                self.push_str("defer");
                if !captures.is_empty() {
                    self.push_str(" use (");
                    for (i, c) in captures.iter().enumerate() {
                        if i > 0 {
                            self.push_str(", ");
                        }
                        if borrows.contains(c) {
                            self.push_str("mut ");
                        }
                        self.push_str(c);
                    }
                    self.push_str(")");
                }
                self.push_str(" ");
                self.fmt_block_or_inline(body);
            }

            Expression::Region { attrs, body } => {
                for attr in attrs {
                    self.push_str(&attr.to_string());
                    self.newline();
                    self.write_indent();
                }
                self.push_str("region ");
                self.fmt_block_or_inline(body);
            }

            Expression::Function { .. } => self.fmt_function_expr(expr, true),

            Expression::Loop {
                identifier,
                pattern,
                iterable,
                body,
                contracts,
            } => {
                // `for mut x in xs` is kept as `for x in mut xs`.
                let (borrow, iterable) = match iterable.1.as_ref() {
                    Expression::Call { name, args: Some(args) }
                        if (identifier.is_some() || pattern.is_some())
                            && matches!(name.1.as_ref(), Expression::Identifier("__mut"))
                            && args.len() == 1 =>
                    {
                        (true, &args[0])
                    }
                    _ => (false, iterable),
                };
                let head = if borrow { "for mut " } else { "for " };
                if let Some(ident) = identifier {
                    self.push_str(head);
                    self.fmt_output(ident);
                    self.push_str(" in ");
                } else if let Some(pat) = pattern {
                    self.push_str(head);
                    self.fmt_let_pattern(pat);
                    self.push_str(" in ");
                } else {
                    self.push_str("while ");
                }
                self.fmt_condition(iterable);
                self.fmt_contracts(contracts);
                self.fmt_block_or_inline(body);
            }

            Expression::IfLet {
                scrutinee,
                then_arm,
                else_arm,
            } => {
                self.push_str("if let ");
                self.fmt_pattern(&then_arm.pattern);
                self.push_str(" = ");
                self.fmt_condition(scrutinee);
                self.push_str(" ");
                self.fmt_block_or_inline(&then_arm.body);
                if !matches!(else_arm.body.1.as_ref(), Expression::Block(items) if items.is_empty())
                {
                    self.push_str(" else ");
                    match else_arm.body.1.as_ref() {
                        Expression::IfLet { .. } | Expression::If(_) => {
                            self.fmt_output(&else_arm.body);
                        }
                        _ => self.fmt_block_or_inline(&else_arm.body),
                    }
                }
            }

            Expression::WhileLet {
                scrutinee,
                then_arm,
                ..
            } => {
                self.push_str("while let ");
                self.fmt_pattern(&then_arm.pattern);
                self.push_str(" = ");
                self.fmt_condition(scrutinee);
                self.push_str(" ");
                self.fmt_block_or_inline(&then_arm.body);
            }

            Expression::Match { scrutinee, arms } => {
                self.push_str("match ");
                self.fmt_condition(scrutinee);
                self.push_str(" {");
                self.newline();
                let spans: Vec<SimpleSpan> = arms
                    .iter()
                    .map(|arm| SimpleSpan::from(arm.pattern.0.start..self.node_end(&arm.body)))
                    .collect();
                self.with_indent(|f| {
                    for (arm, span) in arms.iter().zip(&spans) {
                        f.body_item(*span, |f| {
                            f.fmt_pattern(&arm.pattern);
                            f.push_str(" => ");
                            f.fmt_match_arm_body(&arm.body);
                            f.push_str(",");
                        });
                    }
                    f.body_close(spans.last().copied(), b'}');
                });
                self.write_indent();
                self.push_str("}");
            }

            Expression::Construct {
                enum_name,
                variant_name,
                fields,
            } => {
                self.push_str(enum_name);
                self.push_str("::");
                self.push_str(variant_name);
                self.fmt_construct_payload(fields);
            }

            Expression::Lambda {
                args,
                captures,
                borrows,
                body,
            } => {
                self.push_str("fn ");
                self.fmt_paren_arg_list(args);
                if !captures.is_empty() {
                    let caps: Vec<String> = captures
                        .iter()
                        .map(|c| if borrows.contains(c) { format!("mut {c}") } else { (*c).to_string() })
                        .collect();
                    self.push_str(" use ");
                    self.fmt_delimited_strings("(", ")", &caps, false);
                }
                match body.1.as_ref() {
                    Expression::Block(_) => {
                        self.push_str(" ");
                        self.fmt_block_or_inline(body);
                    }
                    _ => {
                        self.push_str(" => ");
                        self.fmt_output(body);
                    }
                }
            }

            Expression::TypeAlias {
                docs,
                name,
                type_params,
                ty,
            } => {
                self.fmt_docs(docs);
                self.push_str("type ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.push_str(" = ");
                self.with_trailing(1, |f| f.fmt_type(ty));
                self.push_str(";");
            }
            Expression::TypeApp { name, args } => {
                self.push_str(name);
                self.fmt_delimited_outputs("<", ">", args, false);
            }
            Expression::TypeProjection { owner, name, args } => {
                self.push_str(owner);
                self.push_str("::");
                self.push_str(name);
                if !args.is_empty() {
                    self.fmt_delimited_outputs("<", ">", args, false);
                }
            }
            Expression::TypeFn { params, ret, spelling: FnTypeSpelling::Arrow } => {
                // `->` is right-associative and a `fn(..) -> R` return
                // swallows a trailing arrow, so a function-typed domain
                // keeps its parens: `(int -> int) -> int`.
                let group = matches!(params.1.as_ref(), Expression::TypeFn { .. } | Expression::Forall { .. });
                if group {
                    self.push_str("(");
                }
                self.fmt_output(params);
                if group {
                    self.push_str(")");
                }
                self.push_str(" -> ");
                self.fmt_output(ret);
            }
            Expression::TypeFn { params, ret, spelling: FnTypeSpelling::Fn } => {
                self.push_str("fn");
                self.fmt_paren_arg_list(params);
                self.push_str(" -> ");
                self.fmt_output(ret);
            }
            Expression::TypeFn { params, ret, spelling: FnTypeSpelling::Extern } => {
                self.push_str("extern fn");
                self.fmt_paren_arg_list(params);
                if !matches!(ret.1.as_ref(), Expression::Tuple(items) if items.is_empty()) {
                    self.push_str(" -> ");
                    self.fmt_output(ret);
                }
            }
            Expression::Forall { params, ty } => {
                self.push_str("forall ");
                self.fmt_type_params_list(params);
                self.push_str(". ");
                self.fmt_type(ty);
            }

            Expression::AttrDecl {
                docs,
                name,
                type_params,
                args,
                returns,
                where_constraints,
                body,
            } => {
                self.fmt_docs(docs);
                self.push_str("attr ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.fmt_paren_arg_list(args);
                if let Some(ret) = returns {
                    self.push_str(" -> ");
                    self.fmt_type(ret);
                }
                self.fmt_where(where_constraints);
                self.push_str(" ");
                self.fmt_block_or_inline(body);
            }

            Expression::DeriveDecl {
                docs,
                name,
                args,
                returns,
                helpers,
                body,
            } => {
                self.fmt_docs(docs);
                self.push_str("derive ");
                self.push_str(name);
                self.fmt_paren_arg_list(args);
                if let Some(ret) = returns {
                    self.push_str(" -> ");
                    self.fmt_type(ret);
                }
                if !helpers.is_empty() {
                    self.push_str(" attrs(");
                    self.push_str(&helpers.join(", "));
                    self.push_str(")");
                }
                self.push_str(" ");
                self.fmt_block_or_inline(body);
            }

            Expression::FnMacroDecl {
                docs,
                name,
                args,
                returns,
                body,
            } => {
                self.fmt_docs(docs);
                self.push_str("macro ");
                self.push_str(name);
                self.fmt_paren_arg_list(args);
                if let Some(ret) = returns {
                    self.push_str(" -> ");
                    self.fmt_type(ret);
                }
                self.push_str(" ");
                self.fmt_block_or_inline(body);
            }

            Expression::MacroCall { name, args } => {
                self.push_str(name);
                self.push_str("!");
                self.fmt_delimited_outputs("(", ")", args, false);
            }

            // Template text is coil source the user laid out by hand: keep it
            // verbatim and only format the spliced expressions.
            Expression::Quote { kind, parts } => {
                self.push_str("quote ");
                self.push_str(kind.as_str());
                self.push_str(" {");
                for part in parts {
                    match part {
                        QuotePart::Lit(text) => self.push_str(text),
                        QuotePart::Splice(e) => {
                            self.push_str("${");
                            self.fmt_output(e);
                            self.push_str("}");
                        }
                        QuotePart::Repeat { list, sep } => {
                            self.push_str("$(");
                            self.fmt_output(list);
                            self.push_str(")");
                            self.push_str(sep);
                            self.push_str("*");
                        }
                    }
                }
                self.push_str("}");
            }

            Expression::TestCase { name, body } => {
                self.push_str("test(");
                self.fmt_output(name);
                self.push_str(") ");
                self.fmt_block_or_inline(body);
            }

            Expression::ComptimeBlock(body) => {
                self.push_str("comptime ");
                self.fmt_block_or_inline(body);
            }

            Expression::EnumDecl {
                docs,
                attrs,
                name,
                type_params,
                variants,
            } => {
                self.fmt_docs(docs);
                self.fmt_attrs(attrs);
                self.push_str("enum ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.fmt_comma_body(variants);
            }
            Expression::EnumVariant {
                docs,
                attrs,
                name,
                payload,
                discriminant,
            } => {
                self.fmt_docs(docs);
                self.fmt_member_attrs(attrs);
                self.push_str(name);
                self.fmt_enum_variant_payload(payload);
                if let Some(disc) = discriminant {
                    self.push_str(" = ");
                    self.fmt_output(disc);
                }
            }

            Expression::Class {
                docs,
                attrs,
                name,
                type_params,
                fields,
                invariants,
                readonly,
            } => {
                self.fmt_docs(docs);
                let shared = attrs.iter().any(|a| a.name == "shared");
                let view = attrs.iter().any(|a| a.name == "view");
                let others: Vec<Attribute<'_>> = attrs.iter().filter(|a| a.name != "shared" && a.name != "view").cloned().collect();
                self.fmt_attrs(&others);
                if view {
                    self.push_str("view ");
                }
                if shared {
                    self.push_str("shared ");
                }
                if *readonly {
                    self.push_str("readonly ");
                }
                self.push_str("class ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                if invariants.is_empty() {
                    self.fmt_comma_body(fields);
                } else {
                    // The brace goes on its own line under the clauses.
                    self.fmt_contracts(invariants);
                    let at = self.out.len();
                    self.fmt_comma_body(fields);
                    self.out.remove(at);
                }
            }
            Expression::Field {
                docs,
                attrs,
                visibility,
                modifier,
                name,
                ty,
                init,
            } => {
                self.fmt_docs(docs);
                let borrow = attrs.iter().any(|a| a.name == "mut");
                let others: Vec<Attribute<'_>> = attrs.iter().filter(|a| a.name != "mut").cloned().collect();
                self.fmt_member_attrs(&others);
                self.fmt_visibility(*visibility);
                if borrow {
                    self.push_str("mut ");
                }
                self.fmt_field_modifier(*modifier);
                self.fmt_output(name);
                self.push_str(": ");
                self.fmt_type(ty);
                if let Some(i) = init {
                    self.push_str(" = ");
                    self.fmt_value(i);
                }
            }
            Expression::Method(visibility, func) => {
                // Docs and attributes go before `pub`: `#[a]\npub fn f()`.
                let mut bare = func.clone();
                if let Expression::Function { docs, attrs, .. } = bare.1.as_mut() {
                    self.fmt_docs(docs);
                    self.fmt_member_attrs(attrs);
                    attrs.clear();
                }
                self.fmt_visibility(*visibility);
                self.fmt_function(&bare, false);
            }
            Expression::Implementation {
                docs,
                what,
                owner,
                type_params,
                methods,
            } => {
                self.fmt_docs(docs);
                self.push_str("impl ");
                if !what.is_empty() {
                    self.push_str(what);
                    self.push_str(" for ");
                }
                self.push_str(owner);
                self.fmt_type_params(type_params);
                self.fmt_braced_items(methods);
            }
            Expression::TypeClass {
                docs,
                name,
                type_params,
                methods,
            } => {
                self.fmt_docs(docs);
                self.push_str("trait ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.fmt_braced_items(methods);
            }
            Expression::TypeClassImpl {
                docs,
                class,
                args,
                type_params,
                methods,
            } => {
                self.fmt_docs(docs);
                self.push_str("impl ");
                self.push_str(class);
                if let Some((for_ty, rest)) = args.split_first() {
                    if !rest.is_empty() {
                        let was = std::mem::replace(&mut self.type_ctx, true);
                        self.fmt_delimited_outputs("<", ">", rest, false);
                        self.type_ctx = was;
                    }
                    self.push_str(" for ");
                    if type_params.is_empty() {
                        self.fmt_type(for_ty);
                    } else if let Expression::TypeApp { name, .. } = for_ty.1.as_ref() {
                        // `Box<T: Show>`: the head name with its bounded params.
                        self.push_str(name);
                        self.fmt_type_params(type_params);
                    } else {
                        self.fmt_type(for_ty);
                    }
                }
                self.fmt_braced_items(methods);
            }
            Expression::AssocTypeDecl { name, type_params } => {
                self.push_str("type ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.push_str(";");
            }
            Expression::AssocTypeDef {
                name,
                type_params,
                ty,
            } => {
                self.push_str("type ");
                self.push_str(name);
                self.fmt_type_params(type_params);
                self.push_str(" = ");
                self.with_trailing(1, |f| f.fmt_type(ty));
                self.push_str(";");
            }

            Expression::ExternBlock {
                library,
                declarations,
            } => {
                self.push_str("extern \"");
                self.push_str(library);
                self.push_str("\" {");
                self.newline();
                self.with_indent(|f| {
                    for decl in declarations {
                        f.body_item(decl.span, |f| f.fmt_extern_function(decl));
                    }
                    f.body_close(declarations.last().map(|d| d.span), b'}');
                });
                self.write_indent();
                self.push_str("}");
            }
            Expression::ExternStruct(decl) => self.fmt_extern_struct(decl),
        }
    }

    fn fmt_statement_line(&mut self, s: &Output<'_>) {
        match s.1.as_ref() {
            Expression::ExprStatement(_) => self.fmt_expression(s.1.as_ref()),
            other => {
                let semi = stmt_needs_semicolon(other);
                self.with_trailing(usize::from(semi), |f| f.fmt_expression(other));
                if semi {
                    self.push_str(";");
                }
            }
        }
    }

    /// A block statement without indent / newline (see [`Self::body_item`]).
    ///
    /// `is_last`: the value-producing tail of a match-arm / lambda body
    /// (`{ let a = x + 1; a }`) has no `;` in the source and must not gain
    /// one; that would turn the block's value into `unit`.
    fn fmt_block_stmt(&mut self, item: &Output<'_>, is_last: bool) {
        match item.1.as_ref() {
            Expression::Statement(s) => self.fmt_statement_line(s),
            other => {
                let tail = is_last && !self.src.is_empty() && !self.semicolon_after(item.0);
                let semi = stmt_needs_semicolon(other) && !tail && !self.closes_with_brace(item.0);
                self.with_trailing(usize::from(semi), |f| f.fmt_expression(other));
                if semi {
                    self.push_str(";");
                }
            }
        }
    }

    /// Whether the source of the node at `span` ends with `}` and no `;`
    /// follows: an item (`fn`, `class`, `extern "c" { … }`) in a `comptime
    /// if` body, which takes none, or a block-like statement written
    /// without one. Gaining a `;` would not parse in the first case.
    fn closes_with_brace(&self, span: SimpleSpan) -> bool {
        if self.src.is_empty() || self.semicolon_after(span) {
            return false;
        }
        let end = self.content_end(span);
        end > 0 && self.src.as_bytes().get(end - 1) == Some(&b'}')
    }

    /// Whether the source has a `;` ending the node at `span`.
    fn semicolon_after(&self, span: SimpleSpan) -> bool {
        let end = self.content_end(span);
        if end > 0 && self.src.as_bytes().get(end - 1) == Some(&b';') {
            return true;
        }
        self.closing_after(end, b';').is_some()
    }

    fn fmt_block_braced(&mut self, items: &[Output<'_>]) {
        let open = items
            .first()
            .and_then(|first| self.opening_before(self.content_start(first.0), b'{'));
        let comments_inside = open.is_some_and(|open| {
            self.closing_after(self.content_end(items[items.len() - 1].0), b'}')
                .is_some_and(|close| self.has_comment_in(open, close))
        });
        if items.is_empty() && !comments_inside {
            self.push_str("{}");
            return;
        }
        self.push_str("{");
        if let Some(open) = open {
            // `fn f() { // why` keeps its comment on the brace line.
            self.trailing_comment(open + 1);
        }
        self.newline();
        self.with_indent(|f| {
            for (i, item) in items.iter().enumerate() {
                f.body_item(item.0, |f| f.fmt_block_stmt(item, i + 1 == items.len()));
            }
            f.body_close(items.last().map(|i| i.0), b'}');
        });
        self.write_indent();
        self.push_str("}");
    }

    fn fmt_block_or_inline(&mut self, body: &Output<'_>) {
        match body.1.as_ref() {
            Expression::Block(items) => self.fmt_block_braced(items),
            other => self.fmt_expression(other),
        }
    }

    /// Top level: one blank line between items (a run of `use`s is one
    /// item). A comment after an item is separated by a blank line; after a
    /// comment the source spacing is kept, so a comment directly above an
    /// item stays attached and a header block stays one block.
    fn fmt_program(&mut self, items: &[Output<'_>]) {
        // `None` before the first element, else whether it was a comment.
        let mut prev: Option<bool> = None;
        let mut i = 0;
        while i < items.len() {
            let start = self.content_start(items[i].0);
            self.top_level_comments(start, &mut prev);
            self.top_level_separator(prev, start);
            let last = if is_use_item(items[i].1.as_ref()) {
                let run_start = i;
                i += 1;
                // A comment or a blank line between two `use`s ends the run:
                // import groups the author separated stay separated.
                while i < items.len()
                    && is_use_item(items[i].1.as_ref())
                    && !self
                        .pending()
                        .is_some_and(|c| c.span.start < self.content_start(items[i].0))
                    && !self
                        .src
                        .get(self.content_end(items[i - 1].0)..self.content_start(items[i].0))
                        .is_some_and(|gap| gap.matches('\n').count() >= 2)
                {
                    i += 1;
                }
                // `use a::{b, c};` is a fragment of `use`s: group them with
                // their plain neighbours.
                let mut uses = Vec::new();
                for item in &items[run_start..i] {
                    match item.1.as_ref() {
                        Expression::Fragment(parts) => uses.extend(parts.iter().cloned()),
                        _ => uses.push(item.clone()),
                    }
                }
                self.fmt_use_group(&uses);
                &items[i - 1]
            } else {
                if let Some(Some(note)) = self.item_notes.get(i).cloned() {
                    for line in note.lines() {
                        self.push_str("// ");
                        self.push_str(line);
                        self.newline();
                    }
                }
                self.fmt_expression(items[i].1.as_ref());
                i += 1;
                &items[i - 1]
            };
            let end = self.content_end(last.0);
            self.last_end = end;
            self.trailing_comment(end);
            self.newline();
            prev = Some(false);
        }
        self.top_level_comments(usize::MAX, &mut prev);
    }

    fn top_level_comments(&mut self, before: usize, prev: &mut Option<bool>) {
        while let Some(c) = self.pending() {
            if c.span.start >= before {
                break;
            }
            let (start, end, text) = (c.span.start, c.span.end, c.text);
            self.top_level_separator(*prev, start);
            self.push_str(text);
            self.newline();
            self.last_end = end;
            self.next_comment += 1;
            *prev = Some(true);
        }
    }

    fn top_level_separator(&mut self, prev: Option<bool>, start: usize) {
        let source_blank = self
            .src
            .get(self.last_end..start)
            .is_some_and(|gap| gap.matches('\n').count() >= 2);
        let blank = match prev {
            None => false,
            Some(false) => true,
            Some(true) => source_blank,
        };
        if blank {
            self.out.push('\n');
        }
    }

    fn fmt_use(&mut self, public: bool, path: &[String], name: &str, alias: Option<&String>) {
        if public {
            self.push_str("pub ");
        }
        self.push_str("use ");
        for (i, segment) in path.iter().enumerate() {
            if i > 0 {
                self.push_str("::");
            }
            self.push_str(segment);
        }
        if !path.is_empty() {
            self.push_str("::");
        }
        self.push_str(name);
        if let Some(alias) = alias {
            self.push_str(" as ");
            self.push_str(alias);
        }
        self.push_str(";");
    }

    fn fmt_use_group(&mut self, items: &[Output<'_>]) {
        let mut start = 0;
        while start < items.len() {
            let Some((root, _, _)) = use_parts(items[start].1.as_ref()) else {
                start += 1;
                continue;
            };
            let mut end = start + 1;
            while end < items.len()
                && use_parts(items[end].1.as_ref())
                    .is_some_and(|(candidate, _, _)| candidate.first() == root.first())
                && use_public(items[end].1.as_ref()) == use_public(items[start].1.as_ref())
            {
                end += 1;
            }
            let group = &items[start..end];
            if group.len() < 2 {
                if let Some((path, name, alias)) = use_parts(group[0].1.as_ref()) {
                    self.fmt_use(use_public(group[0].1.as_ref()), path, name, alias);
                }
            } else if can_group_uses(group) {
                self.fmt_grouped_use(group);
            } else {
                for (index, item) in group.iter().enumerate() {
                    if index > 0 {
                        self.newline();
                    }
                    if let Some((path, name, alias)) = use_parts(item.1.as_ref()) {
                        self.fmt_use(use_public(item.1.as_ref()), path, name, alias);
                    }
                }
            }
            start = end;
            if start < items.len() {
                self.newline();
            }
        }
    }

    fn fmt_grouped_use(&mut self, items: &[Output<'_>]) {
        let Some((first_path, _, _)) = use_parts(items[0].1.as_ref()) else {
            return;
        };
        let same_namespace = items
            .iter()
            .all(|item| use_parts(item.1.as_ref()).is_some_and(|(path, _, _)| path == first_path));
        let root_len = if same_namespace { first_path.len() } else { 1 };
        let root = &first_path[..root_len];

        if use_public(items[0].1.as_ref()) {
            self.push_str("pub ");
        }
        self.push_str("use ");
        self.push_str(&root.join("::"));
        self.push_str("::{");
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                self.push_str(", ");
            }
            let Some((path, name, alias)) = use_parts(item.1.as_ref()) else {
                continue;
            };
            if !same_namespace {
                let suffix = &path[root_len..];
                if !suffix.is_empty() {
                    self.push_str(&suffix.join("::"));
                    self.push_str("::");
                }
            }
            self.push_str(name);
            if let Some(alias) = alias {
                self.push_str(" as ");
                self.push_str(alias);
            }
        }
        self.push_str("};");
    }

    fn fmt_if(&mut self, branches: &[Output<'_>]) {
        for (i, branch) in branches.iter().enumerate() {
            let Expression::Branch(cond, body) = branch.1.as_ref() else {
                self.fmt_output(branch);
                continue;
            };
            if i > 0 {
                self.push_str(" ");
            }
            if i == 0 {
                self.push_str("if ");
                if let Some(c) = cond {
                    self.fmt_condition(c);
                    self.push_str(" ");
                }
            } else if cond.is_some() {
                self.push_str("else if ");
                self.fmt_condition(cond.as_ref().unwrap());
                self.push_str(" ");
            } else {
                self.push_str("else ");
            }
            self.fmt_block_or_inline(body);
        }
    }

    fn fmt_fragment(&mut self, items: &[Output<'_>]) {
        if items.is_empty() {
            return;
        }
        match items[0].1.as_ref() {
            Expression::Variable(name, ty) => {
                self.push_str("let ");
                self.push_str(name);
                if let Some(t) = ty {
                    self.push_str(": ");
                    self.fmt_type(t);
                }
                if let Some(val) = items.get(1) {
                    self.push_str(" = ");
                    self.fmt_value(val);
                }
            }
            Expression::Constant(name, ty, docs, attrs) => {
                self.fmt_docs(docs);
                self.fmt_member_attrs(attrs);
                self.push_str("const ");
                self.fmt_output(name);
                if let Some(t) = ty {
                    self.push_str(": ");
                    self.fmt_type(t);
                }
                if let Some(val) = items.get(1) {
                    self.push_str(" = ");
                    self.fmt_value(val);
                }
            }
            // Brace-group `use path::{a, b}` parses as Fragment([Use, Use, …]).
            Expression::Use { .. }
                if items
                    .iter()
                    .all(|item| matches!(item.1.as_ref(), Expression::Use { .. })) =>
            {
                self.fmt_use_group(items);
            }
            _ => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.push_str(", ");
                    }
                    self.fmt_output(item);
                }
            }
        }
    }

    fn fmt_braced_items(&mut self, items: &[Output<'_>]) {
        self.push_str(" {");
        self.newline();
        self.with_indent(|f| {
            for item in items {
                f.body_item(item.0, |f| f.fmt_expression(item.1.as_ref()));
            }
            f.body_close(items.last().map(|i| i.0), b'}');
        });
        self.write_indent();
        self.push_str("}");
    }

    fn fmt_match_arm_body(&mut self, body: &Output<'_>) {
        match body.1.as_ref() {
            Expression::Block(items) => self.fmt_block_braced(items),
            other => self.fmt_expression(other),
        }
    }

    fn fmt_construct_payload(&mut self, fields: &EnumConstructPayload<'_>) {
        match fields {
            EnumConstructPayload::Unit => {}
            EnumConstructPayload::Empty => self.push_str("()"),
            EnumConstructPayload::Tuple(args) => {
                self.fmt_delimited_outputs("(", ")", args, false);
            }
            EnumConstructPayload::Record(parts) => {
                self.push_str(" ");
                self.fmt_record_list(parts);
            }
        }
    }

    fn fmt_enum_variant_payload(&mut self, payload: &EnumVariantPayload<'_>) {
        match payload {
            EnumVariantPayload::Unit => {}
            EnumVariantPayload::Tuple(parts) => {
                if parts.is_empty() {
                    return;
                }
                let was = std::mem::replace(&mut self.type_ctx, true);
                self.fmt_delimited_outputs("(", ")", parts, false);
                self.type_ctx = was;
            }
            EnumVariantPayload::Record(fields) => {
                self.push_str(" ");
                self.fmt_record_decls(fields);
            }
        }
    }

    fn fmt_record_decls(&mut self, fields: &[RecordFieldDecl<'_>]) {
        if fields.is_empty() {
            self.push_str("{}");
            return;
        }
        let flat = {
            let mut f = Formatter::measure(self.indent);
            f.push_str("{ ");
            for (i, rf) in fields.iter().enumerate() {
                if i > 0 {
                    f.push_str(", ");
                }
                f.push_str(rf.name);
                f.push_str(": ");
                f.fmt_type(&rf.value);
            }
            f.push_str(" }");
            f.out
        };
        let spans: Vec<SimpleSpan> = fields
            .iter()
            .map(|rf| self.field_span(rf.name, rf.value.0))
            .collect();
        let has_comments = self.has_comment_in(
            self.content_start(spans[0]),
            self.closing_after(self.content_end(spans[spans.len() - 1]), b'}')
                .unwrap_or(0),
        );
        if !has_comments && self.fits_flat(&flat) {
            self.push_str("{ ");
            let was = self.flat;
            self.flat = true;
            for (i, rf) in fields.iter().enumerate() {
                if i > 0 {
                    self.push_str(", ");
                }
                self.push_str(rf.name);
                self.push_str(": ");
                self.fmt_type(&rf.value);
            }
            self.flat = was;
            self.push_str(" }");
            return;
        }
        self.push_str("{");
        self.newline();
        self.with_indent(|f| {
            for (rf, span) in fields.iter().zip(&spans) {
                f.body_item(*span, |f| {
                    f.push_str(rf.name);
                    f.push_str(": ");
                    f.fmt_type(&rf.value);
                    f.push_str(",");
                });
            }
            f.body_close(spans.last().copied(), b'}');
        });
        self.write_indent();
        self.push_str("}");
    }

    fn fmt_extern_function(&mut self, decl: &ExternFunction<'_>) {
        self.fmt_member_attrs(&decl.attrs);
        self.push_str("fn ");
        self.push_str(decl.name);
        match decl.args.1.as_ref() {
            Expression::Fragment(items) => {
                // Variadic FFI uses a synthetic trailing `...` after args.
                if decl.variadic {
                    self.push_str("(");
                    if items.is_empty() {
                        self.push_str("...");
                    } else {
                        let flat = {
                            let mut f = Formatter::measure(self.indent);
                            for (i, item) in items.iter().enumerate() {
                                if i > 0 {
                                    f.push_str(", ");
                                }
                                f.fmt_output(item);
                            }
                            f.push_str(", ...");
                            f.out
                        };
                        if self.fits_flat(&format!("({flat})")) {
                            let was = self.flat;
                            self.flat = true;
                            for (i, item) in items.iter().enumerate() {
                                if i > 0 {
                                    self.push_str(", ");
                                }
                                self.fmt_output(item);
                            }
                            self.push_str(", ...");
                            self.flat = was;
                        } else {
                            self.newline();
                            self.with_indent(|f| {
                                for item in items {
                                    f.write_indent();
                                    f.fmt_output(item);
                                    f.push_str(",");
                                    f.newline();
                                }
                                f.write_indent();
                                f.push_str("...,");
                                f.newline();
                            });
                            self.write_indent();
                        }
                    }
                    self.push_str(")");
                } else {
                    self.fmt_delimited_outputs("(", ")", items, false);
                }
            }
            other => {
                self.push_str("(");
                self.fmt_expression(other);
                if decl.variadic {
                    self.push_str(", ...");
                }
                self.push_str(")");
            }
        }
        if let Some(ret) = &decl.returns {
            self.push_str(" -> ");
            self.fmt_type(ret);
        }
        self.push_str(";");
    }

    fn fmt_extern_struct(&mut self, decl: &ExternStructDecl<'_>) {
        self.push_str("extern struct ");
        self.push_str(decl.name);
        if decl.fields.is_empty() {
            self.push_str(" {};");
            return;
        }
        self.push_str(" {");
        self.newline();
        self.with_indent(|f| {
            for (name, ty) in &decl.fields {
                f.write_indent();
                f.push_str(name);
                f.push_str(": ");
                f.fmt_type(ty);
                f.push_str(",");
                f.newline();
            }
        });
        self.write_indent();
        self.push_str("};");
    }

    fn fmt_visibility(&mut self, visibility: Visibility) {
        if visibility == Visibility::Public {
            self.push_str("pub ");
        }
    }

    fn fmt_field_modifier(&mut self, modifier: FieldModifier) {
        match modifier {
            FieldModifier::Const => self.push_str("const "),
            FieldModifier::Static => self.push_str("static "),
            FieldModifier::Instance => {}
        }
    }

    fn fmt_logic_chain(
        &mut self,
        root: &Expression<'_>,
        _lhs: &Output<'_>,
        _rhs: &Output<'_>,
        op: &str,
    ) {
        let operands = flatten_logic(root, op);
        if operands.len() <= 1 {
            if let Some(e) = operands.first() {
                self.fmt_expression(e);
            }
            return;
        }
        // An operand that binds looser than the chain's operator (`||` in an
        // `&&` chain) needs parentheses; the parser drops them after parsing
        // only in synthetic trees, which have no `Group`.
        let min = expr_prec(root) + 1;

        let mut flat = String::new();
        for (i, operand) in operands.iter().enumerate() {
            if i > 0 {
                flat.push(' ');
                flat.push_str(op);
                flat.push(' ');
            }
            let wrap = expr_prec(operand) < min;
            if wrap {
                flat.push('(');
            }
            flat.push_str(&self.render_flat(operand));
            if wrap {
                flat.push(')');
            }
        }

        if self.fits_flat(&flat) {
            for (i, operand) in operands.iter().enumerate() {
                if i > 0 {
                    self.push_str(" ");
                    self.push_str(op);
                    self.push_str(" ");
                }
                let was_flat = self.flat;
                self.flat = true;
                self.fmt_operand_expr(operand, min);
                self.flat = was_flat;
            }
            return;
        }

        let hang = self.current_col();
        for (i, operand) in operands.iter().enumerate() {
            if i > 0 {
                self.push_str(" ");
                self.push_str(op);
                self.newline();
                self.pad_to_col(hang);
            }
            self.fmt_operand_expr(operand, min);
        }
    }

    /// A left-associative chain of one precedence level (`a + b - c + …`)
    /// that does not fit on the line: operands fill each line, which breaks
    /// after an operator and continues aligned under the first operand.
    fn fmt_binary_chain(&mut self, root: &Expression<'_>, prec: u8) {
        let (first, rest) = flatten_binary_chain(root, prec);
        let hang = self.current_col();
        self.fmt_operand_expr(first, prec);
        let last = rest.len().saturating_sub(1);
        for (i, (op, operand)) in rest.into_iter().enumerate() {
            let flat = self.render_flat(operand);
            // The last operand's line also gets the statement's `;`.
            let trailing = if i == last && !flat.contains('\n') { self.trailing } else { 0 };
            let width = flat.len() + trailing;
            let fits_here = self.current_col() + op.len() + 2 + width <= MAX_WIDTH;
            // Break only when that makes the operand fit; a call too long for
            // any line stays here and breaks inside its own parentheses.
            let fits_below = hang + width <= MAX_WIDTH;
            self.push_str(" ");
            self.push_str(op);
            if fits_here || !fits_below {
                self.push_str(" ");
            } else {
                self.newline();
                self.pad_to_col(hang);
            }
            self.fmt_operand_expr(operand, prec + 1);
        }
    }

    /// Format `e`, in parentheses when it binds looser than `min`.
    /// The prefix `op` (`-`, `+`, `--`, `++`) and then its operand, which
    /// `operand` prints. An operand that starts with the operator's sign gets
    /// a space before it: `- -a` glued is `--a`, a decrement, and `+ +a` is
    /// `++a` (#2519). No other prefix operator forms a longer token with what
    /// can start an operand.
    fn fmt_prefix(&mut self, op: &str, operand: impl FnOnce(&mut Self)) {
        self.push_str(op);
        let at = self.out.len();
        operand(self);
        let sign = op.as_bytes()[op.len() - 1];
        if self.out.as_bytes().get(at) == Some(&sign) {
            self.out.insert(at, ' ');
        }
    }

    fn fmt_operand(&mut self, e: &Output<'_>, min: u8) {
        self.fmt_operand_expr(e.1.as_ref(), min);
    }

    fn fmt_operand_expr(&mut self, e: &Expression<'_>, min: u8) {
        if expr_prec(e) < min {
            self.push_str("(");
            self.fmt_expression(e);
            self.push_str(")");
        } else {
            self.fmt_expression(e);
        }
    }

    fn fmt_member_or_call_atom(&mut self, expr: &Expression<'_>) {
        match expr {
            Expression::Access(receiver, field) => {
                self.fmt_dot_receiver(receiver.1.as_ref());
                self.push_str(".");
                self.push_str(field);
            }
            Expression::OptionalAccess(receiver, field) => {
                self.fmt_dot_receiver(receiver.1.as_ref());
                self.push_str("?.");
                self.push_str(field);
            }
            Expression::Call { name, args: Some(args) }
                if matches!(name.1.as_ref(), Expression::Identifier("__mut")) && args.len() == 1 =>
            {
                self.push_str("mut ");
                self.fmt_output(&args[0]);
            }
            Expression::Call { name, args } => {
                self.fmt_callee(name);
                // A lone block lambda argument opens on the call's line:
                // `scope(fn (Scope s) {` (#1796), as after a short receiver.
                if let Some([arg]) = args.as_deref()
                    && self.hugs_lambda(arg)
                {
                    self.push_str("(");
                    self.fmt_value(arg);
                    self.push_str(")");
                } else {
                    self.fmt_delimited_outputs("(", ")", args.as_deref().unwrap_or(&[]), false);
                }
            }
            other => self.fmt_expression(other),
        }
    }

    /// A call's callee. Parens around a field read stay: `(o.f)(x)` calls
    /// the function the field `f` holds, `o.f(x)` the method `f` (#2472).
    fn fmt_callee(&mut self, name: &Output<'_>) {
        let inner = strip_groups(name);
        if has_group(name) && matches!(inner.1.as_ref(), Expression::Access(..) | Expression::OptionalAccess(..)) {
            self.push_str("(");
            self.fmt_output(inner);
            self.push_str(")");
        } else {
            self.fmt_output(name);
        }
    }

    /// The receiver of a `.` / `?.`. A postfix `?` there is wrapped in
    /// parens: `r?.len()` would read as optional access (#1540).
    fn fmt_dot_receiver(&mut self, expr: &Expression<'_>) {
        if ends_in_try(expr) {
            self.push_str("(");
            self.fmt_expression(expr);
            self.push_str(")");
        } else {
            self.fmt_expression(expr);
        }
    }

    fn fmt_member_chain(&mut self, parts: &[ChainPart<'_>]) {
        let flat = {
            let mut f = Formatter::measure(self.indent);
            f.emit_member_chain_flat(parts);
            f.out
        };
        if self.fits_flat(&flat) {
            self.emit_member_chain_flat(parts);
            return;
        }

        // `s.spawn(…)`: a line break before `.` after a receiver no wider than
        // the indent gains nothing, so the call stays on the receiver's line
        // and its arguments break instead; a lone block lambda argument stays
        // on that line too: `s.spawn(fn () {` (#1774).
        if let [ChainPart::Root(Expression::Identifier(id)), part] = parts
            && id.len() <= INDENT.len()
        {
            self.push_str(id);
            if let ChainPart::Field {
                optional,
                name,
                call_args: Some([arg]),
            } = part
                && self.hugs_lambda(arg)
            {
                self.push_str(if *optional { "?." } else { "." });
                self.push_str(name);
                self.push_str("(");
                self.fmt_value(arg);
                self.push_str(")");
            } else {
                self.emit_chain_field(part);
            }
            return;
        }

        // The parser takes a line break before `.` / `?.` after any
        // receiver (#1540), so every part may start a line.
        match &parts[0] {
            ChainPart::Root(expr) => self.fmt_dot_receiver(expr),
            ChainPart::Field { .. } => unreachable!("member chain must start with root"),
        }
        self.with_indent(|f| {
            for part in &parts[1..] {
                f.newline();
                f.write_indent();
                f.emit_chain_field(part);
            }
        });
    }

    /// Whether a call's only argument `arg` can open on the call's line: a
    /// lambda with a block body and no comment around it.
    fn hugs_lambda(&self, arg: &Output<'_>) -> bool {
        let Expression::Lambda { body, .. } = strip_groups(arg).1.as_ref() else {
            return false;
        };
        if !matches!(body.1.as_ref(), Expression::Block(_)) {
            return false;
        }
        let start = self.content_start(arg.0);
        let end = self.content_end(arg.0);
        let open = self.opening_before(start, b'(').unwrap_or(start);
        let close = self.closing_after(end, b')').unwrap_or(end);
        // Comments inside the lambda stay with its body.
        !self.has_comment_in(open, start) && !self.has_comment_in(end, close)
    }

    fn emit_chain_field(&mut self, part: &ChainPart<'_>) {
        match part {
            ChainPart::Root(_) => unreachable!(),
            ChainPart::Field {
                optional,
                name,
                call_args,
            } => {
                if *optional {
                    self.push_str("?.");
                } else {
                    self.push_str(".");
                }
                self.push_str(name);
                if let Some(args) = call_args {
                    self.fmt_delimited_outputs("(", ")", args, false);
                }
            }
        }
    }

    fn emit_member_chain_flat(&mut self, parts: &[ChainPart<'_>]) {
        match &parts[0] {
            ChainPart::Root(expr) => {
                let was = self.flat;
                self.flat = true;
                self.fmt_dot_receiver(expr);
                self.flat = was;
            }
            ChainPart::Field { .. } => unreachable!("member chain must start with root"),
        }
        for part in &parts[1..] {
            let was = self.flat;
            self.flat = true;
            self.emit_chain_field(part);
            self.flat = was;
        }
    }

    fn fmt_docs(&mut self, docs: &[&str]) {
        if docs.is_empty() {
            return;
        }
        // Each line ends with the next line's indent already written.
        for line in docs {
            self.push_str("///");
            if !line.is_empty() {
                self.push_str(" ");
                self.push_str(line);
            }
            self.newline();
            self.write_indent();
        }
    }

    /// Pretty-print a [`Expression::Function`], optionally emitting attached docs.
    fn fmt_function(&mut self, func: &Output<'_>, emit_docs: bool) {
        self.fmt_function_expr(func.1.as_ref(), emit_docs);
    }

    fn fmt_function_expr(&mut self, expr: &Expression<'_>, emit_docs: bool) {
        let Expression::Function {
            docs,
            attrs,
            name,
            is_coro,
            is_static,
            type_params,
            args,
            returns,
            where_constraints,
            effects,
            contracts,
            body,
        } = expr
        else {
            self.fmt_expression(expr);
            return;
        };
        if emit_docs {
            self.fmt_docs(docs);
        }
        let export = attrs.iter().any(|a| a.name == crate::ast::EXPORT_ATTR);
        let others: Vec<Attribute<'_>> = attrs.iter().filter(|a| a.name != crate::ast::EXPORT_ATTR).cloned().collect();
        self.fmt_attrs(&others);
        if export {
            self.push_str("extern ");
        }
        if *is_coro {
            self.push_str("gen ");
        }
        if *is_static {
            self.push_str("static ");
        }
        if effects.as_ref().is_some_and(|e| e.pure) {
            self.push_str("pure ");
        }
        self.push_str("fn ");
        self.push_str(name);
        self.fmt_type_params(type_params);
        // What follows `)` on the same line: the parameters wrap when the
        // whole `(…) -> Ret {` would not fit, so the return type stays whole.
        let rest = {
            let mut f = Formatter::measure(self.indent);
            f.fmt_signature_tail(returns.as_ref(), where_constraints, effects.as_ref());
            if contracts.is_empty() {
                match body.as_ref().map(|b| b.1.as_ref()) {
                    Some(Expression::Block(items)) if items.is_empty() => f.push_str(" {}"),
                    Some(Expression::Block(_)) => f.push_str(" {"),
                    Some(_) => {}
                    None => f.push_str(";"),
                }
            }
            f.out
        };
        self.fmt_paren_arg_list_before(args, &rest);
        self.fmt_signature_tail(returns.as_ref(), where_constraints, effects.as_ref());
        self.fmt_contracts(contracts);
        match body {
            Some(b) => {
                self.fmt_block_or_inline(b);
            }
            None => {
                self.out.truncate(self.out.trim_end().len());
                self.push_str(";");
            }
        }
    }

    /// ` -> Ret where … uses …` after a signature's parameter list.
    fn fmt_signature_tail(
        &mut self,
        returns: Option<&Output<'_>>,
        where_constraints: &[WhereConstraint<'_>],
        effects: Option<&crate::ast::EffectDecl<'_>>,
    ) {
        if let Some(ret) = returns {
            self.push_str(" -> ");
            self.fmt_type(ret);
        }
        self.fmt_where(where_constraints);
        if let Some(e) = effects.filter(|e| !e.pure) {
            self.push_str(&format!(" {e}"));
        }
    }

    /// Each contract on its own line, one level in; then the body brace on a
    /// line of its own. With no contracts, the space before the brace.
    fn fmt_contracts(&mut self, contracts: &[crate::ast::Contract<'_>]) {
        self.with_indent(|f| {
            for c in contracts {
                f.newline();
                f.write_indent();
                f.push_str(c.kind.keyword());
                f.push_str(" ");
                f.fmt_expression(c.expr.1.as_ref());
                if let Some(m) = c.message {
                    f.push_str(&format!(", \"{m}\""));
                }
            }
        });
        if contracts.is_empty() {
            self.push_str(" ");
        } else {
            self.newline();
            self.write_indent();
        }
    }

    fn fmt_attrs(&mut self, attrs: &[Attribute<'_>]) {
        for attr in attrs {
            self.push_str(&attr.to_string());
            self.newline();
        }
    }

    /// Attributes on a field / variant: one per line at the member's indent.
    fn fmt_member_attrs(&mut self, attrs: &[Attribute<'_>]) {
        for attr in attrs {
            self.push_str(&attr.to_string());
            self.newline();
            self.write_indent();
        }
    }

    fn fmt_type_params(&mut self, params: &[TypeParam<'_>]) {
        if params.is_empty() {
            return;
        }
        let items: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        self.fmt_delimited_strings("<", ">", &items, false);
    }

    fn fmt_type_params_list(&mut self, params: &[TypeParam<'_>]) {
        let items: Vec<String> = params.iter().map(|p| p.to_string()).collect();
        // Bare list without brackets (forall …).
        if items.is_empty() {
            return;
        }
        let flat = items.join(", ");
        if self.fits_flat(&flat) {
            self.push_str(&flat);
            return;
        }
        self.newline();
        self.with_indent(|f| {
            for item in &items {
                f.write_indent();
                f.push_str(item);
                f.push_str(",");
                f.newline();
            }
        });
        self.write_indent();
    }

    fn fmt_where(&mut self, constraints: &[WhereConstraint<'_>]) {
        if constraints.is_empty() {
            return;
        }
        self.push_str(" where ");
        for (i, c) in constraints.iter().enumerate() {
            if i > 0 {
                self.push_str(", ");
            }
            self.push_str(&c.to_string());
        }
    }

    /// A constructor pattern stays on one line while it fits, has no
    /// comments inside, and every payload in it is short: at most four
    /// shorthand fields or tuple elements, three once a field binds a
    /// sub-pattern (`r: _`). Otherwise each element goes on its own line with
    /// a trailing comma, keeping its comments.
    fn fmt_pattern(&mut self, pattern: &(SimpleSpan, Pattern<'_>)) {
        let flat = pattern.1.to_string();
        if self.measuring {
            self.push_str(&flat);
            return;
        }
        let Pattern::Constructor {
            enum_name,
            variant_name,
            payload,
        } = &pattern.1
        else {
            self.push_str(&flat);
            return;
        };
        let (open, close, spans): (u8, u8, Vec<SimpleSpan>) = match payload {
            PatternPayload::Unit => (0, 0, Vec::new()),
            PatternPayload::Tuple(parts) => (b'(', b')', parts.iter().map(|p| p.0).collect()),
            PatternPayload::Record(fields) => (
                b'{',
                b'}',
                fields.iter().map(|f| self.field_span(f.name, f.pattern.0)).collect(),
            ),
        };
        let open_at = spans
            .first()
            .and_then(|first| self.opening_before(self.content_start(*first), open));
        let close_at = spans
            .last()
            .and_then(|last| self.closing_after(self.content_end(*last), close));
        let has_comments = match (open_at, close_at) {
            (Some(open_at), Some(close_at)) => self.has_comment_in(open_at, close_at),
            _ => false,
        };
        if spans.is_empty()
            || (!has_comments && pattern_is_short(&pattern.1) && self.fits_flat(&flat))
        {
            self.push_str(&flat);
            return;
        }
        if !enum_name.is_empty() {
            self.push_str(enum_name);
            self.push_str("::");
        }
        self.push_str(variant_name);
        self.push_str(if open == b'{' { " {" } else { "(" });
        if let Some(open_at) = open_at {
            // `S::B { // why` keeps its comment on the opening line.
            self.trailing_comment(open_at + 1);
        }
        self.newline();
        self.with_indent(|f| {
            match payload {
                PatternPayload::Unit => {}
                PatternPayload::Tuple(parts) => {
                    for (part, span) in parts.iter().zip(&spans) {
                        f.body_item(*span, |f| {
                            f.fmt_pattern(part);
                            f.push_str(",");
                        });
                    }
                }
                PatternPayload::Record(fields) => {
                    for (field, span) in fields.iter().zip(&spans) {
                        f.body_item(*span, |f| {
                            f.push_str(field.name);
                            if !is_shorthand_field(field) {
                                f.push_str(": ");
                                f.fmt_pattern(&field.pattern);
                            }
                            f.push_str(",");
                        });
                    }
                }
            }
            f.body_close(spans.last().copied(), close);
        });
        self.write_indent();
        self.push_str(if close == b'}' { "}" } else { ")" });
    }

    fn fmt_let_pattern(&mut self, pattern: &LetPattern<'_>) {
        self.push_str(&pattern.to_string());
    }
}

enum ChainPart<'a> {
    Root(&'a Expression<'a>),
    Field {
        optional: bool,
        name: &'a str,
        call_args: Option<&'a [Output<'a>]>,
    },
}

/// Flatten a left-associative `&&` / `||` / `??` tree into operand expressions.
/// Split a left-associative chain of precedence `prec` into its first
/// operand and the `(operator, operand)` pairs that follow, in source order.
fn flatten_binary_chain<'a>(
    expr: &'a Expression<'a>,
    prec: u8,
) -> (&'a Expression<'a>, Vec<(&'static str, &'a Expression<'a>)>) {
    let mut rest = Vec::new();
    let mut node = expr;
    loop {
        let parts = match node {
            Expression::Add(l, r)
            | Expression::Sub(l, r)
            | Expression::Mul(l, r)
            | Expression::Div(l, r)
            | Expression::Mod(l, r)
            | Expression::Shl(l, r)
            | Expression::Shr(l, r)
            | Expression::Xor(l, r)
            | Expression::BitAnd(l, r)
            | Expression::BitOr(l, r)
            | Expression::Eq(l, r)
            | Expression::Neq(l, r)
            | Expression::Le(l, r)
            | Expression::Gt(l, r)
            | Expression::Leq(l, r)
            | Expression::Geq(l, r)
                if expr_prec(node) == prec =>
            {
                Some((l, r))
            }
            _ => None,
        };
        let Some((l, r)) = parts else {
            break;
        };
        rest.push((binary_op(node), r.1.as_ref()));
        node = l.1.as_ref();
    }
    rest.reverse();
    (node, rest)
}

fn flatten_logic<'a>(expr: &'a Expression<'a>, op: &str) -> Vec<&'a Expression<'a>> {
    match (expr, op) {
        (Expression::And(lhs, rhs), "&&") => {
            let mut out = flatten_logic(lhs.1.as_ref(), op);
            out.extend(flatten_logic(rhs.1.as_ref(), op));
            out
        }
        (Expression::Or(lhs, rhs), "||") => {
            let mut out = flatten_logic(lhs.1.as_ref(), op);
            out.extend(flatten_logic(rhs.1.as_ref(), op));
            out
        }
        (Expression::Coalesce(lhs, rhs), "??") => {
            let mut out = flatten_logic(lhs.1.as_ref(), op);
            out.extend(flatten_logic(rhs.1.as_ref(), op));
            out
        }
        (other, _) => vec![other],
    }
}

/// Collect `recv.field`, `recv?.field`, and `recv.method(args)` into a chain.
///
/// Returns `None` when `expr` is not a multi-part member/call chain.
fn collect_member_chain<'a>(expr: &'a Expression<'a>) -> Option<Vec<ChainPart<'a>>> {
    let mut rev: Vec<ChainPart<'a>> = Vec::new();
    let mut cur = expr;
    loop {
        match cur {
            Expression::Call { name, args } => match name.1.as_ref() {
                Expression::Access(recv, field) => {
                    rev.push(ChainPart::Field {
                        optional: false,
                        name: field,
                        call_args: args.as_deref(),
                    });
                    cur = recv.1.as_ref();
                }
                Expression::OptionalAccess(recv, field) => {
                    rev.push(ChainPart::Field {
                        optional: true,
                        name: field,
                        call_args: args.as_deref(),
                    });
                    cur = recv.1.as_ref();
                }
                _ => {
                    if rev.is_empty() {
                        return None;
                    }
                    rev.push(ChainPart::Root(cur));
                    break;
                }
            },
            Expression::Access(recv, field) => {
                rev.push(ChainPart::Field {
                    optional: false,
                    name: field,
                    call_args: None,
                });
                cur = recv.1.as_ref();
            }
            Expression::OptionalAccess(recv, field) => {
                rev.push(ChainPart::Field {
                    optional: true,
                    name: field,
                    call_args: None,
                });
                cur = recv.1.as_ref();
            }
            other => {
                if rev.is_empty() {
                    return None;
                }
                rev.push(ChainPart::Root(other));
                break;
            }
        }
    }
    rev.reverse();
    if rev.len() < 2 {
        return None;
    }
    Some(rev)
}

/// Whether `expr` prints ending in a postfix `?`, which would fuse with a
/// following `.` into `?.` (#1540).
fn ends_in_try(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Try(_) => true,
        Expression::Expr(inner) => ends_in_try(inner.1.as_ref()),
        // A `Group` keeps its parens: `x?` is not an atom.
        _ => false,
    }
}

const PREC_POW: u8 = 13;
const PREC_CAST: u8 = 14;
const PREC_UNARY: u8 = 15;

/// Binding strength of an operator expression (the parser's `Precedence`
/// order); atoms and anything parenthesized bind tightest.
fn expr_prec(e: &Expression<'_>) -> u8 {
    match e {
        Expression::Assignment(..) | Expression::CompoundAssign(..) => 0,
        Expression::Coalesce(..) => 1,
        Expression::Or(..) => 2,
        Expression::And(..) => 3,
        Expression::Eq(..) | Expression::Neq(..) => 4,
        Expression::Range { .. } => 5,
        Expression::Le(..) | Expression::Gt(..) | Expression::Leq(..) | Expression::Geq(..) => 6,
        Expression::BitOr(..) => 7,
        Expression::Xor(..) => 8,
        Expression::BitAnd(..) => 9,
        Expression::Shl(..) | Expression::Shr(..) => 10,
        Expression::Add(..) | Expression::Sub(..) => 11,
        Expression::Mul(..) | Expression::Div(..) | Expression::Mod(..) => 12,
        Expression::Pow(..) => PREC_POW,
        Expression::Cast(..) => PREC_CAST,
        Expression::Negate(_)
        | Expression::Positive(_)
        | Expression::Not(_)
        | Expression::LogicalNot(_)
        | Expression::Readonly(_)
        | Expression::Comptime(_)
        | Expression::TypeOf(_) => PREC_UNARY,
        _ => u8::MAX,
    }
}

fn binary_op(expr: &Expression<'_>) -> &'static str {
    match expr {
        Expression::Add(_, _) => "+",
        Expression::Sub(_, _) => "-",
        Expression::Mul(_, _) => "*",
        Expression::Div(_, _) => "/",
        Expression::Mod(_, _) => "%",
        Expression::Pow(_, _) => "**",
        Expression::Shl(_, _) => "<<",
        Expression::Shr(_, _) => ">>",
        Expression::Xor(_, _) => "^",
        Expression::And(_, _) => "&&",
        Expression::BitAnd(_, _) => "&",
        Expression::Or(_, _) => "||",
        Expression::BitOr(_, _) => "|",
        Expression::Eq(_, _) => "==",
        Expression::Neq(_, _) => "!=",
        Expression::Le(_, _) => "<",
        Expression::Gt(_, _) => ">",
        Expression::Leq(_, _) => "<=",
        Expression::Geq(_, _) => ">=",
        _ => "?",
    }
}

/// Numbers and short strings: list items worth packing several per line.
/// Shorthand `x` in `Foo { x }` (binds the field to a local of its name).
fn is_shorthand_field(field: &PatternField<'_>) -> bool {
    matches!(field.pattern.1, Pattern::Binding { name } if name == field.name)
}

/// Whether every constructor payload in `pattern` is short enough to stay on
/// one line (see [`Formatter::fmt_pattern`]).
fn pattern_is_short(pattern: &Pattern<'_>) -> bool {
    let Pattern::Constructor { payload, .. } = pattern else {
        return true;
    };
    match payload {
        PatternPayload::Unit => true,
        PatternPayload::Tuple(parts) => {
            parts.len() <= 4 && parts.iter().all(|p| pattern_is_short(&p.1))
        }
        PatternPayload::Record(fields) => {
            let limit = if fields.iter().all(is_shorthand_field) { 4 } else { 3 };
            fields.len() <= limit && fields.iter().all(|f| pattern_is_short(&f.pattern.1))
        }
    }
}

fn is_short_literal(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Integer(_) | Expression::Float(_) | Expression::Bool(_) => true,
        Expression::String(s) => s.len() <= 8,
        Expression::Negate(inner) | Expression::Expr(inner) => is_short_literal(inner.1.as_ref()),
        _ => false,
    }
}

/// A top-level `use`, or a brace group `use a::{b, c};` (a fragment of them).
fn is_use_item(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Use { .. } => true,
        Expression::Fragment(parts) => {
            !parts.is_empty() && parts.iter().all(|p| matches!(p.1.as_ref(), Expression::Use { .. }))
        }
        _ => false,
    }
}

fn use_parts<'a, 'expr>(
    expr: &'a Expression<'expr>,
) -> Option<(&'a [String], &'a str, Option<&'a String>)> {
    match expr {
        Expression::Use { path, name, alias, written, .. } => {
            let (path, name, alias) =
                written.as_deref().map_or((path, name, alias), |(p, n, a)| (p, n, a));
            Some((path, name, alias.as_ref()))
        }
        _ => None,
    }
}

/// Whether `expr` is a `pub use`.
fn use_public(expr: &Expression<'_>) -> bool {
    matches!(expr, Expression::Use { public: true, .. })
}

fn can_group_uses(items: &[Output<'_>]) -> bool {
    let Some((first_path, _, _)) = use_parts(items[0].1.as_ref()) else {
        return false;
    };
    if first_path.is_empty() {
        return false;
    }
    let same_namespace = items
        .iter()
        .all(|item| use_parts(item.1.as_ref()).is_some_and(|(path, _, _)| path == first_path));
    same_namespace
        || items
            .iter()
            .all(|item| use_parts(item.1.as_ref()).is_some_and(|(path, _, _)| path.len() + 1 > 3))
}

fn is_bare_return(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::Noop(_) => true,
        Expression::Tuple(items) => items.is_empty(),
        Expression::Expr(inner) => is_bare_return(inner.1.as_ref()),
        _ => false,
    }
}

/// `output` without any enclosing parens. `(e)` parses as
/// `Group(Fragment([e]))`; the parser's [`Expression::Expr`] wrapper is
/// transparent too.
fn strip_groups<'a, 'e>(mut output: &'a Output<'e>) -> &'a Output<'e> {
    loop {
        match output.1.as_ref() {
            Expression::Group(inner) | Expression::Expr(inner) => output = inner,
            Expression::Fragment(items) if items.len() == 1 => output = &items[0],
            _ => return output,
        }
    }
}

/// Whether `output` is wrapped in parentheses (above what [`strip_groups`]
/// strips to).
fn has_group(mut output: &Output<'_>) -> bool {
    loop {
        match output.1.as_ref() {
            Expression::Group(_) => return true,
            Expression::Expr(inner) => output = inner,
            Expression::Fragment(items) if items.len() == 1 => output = &items[0],
            _ => return false,
        }
    }
}

/// Operands whose parens are always redundant. Numeric literals are left
/// out: `(1).f()` must not become `1.f()`, which reads as a float.
fn is_atom(expr: &Expression<'_>) -> bool {
    matches!(
        expr,
        Expression::Identifier(_)
            | Expression::String(_)
            | Expression::Bool(_)
            | Expression::Call { .. }
            | Expression::Access(..)
            | Expression::Index(..)
            | Expression::QualifiedAccess { .. }
            | Expression::Group(_)
            | Expression::Array(_)
            | Expression::Tuple(_)
    )
}

fn stmt_needs_semicolon(expr: &Expression<'_>) -> bool {
    !matches!(
        expr,
        Expression::ExprStatement(_)
            | Expression::If(_)
            | Expression::ComptimeIf(_)
            | Expression::Block(_)
            | Expression::Loop { .. }
            | Expression::IfLet { .. }
            | Expression::WhileLet { .. }
            | Expression::Defer { .. }
            | Expression::Region { .. }
            // These print their own `;`.
            | Expression::TypeAlias { .. }
            | Expression::StaticDecl { .. }
            | Expression::Module(..)
            | Expression::Use { .. }
            | Expression::AssocTypeDecl { .. }
            | Expression::AssocTypeDef { .. }
            | Expression::ExternStruct(_)
            // Ends in `}`: an item, not a statement (in a `comptime if` body).
            | Expression::ExternBlock { .. }
    )
}

fn compound_op(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Add => "+=",
        AssignOp::Sub => "-=",
        AssignOp::Mul => "*=",
        AssignOp::Div => "/=",
        AssignOp::Mod => "%=",
        AssignOp::Pow => "**=",
        AssignOp::Shl => "<<=",
        AssignOp::Shr => ">>=",
        AssignOp::BitAnd => "&=",
        AssignOp::BitOr => "|=",
        AssignOp::BitXor => "^=",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::Expression;
    use crate::Pratt;

    fn parse_program(src: &str) -> Expression<'_> {
        Pratt::default()
            .parse(src)
            .expect("parse failed")
            .1
            .as_ref()
            .clone()
    }

    fn parse_exprs(src: &str) -> Vec<Expression<'_>> {
        match parse_program(src) {
            Expression::Program(items) => items.iter().map(|(_, e)| e.as_ref().clone()).collect(),
            other => vec![other],
        }
    }

    fn round_trip(src: &str) {
        let ast1 = parse_exprs(src);
        let formatted = format_source(src).expect("format failed");
        let ast2 = parse_exprs(&formatted);
        assert_eq!(ast1, ast2, "formatted:\n{formatted}");
    }

    #[test]
    fn int_literals_keep_their_spelling() {
        let src = "const M: int = 0xff_ff;\n\nfn f(int n) -> int {\n    let s = \"0x10 // 7\";\n    let a: [int; 0b11] = [1_000, 0o17, 2];\n    return match n {\n        0x0f => g(1.5),\n        -0b1 => n,\n        _ => 42,\n    };\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
        round_trip(src);
    }

    #[test]
    fn extern_fn_keeps_its_keyword() {
        let src = "/// Called by the host each frame.\n#[cold]\nextern fn tick(float dt) -> int {\n    return 1;\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
        round_trip(src);
    }

    #[test]
    fn comptime_keeps_its_operand_parens() {
        let src = "fn f() -> int {\n    let a = comptime sq(2) + 1;\n    return comptime (a + 1) * comptime sq(3);\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
    }

    #[test]
    fn comptime_value_block_round_trips() {
        let src = "fn f() -> int {\n    let n = comptime {\n        let a = sq(3);\n        return a + 1;\n    };\n    return n;\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
    }

    #[test]
    fn comptime_block_round_trips() {
        let src = "use gen::adder;\n\ncomptime {\n    let n = 40;\n    return adder(\"f\", n);\n}\n\nfn main() {}\n";
        assert_eq!(format_source(src).unwrap(), src);
    }

    /// An item in a `comptime if` body keeps its indent after its attributes.
    #[test]
    fn comptime_if_indents_items_with_attributes() {
        let src = "comptime if target::os() == \"linux\" {\n    #[no_alloc]\n    fn f() -> int {\n        return 1;\n    }\n\n    #[derive(Show)]\n    class C {\n        pub x: int,\n    }\n}\n";
        assert_eq!(fmt(src), src);
    }

    /// `extern` blocks and structs in a `comptime if` body stay items: no
    /// `;` after the block's `}`.
    #[test]
    fn comptime_if_keeps_extern_items() {
        let src = "comptime if target::os() == \"linux\" {\n    extern struct P {\n        x: int32,\n    };\n\n    extern \"c\" {\n        fn labs(int x) -> int;\n    }\n\n    fn s() -> string {\n        return \"/\";\n    }\n\n    // A note.\n    fn f() -> int {\n        return labs(-1);\n    }\n} else {\n    fn f() -> int {\n        return 1;\n    }\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
        round_trip(src);
    }

    #[test]
    fn short_constructor_patterns_stay_on_one_line() {
        let src = "fn f(S s) -> int {\n    let t = S::C { r: 1 };\n    return match s {\n        S::C { r: _ } => 1,\n        S::B { a, b, c, d } => 2,\n        S::B { a: x, b: y, c: z } => 3,\n        S::T(a, b, c, d) => 4,\n    };\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
        round_trip(src);
    }

    #[test]
    fn long_constructor_patterns_put_one_element_per_line() {
        let src = "fn f(S s) -> int {\n    return match s {\n        S::B{a, b, c, d, e} => 1,\n        S::B{a: x, b, c, d} => 2,\n        S::T(a, b, c, d, S::U(e)) => 3,\n    };\n}\n";
        let want = "fn f(S s) -> int {\n    return match s {\n        S::B {\n            a,\n            b,\n            c,\n            d,\n            e,\n        } => 1,\n        S::B {\n            a: x,\n            b,\n            c,\n            d,\n        } => 2,\n        S::T(\n            a,\n            b,\n            c,\n            d,\n            S::U(e),\n        ) => 3,\n    };\n}\n";
        assert_eq!(format_source(src).unwrap(), want);
        round_trip(want);
    }

    #[test]
    fn broken_pattern_keeps_the_call_around_its_match() {
        let src = "fn f(Vec<int> lines, S a) {\n    lines.push(match a {\n        S::T(\n            a,\n            b,\n            c,\n            d,\n            e,\n        ) => a,\n    });\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
    }

    #[test]
    fn comments_inside_patterns_stay_with_their_elements() {
        let src = "fn f(S s) -> int {\n    return match s {\n        S::B { // why\n            a, // first\n            // lead\n            b,\n            // before close\n        } => 1,\n        S::T(a, /* x */ b) => 2,\n        S::N(S::B { a }, S::T(x, // inner\n            y)) => 3,\n    };\n}\n";
        let want = "fn f(S s) -> int {\n    return match s {\n        S::B { // why\n            a, // first\n            // lead\n            b,\n            // before close\n        } => 1,\n        S::T(\n            a,\n            /* x */\n            b,\n        ) => 2,\n        S::N(\n            S::B { a },\n            S::T(\n                x, // inner\n                y,\n            ),\n        ) => 3,\n    };\n}\n";
        assert_eq!(format_source(src).unwrap(), want);
        round_trip(want);
    }

    #[test]
    fn format_fib_like_function() {
        let src = r#"fn fib(int n) -> int {
    if n <= 2 {
        return 1;
    }
    return fib(n - 1) + fib(n - 2);
}"#;
        round_trip(src);
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("if n <= 2"));
        assert!(formatted.contains("return fib(n - 1) + fib(n - 2);"));
    }

    #[test]
    fn format_simple_main_with_calls() {
        let src = r#"fn main() {
    write_all(stdout(), to_bytes(format("%i", fib(32))));
    return;
}"#;
        round_trip(src);
    }

    #[test]
    fn readonly_types_and_expressions_round_trip() {
        let src = "/// A value.\nreadonly class Point {\n    pub x: int,\n}\n\nclass H {\n    pub p: readonly Point,\n    pub ps: Vec<readonly Point>,\n}\n\nfn f(readonly Point p, readonly (int -> int) g, readonly Point -> int h) -> readonly Vec<int> {\n    let q: readonly Point = readonly p.inner;\n    let r = readonly (a + b);\n    return readonly xs;\n}\n";
        assert_eq!(format_source(src).unwrap(), src);
        round_trip(src);
    }

    #[test]
    fn typeof_shows_the_operand_it_takes() {
        // #1773: `typeof` is a unary prefix, so `typeof(x) == "T"` is
        // `(typeof x) == "T"` and prints as `typeof x == "T"`. A looser
        // operand keeps its parentheses.
        let src = "\
fn main() {
    let x = 1;
    let a = typeof(x) == \"int\";
    let b = typeof x as float;
    let c = typeof 0..3;
    let d = (typeof x) == \"int\";
    let e = typeof (x);
    let f = typeof (1, 2);
    let g = typeof -x;
    let h = typeof (x == \"int\");
    let i = typeof p.f(1) + \"!\";
}
";
        let expected = "\
fn main() {
    let x = 1;
    let a = typeof x == \"int\";
    let b = typeof x as float;
    let c = typeof 0..3;
    let d = (typeof x) == \"int\";
    let e = typeof x;
    let f = typeof (1, 2);
    let g = typeof -x;
    let h = typeof (x == \"int\");
    let i = typeof p.f(1) + \"!\";
}
";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, expected);
        round_trip(&formatted);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn format_is_idempotent() {
        let src = "fn main() { return; }\n";
        let once = format_source(src).unwrap();
        let twice = format_source(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn gen_fn_round_trips() {
        round_trip("gen fn count() {\n    yield 1;\n}\n");
    }

    #[test]
    fn comments_are_preserved() {
        let src = "fn main() {\n    // hello\n    return;\n}\n";
        round_trip(src);
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("// hello"));
    }

    #[test]
    fn method_doc_comment_lines_share_one_indent() {
        let src = "class C {\n    pub v: int,\n}\n\nimpl C {\n    /// First line.\n    /// Second line.\n    pub fn get() -> int {\n        return self.v;\n    }\n}\n";
        assert_eq!(format_source(src).expect("formats"), src);
    }

    #[test]
    fn long_binary_chain_fills_lines_under_its_first_operand() {
        let src = "fn f(string a, string b) -> string {\n    return \"aaaaaaaaaaaaaaaaaaaa\" + a + \"bbbbbbbbbbbbbbbbbbbbbbbb\" + b + \"cccccccccccccccccccccc\" + a + \"dddddddd\";\n}\n";
        let want = "fn f(string a, string b) -> string {\n    return \"aaaaaaaaaaaaaaaaaaaa\" + a + \"bbbbbbbbbbbbbbbbbbbbbbbb\" + b + \"cccccccccccccccccccccc\" +\n           a + \"dddddddd\";\n}\n";
        assert!(want.lines().all(|l| l.len() <= MAX_WIDTH));
        let got = format_source(src).expect("formats");
        assert_eq!(got, want);
        assert_eq!(format_source(&got).expect("formats"), got, "idempotent");
    }

    #[test]
    fn binary_chain_ending_in_a_block_stays_inline() {
        let src = "fn f(Option<int> o) -> int {\n    let acc = 1;\n    acc = acc + match o {\n        Option::Some(v) => v,\n        Option::None => 0,\n    };\n    return acc;\n}\n";
        assert_eq!(format_source(src).expect("formats"), src);
    }

    #[test]
    fn doc_comments_attach_and_round_trip() {
        let src = "/// Adds one.\n/// More detail.\nfn add(int x) -> int {\n    return x + 1;\n}\n";
        round_trip(src);
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("/// Adds one."));
        assert!(formatted.contains("/// More detail."));
        let once = format_source(src).unwrap();
        let twice = format_source(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn parameter_docs_force_multiline_and_round_trip() {
        let src = "fn add(\n/// Left operand.\nint left,\n/// Right operand.\nint right,\n) -> int {\n    return left + right;\n}\n";
        let once = format_source(src).unwrap();
        assert!(once.contains("/// Left operand."));
        assert!(once.contains("/// Right operand."));
        assert!(once.contains("int left,"));
        assert_eq!(once, format_source(&once).unwrap());
    }

    #[test]
    fn keeps_empty_call_parens_on_paths() {
        let src = "fn main() {\n    let v: Vec<int> = Vec::new();\n    let n = Option::None;\n    let m = Option::None();\n    let t = clock::mono_nanos();\n    let f = Vec::new;\n    let g = Src::inc;\n    let h = Src::fresh();\n}\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, src);
        round_trip(src);
    }

    #[test]
    fn groups_use_statements_by_namespace() {
        let src = "use io::stdout;\nuse io::open;\nfn main() { return; }\n";
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("use io::{stdout, open};"));
        assert!(formatted.contains("};\n\nfn main"));
        assert!(!formatted.contains("stdout;\n\nuse"));
        Pratt::default()
            .parse(&formatted)
            .expect("grouped use parses");
    }

    #[test]
    fn brace_group_use_formats_without_comma_after_semicolon() {
        let src = "use io::{stdout, open};\nfn main() { return; }\n";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("use io::{stdout, open};"),
            "expected regrouped brace import, got:\n{formatted}"
        );
        assert!(
            !formatted.contains(";,"),
            "must not emit comma after semicolon:\n{formatted}"
        );
        Pratt::default()
            .parse(&formatted)
            .expect("brace-group format must reparse");
        assert_eq!(formatted, format_source(&formatted).unwrap());
    }

    #[test]
    fn brace_group_use_with_aliases_round_trips() {
        let src = "use io::{stdout as out, open as o};\nfn main() { return; }\n";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("use io::{stdout as out, open as o};"),
            "expected aliased brace import, got:\n{formatted}"
        );
        assert!(
            !formatted.contains(";,"),
            "must not emit comma after semicolon:\n{formatted}"
        );
        Pratt::default()
            .parse(&formatted)
            .expect("aliased brace-group format must reparse");
        assert_eq!(formatted, format_source(&formatted).unwrap());
    }

    #[test]
    fn groups_deep_use_statements_only_past_three_segments() {
        let deep = "use a::b::c::one;\nuse a::b::d::two;\nfn main() { return; }\n";
        let formatted = format_source(deep).unwrap();
        assert!(formatted.contains("use a::{b::c::one, b::d::two};"));
        Pratt::default()
            .parse(&formatted)
            .expect("deep grouped use parses");

        let shallow = "use a::b::one;\nuse a::c::two;\nfn main() { return; }\n";
        let formatted = format_source(shallow).unwrap();
        assert!(!formatted.contains("use a::{"));
        assert!(formatted.contains("use a::b::one;\nuse a::c::two;"));
        Pratt::default()
            .parse(&formatted)
            .expect("shallow use parses");
    }

    #[test]
    fn orphan_doc_comment_is_error() {
        let err = Pratt::default()
            .parse("/// orphan\n")
            .expect_err("should fail");
        let msg = format!("{err:?}");
        assert!(
            msg.contains("doc comment")
                || msg.contains("Parse error")
                || msg.contains("unexpected")
                || err.code() == Some(reporting::ErrorCode::ParseError),
            "{msg}"
        );
    }

    #[test]
    fn duplicate_record_fields_are_not_formatted() {
        let err = format_source("fn main() { let x = { foo: 1, foo: 2 }; }\n")
            .expect_err("duplicate fields must not format");
        assert_eq!(err.code(), Some(reporting::ErrorCode::DuplicateField));
        assert!(
            err.message().contains("Duplicate field `foo`"),
            "got {}",
            err.message()
        );
    }

    #[test]
    fn duplicate_class_fields_are_not_formatted() {
        for src in [
            "class C { pub x: int, pub x: int }\nfn main() {}\n",
            "class C { pub x: int, pub static x: int = 0 }\nfn main() {}\n",
            "class C { const X: int = 1, const X: int = 2 }\nfn main() {}\n",
        ] {
            let err = format_source(src).expect_err("duplicate class fields must not format");
            assert_eq!(err.code(), Some(reporting::ErrorCode::DuplicateField), "{src}");
            assert!(
                err.message().contains("Duplicate field `x`")
                    || err.message().contains("Duplicate field `X`"),
                "got {}",
                err.message()
            );
        }
    }

    #[test]
    fn duplicate_construct_and_enum_fields_are_not_formatted() {
        let construct = format_source(
            "enum E { Foo { x: int, y: int } }\nfn main() { E::Foo { x: 1, x: 2 }; }\n",
        )
        .expect_err("duplicate construct fields must not format");
        assert_eq!(construct.code(), Some(reporting::ErrorCode::DuplicateField));
        assert!(
            construct.message().contains("Duplicate field `x`"),
            "got {}",
            construct.message()
        );

        let enum_decl = format_source("enum E { Foo { x: int, x: int } }\n")
            .expect_err("duplicate enum field decls must not format");
        assert_eq!(enum_decl.code(), Some(reporting::ErrorCode::DuplicateField));
        assert!(
            enum_decl.message().contains("Duplicate field `x`"),
            "got {}",
            enum_decl.message()
        );
    }

    #[test]
    fn item_docs_reads_attached_lines() {
        use crate::ast::item_docs;
        let src = "/// Hello\n/// World\nfn f() { return; }\n";
        let ast = Pratt::default().parse(src).unwrap();
        let Expression::Program(items) = ast.1.as_ref() else {
            panic!("expected program");
        };
        let docs = item_docs(items[0].1.as_ref()).expect("docs");
        assert_eq!(docs, ["Hello", "World"]);
    }

    #[test]
    fn short_receiver_keeps_its_call_and_lambda_on_one_line() {
        // #1774: `s`, `.spawn(` and `fn () {` used to land on three lines.
        let src = "fn main() {\n    s.spawn(fn () {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n        0\n    });\n    self.push(first_argument_with_a_long_name, second_argument_with_a_long_name, third_argument_xyz_long);\n    s.run(\n        // why\n        fn () {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n        },\n    );\n    holder.spawn(fn () {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n    });\n}\n";
        let want = "fn main() {\n    s.spawn(fn () {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n        0\n    });\n    self.push(\n        first_argument_with_a_long_name,\n        second_argument_with_a_long_name,\n        third_argument_xyz_long,\n    );\n    s.run(\n        // why\n        fn () {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n        },\n    );\n    holder\n        .spawn(\n            fn () {\n                let first_value_with_a_long_name = 41 + 1;\n                let second_value_with_a_long_name = first_value_with_a_long_name;\n            },\n        );\n}\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, want);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn free_call_hugs_its_sole_block_lambda() {
        // #1796: `scope(` and `fn (Scope s) {` used to land on two lines.
        let src = "fn main() {\n    let r = scope(\n        fn (Scope s) {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n            0\n        },\n    );\n    task::scope(fn (Scope s) {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n    });\n    run(\n        // why\n        fn () {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n        },\n    );\n    both(1, fn () {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n    });\n    short(fn () { 0 });\n}\n";
        let want = "fn main() {\n    let r = scope(fn (Scope s) {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n        0\n    });\n    task::scope(fn (Scope s) {\n        let first_value_with_a_long_name = 41 + 1;\n        let second_value_with_a_long_name = first_value_with_a_long_name;\n    });\n    run(\n        // why\n        fn () {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n        },\n    );\n    both(\n        1,\n        fn () {\n            let first_value_with_a_long_name = 41 + 1;\n            let second_value_with_a_long_name = first_value_with_a_long_name;\n        },\n    );\n    short(fn () {\n        0\n    });\n}\n";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, want);
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }

    #[test]
    fn wraps_long_and_chain_with_hanging_indent() {
        let src = "\
fn main() {
    if (object.veryLongPropertyName == other.notSoLongName && object.shortName == other.somewhatLongerNameButStillGrowing && object.extraFlag == other.anotherFlag) {
        return;
    }
}
";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("&&\n"),
            "expected soft wrap before continuation:\n{formatted}"
        );
        assert!(
            formatted.contains("object.veryLongPropertyName == other.notSoLongName &&"),
            "&& should trail the previous line:\n{formatted}"
        );
        let once = format_source(src).unwrap();
        let twice = format_source(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn wraps_long_method_chain() {
        let src = "\
fn main() {
    let x = builder.withVeryLongConfigurationOption(1).withAnotherQuiteLongOption(2).withYetAnotherOption(3).build();
    return;
}
";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("\n") && formatted.contains(".with"),
            "expected wrapped method chain:\n{formatted}"
        );
        assert!(
            formatted.lines().any(|l| l.trim_start().starts_with('.')),
            "continuation lines should start with '.':\n{formatted}"
        );
        let once = format_source(src).unwrap();
        let twice = format_source(&once).unwrap();
        assert_eq!(once, twice);
    }

    #[test]
    fn keeps_short_and_on_one_line() {
        let src = "fn main() {\n    if (a == 1 && b == 2) {\n        return;\n    }\n}\n";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("a == 1 && b == 2"),
            "short condition should stay flat:\n{formatted}"
        );
        assert!(
            !formatted.contains("&&\n"),
            "should not wrap short &&:\n{formatted}"
        );
    }

    #[test]
    fn wraps_long_or_and_null_coalesce_chains() {
        let or_src = "\
fn main() {
    if (object.veryLongPropertyName == other.notSoLongName || object.shortName == other.somewhatLongerNameButStillGrowing || object.extraFlag == other.anotherFlag) {
        return;
    }
}
";
        let or_fmt = format_source(or_src).unwrap();
        assert!(
            or_fmt.contains("||\n"),
            "expected soft wrap before || continuation:\n{or_fmt}"
        );
        assert_eq!(or_fmt, format_source(&or_fmt).unwrap());

        let coalesce_src = "\
fn main() {
    let x = object.veryLongOptionalProperty ?? other.alsoQuiteLongFallbackValue ?? yetAnotherFallbackValue;
    return;
}
";
        let coalesce_fmt = format_source(coalesce_src).unwrap();
        assert!(
            coalesce_fmt.contains("??\n"),
            "expected soft wrap before ?? continuation:\n{coalesce_fmt}"
        );
        assert_eq!(coalesce_fmt, format_source(&coalesce_fmt).unwrap());
    }

    #[test]
    fn wraps_long_call_args_with_trailing_commas() {
        let src = "\
fn main() {
    write_all(stdout(), to_bytes(format(\"%s %s %s %s\", \"alpha-alpha-alpha\", \"beta-beta-beta-beta\", \"gamma-gamma-gamma\", \"delta-delta-delta-delta\")));
    return;
}
";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains(",\n"),
            "expected wrapped args with commas:\n{formatted}"
        );
        // Last wrapped arg should still have a trailing comma before the closing paren.
        let broken = formatted
            .lines()
            .filter(|l| l.contains('"') && l.trim_end().ends_with(','))
            .count();
        assert!(
            broken >= 2,
            "expected multiple trailing-comma argument lines:\n{formatted}"
        );
        round_trip(&formatted);
    }

    #[test]
    fn wraps_long_array_and_dict_with_trailing_commas() {
        let src = "\
fn main() {
    let a = [\"one-long-string-value\", \"two-long-string-value\", \"three-long-string-value\", \"four-long-string-value\"];
    let d = { alpha: 1, beta: 2, gamma: 3, delta: 4, epsilon: 5, zeta: 6, eta: 7, theta: 8, iota: 9, kappa: 10 };
    return;
}
";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("[\n") || formatted.contains("{\n"),
            "expected wrapped collection:\n{formatted}"
        );
        assert!(
            formatted.contains(",\n"),
            "expected trailing commas on wrapped items:\n{formatted}"
        );
        round_trip(&formatted);
    }

    #[test]
    fn class_fields_keep_trailing_commas() {
        let src = "\
class Point {
    pub x: int,
    pub y: int
}
fn main() { return; }
";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("pub x: int,") && formatted.contains("pub y: int,"),
            "class fields need trailing commas:\n{formatted}"
        );
        round_trip(&formatted);
    }

    #[test]
    fn one_tuple_keeps_trailing_comma() {
        let src = "fn main() {\n    let t = (1,);\n    return;\n}\n";
        let formatted = format_source(src).unwrap();
        assert!(
            formatted.contains("(1,)"),
            "1-tuple must keep trailing comma:\n{formatted}"
        );
        round_trip(src);
    }

    /// Already-formatted input must come back byte-identical.
    fn stable(src: &str) {
        let formatted = format_source(src).expect("format failed");
        assert_eq!(formatted, src, "formatted:\n{formatted}");
    }

    #[test]
    fn header_comment_block_stays_one_block() {
        stable("// one\n// two\n//\n// four\n\nuse io::stdout;\n");
    }

    #[test]
    fn trailing_comments_stay_on_their_line() {
        stable(
            "fn f(int a) -> int { // why\n    let x = a + 1; // step\n    return x; // done\n}\n",
        );
    }

    #[test]
    fn single_blank_lines_are_kept_and_runs_collapse() {
        let src = "fn main() {\n    let a = 1;\n\n\n\n    let b = 2;\n    let c = 3;\n}\n";
        assert_eq!(
            format_source(src).unwrap(),
            "fn main() {\n    let a = 1;\n\n    let b = 2;\n    let c = 3;\n}\n"
        );
    }

    #[test]
    fn comments_in_bodies_and_lists() {
        stable(concat!(
            "class P {\n",
            "    // lead\n",
            "    pub x: int, // trail\n",
            "}\n",
            "\n",
            "fn main() {\n",
            "    let xs = [\n",
            "        1, // one\n",
            "        // before two\n",
            "        2,\n",
            "    ];\n",
            "    /* closing */\n",
            "}\n",
        ));
    }

    #[test]
    fn comment_forces_list_to_break() {
        let formatted = format_source("fn main() {\n    let xs = [1, /* one */ 2];\n}\n").unwrap();
        assert!(formatted.contains("[\n"), "list must break around its comment:\n{formatted}");
        assert!(formatted.contains("/* one */"));
    }

    #[test]
    fn arm_trailing_comment_stays_on_the_arm() {
        let src = "fn f(int y) -> int {\n    return match y {\n        1 => {\n            return 1;\n        }, // arm\n        _ => y,\n    };\n}\n";
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("}, // arm"), "{formatted}");
    }

    #[test]
    fn block_tail_value_gets_no_semicolon() {
        let src = "fn f(int y) -> int {\n    return match y {\n        _ => {\n            let a = y + 1;\n            a\n        }\n    };\n}\n";
        let formatted = format_source(src).unwrap();
        assert!(formatted.contains("            a\n"), "tail `a` must stay bare:\n{formatted}");
    }

    #[test]
    fn hidden_bindings_round_trip() {
        stable("/// Limit.\n#[doc(hidden)]\nconst LIMIT: int = 4;\n\n#[doc(hidden)]\nstatic let COUNT: int = 0;\n");
    }

    #[test]
    fn static_decl_and_fixed_array_types_round_trip() {
        stable("static let hits: int = 0;\n\nfn sum3([int; 3] xs) -> int {\n    return xs[0];\n}\n");
    }

    /// `static const` is the deprecated spelling of a module `const`
    /// (#1558): `coil fmt` rewrites it.
    #[test]
    fn static_const_formats_as_const() {
        let src = "static const LIMIT: int = 10;\n\nstatic const TABLE = [1, 2];\n";
        assert_eq!(format_source(src).unwrap(), "const LIMIT: int = 10;\n\nconst TABLE = [1, 2];\n");
    }

    #[test]
    fn empty_block_is_compact() {
        stable("fn g() {}\n");
    }

    #[test]
    fn statement_match_drops_semicolon_and_every_arm_has_a_comma() {
        let src = "fn f(int d) {\n    match d {\n        1 => {},\n        default => {}\n    };\n}\n";
        assert_eq!(
            format_source(src).unwrap(),
            "fn f(int d) {\n    match d {\n        1 => {},\n        default => {},\n    }\n}\n"
        );
    }

    #[test]
    fn value_match_keeps_its_semicolon() {
        stable("fn f(int d) -> int {\n    return match d {\n        default => 1,\n    };\n}\n");
    }

    #[test]
    fn redundant_parens_are_removed() {
        let src = "fn main() {\n    let w = ((1 + 2));\n    let a = (x);\n    if (a > 1) {\n        return;\n    }\n    f((2 * 2 + 3), (y).z);\n    return (a);\n}\n";
        assert_eq!(
            format_source(src).unwrap(),
            "fn main() {\n    let w = 1 + 2;\n    let a = x;\n    if a > 1 {\n        return;\n    }\n    f(2 * 2 + 3, y.z);\n    return a;\n}\n"
        );
    }

    #[test]
    fn meaningful_parens_are_kept() {
        stable("fn main() {\n    let z = (1 + 2) * 3;\n    let n = (1).to_string();\n    let t = (1, 2);\n    let u = (1,);\n}\n");
    }

    #[test]
    fn brace_group_uses_join_their_run() {
        let src = "use io::{stdout};\nuse io::sync::{write_all};\nuse string::{format, to_bytes};\nfn main() {}\n";
        assert_eq!(
            format_source(src).unwrap(),
            "use io::stdout;\nuse io::sync::write_all;\nuse string::{format, to_bytes};\n\nfn main() {}\n"
        );
    }

    #[test]
    fn blank_line_between_use_groups_is_kept() {
        stable("use io::stdout;\n\nuse string::format;\n\nfn main() {}\n");
    }

    #[test]
    fn long_literal_lists_fill_lines() {
        let items: Vec<String> = (0..60).map(|n| n.to_string()).collect();
        let src = format!("fn main() {{\n    let a = [{}];\n}}\n", items.join(", "));
        let formatted = format_source(&src).unwrap();
        let lines: Vec<&str> = formatted.lines().collect();
        assert!(lines.len() < 10, "packed, not one per line:\n{formatted}");
        assert!(lines.iter().all(|l| l.len() <= MAX_WIDTH), "{formatted}");
        stable(&formatted);
    }

    #[test]
    fn long_literal_receiver_keeps_its_method_on_the_same_line() {
        // #1505: no space is allowed between a literal (or a `.field`) and
        // the `.` after it, so a chain must not break there.
        let long = "x".repeat(110);
        let chain = ".show().len()".repeat(7);
        for line in [
            format!("    let b = t.len() == \"{long}\".len();"),
            format!("    assert!(t.len() == \"{long}\".len());"),
            format!("    let n = 1234567{chain};"),
            format!("    let n = 12345.5{chain};"),
            format!("    let n = (\"a\"){chain};"),
            format!("    let n = x?{chain};"),
            format!("    let n = holder.field_with_a_rather_long_name{chain};"),
            format!("    let n = a.long_field_name_one.long_field_name_two.long_field_name_three.f{chain};"),
        ] {
            let src = format!("fn main() {{\n{line}\n}}\n");
            let once = format_source(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert_eq!(format_source(&once).unwrap(), once);
        }
    }

    /// How many `Try`, `Access` and `OptionalAccess` nodes `src` parses to.
    /// Parens only add `Group` nodes, so equal counts mean the same reading.
    fn shape(src: &str) -> [usize; 3] {
        let ast = Pratt::default()
            .parse(src)
            .unwrap_or_else(|e| panic!("{src}: {e:?}"));
        let text = format!("{:?}", ast.1);
        ["Try(", " Access(", "OptionalAccess("].map(|k| {
            text.match_indices(k).count()
                + usize::from(k == " Access(") * text.match_indices("(Access(").count()
        })
    }

    #[test]
    fn parens_around_a_field_callee_stay() {
        // #2472: `(o.f)(1)` calls the function the field `f` holds;
        // `o.f(1)` is the method call.
        let chain = ".show().len()".repeat(7);
        for (body, kept) in [
            ("(o.f)(1)".to_string(), "(o.f)(1)"),
            ("((o.f))(1)".to_string(), "(o.f)(1)"),
            ("(a.b.f)(x)".to_string(), "(a.b.f)(x)"),
            ("(o.f)(1)(2)".to_string(), "(o.f)(1)(2)"),
            ("(o.f)(1).show()".to_string(), "(o.f)(1).show()"),
            ("(self.f)(self.v)".to_string(), "(self.f)(self.v)"),
            ("(o?.f)(1)".to_string(), "(o?.f)(1)"),
            ("g((o.f)(1), (o.f)(2))".to_string(), "g((o.f)(1), (o.f)(2))"),
            (format!("(o.f)(1){chain}"), "(o.f)(1)"),
        ] {
            let src = format!("fn main() {{\n    let n = {body};\n}}\n");
            let once = format_source(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert!(once.contains(kept), "{src}\n=>\n{once}");
            stable(&once);
        }
        // A statement, too.
        stable("fn main() {\n    (o.f)(1);\n}\n");
        // Parens around any other callee are still dropped, and a method
        // call stays one.
        for (body, want) in [("(f)(1)", "f(1)"), ("(m::f)(1)", "m::f(1)"), ("(fs[0])(1)", "fs[0](1)"), ("o.f(1)", "o.f(1)")] {
            let src = format!("fn main() {{\n    let n = {body};\n}}\n");
            let once = format_source(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert!(once.contains(&format!("let n = {want};")), "{src}\n=>\n{once}");
        }
    }

    #[test]
    fn member_after_try_keeps_its_meaning() {
        // #1540: `r? .len()` is `(r?).len()`; printing it as `r?.len()`
        // would turn it into optional access.
        let chain = ".show().len()".repeat(7);
        for body in [
            "r? .len()".to_string(),
            "r?\n        .len()".to_string(),
            "r? .text".to_string(),
            "r? .text.len()".to_string(),
            format!("r? .text{chain}"),
            format!("r? {chain}"),
        ] {
            let src = format!("fn main() {{\n    let n = {body};\n}}\n");
            let once = format_source(&src).unwrap_or_else(|e| panic!("{src}: {e:?}"));
            assert_eq!(shape(&once), shape(&src), "meaning changed:\n{src}\n=>\n{once}");
            assert!(once.contains("(r?)"), "{once}");
            stable(&once);
        }
        // Unbroken `?.` is optional access and stays as written.
        stable("fn main() {\n    let n = r?.text;\n}\n");
        let src = format!("fn main() {{\n    let n = r?{chain};\n}}\n");
        let once = format_source(&src).unwrap();
        assert_eq!(shape(&once), shape(&src), "meaning changed:\n{once}");
        assert!(!once.contains("(r?)"), "{once}");
    }

    #[test]
    fn long_signature_wraps_parameters_not_the_return_type() {
        // #1743: `(params) -> Ret {` is measured as a whole; when it does not
        // fit, the parameters go one per line and `-> Ret {` stays together.
        let src = "fn lock_write_all(string path, Vec<string> packages, Vec<string> allow_include, Vec<string> scripts) -> Result<int, string> {\n    return Result::Ok(0);\n}\n\nfn lock_count_entries(string path, Vec<string> packages, Vec<string> allow_include, Vec<string> sc) {\n}\n";
        let expected = "\
fn lock_write_all(
    string path,
    Vec<string> packages,
    Vec<string> allow_include,
    Vec<string> scripts,
) -> Result<int, string> {
    return Result::Ok(0);
}

fn lock_count_entries(
    string path,
    Vec<string> packages,
    Vec<string> allow_include,
    Vec<string> sc,
) {}
";
        let formatted = format_source(src).unwrap();
        assert_eq!(formatted, expected);
        assert!(formatted.lines().all(|l| l.len() <= MAX_WIDTH), "{formatted}");
        assert_eq!(format_source(&formatted).unwrap(), formatted);
    }
}

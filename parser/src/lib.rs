//! Pratt parser for coil source.
//!
//! Builds a span-annotated `Expression` AST for the compiler pipeline.

use ast::{
    AdjustOp, AssignOp, AttrArgs, AttrLit, Attribute, EnumConstructPayload, EnumVariantPayload,
    Expression, FieldModifier, FnTypeSpelling, LetFieldPattern, LetPattern, MatchArm, Output, Pattern,
    PatternField, PatternOutput, PatternPayload, QuoteKind, QuotePart, RecordFieldDecl,
    RecordFieldValue, TypeParam, Visibility,
};
use std::{
    collections::HashSet,
    marker::PhantomData,
    num::ParseFloatError,
};

pub use chumsky::span::SimpleSpan;
use chumsky::{
    error::{Rich, RichReason},
    extra,
    pratt::{infix, left, none, postfix, prefix, right},
    prelude::{any, choice, custom, empty, just, none_of, recursive},
    text, IterParser, Parser,
};
use reporting::{ErrorCode, Label, Message};

#[repr(u16)]
enum Precedence {
    Assign,
    /// `??` null-coalesce (between Or and Assign).
    Coalesce,
    Or,
    And,
    /// `==` `!=`, left-associative.
    Equal,
    /// `..` / `..=` — below comparisons, non-associative (Phase P3).
    Range,
    /// `<` `<=` `>` `>=`, left-associative.
    Compare,
    /// Bitwise `|` < `^` < `&` < shifts, all above comparisons and
    /// left-associative (Rust order: `1 << 2 | 1` is 5, `6 & 3 | 8` is 10).
    BitOr,
    BitXor,
    BitAnd,
    Shift,
    Term,
    /// `*` `/` `%`, left-associative (`a * b / c` is `(a * b) / c`).
    Factor,
    /// `**`, right-associative and tighter than `*` (`2 * 3 ** 2` is 18,
    /// `2 ** 3 ** 2` is `2 ** 9`).
    Power,
    /// `as` — below unary `-` so `-1 as byte` is `(-1) as byte` (Rust-like).
    Cast,
    Negate,
    Unary,
    Call,
    Primary,
}

/// One item of a value block: a statement, or the expression before its
/// closing `}` that is the block's value.
enum BodyItem<'p> {
    Statement(Output<'p>),
    Value(Output<'p>),
}

/// An `if` parsed once, before it is known whether it is a statement or a
/// value (#2654): both forms are built from it.
struct IfTree<'p> {
    /// The whole `if … else …`.
    span: SimpleSpan,
    head: IfHead<'p>,
    then: IfBody<'p>,
    els: Option<IfElse<'p>>,
}

enum IfHead<'p> {
    Bool(Output<'p>),
    Let(PatternOutput<'p>, Output<'p>),
}

/// A branch's `{ … }`: its span with and without the braces, and its items
/// (statements not wrapped in [`Expression::Statement`]) with theirs.
struct IfBody<'p> {
    outer: SimpleSpan,
    inner: SimpleSpan,
    items: Vec<(BodyItem<'p>, SimpleSpan)>,
}

enum IfElse<'p> {
    Block(IfBody<'p>),
    If(Box<IfTree<'p>>),
}

impl<'p> IfTree<'p> {
    /// The statement parser takes the `if` at all: its first branch ends in
    /// no value. (When a later branch does, it takes the `if` without its
    /// `else` part, and what follows fails; [`Pratt::if_`] does that.)
    fn starts_statement(&self) -> bool {
        self.then.is_statements()
    }

    /// Every branch ends in a value, a final `match` with no `;` included
    /// (it is the branch's value in a value block, [`value_block`]), and
    /// there is an `else`: the `if` reads as a value even when its first
    /// branch is such a `match` (#3591).
    fn has_value_branches(&self) -> bool {
        self.then.ends_in_value()
            && match &self.els {
                None => false,
                Some(IfElse::Block(b)) => b.ends_in_value(),
                Some(IfElse::If(t)) => t.has_value_branches(),
            }
    }

    /// The `if` is a statement: no branch ends in a value.
    fn is_statement(&self) -> bool {
        self.then.is_statements()
            && match &self.els {
                None => true,
                Some(IfElse::Block(b)) => b.is_statements(),
                Some(IfElse::If(t)) => t.is_statement(),
            }
    }

    /// The statement `if`, as [`Pratt::if_`] builds it (bodies are blocks
    /// of statements spanning the inside of their braces).
    fn statement(self) -> Output<'p> {
        let span = self.span;
        let else_output = self.els.map(|e| match e {
            IfElse::Block(b) => b.statements(),
            IfElse::If(t) => t.statement(),
        });
        match self.head {
            IfHead::Let(pattern, scrutinee) => if_let_node(span, pattern, scrutinee, self.then.statements(), else_output),
            IfHead::Bool(cond) => {
                let mut branches: Vec<Output> = vec![(span, Box::new(Expression::Branch(Some(cond), self.then.statements())))];
                if let Some(else_output) = else_output {
                    match else_output.1.as_ref() {
                        Expression::If(more_branches) => branches.extend(more_branches.iter().cloned()),
                        _ => branches.push((span, Box::new(Expression::Branch(None, else_output)))),
                    }
                }
                (span, Box::new(Expression::If(branches)))
            }
        }
    }

    /// The `if` as a value, as the expression parser built it before #2654 (bodies are value
    /// blocks spanning their braces), wrapped in [`Expression::Expr`].
    fn value(self) -> Output<'p> {
        let span = self.span;
        let else_output = self.els.map(|e| match e {
            IfElse::Block(b) => b.value_block(),
            IfElse::If(t) => t.value(),
        });
        let node = match self.head {
            IfHead::Let(pattern, scrutinee) => if_let_node(span, pattern, scrutinee, self.then.value_block(), else_output),
            IfHead::Bool(cond) => {
                let mut branches: Vec<Output> = vec![(span, Box::new(Expression::Branch(Some(cond), self.then.value_block())))];
                if let Some(else_output) = else_output {
                    // An `else if` chain is one flat `If`, as a statement's.
                    if let Expression::Expr(inner) = else_output.1.as_ref()
                        && let Expression::If(more) = inner.1.as_ref()
                    {
                        branches.extend(more.iter().cloned());
                    } else {
                        branches.push((span, Box::new(Expression::Branch(None, else_output))));
                    }
                }
                (span, Box::new(Expression::If(branches)))
            }
        };
        (span, Box::new(Expression::Expr(node)))
    }
}

/// An `if let` node; a missing `else` is an empty block spanning the `if let`.
fn if_let_node<'p>(span: SimpleSpan, pattern: PatternOutput<'p>, scrutinee: Output<'p>, then_body: Output<'p>, else_output: Option<Output<'p>>) -> Output<'p> {
    let else_body = else_output.unwrap_or_else(|| (span, Box::new(Expression::Block(Vec::new()))));
    (
        span,
        Box::new(Expression::IfLet {
            scrutinee,
            then_arm: MatchArm { pattern, body: then_body },
            else_arm: MatchArm { pattern: (span, Pattern::Default), body: else_body },
        }),
    )
}

impl<'p> IfBody<'p> {
    fn is_statements(&self) -> bool {
        self.items.iter().all(|(item, _)| matches!(item, BodyItem::Statement(_)))
    }

    /// The last item is a value, or a `match` with no `;`.
    fn ends_in_value(&self) -> bool {
        match self.items.last() {
            Some((BodyItem::Value(_), _)) => true,
            Some((BodyItem::Statement(s), _)) => {
                matches!(s.1.as_ref(), Expression::ExprStatement(m) if matches!(m.1.as_ref(), Expression::Match { .. }) && m.0 == s.0)
            }
            None => false,
        }
    }

    /// A block of statements ([`Pratt::block`]).
    fn statements(self) -> Output<'p> {
        let statements = self
            .items
            .into_iter()
            .map(|(item, _)| match item {
                BodyItem::Statement(s) | BodyItem::Value(s) => s,
            })
            .collect();
        (self.inner, Box::new(Expression::Block(statements)))
    }

    /// A value block ([`Pratt::brace_body`] over wrapped items).
    fn value_block(self) -> Output<'p> {
        let items = self.items.into_iter().map(|(item, span)| match item {
            BodyItem::Statement(s) => BodyItem::Statement((span, Box::new(Expression::Statement(s)))),
            value => value,
        });
        value_block(self.outer, items)
    }
}

/// The value block of `items` spanning `span`: its statements and the value
/// before its `}`; a final `match` statement with no `;` is the value.
fn value_block<'p>(span: SimpleSpan, items: impl IntoIterator<Item = BodyItem<'p>>) -> Output<'p> {
    let mut statements = Vec::new();
    let mut trailing = None;
    for item in items {
        match item {
            BodyItem::Statement(s) => statements.push(s),
            // Only before `}`, so only the last.
            BodyItem::Value(v) => trailing = Some(v),
        }
    }
    // `{ …; match x { … } }`: a final `match` with no `;` is the
    // body's value, as in any value block.
    if trailing.is_none()
        && let Some(tail) = statements.last().and_then(bare_statement_match)
    {
        let tail = tail.clone();
        statements.pop();
        statements.push(tail);
        return (span, Box::new(Expression::Block(statements)));
    }
    statements.extend(trailing);
    (span, Box::new(Expression::Block(statements)))
}

/// The `match` of a `match … { … }` statement written without `;` (its
/// `ExprStatement` has exactly the match's span; the `;` form extends past it).
fn bare_statement_match<'a, 'p>(stmt: &'a Output<'p>) -> Option<&'a Output<'p>> {
    let Expression::Statement(inner) = stmt.1.as_ref() else {
        return None;
    };
    let Expression::ExprStatement(m) = inner.1.as_ref() else {
        return None;
    };
    (matches!(m.1.as_ref(), Expression::Match { .. }) && inner.0 == m.0).then_some(m)
}

/// A lone `_` wildcard: not the start of an identifier such as `_b` (#1072).
fn wildcard_underscore<'a>() -> impl Parser<'a, &'a str, (), extra::Err<Rich<'a, char>>> + Clone {
    just('_')
        .then_ignore(
            any()
                .filter(|c: &char| c.is_alphanumeric() || *c == '_')
                .not(),
        )
        .ignored()
}

/// Whitespace and comments between tokens.
///
/// `// …` line comments and `/* … */` block comments (nestable) are trivia:
/// they may appear between any two tokens and never reach the AST. Tooling
/// that needs them (the formatter) reads [`comments::collect`]. `///` (exactly
/// three slashes) is a doc comment and stays a token for `docs_prefix`;
/// `////…` is an ordinary comment.
fn trivia<'a>() -> impl Parser<'a, &'a str, (), extra::Err<Rich<'a, char>>> + Clone {
    custom(|inp| {
        loop {
            match inp.peek() {
                Some(c) if c.is_whitespace() => inp.skip(),
                Some('/') => {
                    let before = inp.save();
                    let start = inp.cursor();
                    inp.skip();
                    match inp.peek() {
                        Some('*') => {
                            inp.skip();
                            let mut depth = 1usize;
                            while depth > 0 {
                                match inp.next() {
                                    Some('*') if inp.peek() == Some('/') => {
                                        inp.skip();
                                        depth -= 1;
                                    }
                                    Some('/') if inp.peek() == Some('*') => {
                                        inp.skip();
                                        depth += 1;
                                    }
                                    Some(_) => {}
                                    None => {
                                        return Err(Rich::custom(
                                            inp.span_since(&start),
                                            "unterminated block comment (missing `*/`)",
                                        ));
                                    }
                                }
                            }
                        }
                        Some('/') => {
                            inp.skip();
                            if inp.peek() == Some('/') {
                                let third = inp.save();
                                inp.skip();
                                let doc = inp.peek() != Some('/');
                                inp.rewind(third);
                                if doc {
                                    inp.rewind(before);
                                    return Ok(());
                                }
                            }
                            while inp.peek().is_some_and(|c| c != '\n') {
                                inp.skip();
                            }
                        }
                        _ => {
                            inp.rewind(before);
                            return Ok(());
                        }
                    }
                }
                _ => return Ok(()),
            }
        }
    })
}

macro_rules! op {
    ($operator: literal) => {
        just($operator).padded_by(trivia())
    };
}

macro_rules! keyword {
    ($word: literal) => {
        bare_keyword!($word).padded_by(trivia())
    };
}

/// `text::keyword($word)` without its per-failure cost: chumsky labels a
/// failed keyword `TextExpected::Identifier`, which `Rich` turns into a
/// pattern with `format!("{:?}")` on every alternative tried, a fifth of
/// all parse time. This one labels it with the same text, spelled once.
macro_rules! bare_keyword {
    ($word: literal) => {
        text::ident()
            .try_map(|word: &str, span| {
                if word == $word {
                    Ok(())
                } else {
                    Err(<Rich<'_, char> as chumsky::label::LabelError<&str, _>>::expected_found(
                        [text::TextExpected::<()>::AnyIdentifier],
                        None,
                        span,
                    ))
                }
            })
            .to_slice()
            .labelled(concat!("'\"", $word, "\"'"))
    };
}

macro_rules! output {
    ($kind: tt) => {
        |v, e| (e.span(), Box::new(Expression::$kind(v)))
    };
    ($kind: tt) => {
        |(lhs, rhs), e| (e.span(), Box::new(Expression::$kind(lhs, rhs)))
    };
}

pub mod ast;
pub mod comments;
pub mod doc_examples;
pub mod fmt;
pub mod idiom;
pub mod test_headers;

pub use ast::item_docs;
pub use fmt::{format_program, format_program_noted, format_range, format_source};

#[derive(Default)]
pub struct Pratt<'pratt> {
    _data: PhantomData<&'pratt ()>,
}

/// Join `a`, `b`, `C` into `a::b::C` for a `'src` AST borrow. One segment
/// borrows it directly; longer paths leak the joined string (as the
/// multi-segment `Construct` head always has).
/// An integer literal: decimal digits, or `0x` / `0o` / `0b` and digits in
/// that radix, with `_` between digits (`0xff_ff`, `1_000`, #1849). Yields
/// the magnitude, or why the digits are not one.
fn int_literal<'a>() -> impl Parser<'a, &'a str, Result<i128, String>, extra::Err<Rich<'a, char>>> + Clone {
    let body = |radix: u32| {
        any()
            .filter(move |c: &char| c.is_digit(radix) || *c == '_')
            .repeated()
            .to_slice()
            .map(move |digits: &str| int_digits(digits, radix))
    };
    let decimal = text::int(10)
        .then(just('_').then(body(10)).or_not())
        .to_slice()
        .map(|digits: &str| int_digits(digits, 10));
    choice((
        just("0x").ignore_then(body(16)),
        just("0o").ignore_then(body(8)),
        just("0b").ignore_then(body(2)),
        decimal,
    ))
}

/// The value of `digits` in `radix`, `_` separators dropped. A separator
/// goes between two digits: not first, last, or doubled.
fn int_digits(digits: &str, radix: u32) -> Result<i128, String> {
    if digits.is_empty() {
        return Err("expected digits after the radix prefix".to_string());
    }
    if digits.starts_with('_') || digits.ends_with('_') || digits.contains("__") {
        return Err("`_` in a number goes between two digits".to_string());
    }
    let plain: String = digits.chars().filter(|c| *c != '_').collect();
    i128::from_str_radix(&plain, radix)
        .ok()
        .filter(|v| *v <= i64::MAX as i128 + 1)
        .ok_or_else(|| "integer literal is too large for `int`".to_string())
}

/// [`int_literal`] as an `int`, a too-large or malformed one reported at
/// its span (as 0). `negative` allows `int`'s minimum (`-0x8000_…`).
fn int_literal_i64<'a>(
    negative: bool,
) -> impl Parser<'a, &'a str, i64, extra::Err<Rich<'a, char>>> + Clone {
    int_literal().validate(move |v, e, emitter| {
        let signed = v.map(|n| if negative { -n } else { n });
        match signed {
            Ok(n) if (i64::MIN as i128..=i64::MAX as i128).contains(&n) => n as i64,
            Ok(_) => {
                emitter.emit(Rich::custom(e.span(), "integer literal is too large for `int`"));
                0
            }
            Err(msg) => {
                emitter.emit(Rich::custom(e.span(), msg));
                0
            }
        }
    })
}

/// The value of one integer literal's text, as [`int_literal`] reads it.
/// The formatter compares literals by value (#1849).
pub(crate) fn int_literal_value(text: &str) -> Option<i128> {
    let (radix, digits) = match text.get(..2) {
        Some("0x") => (16, &text[2..]),
        Some("0o") => (8, &text[2..]),
        Some("0b") => (2, &text[2..]),
        _ => (10, text),
    };
    int_digits(digits, radix).ok()
}

fn join_path_segments(mut segments: Vec<&str>) -> &str {
    if segments.len() == 1 {
        return segments.pop().unwrap_or_default();
    }
    Box::leak(segments.join("::").into_boxed_str())
}

fn first_duplicate_name<'a, I>(names: I) -> Option<&'a str>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen = HashSet::new();
    names.into_iter().find(|&name| !seen.insert(name)).map(|v| v as _)
}

fn duplicate_field_error<'src>(
    names: impl IntoIterator<Item = &'src str>,
    span: SimpleSpan,
) -> Option<Rich<'src, char>> {
    first_duplicate_name(names).map(|name| Rich::custom(span, format!("Duplicate field `{name}`")))
}

/// Like [`duplicate_field_error`], but each name carries its own span and
/// the error points at the second occurrence instead of the whole list.
fn duplicate_field_error_at<'src>(
    fields: impl IntoIterator<Item = (&'src str, SimpleSpan)>,
) -> Option<Rich<'src, char>> {
    let mut seen = HashSet::new();
    fields
        .into_iter()
        .find(|(name, _)| !seen.insert(*name))
        .map(|(name, span)| Rich::custom(span, format!("Duplicate field `{name}`")))
}

fn is_duplicate_field_parse_error(err: &Rich<'_, char>) -> bool {
    matches!(
        err.reason(),
        RichReason::Custom(msg) if msg.starts_with("Duplicate field `")
    )
}

impl<'pratt> Pratt<'pratt> {
    fn int(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        int_literal_i64(false)
            .labelled("integer")
            .map_with(output!(Integer))
    }

    fn float(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // The fraction is any digits: `text::int` stops at a leading zero
        // (`0.05`, #997).
        text::int(10)
            .then(just(".").then(text::digits(10)))
            .to_slice()
            .from_str()
            .validate(|v: Result<f64, ParseFloatError>, e, emitter| match v {
                Ok(value) => value,
                Err(msg) => {
                    emitter.emit(Rich::custom(e.span(), msg.to_string()));

                    0_f64
                }
            })
            .labelled("float")
            .map_with(output!(Float))
    }

    /// Body of a `"..."` literal (between the quotes).
    ///
    /// A backslash escapes the next character, so `\"` is content and does not
    /// end the literal. The returned slice is the raw source (escapes intact);
    /// [`crate::codegen::unescape_coil_string`] expands them later.
    fn string_lit_body(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, &'pratt str, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        choice((just('\\').then(any()).ignored(), none_of('"').ignored()))
            .repeated()
            .to_slice()
    }

    fn string(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        just('"')
            .ignore_then(self.string_lit_body())
            .then_ignore(just('"'))
            .map_with(output!(String))
            .labelled("string")
    }
    fn ident(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        text::ident().padded_by(trivia()).map_with(output!(Identifier))
    }

    /// Shared type-atom parser: arrays, tuples, `forall`, projections, names.
    fn type_annotation_atoms<T>(
        &self,
        type_ann: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    where
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    {
        use chumsky::Parser;
        let array_type = type_ann
            .clone()
            .then(
                op!(";")
                    .ignore_then(choice((
                        int_literal_i64(false)
                            .map_with(|n, e| (e.span(), Box::new(Expression::Integer(n)))),
                        text::ident().padded_by(trivia()).map_with(output!(Type)),
                    )))
                    .or_not(),
            )
            .delimited_by(op!('['), op!(']'))
            .map_with(|(elem, n_opt), e| match n_opt {
                Some(n) => (e.span(), Box::new(Expression::Array(vec![elem, n]))),
                None => (e.span(), Box::new(Expression::Array(vec![elem]))),
            });
        let paren_type = self.paren_type(type_ann.clone());
        let named_type = text::ident()
            .padded_by(trivia())
            .then(
                type_ann
                    .clone()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!('<'), op!('>'))
                    .or_not(),
            )
            .map_with(|(name, args_opt), e| match args_opt {
                Some(args) => (e.span(), Box::new(Expression::TypeApp { name, args })),
                None => (e.span(), Box::new(Expression::Type(name))),
            });
        // `Owner::Name` (associated type) or a module path `a::b::Name`;
        // the checker picks which from what `Owner` names.
        let projection_type = text::ident()
            .padded_by(trivia())
            .separated_by(op!("::"))
            .at_least(2)
            .collect::<Vec<_>>()
            .map(|mut segments| {
                let name = segments.pop().unwrap_or_default();
                (join_path_segments(segments), name)
            })
            .then(
                type_ann
                    .clone()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!('<'), op!('>'))
                    .or_not(),
            )
            .map_with(|((owner, name), args_opt), e| {
                (
                    e.span(),
                    Box::new(Expression::TypeProjection {
                        owner,
                        name,
                        args: args_opt.unwrap_or_default(),
                    }),
                )
            });
        let forall_type = keyword!("forall")
            .ignore_then(
                self.single_type_param()
                    .separated_by(op!(","))
                    .at_least(1)
                    .collect::<Vec<_>>(),
            )
            .then_ignore(op!("."))
            .then(type_ann.clone())
            .map_with(|(params, ty), e| {
                (
                    e.span(),
                    Box::new(Expression::Forall {
                        params,
                        ty: Box::new(ty),
                    }),
                )
            });
        choice((
            array_type,
            paren_type,
            forall_type,
            projection_type,
            named_type,
        ))
    }

    /// Type annotation: bare identifiers, `[T]`, `[T; N]`, `(T1, T2, ...)`,
    /// `(T)`, `T -> R`, or `fn(T x, ...args) -> R` / `fn(T) -> R`.
    ///
    /// Every type position (parameters, returns, fields, `let`, generic
    /// args, aliases) shares this one grammar (#1391).
    fn type_annotation(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use chumsky::Parser;
        recursive(|type_ann| {
            let base_atom = self.type_annotation_atoms(type_ann.clone());
            let fn_sig_type = keyword!("fn")
                .ignore_then(self.fn_type_params(type_ann.clone()))
                .then(op!("->").ignore_then(type_ann.clone()))
                .map_with(|(params, ret), e| {
                    (e.span(), Box::new(Expression::TypeFn { params, ret, spelling: FnTypeSpelling::Fn }))
                });
            // `extern fn(T x) -> R`: a C function pointer (#3272); no `->` is
            // a `void` one.
            let extern_fn_type = keyword!("extern")
                .ignore_then(keyword!("fn"))
                .ignore_then(self.fn_type_params(type_ann.clone()))
                .then(op!("->").ignore_then(type_ann.clone()).or_not())
                .map_with(|(params, ret), e| {
                    let ret = ret.unwrap_or_else(|| (e.span(), Box::new(Expression::Tuple(Vec::new()))));
                    (e.span(), Box::new(Expression::TypeFn { params, ret, spelling: FnTypeSpelling::Extern }))
                });
            // `readonly T` qualifies the atom it prefixes, so
            // `readonly P -> int` is `(readonly P) -> int`.
            let readonly_type = recursive(|readonly_type| {
                keyword!("readonly")
                    .ignore_then(choice((readonly_type, fn_sig_type.clone(), base_atom.clone())))
                    .map_with(|inner, e| (e.span(), Box::new(Expression::Readonly(inner))))
            });
            choice((extern_fn_type, readonly_type, fn_sig_type, base_atom))
                .then(op!("->").ignore_then(type_ann.clone()).or_not())
                .map_with(|(lhs, rhs), e| match rhs {
                    Some(ret) => (
                        e.span(),
                        Box::new(Expression::TypeFn { params: lhs, ret, spelling: FnTypeSpelling::Arrow }),
                    ),
                    None => lhs,
                })
        })
    }

    /// Parameter list of a `fn(...) -> R` type: `(T x, U... rest)` like a
    /// declaration, `(... args)`, or names left out: `(int, string)`.
    /// An unnamed parameter is an `Argument` with an empty name.
    fn fn_type_params<T>(
        &self,
        ty_parser: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    where
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    {
        let unnamed_arg = ty_parser
            .clone()
            .then_ignore(choice((op!(','), op!(')'))).rewind())
            .map_with(|ty, e| {
                (
                    e.span(),
                    Box::new(Expression::Argument {
                        docs: vec![],
                        ty: Some(ty),
                        name: "",
                        is_rest: false,
                    }),
                )
            });
        // Each parameter's type parsed once (#2654): trying the named list,
        // whose parameters try their type as `T... rest` and then as
        // `T name`, and then the unnamed one parsed each type three times,
        // so `fn(fn(fn(int) -> int) -> int) -> int` took time exponential in
        // its depth. Here the token after the first parameter's type picks
        // the list, and every later parameter is read as that list reads
        // it. A list that is not well formed is then read by those two
        // parsers as before, for their diagnostics.
        let name = || text::ident().padded_by(trivia());
        let named_tail = choice((
            op!("...").ignore_then(name()).map(|n| (n, true)),
            name().map(|n| (n, false)),
        ));
        let argument = |(docs, ty, (name, is_rest)): (Vec<&'pratt str>, Option<Output<'pratt>>, (&'pratt str, bool)), span| {
            (span, Box::new(Expression::Argument { docs, ty, name, is_rest }))
        };
        let named_param = self
            .docs_prefix()
            .then(choice((
                op!("...").ignore_then(name()).map(|n| (None, (n, true))),
                ty_parser.clone().then(named_tail.clone()).map(|(ty, n)| (Some(ty), n)),
            )))
            .map_with(move |(docs, (ty, n)), e| argument((docs, ty, n), e.span()));
        let more = |p| op!(',').ignore_then(p).repeated().collect::<Vec<_>>().then_ignore(op!(',').or_not());
        let named_more = more(named_param.boxed());
        let unnamed_more = more(unnamed_arg.clone().boxed());
        // The token after the first parameter's type picks the list, and
        // the rest of it is read as that list reads it. Each part notes
        // where it ends: the first parameter's span ends there.
        let params = self
            .docs_prefix()
            .then(choice((
                op!("...")
                    .ignore_then(name())
                    .map_with(|n, e| (n, e.span().end))
                    .then(named_more.clone())
                    .map(|((n, end), more)| (None, (n, true), end, Ok(more))),
                ty_parser
                    .clone()
                    .map_with(|ty, e| (ty, e.span().end))
                    .then(choice((
                        named_tail
                            .map_with(|n, e| (Some(n), e.span().end))
                            .then(named_more)
                            .map(|((n, end), more)| (n, end, Ok(more))),
                        choice((op!(','), op!(')')))
                            .rewind()
                            .ignore_then(unnamed_more)
                            .map(|more| (None, 0, Err(more))),
                    )))
                    .map(|((ty, ty_end), (n, n_end, rest))| match n {
                        Some(n) => (Some(ty), n, n_end, rest),
                        None => (Some(ty), ("", false), ty_end, rest),
                    }),
            )))
            .map_with(|(docs, part), e| (docs, part, e.span().start));
        let once = params
            .map_with(|params, e| (params, e.span()))
            .delimited_by(op!("("), op!(")"))
            .try_map(move |((docs, part, start), inside), span| {
                let (ty, n, end, rest) = part;
                let at = SimpleSpan::from(start..end);
                let args: Vec<Output<'pratt>> = match rest {
                    Ok(more) => std::iter::once(argument((docs, ty, n), at)).chain(more).collect(),
                    Err(more) if docs.is_empty() => std::iter::once((
                        at,
                        Box::new(Expression::Argument { docs, ty, name: "", is_rest: false }),
                    ))
                    .chain(more)
                    .collect(),
                    Err(_) => return Err(Rich::custom(span, "an unnamed parameter with a doc comment")),
                };
                Ok((inside, Box::new(Expression::Fragment(args))))
            });
        let named = self.arg_list_typed(ty_parser);
        let unnamed = unnamed_arg
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .map_with(output!(Fragment))
            .delimited_by(op!("("), op!(")"));
        choice((once, named, unnamed)).labelled("parameter list")
    }

    /// One type parameter: `T`, `T: Num + Eq`, `F: * -> *`, or
    /// `c: * -> Constraint`.
    ///
    /// After `:`, either class bounds or a kind annotation. A kind annotation
    /// may be followed by class bounds separated with a comma.
    fn single_type_param(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, TypeParam<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        use crate::ast::Kind;

        let kind_ann = recursive(|kind| {
            let atom = just('*')
                .padded_by(trivia())
                .to(Kind::Type)
                .or(keyword!("Constraint").to(Kind::Constraint))
                .or(kind.clone().delimited_by(op!("("), op!(")")));

            atom.then(op!("->").ignore_then(kind).or_not())
                .map(|(domain, codomain)| match codomain {
                    Some(codomain) => Kind::Arrow(Box::new(domain), Box::new(codomain)),
                    None => domain,
                })
        });

        let class_bound = text::ident().padded_by(trivia()).then_ignore(op!(":").not());
        let class_bounds = class_bound
            .separated_by(op!("+"))
            .at_least(1)
            .collect::<Vec<_>>();

        // After `:`, try kind first (leading `*` or `(`), else class bounds.
        let after_colon = kind_ann
            .then(op!(",").ignore_then(class_bounds.clone()).or_not())
            .map(|(kind, bounds)| (bounds.unwrap_or_default(), kind))
            .or(class_bounds.map(|bounds| (bounds, Kind::Type)));

        text::ident()
            .padded_by(trivia())
            .then(op!(":").ignore_then(after_colon).or_not())
            .map(|(name, ann)| {
                let (bounds, kind) = ann.unwrap_or_else(|| (Vec::new(), Kind::Type));
                TypeParam { name, bounds, kind }
            })
    }

    /// `<T, U: Num + Eq, F: * -> *, ...>` — optional generic type parameter list.
    ///
    /// Returns an empty `Vec` when no `<` is found.
    fn type_param_list(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Vec<TypeParam<'pratt>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        self.single_type_param()
            .separated_by(op!(","))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!("<"), op!(">"))
            .or_not()
            .map(|opt| opt.unwrap_or_default())
    }

    fn expr(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        recursive(|expr| {
            // Value-block items (`match` arms, `if` branches, lambda bodies)
            // and the `if` expression.
            let (stmt, if_value) = self.value_statement_parsers(expr.clone());
            let atom = choice((
                // `match` and `if` are keyword atoms — registered before
                // `self.ident()` so the identifier parser refuses
                // to match them.
                choice((
                    self.match_expr(expr.clone(), stmt.clone()),
                    if_value,
                )),
                // `done` stays a keyword builtin. `dload` / `declare` /
                // `invoke` are ordinary calls resolved via `use ffi::{…}`.
                self.done_(expr.clone()),
                self.resume_(expr.clone()),
                self.yield_expr_(expr.clone()),
                // `raise expr` as an expression atom (also a statement).
                keyword!("raise")
                    .ignore_then(expr.clone())
                    .map_with(|inner, e| (e.span(), Box::new(Expression::Raise(inner)))),
                // `panic expr` as an expression atom (also a statement).
                keyword!("panic")
                    .ignore_then(expr.clone())
                    .map_with(|inner, e| (e.span(), Box::new(Expression::Panic(inner)))),
                // `()`, `(e)`, `(e,)`, `(a, b, c)`: tuples and groups.
                self.paren_atom(expr.clone()),
                // `[a, b, c]` — array atom.
                self.array_atom(expr.clone()),
                self.dict_atom(expr.clone()),
                // `EnumName::Variant(args)` — qualified constructor
                // application. MUST be tried before `qualified_access`
                // so multi-segment paths (`ffi::types::Int`) and enum
                // unit/tuple/record shapes win over static field access.
                // `name!(…)` before `construct` / `ident`, which would take
                // the name and stop at `!`.
                self.macro_call(expr.clone()),
                self.construct(expr.clone()),
                self.qualified_access(),
                self.new_readonly_removed(),
                self.instantiate(expr.clone()),
                // float comes before int so that `1.0` is parsed as a
                // float, not an `int` `1` followed by a stray `.0`.
                self.float(),
                self.int(),
                self.string(),
                // Keyword atoms come before self.ident() so they're
                // registered in chumsky's KEYWORDS set before the
                // identifier parser is built (which then refuses to
                // match them).
                keyword!("true")
                    .map_with(|state, e| (e.span(), Box::new(Expression::Bool(state == "true"))))
                    .labelled("boolean"),
                keyword!("false")
                    .map_with(|state, e| (e.span(), Box::new(Expression::Bool(state == "true"))))
                    .labelled("boolean"),
                keyword!("new")
                    .ignore_then(self.item_path())
                    .map_with(|class, e| {
                        let class_output = (e.span(), Box::new(Expression::Identifier(class)));
                        (
                            e.span(),
                            Box::new(Expression::Instantiate(class_output, None)),
                        )
                    })
                    .labelled("new"),
                // Contextual `quote kind { … }`; `quote(x)` stays a call.
                self.quote_atom(expr.clone()),
                // `comptime { … }` in an expression: a block computed while
                // compiling (`comptime e` with any other operand is a prefix).
                keyword!("comptime")
                    .ignore_then(self.brace_body(stmt.clone()))
                    .map_with(|body, e| (e.span(), Box::new(Expression::ComptimeBlock(body)))),
                // Anonymous `fn (…)` before `ident` so `fn` stays a keyword.
                self.lambda_atom(expr.clone(), stmt),
                self.ident(),
            ));

            
            atom.pratt((
                // No postfix `!` here — it would conflict with `!=`
                // (which should be parsed as a single infix operator).
                // Prefix `!` is logical NOT; prefix `~` is bitwise NOT on integers.
                infix(
                    left(Precedence::Shift as u16),
                    op!("<<"),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::Shl(lhs, rhs))),
                ),
                infix(
                    left(Precedence::Shift as u16),
                    op!(">>"),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::Shr(lhs, rhs))),
                ),
                infix(
                    left(Precedence::BitAnd as u16),
                    op!('&'),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::BitAnd(lhs, rhs))),
                ),
                infix(
                    right(Precedence::And as u16),
                    op!("&&"),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::And(lhs, rhs))),
                ),
                infix(
                    left(Precedence::BitOr as u16),
                    op!('|'),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::BitOr(lhs, rhs))),
                ),
                infix(right(Precedence::Or as u16), op!("||"), |lhs, _, rhs, e| {
                    (e.span(), Box::new(Expression::Or(lhs, rhs)))
                }),
                // `**` before `*` so the digraph wins.
                infix(right(Precedence::Power as u16), op!("**"), |lhs, _, rhs, e| {
                    (e.span(), Box::new(Expression::Pow(lhs, rhs)))
                }),
                infix(
                    left(Precedence::Factor as u16),
                    choice((op!("*"), op!("/"), op!("%"))),
                    |lhs, op, rhs, e| {
                        (
                            e.span(),
                            Box::new(match op {
                                "*" => Expression::Mul(lhs, rhs),
                                "/" => Expression::Div(lhs, rhs),
                                "%" => Expression::Mod(lhs, rhs),
                                _ => unreachable!("No other operators"),
                            }),
                        )
                    },
                ),
                infix(
                    left(Precedence::Compare as u16),
                    choice((op!(">="), op!("<="), op!(">"), op!("<"))),
                    |lhs, op, rhs, e| {
                        (
                            e.span(),
                            Box::new(match op {
                                ">" => Expression::Gt(lhs, rhs),
                                ">=" => Expression::Geq(lhs, rhs),
                                "<=" => Expression::Leq(lhs, rhs),
                                "<" => Expression::Le(lhs, rhs),
                                _ => unreachable!("No more comparison operators"),
                            }),
                        )
                    },
                ),
                // `..=` before `..` so the digraph wins. Non-associative
                // (reject `a..b..c`). Float `1.0` stays an atom; postfix
                // `.field` requires an ident after `.`, so `0..10` is fine.
                infix(
                    none(Precedence::Range as u16),
                    choice((op!("..="), op!(".."))),
                    |lhs, op, rhs, e| {
                        (
                            e.span(),
                            Box::new(Expression::Range {
                                start: lhs,
                                end: rhs,
                                inclusive: op == "..=",
                            }),
                        )
                    },
                ),
                infix(
                    left(Precedence::Equal as u16),
                    choice((op!("=="), op!("!="))),
                    |lhs, op, rhs, e| {
                        (
                            e.span(),
                            Box::new(match op {
                                "==" => Expression::Eq(lhs, rhs),
                                "!=" => Expression::Neq(lhs, rhs),
                                _ => unreachable!("No more equality operators"),
                            }),
                        )
                    },
                ),
                infix(left(Precedence::BitXor as u16), op!('^'), |lhs, _, rhs, e| {
                    (e.span(), Box::new(Expression::Xor(lhs, rhs)))
                }),
                infix(
                    right(Precedence::Assign as u16),
                    choice((
                        op!("**="),
                        op!("<<="),
                        op!(">>="),
                        op!("+="),
                        op!("-="),
                        op!("*="),
                        op!("/="),
                        op!("%="),
                        op!("&="),
                        op!("|="),
                        op!("^="),
                    )),
                    |lhs, op, rhs, e| {
                        let assign_op = match op {
                            "+=" => AssignOp::Add,
                            "-=" => AssignOp::Sub,
                            "*=" => AssignOp::Mul,
                            "/=" => AssignOp::Div,
                            "%=" => AssignOp::Mod,
                            "**=" => AssignOp::Pow,
                            "<<=" => AssignOp::Shl,
                            ">>=" => AssignOp::Shr,
                            "&=" => AssignOp::BitAnd,
                            "|=" => AssignOp::BitOr,
                            "^=" => AssignOp::BitXor,
                            _ => unreachable!("No other compound assignment operators"),
                        };
                        (
                            e.span(),
                            Box::new(Expression::CompoundAssign(lhs, assign_op, rhs)),
                        )
                    },
                ),
                infix(
                    right(Precedence::Assign as u16),
                    op!("="),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::Assignment(lhs, rhs))),
                ),
                prefix(
                    Precedence::Unary as u16,
                    choice((op!("++"), op!("--"))),
                    |op, rhs, e| {
                        (
                            e.span(),
                            Box::new(Expression::Adjust {
                                op: if op == "++" {
                                    AdjustOp::Inc
                                } else {
                                    AdjustOp::Dec
                                },
                                prefix: true,
                                target: rhs,
                            }),
                        )
                    },
                ),
                // `readonly e` (`'r'`): `e`'s value seen read-only, for any
                // `e` (`readonly p.inner`, `readonly new P(1)`, `readonly [1]`).
                // `comptime e` (`'c'`): `e` computed while compiling; binds
                // like `-`, so `comptime f(x)? + 1` adds at run time.
                // `typeof e` (`'t'`): compile-time type name (string). As a
                // unary prefix, `typeof(x) == "T"` compares the name (#1773).
                prefix(
                    Precedence::Negate as u16,
                    choice((
                        op!('-'),
                        op!('~'),
                        op!('+'),
                        op!('!'),
                        keyword!("readonly").to('r'),
                        keyword!("mut").to('m'),
                        keyword!("comptime").to('c'),
                        keyword!("typeof").to('t'),
                    )),
                    |c, rhs, e| {
                        (
                            e.span(),
                            Box::new(match c {
                                '-' => Expression::Negate(rhs),
                                '+' => Expression::Positive(rhs),
                                '~' => Expression::Not(rhs),
                                '!' => Expression::LogicalNot(rhs),
                                'r' => Expression::Readonly(rhs),
                                // `mut e`: a borrow of the place `e`, kept as
                                // a call of the prelude's identity `__mut`.
                                'm' => Expression::Call {
                                    name: (rhs.0, Box::new(Expression::Identifier("__mut"))),
                                    args: Some(vec![rhs]),
                                },
                                'c' => Expression::Comptime(rhs),
                                't' => Expression::TypeOf(rhs),
                                _ => unreachable!("No other prefix operators"),
                            }),
                        )
                    },
                ),
                infix(left(Precedence::Term as u16), op!('-'), |lhs, _, rhs, e| {
                    (e.span(), Box::new(Expression::Sub(lhs, rhs)))
                }),
                infix(left(Precedence::Term as u16), op!('+'), |lhs, _, rhs, e| {
                    (e.span(), Box::new(Expression::Add(lhs, rhs)))
                }),
                // `??` between Or and Assign (right-associative).
                infix(
                    right(Precedence::Coalesce as u16),
                    op!("??"),
                    |lhs, _, rhs, e| (e.span(), Box::new(Expression::Coalesce(lhs, rhs))),
                ),
                postfix(
                    Precedence::Primary as u16,
                    choice((op!("++"), op!("--"))),
                    |lhs, op, e| {
                        (
                            e.span(),
                            Box::new(Expression::Adjust {
                                op: if op == "++" {
                                    AdjustOp::Inc
                                } else {
                                    AdjustOp::Dec
                                },
                                prefix: false,
                                target: lhs,
                            }),
                        )
                    },
                ),
                // `?.field` before bare `.` / `?` so the digraph wins.
                //
                // Both take leading trivia themselves (#1540): literals, a
                // `.field` ident and postfix `?` leave trailing whitespace
                // unconsumed, so `"abc"\n    .len()` must not depend on the
                // receiver. Requiring an ident after `.` keeps floats
                // (`1.5`, `1 .5` is an error) and ranges (`a ..b`) apart.
                postfix(
                    Precedence::Primary as u16,
                    trivia().ignore_then(just("?.")).ignore_then(text::ident()),
                    |lhs, field, e| (e.span(), Box::new(Expression::OptionalAccess(lhs, field))),
                ),
                postfix(
                    Precedence::Primary as u16,
                    trivia().ignore_then(just('.')).ignore_then(text::ident()),
                    |lhs, field, e| (e.span(), Box::new(Expression::Access(lhs, field))),
                ),
                // Postfix `?` must not steal the first `?` of `??`.
                postfix(
                    Precedence::Primary as u16,
                    just('?').then_ignore(just('?').not()),
                    |lhs, _, e| (e.span(), Box::new(Expression::Try(lhs))),
                ),
                postfix(
                    Precedence::Primary as u16,
                    expr.clone().map(Some).delimited_by(op!('['), op!(']')),
                    |lhs, index, e| (e.span(), Box::new(Expression::Index(lhs, index))),
                ),
                postfix(
                    Precedence::Call as u16,
                    self.params(expr.clone()),
                    |lhs, args, e| (e.span(), Box::new(Expression::Call { name: lhs, args })),
                ),
                // Below unary `-` so `-1 as byte` is `(-1) as byte`; still above
                // `*`/`+`/assignment so `c = m as byte` stays `c = (m as byte)`.
                postfix(
                    Precedence::Cast as u16,
                    op!("as").ignore_then(self.type_annotation()),
                    |lhs, ty, e| (e.span(), Box::new(Expression::Cast(lhs, ty))),
                ),
            ))
        })
        .map_with(output!(Expr))
    }

    fn block<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        stmt.repeated()
            .at_least(0)
            .collect()
            .map_with(output!(Block))
            .delimited_by(op!('{'), op!('}'))
    }

    /// Expression-valued brace body: statements followed by an optional bare
    /// trailing expression. Used by match arms and long-form lambdas.
    ///
    /// `item` is a value block's item parser from [`Self::statement_parsers`].
    fn brace_body<
        S: Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        item: S,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        item.repeated()
            .collect::<Vec<_>>()
            .delimited_by(op!("{"), op!("}"))
            .map_with(|items, e| value_block(e.span(), items))
    }

    fn arg_list_typed<T>(
        &self,
        ty_parser: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    where
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    {
        // `... name` (tuple rest), `T... name` (homogeneous rest), or `T name` (fixed).
        let tuple_rest_arg = self
            .docs_prefix()
            .then(op!("...").ignore_then(text::ident().padded_by(trivia())))
            .map_with(|(docs, name), e| {
                (
                    e.span(),
                    Box::new(Expression::Argument {
                        docs,
                        ty: None,
                        name,
                        is_rest: true,
                    }),
                )
            });
        let rest_arg = self
            .docs_prefix()
            .then(
                ty_parser
                    .clone()
                    .then_ignore(just("...").padded_by(trivia()))
                    .then(text::ident().padded_by(trivia())),
            )
            .map_with(|(docs, (ty, name)), e| {
                (
                    e.span(),
                    Box::new(Expression::Argument {
                        docs,
                        ty: Some(ty),
                        name,
                        is_rest: true,
                    }),
                )
            });
        let fixed_arg = self
            .docs_prefix()
            .then(ty_parser.clone().then(text::ident().padded_by(trivia())))
            .map_with(|(docs, (ty, name)), e| {
                (
                    e.span(),
                    Box::new(Expression::Argument {
                        docs,
                        ty: Some(ty),
                        name,
                        is_rest: false,
                    }),
                )
            })
            .labelled("typed parameter (`Type name`)");
        // Common mistake: Rust-style `name: Type` instead of coil `Type name`.
        let rust_style_param = self
            .docs_prefix()
            .then(text::ident().padded_by(trivia()))
            .then_ignore(op!(":"))
            .then(ty_parser.clone())
            .try_map(|((docs, name), _ty), span| {
                let _ = docs;
                Err(Rich::custom(
                    span,
                    format!(
                        "parameter `{name}` uses `name: Type` syntax; write `Type {name}` instead (for example `int {name}`)"
                    ),
                ))
            });
        // Bare `name)` / `name,` — consume the trailing delimiter so the
        // custom error span is at least as far as the typed-param failure
        // (which otherwise wins on `found ')' expected identifier`).
        let untyped_param = self
            .docs_prefix()
            .then(text::ident().padded_by(trivia()))
            .then(choice((op!(','), op!(')'))))
            .try_map(|((docs, name), _), span| {
                let _ = docs;
                Err(Rich::custom(
                    span,
                    format!(
                        "parameter `{name}` is missing a type; write `Type {name}` (for example `int {name}`)"
                    ),
                ))
            });
        let arg = tuple_rest_arg
            .or(rest_arg)
            .or(rust_style_param)
            .or(fixed_arg)
            .or(untyped_param);

        arg.separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .map_with(output!(Fragment))
            .delimited_by(op!("("), op!(")"))
            .labelled("parameter list")
    }

    fn arg_list(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.arg_list_typed(self.type_annotation())
    }

    /// Anonymous lambda: `fn (T x) use (y) => expr` or
    /// `fn (T x) { statement; … trailing_expr }`.
    ///
    /// Distinct from named `fn name(…)` declarations (`func`): this form has
    /// no name between `fn` and `(`. Optional `use (id, …)` after the param
    /// list lists explicit captures (same `use` keyword as module imports;
    /// disambiguated by position after `fn (…)`).
    ///
    /// Long-form bodies use the statement and expression handles from the
    /// surrounding recursive expression parser, avoiding construction-time
    /// re-entry through `statement()` → `expr()`.
    fn lambda_atom<
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        S: Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: E,
        stmt: S,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // `use (a, mut b)`: `mut` borrows the capture instead of copying it.
        let captures = keyword!("use")
            .ignore_then(
                keyword!("mut")
                    .or_not()
                    .then(text::ident().padded_by(trivia()))
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("("), op!(")")),
            )
            .or_not()
            .map(|opt| {
                let list = opt.unwrap_or_default();
                let borrows: Vec<&str> = list.iter().filter(|(m, _)| m.is_some()).map(|(_, n)| *n).collect();
                (list.into_iter().map(|(_, n)| n).collect::<Vec<_>>(), borrows)
            });

        let short_body = op!("=>").ignore_then(expr.clone());
        // Use only handles built inside the surrounding `recursive(|expr| …)`.
        let long_body = self.brace_body(stmt);

        keyword!("fn")
            .ignore_then(self.arg_list())
            .then(captures)
            .then(choice((short_body, long_body)))
            .map_with(|((args, (captures, borrows)), body), e| {
                (
                    e.span(),
                    Box::new(Expression::Lambda {
                        args,
                        captures,
                        borrows,
                        body,
                    }),
                )
            })
            .labelled("lambda")
    }

    /// Parse one `where` constraint: `Convert<A, B>` or unary `Num<T>`.
    fn where_constraint(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, ast::WhereConstraint<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        text::ident()
            .padded_by(trivia())
            .then(
                self.type_annotation()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("<"), op!(">")),
            )
            .map(|(class, args)| ast::WhereConstraint { class, args })
    }

    /// Optional `where Class<T1, T2>, …` clause after a function's return type.
    fn where_clause(
        &self,
    ) -> impl Parser<
        'pratt,
        &'pratt str,
        Vec<ast::WhereConstraint<'pratt>>,
        extra::Err<Rich<'pratt, char>>,
    > + Clone
           + 'pratt {
        keyword!("where")
            .ignore_then(
                self.where_constraint()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .at_least(1)
                    .collect(),
            )
            .or_not()
            .map(|opt| opt.unwrap_or_default())
    }

    /// Optional `uses {read, write}` clause after `where`: the effects a
    /// function declares. `uses` is a contextual word.
    fn uses_clause(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Option<ast::EffectDecl<'pratt>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        let name = text::ident().padded_by(trivia()).try_map(|w: &'pratt str, span| {
            if ast::EFFECT_NAMES.contains(&w) {
                Ok(w)
            } else {
                Err(Rich::custom(
                    span,
                    format!("unknown effect `{w}`; expected one of {}", ast::EFFECT_NAMES.join(", ")),
                ))
            }
        });
        text::ident()
            .filter(|w: &&str| *w == "uses")
            .padded_by(trivia())
            .ignore_then(
                name.separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}")),
            )
            .map_with(|uses, e| ast::EffectDecl {
                pure: false,
                uses,
                span: e.span(),
            })
            .or_not()
    }

    /// `requires expr` / `ensures expr` clauses after `uses`, each with an
    /// optional `, "message"`. Both words are contextual.
    fn contracts(
        &self,
        kinds: &'static [ast::ContractKind],
    ) -> impl Parser<'pratt, &'pratt str, Vec<ast::Contract<'pratt>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        self.contracts_with(self.expr(), kinds)
    }

    /// [`Self::contracts`] with the expression parser of the caller (a loop
    /// inside an expression must not build a fresh one: it recurses).
    fn contracts_with<
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: E,
        kinds: &'static [ast::ContractKind],
    ) -> impl Parser<'pratt, &'pratt str, Vec<ast::Contract<'pratt>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        // The clause's span runs from its keyword to the end of its
        // expression or message, without the trivia around it.
        let kind = trivia().ignore_then(text::ident().try_map(move |w: &'pratt str, span: SimpleSpan| {
            kinds
                .iter()
                .copied()
                .find(|k| k.keyword() == w)
                .map(|k| (k, span.start))
                .ok_or_else(|| Rich::custom(span, "expected a contract clause"))
        }));
        let expr = expr.map_with(|e, x| {
            let slice: &str = x.slice();
            let span: SimpleSpan = x.span();
            (e, slice.trim(), span.start + slice.trim_end().len())
        });
        let message = op!(',')
            .ignore_then(
                trivia().ignore_then(
                    just('"')
                        .ignore_then(self.string_lit_body())
                        .then_ignore(just('"'))
                        .map_with(|m, x| (m, x.span().end)),
                ),
            )
            .then_ignore(trivia())
            .or_not();
        kind.then(expr)
            .then(message)
            .map(|(((kind, start), (expr, text, expr_end)), message)| {
                let end = message.map_or(expr_end, |(_, end)| end);
                ast::Contract {
                    kind,
                    expr,
                    text,
                    message: message.map(|(m, _)| m),
                    span: SimpleSpan::from(start..end),
                }
            })
            .repeated()
            .collect()
    }

    /// `pure` before `fn`, and the `uses {…}` clause: one or neither. Both
    /// is an error, reported without stopping the parse.
    fn effect_decl(
        pure: Option<SimpleSpan>,
        uses: Option<ast::EffectDecl<'pratt>>,
        emitter: &mut chumsky::input::Emitter<Rich<'pratt, char>>,
    ) -> Option<ast::EffectDecl<'pratt>> {
        match (pure, uses) {
            (Some(_), Some(u)) => {
                emitter.emit(Rich::custom(
                    u.span,
                    "a `pure fn` has no `uses` clause; drop `pure` or the clause",
                ));
                Some(u)
            }
            (Some(p), None) => Some(ast::EffectDecl {
                pure: true,
                uses: Vec::new(),
                span: p,
            }),
            (None, uses) => uses,
        }
    }

    /// `gen` before `fn`. The removed spelling `async fn` is still parsed so
    /// the error can name `gen fn`.
    fn gen_kw(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Option<&'pratt str>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("gen")
            .or(bare_keyword!("async")
                .validate(|w, e, emitter| {
                    emitter.emit(Rich::custom(
                        e.span(),
                        "`async fn` was removed; write `gen fn` to declare a generator function",
                    ));
                    w
                })
                .padded_by(trivia()))
            .or_not()
    }

    /// `pure` before `fn` (a contextual word): its span.
    fn pure_kw(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Option<SimpleSpan>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        text::ident()
            .filter(|w: &&str| *w == "pure")
            .map_with(|_, e| e.span())
            .padded_by(trivia())
            .then_ignore(keyword!("fn").rewind())
            .or_not()
    }

    /// Parses the function *signature* (`gen? static? fn Name<T>(args) -> ret where …`)
    /// without consuming the body block.
    fn func_sig(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.gen_kw())
            .then(keyword!("static").or_not())
            .then(self.pure_kw())
            .then(keyword!("fn"))
            .then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then(self.arg_list())
            .then(op!("->").ignore_then(self.type_annotation()).or_not())
            .then(self.where_clause())
            .then(self.uses_clause())
            .then(self.contracts(FN_CONTRACTS))
            .validate(
                |(
                    (
                        (
                            ((((((((docs, is_coro), is_static), pure), _), name), type_params), args), returns),
                            where_constraints,
                        ),
                        uses,
                    ),
                    contracts,
                ),
                 e,
                 emitter| {
                    let effects = Self::effect_decl(pure, uses, emitter);
                    let empty_block = (e.span(), Box::new(Expression::Block(vec![])));
                    (
                        e.span(),
                        Box::new(Expression::Function {
                            docs,
                            attrs: vec![],
                            name,
                            is_coro: is_coro.is_some(),
                            is_static: is_static.is_some(),
                            type_params,
                            args,
                            returns,
                            where_constraints,
                            effects,
                            contracts,
                            body: Some(empty_block),
                        }),
                    )
                },
            )
    }

    /// `attr Name<T>(target, extras..., ...args) -> R { body }`
    fn attr_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(
                keyword!("attr")
                    .ignore_then(text::ident().padded_by(trivia()))
                    .then(self.type_param_list())
                    .then(self.arg_list_typed(self.type_annotation()))
                    .then(op!("->").ignore_then(self.type_annotation()).or_not())
                    .then(self.where_clause())
                    .then(self.block(self.statement())),
            )
            .map_with(
                |(docs, (((((name, type_params), args), returns), where_constraints), body)), e| {
                    (
                        e.span(),
                        Box::new(Expression::AttrDecl {
                            docs,
                            name,
                            type_params,
                            args,
                            returns,
                            where_constraints,
                            body,
                        }),
                    )
                },
            )
    }

    /// `derive Name(TypeDecl t) -> Items attrs(helper, …) { body }`
    ///
    /// `derive` and `attrs` are contextual words, so neither is reserved as
    /// an identifier elsewhere.
    fn derive_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let helpers = text::ident()
            .filter(|w: &&str| *w == "attrs")
            .padded_by(trivia())
            .ignore_then(
                text::ident()
                    .padded_by(trivia())
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("("), op!(")")),
            )
            .or_not()
            .map(Option::unwrap_or_default);
        self.docs_prefix()
            .then(
                text::ident()
                    .filter(|w: &&str| *w == "derive")
                    .padded_by(trivia())
                    .ignore_then(text::ident().padded_by(trivia()))
                    .then(self.arg_list_typed(self.type_annotation()))
                    .then(op!("->").ignore_then(self.type_annotation()).or_not())
                    .then(helpers)
                    .then(self.block(self.statement())),
            )
            .map_with(|(docs, ((((name, args), returns), helpers), body)), e| {
                (
                    e.span(),
                    Box::new(Expression::DeriveDecl {
                        docs,
                        name,
                        args,
                        returns,
                        helpers,
                        body,
                    }),
                )
            })
            .labelled("derive declaration")
    }

    /// `macro name(Expr a, …) -> Code { body }`
    ///
    /// `macro` is a contextual word (`use macro::{…}` is unaffected): a
    /// declaration needs a name and a parameter list after it.
    fn fn_macro_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(
                text::ident()
                    .filter(|w: &&str| *w == "macro")
                    .padded_by(trivia())
                    .ignore_then(text::ident().padded_by(trivia()))
                    .then(self.arg_list_typed(self.type_annotation()))
                    .then(op!("->").ignore_then(self.type_annotation()).or_not())
                    .then(self.block(self.statement())),
            )
            .map_with(|(docs, (((name, args), returns), body)), e| {
                (
                    e.span(),
                    Box::new(Expression::FnMacroDecl {
                        docs,
                        name,
                        args,
                        returns,
                        body,
                    }),
                )
            })
            .labelled("macro declaration")
    }

    /// `name!(args)`: a function-style macro use. `!` must be directly
    /// followed by `(`, so `a != b` and `!x` are unaffected.
    fn macro_call<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        trivia()
            .ignore_then(text::ident())
            .then_ignore(just("!(").rewind())
            .then_ignore(just('!'))
            .then(self.params(expr))
            .then_ignore(trivia())
            .map_with(|(name, args), e| {
                (
                    e.span(),
                    Box::new(Expression::MacroCall {
                        name,
                        args: args.unwrap_or_default(),
                    }),
                )
            })
    }

    /// `quote items|expr|stmts|type { template }`.
    ///
    /// The template is kept as text with `${expr}` / `$(expr) sep *` holes.
    /// Braces must balance; holes inside string literals are plain text.
    fn quote_atom<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let parts = recursive(|body| {
            let splice = just("${")
                .ignore_then(expr.clone().padded_by(trivia()))
                .then_ignore(just('}'))
                .map(|e| vec![QuotePart::Splice(e)]);
            let sep = none_of("*{}$() \t\r\n").repeated().at_most(2).to_slice();
            let repeat = just("$(")
                .ignore_then(expr.clone().padded_by(trivia()))
                .then_ignore(just(')'))
                .then(sep)
                .then_ignore(just('*'))
                .map(|(list, sep)| vec![QuotePart::Repeat { list, sep }]);
            let string_lit = just('"')
                .then(self.string_lit_body())
                .then(just('"'))
                .to_slice()
                .map(|t| vec![QuotePart::Lit(t)]);
            let nested = just('{')
                .to_slice()
                .then(body)
                .then(just('}').to_slice())
                .map(|((open, inner), close): ((&str, Vec<QuotePart>), &str)| {
                    let mut v = vec![QuotePart::Lit(open)];
                    v.extend(inner);
                    v.push(QuotePart::Lit(close));
                    v
                });
            let text = none_of("{}$\"")
                .repeated()
                .at_least(1)
                .to_slice()
                .map(|t| vec![QuotePart::Lit(t)]);
            let dollar = just('$').to_slice().map(|t| vec![QuotePart::Lit(t)]);
            choice((splice, repeat, string_lit, nested, text, dollar))
                .repeated()
                .collect::<Vec<Vec<QuotePart>>>()
                .map(|chunks| chunks.into_iter().flatten().collect::<Vec<_>>())
        });
        text::ident()
            .filter(|w: &&str| *w == "quote")
            .padded_by(trivia())
            .ignore_then(text::ident().try_map(|k: &str, span| {
                QuoteKind::from_name(k).ok_or_else(|| {
                    Rich::custom(span, "quote kind must be `items`, `expr`, `stmts` or `type`")
                })
            }))
            .then_ignore(trivia())
            .then(parts.delimited_by(just('{'), just('}')))
            .then_ignore(trivia())
            .map_with(|(kind, parts), e| (e.span(), Box::new(Expression::Quote { kind, parts })))
            .labelled("quote")
    }

    fn func<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.func_after_docs(stmt))
            .map_with(|(docs, mut func), e| {
                if let Expression::Function { docs: d, .. } = func.1.as_mut() {
                    *d = docs;
                }
                (e.span(), func.1)
            })
    }

    /// `#[…] gen? static? fn …` without a leading `///` prefix (docs applied by callers).
    fn func_after_docs<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.attr_list()
            .then(self.gen_kw())
            .then(keyword!("static").or_not())
            .then(self.pure_kw())
            .then(keyword!("fn"))
            .then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then(self.arg_list())
            .then(op!("->").ignore_then(self.type_annotation()).or_not())
            .then(self.where_clause())
            .then(self.uses_clause())
            .then(self.contracts(FN_CONTRACTS))
            .then(self.block(stmt).labelled("function body `{ ... }`"))
            .validate(|full, e, emitter| {
                let (
                    (
                        (
                            (
                                (
                                    (((((((attrs, is_coro), is_static), pure), _), name), type_params), args),
                                    returns,
                                ),
                                where_constraints,
                            ),
                            uses,
                        ),
                        contracts,
                    ),
                    body,
                ) = full;
                let effects = Self::effect_decl(pure, uses, emitter);
                (
                    e.span(),
                    Box::new(Expression::Function {
                        docs: Vec::new(),
                        attrs,
                        name,
                        is_coro: is_coro.is_some(),
                        is_static: is_static.is_some(),
                        type_params,
                        args,
                        returns,
                        where_constraints,
                        effects,
                        contracts,
                        body: Some(body),
                    }),
                )
            })
    }

    fn yield_expr_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("yield")
            .ignore_then(choice((
                keyword!("from").ignore_then(expr.clone()).map(Expression::YieldFrom),
                expr.map(Expression::Yield),
            )))
            .map_with(|node, e| (e.span(), Box::new(node)))
    }

    fn resume_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("resume")
            .ignore_then(expr.clone())
            .then(keyword!("with").ignore_then(expr).or_not())
            .map_with(|(target, arg), e| (e.span(), Box::new(Expression::Resume(target, arg))))
    }

    /// `region { … }`, with attributes before it (`#[memory(Arena)]`), or
    /// a plain block with attributes (`#[allow(E0141)] { … }`).
    fn region<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let block = self.block(stmt);
        let region = self
            .attr_list()
            .then_ignore(keyword!("region"))
            .then(block.clone())
            .map(|(attrs, body)| Expression::Region { attrs, body, bare: false });
        // `block` comes before this among the statement forms, so there is
        // at least one attribute here.
        let attributed = self
            .attr_list()
            .then(block)
            .map(|(attrs, body)| Expression::Region { attrs, body, bare: true });
        region.or(attributed).map_with(|node, e| (e.span(), Box::new(node)))
    }

    /// `defer { … }` or `defer use (a, b) { … }`.
    ///
    /// Optional `use (id, …)` after `defer` lists explicit captures from the
    /// enclosing function (same keyword and list shape as lambda captures).
    fn defer<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // `use (a, mut b)`: `mut` borrows the capture instead of copying it.
        let captures = keyword!("use")
            .ignore_then(
                keyword!("mut")
                    .or_not()
                    .then(text::ident().padded_by(trivia()))
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("("), op!(")")),
            )
            .or_not()
            .map(|opt| {
                let list = opt.unwrap_or_default();
                let borrows: Vec<&str> = list.iter().filter(|(m, _)| m.is_some()).map(|(_, n)| *n).collect();
                (list.into_iter().map(|(_, n)| n).collect::<Vec<_>>(), borrows)
            });

        keyword!("defer")
            .ignore_then(captures)
            .then(self.block(stmt))
            .map_with(|((captures, borrows), body), e| {
                (e.span(), Box::new(Expression::Defer { captures, borrows, body }))
            })
    }

    fn while_<
        S: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: S,
        expr: E,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        choice((
            keyword!("while")
                .ignore_then(keyword!("let"))
                .ignore_then(self.pattern())
                .then_ignore(op!("="))
                .then(expr.clone())
                .then(self.block(stmt.clone()))
                .map_with(|((pattern, scrutinee), body), e| {
                    let on_miss = MatchArm {
                        pattern: (e.span(), Pattern::Default),
                        body: (e.span(), Box::new(Expression::Break)),
                    };
                    (
                        e.span(),
                        Box::new(Expression::WhileLet {
                            scrutinee,
                            then_arm: MatchArm { pattern, body },
                            on_miss,
                        }),
                    )
                }),
            keyword!("while")
                .ignore_then(expr.clone())
                .then(self.contracts_with(expr, WHILE_CONTRACTS))
                .then(self.block(stmt))
                .map_with(|((iterable, contracts), body), e| {
                    (
                        e.span(),
                        Box::new(Expression::Loop {
                            identifier: None,
                            pattern: None,
                            iterable,
                            body,
                            contracts,
                        }),
                    )
                }),
        ))
    }

    fn c_style_for_removed(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("for").ignore_then(op!("(")).try_map(|_, span| {
            Err::<Output<'pratt>, _>(Rich::custom(
                span,
                "C-style `for` loops were removed; use `while` or `for x in`",
            ))
        })
    }

    fn for_<
        S: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: S,
        expr: E,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // For-in: `for x in expr` (ident node, flagship-stable) or
        // `for (k, v) in expr` / `for _` / `for { … }` via LetPattern.
        // Tried before `c_style_for_removed` so `for (` is a tuple pattern.
        let ident_bind = text::ident()
            .padded_by(trivia())
            .map_with(output!(Identifier))
            .map(|identifier| (Some(identifier), None));
        let pattern_bind = choice((
            wildcard_underscore().padded_by(trivia()).to(LetPattern::Wildcard),
            self.let_tuple_pattern(),
            self.let_record_pattern(),
        ))
        .map(|pattern| (None, Some(pattern)));
        // `for mut x in xs` borrows each element: kept as `for x in mut xs`.
        keyword!("for")
            .ignore_then(keyword!("mut").or_not())
            .then(choice((pattern_bind, ident_bind)))
            .then_ignore(keyword!("in"))
            .then(expr.clone())
            .then(self.contracts_with(expr, FOR_CONTRACTS))
            .then(self.block(stmt))
            .map_with(|((((borrow, (identifier, pattern)), iterable), contracts), body), e| {
                let iterable = if borrow.is_some() {
                    (iterable.0, Box::new(Expression::Call { name: (iterable.0, Box::new(Expression::Identifier("__mut"))), args: Some(vec![iterable]) }))
                } else {
                    iterable
                };
                (
                    e.span(),
                    Box::new(Expression::Loop {
                        identifier,
                        pattern,
                        iterable,
                        body,
                        contracts,
                    }),
                )
            })
    }

    fn if_<
        S: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        P: Parser<'pratt, &'pratt str, PatternOutput<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: S,
        expr: E,
        pattern: P,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // `recursive` enables `else if` / `else if let` to call back.
        recursive(|if_parser| {
            let else_tail = keyword!("else")
                .ignore_then(choice((
                    self.block(stmt.clone()).labelled("block `{ ... }`"),
                    if_parser.clone(),
                )))
                .or_not();

            let if_let = keyword!("if")
                .ignore_then(keyword!("let"))
                .ignore_then(pattern.clone())
                .then_ignore(op!("="))
                .then(expr.clone().labelled("condition"))
                .then(self.block(stmt.clone()).labelled("block `{ ... }`"))
                .then(else_tail.clone())
                .map_with(|(((pattern, scrutinee), then_body), else_clause), e| {
                    let else_body = else_clause
                        .unwrap_or_else(|| (e.span(), Box::new(Expression::Block(Vec::new()))));
                    (
                        e.span(),
                        Box::new(Expression::IfLet {
                            scrutinee,
                            then_arm: MatchArm {
                                pattern,
                                body: then_body,
                            },
                            else_arm: MatchArm {
                                pattern: (e.span(), Pattern::Default),
                                body: else_body,
                            },
                        }),
                    )
                });

            let if_bool = keyword!("if")
                .ignore_then(expr.clone().labelled("condition"))
                .then(self.block(stmt.clone()).labelled("block `{ ... }`"))
                .then(else_tail)
                .map_with(|((cond, body), else_clause), e| {
                    let then_branch: Output =
                        (e.span(), Box::new(Expression::Branch(Some(cond), body)));
                    let mut branches: Vec<Output> = vec![then_branch];
                    if let Some(else_output) = else_clause {
                        match else_output.1.as_ref() {
                            Expression::If(more_branches) => {
                                branches.extend(more_branches.iter().cloned());
                            }
                            _ => {
                                branches.push((
                                    e.span(),
                                    Box::new(Expression::Branch(None, else_output)),
                                ));
                            }
                        }
                    }
                    (e.span(), Box::new(Expression::If(branches)))
                });

            choice((if_let, if_bool))
        })
    }

    /// `done(handle)` — true when a coroutine has completed.
    fn done_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        bare_keyword!("done")
            .labelled("done builtin")
            .ignore_then(
                expr.clone()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .at_least(1)
                    .at_most(1)
                    .collect::<Vec<_>>()
                    .delimited_by(op!('('), op!(')')),
            )
            .map_with(|args, e| {
                (
                    e.span(),
                    Box::new(Expression::Done(args.into_iter().next().unwrap())),
                )
            })
    }

    fn return_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("return")
            .labelled("return")
            .ignore_then(expr.or_not())
            .map_with(|opt, e| {
                let span = e.span();
                let result = opt.unwrap_or_else(|| (span, Box::new(Expression::Tuple(Vec::new()))));
                (span, Box::new(Expression::Return(result)))
            })
    }

    fn raise_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("raise")
            .labelled("raise")
            .ignore_then(expr)
            .map_with(|result, e| (e.span(), Box::new(Expression::Raise(result))))
    }

    fn panic_<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("panic")
            .labelled("panic")
            .ignore_then(expr)
            .map_with(|result, e| (e.span(), Box::new(Expression::Panic(result))))
    }

    /// One `///` doc line; returns the body without the `///` prefix.
    fn doc_comment_line(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, &'pratt str, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        just("///")
            .ignore_then(none_of('\n').repeated().to_slice())
            .then_ignore(just('\n').or_not())
            .map(|text: &str| text.strip_prefix(' ').unwrap_or(text))
            .padded_by(trivia())
    }

    /// Zero or more leading `///` lines before a declaration.
    fn docs_prefix(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Vec<&'pratt str>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        self.doc_comment_line().repeated().collect()
    }

    /// Bare `///` not followed by a documentable item — hard error.
    fn orphan_doc_comment(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.doc_comment_line()
            .repeated()
            .at_least(1)
            .collect::<Vec<_>>()
            .try_map(|_docs, span| {
                Err(Rich::custom(
                    span,
                    "doc comment (`///`) must immediately precede a declaration",
                ))
            })
    }

    fn expr_statement<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        expr.then_ignore(op!(';')).map_with(output!(ExprStatement))
    }

    fn break_(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("break")
            .then_ignore(op!(";"))
            .map_with(|_, e| (e.span(), Box::new(Expression::Break)))
    }

    fn continue_(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("continue")
            .then_ignore(op!(";"))
            .map_with(|_, e| (e.span(), Box::new(Expression::Continue)))
    }

    fn statement(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.statement_with_expr(self.expr())
    }

    fn statement_with_expr<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.statement_parsers(expr).0
    }

    /// The statement parser over `expr` (each statement wrapped in
    /// [`Expression::Statement`]) and the item parser of a value block
    /// ([`Self::brace_body`]) with the same statements.
    ///
    /// A statement is one of the `core` forms, an expression statement
    /// `e;`, or an orphan doc comment. A value block's item tries the same
    /// in the same order, except that the expression is parsed once and
    /// then ends in `;` (a statement) or before `}` (the block's value):
    /// parsing it as a statement and then again as the value took time
    /// exponential in the nesting of value blocks (#2643).
    // Two `impl Parser` types: an alias cannot name them.
    #[allow(clippy::type_complexity)]
    fn statement_parsers<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> (
        impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt,
        impl Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt,
    ) {
        // Inside `recursive` the handle is weak: a strong one would make
        // the grammar a reference cycle that is never freed.
        let core = recursive(|core| {
            // Nested statements (loop and `if` bodies) are not wrapped.
            let stmt = self.statement_of(core.clone(), expr.clone());
            let item = self.body_item(core, expr.clone(), false);
            self.core_forms(stmt.clone(), expr.clone(), item, self.if_(stmt, expr.clone(), self.pattern()))
        });
        (
            self.statement_of(core.clone(), expr.clone()).map_with(output!(Statement)),
            self.body_item(core, expr, true),
        )
    }

    /// The statement forms over `stmt` (nested statements), `expr` and
    /// `item` (a value block's item, for `match` and `region`), with
    /// `if_form` for an `if`.
    fn core_forms<
        S: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        B: Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        F: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: S,
        expr: T,
        item: B,
        if_form: F,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        choice((
            self.comptime_if(stmt.clone(), expr.clone()),
            self.break_(),
            self.continue_(),
            self.for_(stmt.clone(), expr.clone()),
            self.c_style_for_removed(),
            self.while_(stmt.clone(), expr.clone()),
            if_form,
            self.block(stmt.clone()),
            self.type_alias(),
            self.variable(expr.clone()).then_ignore(op!(';')),
            self.constant(expr.clone()).then_ignore(op!(';')),
            // Statement keywords before `expr_statement`: otherwise
            // `return -1;` parses as `Sub(Identifier("return"), 1)`.
            self.return_(expr.clone()).then_ignore(op!(';')),
            self.raise_(expr.clone()).then_ignore(op!(';')),
            self.panic_(expr.clone()).then_ignore(op!(';')),
            self.yield_expr_(expr.clone()).then_ignore(op!(';')),
            // `defer { … }` before `expr_statement` so `defer` is not
            // parsed as a bare identifier call / expression.
            self.defer(stmt.clone()),
            self.region(stmt.clone()),
            // A `match` at statement start ends at its `}` like `if`, so
            // it needs no `;`. `.` / `?` continue an expression
            // (`match x { … }.len();`) and `match … {};` is an ordinary
            // `expr_statement`. The statement keeps the match's own span:
            // `brace_body` uses that to turn a trailing one into the
            // body's value.
            self.match_expr(expr.clone(), item.clone())
                .then_ignore(choice((op!("."), op!("?"), op!(";"))).not())
                .map(|m| (m.0, Box::new(Expression::ExprStatement(m)))),
        ))
    }

    /// The statement parsers of a value context (the expression parser's
    /// own: `match` arms, lambda bodies, `if` branches), with each `if`
    /// parsed once (#2654): a value block's item parser (statements wrapped
    /// in [`Expression::Statement`]) and the `if` expression atom.
    ///
    /// [`Self::if_`] tried an `if` as a statement and then, when a branch
    /// ended in a value, an expression parser parsed it again as a value; each
    /// parsed the `if`s inside both ways again, so a value `if` nested in a
    /// value `if` took time exponential in the depth. Here
    /// [`Self::statement_if`] parses the `if` once into an [`IfTree`], and
    /// the statement or the value is built from it, as those two parsers
    /// built them.
    // Two `impl Parser` types: an alias cannot name them.
    #[allow(clippy::type_complexity)]
    fn value_statement_parsers<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> (
        impl Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt,
        impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt,
    ) {
        // One pattern parser for every `if let` here.
        let pattern = self.pattern();
        let core = recursive(|core| {
            let stmt = self.statement_of(core.clone(), expr.clone());
            let ifs = self.statement_if(core.clone(), expr.clone(), pattern.clone());
            let item = self.if_item(ifs.clone()).or(self.item_forms(core, expr.clone())).map(|(item, _)| item);
            // As a statement only: a value `if` is an expression statement.
            let if_form = ifs.try_map(|tree, span| {
                if tree.is_statement() {
                    Ok(tree.statement())
                } else {
                    Err(Rich::custom(span, "an `if` with a value"))
                }
            });
            // A statement `if` whose later branch ends in a value is taken
            // without that part, as before: the statement parser does it.
            let if_form = if_form.or(self.if_(stmt.clone(), expr.clone(), pattern.clone()));
            self.core_forms(stmt, expr.clone(), item, if_form)
        });
        let ifs = self.statement_if(core.clone(), expr.clone(), pattern.clone());
        let item = self.if_item(ifs.clone()).or(self.item_forms(core.clone(), expr.clone())).map(|(item, span)| match item {
            BodyItem::Statement(s) => BodyItem::Statement((span, Box::new(Expression::Statement(s)))),
            value => value,
        });
        (item, self.value_if(core, expr, ifs, pattern).map(IfTree::value))
    }

    /// An `if` parsed once ([`IfTree`]) over the statement forms `core`, as
    /// the statement parser reads one ([`Self::if_`]): a statement in a
    /// branch, which may end in a value, expects `;` (and so names only `;`
    /// when it fails). The `if`s inside are read the same way.
    fn statement_if<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        P: Parser<'pratt, &'pratt str, PatternOutput<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
        pattern: P,
    ) -> impl Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        recursive(|ifs| {
            let item = self.if_item(ifs.clone()).or(self.statement_item_forms(core, expr.clone()));
            self.if_tree(expr, item, ifs, pattern)
        })
    }

    /// The same `if` as the expression parser read one: a branch's
    /// statement may also end before the `}` (and so names `;` or `}`).
    /// Used where an `if` is an expression; an `if` inside is first read
    /// as a statement (`statement_if`), as there.
    fn value_if<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        U: Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        P: Parser<'pratt, &'pratt str, PatternOutput<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
        statement_if: U,
        pattern: P,
    ) -> impl Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        recursive(|ifs| {
            let item = self.if_item(statement_if).or(self.item_forms(core, expr.clone()));
            self.if_tree(expr, item, ifs, pattern)
        })
    }

    /// `if` (or `if let`) with branches of `item`s, `else if` by `ifs`.
    fn if_tree<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        B: Parser<'pratt, &'pratt str, (BodyItem<'pratt>, SimpleSpan), extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        U: Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        P: Parser<'pratt, &'pratt str, PatternOutput<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
        item: B,
        ifs: U,
        pattern: P,
    ) -> impl Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let body = op!("{")
            .ignore_then(item.repeated().collect::<Vec<_>>().map_with(|items, e| (items, e.span())))
            .then_ignore(op!("}"))
            .map_with(|(items, inner), e| IfBody { outer: e.span(), inner, items })
            .labelled("block `{ ... }`");
        let else_tail = keyword!("else")
            .ignore_then(choice((body.clone().map(IfElse::Block), ifs.map(|t| IfElse::If(Box::new(t))))))
            .or_not();
        let if_let = keyword!("if")
            .ignore_then(keyword!("let"))
            .ignore_then(pattern)
            .then_ignore(op!("="))
            .then(expr.clone().labelled("condition"))
            .then(body.clone())
            .then(else_tail.clone())
            .map_with(|(((pattern, scrutinee), then), els), e| IfTree { span: e.span(), head: IfHead::Let(pattern, scrutinee), then, els });
        let if_bool = keyword!("if")
            .ignore_then(expr.labelled("condition"))
            .then(body)
            .then(else_tail)
            .map_with(|((cond, then), els), e| IfTree { span: e.span(), head: IfHead::Bool(cond), then, els });
        choice((if_let, if_bool))
    }

    /// A value block's item that is an `if` ([`Self::statement_if`]), with
    /// its span: a statement `if`; a value `if` and `;` (an expression
    /// statement); or a value `if` before the block's `}` (its value). Any
    /// other `if` fails here and is parsed as an expression, so a value
    /// `if` an operator follows (`if c { 1 } else { 2 } + 3`) and a
    /// statement `if` a stray `;` follows are as before.
    fn if_item<
        U: Parser<'pratt, &'pratt str, IfTree<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        ifs: U,
    ) -> impl Parser<'pratt, &'pratt str, (BodyItem<'pratt>, SimpleSpan), extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // What follows, looked at with no expectation left behind when it
        // is not there (`not()`): a statement `if` expects nothing after
        // it, so a failure there must name only what the next item could
        // be. (When it is there, it is consumed or the block's `}`.)
        let semi = op!(';').not().to(false).or(op!(';').to(true));
        let close = op!('}').not().to(false).or(op!('}').rewind().to(true));
        ifs.then(semi)
            .then(close)
            .try_map(|((tree, semi), close), span| {
                // Every branch ends in a value or a `match` with no `;`
                // (#3591): the `if` is a value, even when its first branch
                // ends in such a `match`, and before the block's `}` it is
                // the block's value, as a lone `match` there is.
                let value_branches = tree.has_value_branches();
                let starts = tree.starts_statement() && (tree.is_statement() || !value_branches);
                match (starts, tree.is_statement(), semi, close) {
                    (true, true, false, true) if value_branches => Ok((BodyItem::Value(tree.value()), span)),
                    (true, true, false, _) => Ok((BodyItem::Statement(tree.statement()), span)),
                    (false, _, true, _) => Ok((
                        BodyItem::Statement((span, Box::new(Expression::ExprStatement(tree.value())))),
                        span,
                    )),
                    (false, _, false, true) => Ok((BodyItem::Value(tree.value()), span)),
                    _ => Err(Rich::custom(span, "an `if` an operator or `;` follows")),
                }
            })
    }

    /// [`Self::item_forms`] as a statement block reads its items
    /// ([`Self::block`]): an expression that ends in no `;` names only
    /// `;`. One before the `}` is still taken as the value (a branch of a
    /// value `if`); that it is there is looked at with nothing named.
    fn statement_item_forms<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, (BodyItem<'pratt>, SimpleSpan), extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // `}` ahead, with nothing left behind when it is not.
        let close = op!('}').not().to(false).or(empty().to(true));
        choice((
            core.map_with(|s, e| (BodyItem::Statement(s), e.span())),
            expr.then(op!(';').or_not()).then(close).try_map(|((value, semi), close), span| match (semi, close) {
                (Some(_), _) => Ok((BodyItem::Statement((span, Box::new(Expression::ExprStatement(value)))), span)),
                (None, true) => Ok((BodyItem::Value(value), span)),
                (None, false) => Err(Rich::custom(span, "a statement with no `;`")),
            }),
            self.orphan_doc_comment().map_with(|s, e| (BodyItem::Statement(s), e.span())),
        ))
    }

    /// A value block's item over the statement forms `core`, not wrapped,
    /// with its span: a statement, `e;`, the value `e }`, or an orphan doc
    /// comment ([`Self::body_item`]).
    fn item_forms<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, (BodyItem<'pratt>, SimpleSpan), extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        choice((
            core.map_with(|s, e| (BodyItem::Statement(s), e.span())),
            expr.then(choice((op!(';').to(true), op!('}').rewind().to(false)))).map_with(|(value, semi), e| {
                if semi {
                    (BodyItem::Statement((e.span(), Box::new(Expression::ExprStatement(value)))), e.span())
                } else {
                    (BodyItem::Value(value), e.span())
                }
            }),
            self.orphan_doc_comment().map_with(|s, e| (BodyItem::Statement(s), e.span())),
        ))
    }

    /// A statement: one of the `core` forms, `e;`, or an orphan doc comment.
    fn statement_of<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        choice((core, self.expr_statement(expr), self.orphan_doc_comment()))
    }

    /// One item of a value block over the statement forms `core`: a
    /// statement (wrapped in [`Expression::Statement`] when `wrap`), or the
    /// expression before the block's `}`. See [`Self::statement_parsers`].
    fn body_item<
        C: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        core: C,
        expr: T,
        wrap: bool,
    ) -> impl Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let statement = move |s: Output<'pratt>, span: SimpleSpan| {
            BodyItem::Statement(if wrap {
                (span, Box::new(Expression::Statement(s)))
            } else {
                s
            })
        };
        choice((
            core.map_with(move |s, e| statement(s, e.span())),
            // `e;` as `expr_statement` parses it, or the value `e }`.
            expr.then(choice((op!(';').to(true), op!('}').rewind().to(false))))
                .map_with(move |(value, semi), e| {
                    if semi {
                        statement((e.span(), Box::new(Expression::ExprStatement(value))), e.span())
                    } else {
                        BodyItem::Value(value)
                    }
                }),
            self.orphan_doc_comment().map_with(move |s, e| statement(s, e.span())),
        ))
    }

    fn declaration(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let stmt = self.statement();
        let expr = self.expr();

        // `enum_decl` is registered before `variable()` (which lives
        // inside `stmt`) so a leading `enum` keyword is not
        // mis-parsed as `let`.
        //
        // Ordering notes:
        //  - `typeclass_decl` before `type_alias` so `trait` keyword
        //    is not confused with a user identifier.
        //  - `trait_impl_for_block` (`impl Trait for T` / `impl Trait<A,B> for T`)
        //    is the only trait-instance form.
        //  - `impl_block` is inherent impls only (`impl Cell`, `impl Cell<T>`).
        let base = choice((
            self.static_decl(),
            self.class(),
            self.typeclass_decl(stmt.clone()),
            self.trait_impl_for_block(stmt.clone()),
            self.impl_block(stmt.clone()),
            self.test_case(stmt.clone()),
            self.comptime_block(stmt.clone()),
            self.attr_decl(),
            self.derive_decl(),
            self.fn_macro_decl(),
            self.func(stmt.clone()),
            self.type_alias(),
            self.use_(),
            self.mod_(),
            self.enum_decl(),
            self.defer(stmt.clone()),
            self.extern_fn(stmt.clone()),
            self.extern_struct(),
            self.extern_block(),
            self.orphan_doc_comment(),
            stmt.clone(),
        ))
        .boxed();
        // `comptime if` bodies hold declarations, so it recurses into this
        // parser. Only it sits inside `recursive`, with the rest boxed once:
        // wrapping the whole choice grew the crate by about a tenth.
        recursive(move |decl| choice((self.comptime_if(decl, expr.clone()), base.clone())))
    }

    /// `test("description") { … }` — harness test case declaration.
    fn test_case<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("test")
            .ignore_then(self.expr().delimited_by(op!("("), op!(")")))
            .then(self.block(stmt))
            .map_with(|(name, body), e| (e.span(), Box::new(Expression::TestCase { name, body })))
            .labelled("test case")
    }

    /// Top-level `comptime { … }`: a block that returns the `Code` it
    /// expands to. (`comptime e` in an expression is a prefix operator.)
    fn comptime_block<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("comptime")
            .ignore_then(self.block(stmt))
            .map_with(|body, e| (e.span(), Box::new(Expression::ComptimeBlock(body))))
            .labelled("comptime block")
    }

    /// `comptime if COND { … } else if COND { … } else { … }`, each body
    /// a list of `item`s: declarations at the top level, statements in a
    /// body. An `Expression::ComptimeIf` of `Branch`es, as `If` holds.
    fn comptime_if<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        item: T,
        expr: E,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // Boxed: the item and expression parsers are large generic types, and
        // this form is spliced into both the statement and declaration
        // choices, so unboxed it multiplies the parser crate's code size.
        let item = item.boxed();
        let expr = expr.boxed();
        let body = item
            .repeated()
            .collect::<Vec<_>>()
            .map_with(output!(Block))
            .delimited_by(op!('{'), op!('}'))
            .labelled("block `{ ... }`");
        let chain = recursive(|chain| {
            keyword!("if")
                .ignore_then(expr.clone().labelled("condition"))
                .then(body.clone())
                .then(
                    keyword!("else")
                        .ignore_then(choice((
                            chain.map(Err),
                            body.clone().map(Ok),
                        )))
                        .or_not(),
                )
                .map_with(|((cond, then), els), e| {
                    let mut branches: Vec<Output<'pratt>> =
                        vec![(e.span(), Box::new(Expression::Branch(Some(cond), then)))];
                    match els {
                        Some(Err(more)) => branches.extend::<Vec<Output<'pratt>>>(more),
                        Some(Ok(body)) => branches.push((body.0, Box::new(Expression::Branch(None, body)))),
                        None => {}
                    }
                    branches
                })
        });
        keyword!("comptime")
            .ignore_then(chain)
            .map_with(|branches, e| (e.span(), Box::new(Expression::ComptimeIf(branches))))
            .labelled("comptime if")
            .boxed()
    }

    /// `type Name = T;` — type alias declaration.
    fn type_alias(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(
                keyword!("type")
                    .ignore_then(text::ident().padded_by(trivia()))
                    .then(self.type_param_list())
                    .then_ignore(op!("="))
                    .then(self.type_annotation())
                    .then_ignore(op!(";")),
            )
            .map_with(|(docs, ((name, type_params), ty)), e| {
                (
                    e.span(),
                    Box::new(Expression::TypeAlias {
                        docs,
                        name,
                        type_params,
                        ty: Box::new(ty),
                    }),
                )
            })
            .labelled("type alias")
    }

    /// `use path::item;`, `use path::item as alias;`, `use path::*;`,
    /// or `use path::{a, b as c};` (brace-group import).
    fn use_(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let segment = text::ident().padded_by(trivia());

        // One item inside `{ … }`: `name`, `path::name`, or either with `as`.
        let brace_item = text::ident()
            .padded_by(trivia())
            .then(
                op!("::")
                    .ignore_then(text::ident().padded_by(trivia()).map(|s: &str| s.to_string()))
                    .repeated()
                    .collect::<Vec<String>>(),
            )
            .then(
                keyword!("as")
                    .ignore_then(text::ident().padded_by(trivia()))
                    .map(|s: &str| s.to_string())
                    .or_not(),
            )
            .map(
                |((first, mut rest), alias): ((&str, Vec<String>), Option<String>)| {
                    rest.insert(0, first.to_string());
                    (rest, alias)
                },
            );

        // Empty `{ }` is a parse error (silent no-op would hide typos).
        let brace_group = just('{')
            .padded_by(trivia())
            .ignore_then(
                brace_item
                    .separated_by(op!(","))
                    .allow_trailing()
                    .at_least(1)
                    .collect::<Vec<_>>(),
            )
            .then_ignore(just('}').padded_by(trivia()));

        // After the first ident: zero or more `::ident`, then either
        // `::{…}`, `::*`, or end-of-path (+ optional `as`).
        let path_middle = op!("::")
            .ignore_then(text::ident().padded_by(trivia()).map(|s: &str| s.to_string()))
            .repeated()
            .collect::<Vec<String>>();

        #[derive(Clone)]
        enum EndKind {
            Brace(Vec<(Vec<String>, Option<String>)>),
            Glob,
            Concrete(Option<String>),
        }

        let path_end = choice((
            // `::{a, b as c}`
            op!("::").ignore_then(brace_group).map(EndKind::Brace),
            // `::*`
            op!("::").ignore_then(just('*').padded_by(trivia())).to(EndKind::Glob),
            // bare end — optional `as alias`
            keyword!("as")
                .ignore_then(text::ident().padded_by(trivia()))
                .map(|s: &str| s.to_string())
                .or_not()
                .map(EndKind::Concrete),
        ));

        keyword!("pub")
            .or_not()
            .map(|p| p.is_some())
            .then_ignore(keyword!("use"))
            .then(segment.then(path_middle).then(path_end))
            .then_ignore(op!(";"))
            .map_with(
                |(public, ((first, middle), end)): (bool, ((&str, Vec<String>), EndKind)), e| {
                    let span = e.span();
                    match end {
                        EndKind::Brace(items) => {
                            // `use foo::bar::{a, b as c};` → path = [foo, bar]
                            let mut path = Vec::with_capacity(1 + middle.len());
                            path.push(first.to_string());
                            path.extend(middle);
                            let children: Vec<Output<'pratt>> = items
                                .into_iter()
                                .map(|(mut item_path, alias)| {
                                    let name = item_path.pop().expect("brace item has a name");
                                    let mut child_path = path.clone();
                                    child_path.extend(item_path);
                                    (
                                        span,
                                        Box::new(Expression::Use {
                                            path: child_path,
                                            name,
                                            alias,
                                            public,
                                            written: None,
                                        }),
                                    )
                                })
                                .collect();
                            if children.len() == 1 {
                                children.into_iter().next().unwrap()
                            } else {
                                (span, Box::new(Expression::Fragment(children)))
                            }
                        }
                        EndKind::Glob => {
                            let mut path = Vec::with_capacity(1 + middle.len());
                            path.push(first.to_string());
                            path.extend(middle);
                            (
                                span,
                                Box::new(Expression::Use {
                                    path,
                                    name: "*".to_string(),
                                    alias: None,
                                    public,
                                    written: None,
                                }),
                            )
                        }
                        EndKind::Concrete(alias) => {
                            // `use foo;` / `use foo::bar;` / `use foo::bar as x;`
                            let mut segs = Vec::with_capacity(1 + middle.len());
                            segs.push(first.to_string());
                            segs.extend(middle);
                            let name = segs.pop().expect("at least the leading ident");
                            (
                                span,
                                Box::new(Expression::Use {
                                    path: segs,
                                    name,
                                    alias,
                                    public,
                                    written: None,
                                }),
                            )
                        }
                    }
                },
            )
            .labelled("use statement")
    }

    /// `mod name;` — forward module declaration (loads the file; does not import items).
    fn mod_(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("mod")
            .ignore_then(text::ident().padded_by(trivia()).map(|s: &str| s))
            .then_ignore(op!(";"))
            .map_with(|name: &'pratt str, e| {
                let noop_span = e.span();
                // Body is unused; pipeline only needs the module name.
                let inner: Output = (noop_span, Box::new(Expression::Integer(0)));
                let body: Output = (noop_span, Box::new(Expression::Noop(inner)));
                (
                    e.span(),
                    Box::new(Expression::Module(name.to_string(), body)),
                )
            })
            .labelled("mod declaration")
    }

    /// `extern fn name(args) -> ret { body }` — a function the host
    /// application calls through the C ABI: the symbol `name`
    /// (docs/internals/embedding.md). It is a function carrying the
    /// [`crate::ast::EXPORT_ATTR`] attribute, which source cannot spell.
    fn extern_fn<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.attr_list())
            .then_ignore(keyword!("extern"))
            .then(self.func_after_docs(stmt))
            .map_with(|((docs, attrs_before), mut func), e| {
                if let Expression::Function { docs: d, attrs, .. } = func.1.as_mut() {
                    *d = docs;
                    attrs.splice(0..0, attrs_before);
                    attrs.push(Attribute { name: crate::ast::EXPORT_ATTR, args: AttrArgs::Empty });
                }
                (e.span(), func.1)
            })
            .labelled("extern fn")
    }

    /// `extern struct Name { field: type, ... };` — C-layout FFI struct.
    fn extern_struct(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use crate::ast::ExternStructDecl;
        let field = text::ident()
            .padded_by(trivia())
            .then_ignore(op!(":"))
            .then(self.type_annotation())
            .map_with(|(name, ty), _e| (name.to_string(), ty));

        keyword!("extern")
            .ignore_then(keyword!("struct"))
            .ignore_then(text::ident().padded_by(trivia()))
            .then(
                field
                    .separated_by(op!(","))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}")),
            )
            .then_ignore(op!(";"))
            .map_with(|(name, fields), e| {
                (
                    e.span(),
                    Box::new(Expression::ExternStruct(ExternStructDecl { name, fields })),
                )
            })
            .labelled("extern struct declaration")
    }

    /// Extern-only parameter list: fixed `T name` args plus optional trailing bare `...`.
    /// Language rest (`T... name`) is rejected with a clear diagnostic.
    fn extern_arg_list(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, (Output<'pratt>, bool), extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        #[derive(Clone)]
        enum ExternArg<'a> {
            Fixed(Output<'a>),
            /// Matched `T... name` — rejected after the list is collected.
            IllegalRest,
        }

        let illegal_rest = self
            .type_annotation()
            .then_ignore(just("...").padded_by(trivia()))
            .then(text::ident().padded_by(trivia()))
            .to(ExternArg::IllegalRest);
        // `mut S s`: a C `S *` the call writes back into the record (#3272),
        // kept as the type `S` under a `__mut` call, as `mut e` is.
        let fixed_arg = keyword!("mut")
            .or_not()
            .then(self.type_annotation())
            .map(|(m, ty)| match m {
                Some(_) => (ty.0, Box::new(Expression::Call { name: (ty.0, Box::new(Expression::Identifier("__mut"))), args: Some(vec![ty]) })),
                None => ty,
            })
            .then(text::ident().padded_by(trivia()))
            .map_with(|(ty, name), e| {
                ExternArg::Fixed((
                    e.span(),
                    Box::new(Expression::Argument {
                        docs: Vec::new(),
                        ty: Some(ty),
                        name,
                        is_rest: false,
                    }),
                ))
            });
        // Prefer illegal-rest so `int... xs` is recognized (then rejected).
        let arg = illegal_rest.or(fixed_arg);

        let bare_only = just("...")
            .padded_by(trivia())
            .map_with(|_, e| ((e.span(), Box::new(Expression::Fragment(Vec::new()))), true));

        let fixed_then_ellipsis = arg
            .separated_by(op!(','))
            .at_least(1)
            .collect::<Vec<_>>()
            .then(
                op!(',')
                    .ignore_then(just("...").padded_by(trivia()))
                    .or_not()
                    .map(|o| o.is_some()),
            )
            // A trailing comma, as `coil fmt` writes after the last
            // parameter (or the `...`) of a wrapped list.
            .then_ignore(op!(',').or_not())
            .try_map(|(args, variadic), span| {
                if args.iter().any(|a| matches!(a, ExternArg::IllegalRest)) {
                    return Err(Rich::custom(
                        span,
                        "use bare `...` for C varargs; `T... name` is only for language rest parameters",
                    ));
                }
                let fixed: Vec<Output<'_>> = args
                    .into_iter()
                    .filter_map(|a| match a {
                        ExternArg::Fixed(o) => Some(o),
                        ExternArg::IllegalRest => None,
                    })
                    .collect();
                Ok((
                    (span, Box::new(Expression::Fragment(fixed))),
                    variadic,
                ))
            });

        let empty = empty().map_with(|_, e| {
            (
                (e.span(), Box::new(Expression::Fragment(Vec::new()))),
                false,
            )
        });

        choice((bare_only, fixed_then_ellipsis, empty)).delimited_by(op!("("), op!(")"))
    }

    /// `extern "libname" { fn name(args) -> ret; ... }` — declare
    /// external (FFI) functions from a shared library.
    ///
    /// The block contains a list of zero-or-more function
    /// declarations with a trailing semicolon (no body). Each
    /// `fn name(args) -> ret;` inside the `{ ... }` produces an
    /// `ExternFunction` (a separate struct, not an `Expression`
    /// variant — extern functions are metadata, not runtime
    /// expressions). The whole block produces an
    /// `Expression::ExternBlock` carrying the library name and
    /// the list of declared functions.
    fn extern_block(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use crate::ast::ExternFunction;
        // The `fn name(args) -> ret;` sub-parser produces
        // `ExternFunction` directly (not an `Output`). The
        // declaration chain accepts parsers of any output type
        // as long as the final `map_with` produces an `Output`.
        let extern_function_decl = self
            .attr_list()
            .then(keyword!("fn").ignore_then(text::ident().padded_by(trivia())))
            .then(self.extern_arg_list())
            .then(op!("->").ignore_then(self.type_annotation()).or_not())
            // The trailing `;` is required (no body).
            .then_ignore(op!(";"))
            .map_with(
                |(((attrs, name), (args, variadic)), returns), e| ExternFunction {
                    span: e.span(),
                    symbol: crate::ast::extern_symbol_attr(&attrs),
                    attrs,
                    name,
                    args,
                    returns,
                    variadic,
                },
            );

        // Library name as raw String metadata (not `self.string()` → Expression).
        let library_name = just('"')
            .ignore_then(self.string_lit_body())
            .then_ignore(just('"'))
            .map(|s: &'pratt str| s.to_string());

        keyword!("extern")
            .ignore_then(library_name)
            .then(
                extern_function_decl
                    .repeated()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}")),
            )
            .map_with(|(library, declarations), e| {
                (
                    e.span(),
                    Box::new(Expression::ExternBlock {
                        library,
                        declarations,
                    }),
                )
            })
    }

    /// Zero or more `#[attr]` / `#[attr(args)]` prefixes on a declaration.
    fn attr_list(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Vec<Attribute<'pratt>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        let attr_float = text::int(10)
            .then(just('.').then(text::digits(10)))
            .to_slice()
            .from_str::<f64>()
            .validate(|v: Result<f64, _>, _, _| v.unwrap_or(0.0))
            .map(AttrLit::Float);

        let attr_lit = choice((
            just('"')
                .ignore_then(self.string_lit_body())
                .then_ignore(just('"'))
                .map(AttrLit::String),
            // Try the longer form before its integer prefix.
            attr_float,
            int_literal_i64(false).map(AttrLit::Int),
            keyword!("true").to(AttrLit::Bool(true)),
            keyword!("false").to(AttrLit::Bool(false)),
        ));

        let attr_kv = text::ident().then_ignore(op!("=")).then(attr_lit.clone());

        // Literals in order and/or `key = lit` pairs. All named: `KeyValues`;
        // none named: `Positional` (one string: `String`); a mix keeps the
        // order as `KeyValues` with an empty key for each positional one.
        let attr_item = choice((attr_kv.clone(), attr_lit.clone().map(|v| ("", v))));
        let attr_items = attr_item
            .padded_by(trivia())
            .separated_by(op!(','))
            .at_least(1)
            .collect::<Vec<_>>()
            .map(|items: Vec<(&'pratt str, AttrLit<'pratt>)>| {
                if items.iter().all(|(k, _)| k.is_empty()) {
                    match items.as_slice() {
                        [(_, AttrLit::String(s))] => AttrArgs::String(s),
                        _ => AttrArgs::Positional(items.into_iter().map(|(_, v)| v).collect()),
                    }
                } else {
                    AttrArgs::KeyValues(items)
                }
            });

        let named = text::ident().padded_by(trivia()).then_ignore(op!(','))
            .then(attr_kv.padded_by(trivia()).separated_by(op!(',')).at_least(1).collect::<Vec<_>>())
            .map(|(name, pairs)| AttrArgs::Named(name, pairs));
        let attr_args = choice((
            attr_items,
            named,
            text::ident()
                .padded_by(trivia())
                .separated_by(op!(','))
                .at_least(1)
                .collect::<Vec<_>>()
                .map(AttrArgs::Idents),
        ))
        .delimited_by(op!("("), op!(")"));

        let attribute = text::ident()
            .then(attr_args.or_not())
            .validate(|(name, args), e, emitter| {
                if name == crate::ast::EXPORT_ATTR {
                    emitter.emit(Rich::custom(e.span(), "`#[extern]` is not an attribute: write `extern fn name(...) { ... }`"));
                }
                Attribute {
                    name,
                    args: args.unwrap_or(AttrArgs::Empty),
                }
            });

        op!("#")
            .ignore_then(attribute.delimited_by(op!("["), op!("]")))
            .repeated()
            .collect::<Vec<_>>()
    }

    /// `[view | shared] [readonly] class Name { [pub] [mut] field: Type, ... }`
    ///
    /// `shared` is kept as the attribute `shared`: an identity type that
    /// copy-on-write never copies. `view` is kept as the attribute `view`: a
    /// class whose `mut` fields hold borrows, so its values are held to the
    /// borrows' scope.
    ///
    /// Fields are private by default; `pub` makes them public.
    fn class(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.attr_list())
            .then(choice((keyword!("view").to("view"), keyword!("shared").to("shared"))).or_not())
            .then(keyword!("readonly").or_not())
            .then_ignore(keyword!("class"))
            .then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then(self.contracts(CLASS_CONTRACTS))
            .then(
                self.field_decl()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}"))
                    .validate(|fields: Vec<Output<'pratt>>, _, emitter| {
                        // Instance, `static` and `const` fields share one
                        // namespace (`C.x` / `C::x`), so a name may appear
                        // once per class (#2090).
                        let names = fields.iter().filter_map(|(span, f)| match f.as_ref() {
                            Expression::Field { name, .. } => match name.1.as_ref() {
                                Expression::Identifier(n) => Some((*n, *span)),
                                _ => None,
                            },
                            _ => None,
                        });
                        if let Some(err) = duplicate_field_error_at(names) {
                            emitter.emit(err);
                        }
                        fields
                    }),
            )
            .map_with(|(((((((docs, mut attrs), kind), readonly), name), type_params), invariants), fields), e| {
                if let Some(kind) = kind {
                    attrs.push(Attribute { name: kind, args: AttrArgs::Empty });
                }
                (
                    e.span(),
                    Box::new(Expression::Class {
                        docs,
                        attrs,
                        name,
                        type_params,
                        fields,
                        invariants,
                        readonly: readonly.is_some(),
                    }),
                )
            })
    }

    /// `[pub] [static|const] name: Type [= expr]` — class field declaration.
    fn field_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.attr_list())
            .then(keyword!("pub").or_not())
            .then(keyword!("mut").or_not())
            .then(
                choice((
                    just("static").padded_by(trivia()).to(FieldModifier::Static),
                    keyword!("const").to(FieldModifier::Const),
                ))
                .or_not(),
            )
            .then(text::ident())
            .then_ignore(op!(":").labelled("':' before field type"))
            .then(self.type_annotation().labelled("field type"))
            .then(op!("=").ignore_then(self.expr()).or_not())
            .map_with(|(((((((docs, mut attrs), vis), borrow), modifier), name), ty), init), e| {
                // `mut name: T`: a borrow field of a `view class`, kept as
                // the attribute `mut`.
                if borrow.is_some() {
                    attrs.push(Attribute { name: "mut", args: AttrArgs::Empty });
                }
                let visibility = if vis.is_some() {
                    Visibility::Public
                } else {
                    Visibility::Private
                };
                let modifier = modifier.unwrap_or(FieldModifier::Instance);
                let name_output: Output = (e.span(), Box::new(Expression::Identifier(name)));
                (
                    e.span(),
                    Box::new(Expression::Field {
                        docs,
                        attrs,
                        visibility,
                        modifier,
                        name: name_output,
                        ty,
                        init,
                    }),
                )
            })
            .labelled("class field (`name: Type`)")
    }

    /// Only the documentation attribute applies to bindings.
    fn binding_attrs(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Vec<Attribute<'pratt>>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt {
        self.attr_list().filter(|attrs| attrs.iter().all(Attribute::is_doc_hidden)).boxed()
    }

    /// Top-level `static let` / `static const` singleton binding
    /// (`static const` is deprecated: write `const`, #1558).
    fn static_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.binding_attrs())
            .then_ignore(just("static").padded_by(trivia()))
            .then(choice((
                keyword!("const").to(true),
                just("let").padded_by(trivia()).to(false),
            )))
            .then(text::ident().padded_by(trivia()))
            .then(op!(":").ignore_then(self.type_annotation()).or_not())
            .then_ignore(op!("="))
            .then(self.expr())
            .then_ignore(op!(";"))
            .map_with(|(((((docs, attrs), is_const), name), ty), init), e| {
                (
                    e.span(),
                    Box::new(Expression::StaticDecl {
                        docs,
                        attrs,
                        is_const,
                        name,
                        ty,
                        init,
                        lifted: false,
                    }),
                )
            })
            .labelled("static declaration")
    }

    /// `Name` or a module-qualified `a::b::Name` (`new` heads).
    fn item_path(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, &'pratt str, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        text::ident()
            .separated_by(just("::").padded_by(trivia()))
            .at_least(1)
            .collect::<Vec<_>>()
            .map(join_path_segments)
    }

    /// `ClassName::member` — static field access (not enum constructor).
    fn qualified_access(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        text::ident()
            .then_ignore(just("::").padded_by(trivia()))
            .then(text::ident())
            .then_ignore(choice((op!("("), op!("{"))).not())
            .map_with(|(owner, member), e| {
                (
                    e.span(),
                    Box::new(Expression::QualifiedAccess { owner, member }),
                )
            })
            .labelled("qualified access")
    }

    /// Reject postfix `new readonly Class(...)`.
    fn new_readonly_removed(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("new")
            .ignore_then(keyword!("readonly"))
            .try_map(|_, span| {
                Err::<Output<'pratt>, _>(Rich::custom(
                    span,
                    "`readonly` is a prefix: write `readonly new Class(...)`",
                ))
            })
    }

    /// `trait Name<T, U: Bound> { type Elem; fn sig(…) -> ret; fn default(…) { body } }`
    ///
    /// Each body item is either:
    /// - Associated type declaration: `type Elem;`
    /// - Signature-only method: `fn name(args) -> ret;`  (represented as a
    ///   `Function` with an empty `Block` body).
    /// - Default implementation: `fn name(args) -> ret { body }`.
    fn typeclass_decl<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // A method that ends in `;` is signature-only: emit an empty Block.
        let sig_only = self.func_sig().then_ignore(op!(";"));

        // A method with a full block body (the default implementation).
        let default_method = self.func(stmt);

        // Associated type declaration: `type Elem;` / `type Ref<T>;`
        let assoc_decl = keyword!("type")
            .ignore_then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then_ignore(op!(";"))
            .map_with(|(name, type_params), e| {
                (
                    e.span(),
                    Box::new(Expression::AssocTypeDecl { name, type_params }),
                )
            });

        self.docs_prefix()
            .then(
                keyword!("trait")
                    .ignore_then(text::ident().padded_by(trivia()))
                    .then(self.type_param_list())
                    .then(
                        choice((assoc_decl, sig_only, default_method))
                            .padded_by(trivia())
                            .repeated()
                            .collect::<Vec<_>>()
                            .delimited_by(op!("{"), op!("}")),
                    ),
            )
            .map_with(|(docs, ((name, type_params), methods)), e| {
                (
                    e.span(),
                    Box::new(Expression::TypeClass {
                        docs,
                        name,
                        type_params,
                        methods,
                    }),
                )
            })
    }

    /// Preferred trait-instance form: `impl Trait for Type { … }` or
    /// `impl Trait<A, B> for Type { … }`.
    ///
    /// The type after `for` is prepended as the first type argument (Self
    /// slot), so `impl Show for Foo` ≡ `impl Show<Foo>` and
    /// `impl Thing<string, int> for Message` ≡ `impl Thing<Message, string, int>`.
    fn trait_impl_for_block<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let assoc_def = keyword!("type")
            .ignore_then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then_ignore(op!("="))
            .then(self.type_annotation())
            .then_ignore(op!(";"))
            .map_with(|((name, type_params), ty), e| {
                (
                    e.span(),
                    Box::new(Expression::AssocTypeDef {
                        name,
                        type_params,
                        ty: Box::new(ty),
                    }),
                )
            });

        let opt_bracket_args = self
            .type_annotation()
            .padded_by(trivia())
            .separated_by(op!(","))
            .allow_trailing()
            .at_least(1)
            .collect::<Vec<_>>()
            .delimited_by(op!("<"), op!(">"))
            .or_not()
            .map(|opt| opt.unwrap_or_default());

        // `impl Show for Box<T: Show>`: a generic head whose parameters carry
        // bounds is the instance's own parameter list (as inherent
        // `impl Cell<T: Eq>`), and the `for` type is `Box<T>`. A head without
        // bounds (`Box<T>`, `Box<int>`) is an ordinary type annotation.
        let bounded_head = text::ident()
            .padded_by(trivia())
            .then(
                self.single_type_param()
                    .separated_by(op!(","))
                    .allow_trailing()
                    .at_least(1)
                    .collect::<Vec<_>>()
                    .delimited_by(op!("<"), op!(">")),
            )
            .try_map(|(name, params): (&str, Vec<TypeParam<'pratt>>), span| {
                if params.iter().any(|p| !p.bounds.is_empty()) {
                    Ok((name, params))
                } else {
                    Err(Rich::custom(span, "instance head without bounds"))
                }
            })
            .map_with(|(name, params), e| {
                let args: Vec<Output<'pratt>> = params
                    .iter()
                    .map(|p| (e.span(), Box::new(Expression::Type(p.name))))
                    .collect();
                (
                    (e.span(), Box::new(Expression::TypeApp { name, args })),
                    params,
                )
            });
        let for_head = choice((
            bounded_head,
            self.type_annotation()
                .padded_by(trivia())
                .map(|ty| (ty, Vec::new())),
        ));

        // Trait name may be module-qualified: `impl json::Serialize for T`.
        self.docs_prefix()
            .then_ignore(keyword!("impl"))
            .then(self.item_path())
            .then(opt_bracket_args)
            .then_ignore(keyword!("for"))
            .then(for_head)
            .then(
                choice((assoc_def, self.method_decl(stmt)))
                    .repeated()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}")),
            )
            .map_with(|((((docs, class), bracket_args), (for_ty, type_params)), methods), e| {
                let mut args = Vec::with_capacity(bracket_args.len() + 1);
                args.push(for_ty);
                args.extend(bracket_args);
                (
                    e.span(),
                    Box::new(Expression::TypeClassImpl {
                        docs,
                        class,
                        args,
                        type_params,
                        methods,
                    }),
                )
            })
    }

    /// Inherent `impl` only: `impl Cell { … }` / `impl Cell<T> { … }` / `impl Cell<T: Num>`.
    /// Trait instances use [`Self::trait_impl_for_block`] (`impl Trait for Type`).
    fn impl_block<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // The checker rejects a trait owner (`impl Show<Foo>`): trait
        // instances are `impl Trait for Type`.
        self.docs_prefix()
            .then_ignore(keyword!("impl"))
            .then(text::ident())
            .then(self.type_param_list())
            .then(
                self.method_decl(stmt)
                    .repeated()
                    .collect::<Vec<_>>()
                    .delimited_by(op!("{"), op!("}")),
            )
            .map_with(|(((docs, name), type_params), methods), e| {
                (
                    e.span(),
                    Box::new(Expression::Implementation {
                        docs,
                        what: "",
                        owner: name,
                        type_params,
                        methods,
                    }),
                )
            })
    }

    /// `[#[attr]]* [pub] [#[attr]]* fn name(...) -> ret { body }` — a method
    /// declaration inside an `impl` block. `pub` may sit before or after attributes.
    fn method_decl<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        stmt: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.attr_list())
            .then(keyword!("pub").or_not())
            .then(self.func_after_docs(stmt))
            .map_with(|(((docs, attrs_before), vis), mut func), e| {
                if let Expression::Function { docs: d, attrs, .. } = func.1.as_mut() {
                    *d = docs;
                    if !attrs_before.is_empty() {
                        attrs.splice(0..0, attrs_before);
                    }
                }
                let visibility = if vis.is_some() {
                    Visibility::Public
                } else {
                    Visibility::Private
                };
                (e.span(), Box::new(Expression::Method(visibility, func)))
            })
    }

    /// `new ClassName(args)` — instantiation.
    ///
    /// Constructed as an atom-style parser so it can be embedded in
    /// expressions. Returns `(ClassName, args)` via `Instantiate`.
    fn instantiate<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("new")
            .ignore_then(self.item_path())
            .then(self.params(expr))
            .map_with(|(class, args), e| {
                let class_output = (e.span(), Box::new(Expression::Identifier(class)));
                (
                    e.span(),
                    Box::new(Expression::Instantiate(class_output, args)),
                )
            })
    }

    fn variable<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        let simple = keyword!("let")
            .ignore_then(text::ident())
            .then(op!(":").ignore_then(self.type_annotation()).or_not())
            .then(op!("=").ignore_then(expr.clone()).or_not())
            .map_with(|((name, ty), val), e| {
                let mut result = vec![(e.span(), Box::new(Expression::Variable(name, ty)))];
                if let Some(v) = val {
                    result.push(v);
                }
                (e.span(), Box::new(Expression::Fragment(result)))
            });

        // `let (a, b) = expr;` / `let { x, y } = expr;` — tried before
        // the simple `let name` form so `(` / `{` are not misread as
        // identifiers. Top-level LHS is tuple/record only (not a bare
        // binding — that stays on the simple path).
        let destructure = keyword!("let")
            .ignore_then(self.let_destructure_lhs())
            .then_ignore(op!("="))
            .then(expr)
            .map_with(|(pattern, rhs), e| {
                (
                    e.span(),
                    Box::new(Expression::LetDestructure { pattern, rhs }),
                )
            });

        choice((destructure, simple))
    }

    /// Top-level `let` destructure LHS: `(p, …)` or `{ field, … }` only.
    fn let_destructure_lhs(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        choice((self.let_tuple_pattern(), self.let_record_pattern()))
    }

    fn let_tuple_pattern(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        // Require a comma (or trailing comma) so `(a)` is not a
        // 1-tuple — same rule as tuple literals.
        Self::let_tuple_of(self.let_pattern())
    }

    /// `(p, …)` with at least one comma: `(p,)` or `(p, q, …)`. The first
    /// pattern is parsed once whatever follows it (#2643).
    fn let_tuple_of<P>(
        pattern: P,
    ) -> impl Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt
    where
        P: Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    {
        pattern
            .clone()
            .then_ignore(op!(','))
            .then(
                pattern
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>(),
            )
            .delimited_by(op!('('), op!(')'))
            .map(|(first, more)| LetPattern::Tuple(std::iter::once(first).chain(more).collect()))
    }

    fn let_record_pattern(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        let field = text::ident()
            .padded_by(trivia())
            .then(op!(":").ignore_then(self.let_pattern()).or_not())
            .map(|(name, sub)| {
                let pattern = sub.unwrap_or(LetPattern::Binding { name });
                LetFieldPattern { name, pattern }
            });
        field
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!("{"), op!("}"))
            .validate(|fields, e, emitter| {
                if let Some(err) = duplicate_field_error(fields.iter().map(|f| f.name), e.span()) {
                    emitter.emit(err);
                }
                LetPattern::Record(fields)
            })
    }

    /// Nested irrefutable `let` pattern: `_`, binding, `(p, …)`, `{ field, … }`.
    fn let_pattern(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, LetPattern<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        recursive(|pattern_parser| {
            let record_field = text::ident()
                .padded_by(trivia())
                .then(op!(":").ignore_then(pattern_parser.clone()).or_not())
                .map(|(name, sub)| {
                    let pattern = sub.unwrap_or(LetPattern::Binding { name });
                    LetFieldPattern { name, pattern }
                });

            let record = record_field
                .separated_by(op!(','))
                .allow_trailing()
                .collect::<Vec<_>>()
                .delimited_by(op!("{"), op!("}"))
                .validate(|fields, e, emitter| {
                    if let Some(err) =
                        duplicate_field_error(fields.iter().map(|f| f.name), e.span())
                    {
                        emitter.emit(err);
                    }
                    LetPattern::Record(fields)
                });

            let tuple = Self::let_tuple_of(pattern_parser.clone());

            choice((
                wildcard_underscore().padded_by(trivia()).to(LetPattern::Wildcard),
                tuple,
                record,
                text::ident()
                    .padded_by(trivia())
                    .map(|name| LetPattern::Binding { name }),
            ))
        })
    }

    fn constant<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.binding_attrs())
            .then_ignore(keyword!("const"))
            .then(text::ident().map_with(output!(Identifier)))
            .then(op!(":").ignore_then(self.type_annotation()).or_not())
            .then_ignore(op!("="))
            .then(expr)
            .map_with(|((((docs, attrs), name), ty), val), e| {
                let result = vec![(e.span(), Box::new(Expression::Constant(name, ty, docs, attrs))), val];
                (e.span(), Box::new(Expression::Fragment(result)))
            })
    }

    fn params<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Option<Vec<Output<'pratt>>>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        // Named call-site arg: `ident : expr` → `NamedArg`. Tried before
        // bare `expr` so `f(a: 1)` does not parse as a labelled type /
        // weird binary form. Positional `expr` still wins when there is
        // no colon after the identifier.
        let named = text::ident()
            .padded_by(trivia())
            .then_ignore(op!(":"))
            .then(expr.clone())
            .map_with(|(name, value), e| (e.span(), Box::new(Expression::NamedArg(name, value))))
            .labelled("named argument");
        let spread = op!("...")
            .ignore_then(expr.clone())
            .map_with(|inner, e| (e.span(), Box::new(Expression::Spread(inner))));
        let arg = spread.or(named).or(expr.clone());
        arg.separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .or_not()
            .delimited_by(op!('('), op!(')'))
    }

    /// `( … )` in an expression: the empty tuple `()` (zero-arity FFI
    /// declare/invoke), a group `(e)`, a one-element tuple `(e,)` or a tuple
    /// `(a, b, …)`. A tuple needs a comma, so `(1)` stays a group.
    ///
    /// The first element is parsed once and the token after it picks the
    /// form: `,` a tuple, anything else a group (#2643). Trying each form in
    /// turn re-parsed the inside once per form, so nested parentheses took
    /// time exponential in their depth.
    fn paren_atom<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use chumsky::Parser;
        // The elements after the first one's comma, if it is a tuple; the
        // group's other expressions (`(f x)`) otherwise.
        let tuple_rest = op!(',').ignore_then(
            expr.clone()
                .separated_by(op!(','))
                .allow_trailing()
                .collect::<Vec<_>>(),
        );
        let inside = expr
            .clone()
            .then(choice((
                tuple_rest.map(Ok),
                expr.repeated().collect::<Vec<_>>().map(Err),
            )))
            .map_with(|(first, rest), e| match rest {
                Ok(more) => Ok(std::iter::once(first).chain(more).collect::<Vec<_>>()),
                Err(more) => Err((
                    e.span(),
                    Box::new(Expression::Fragment(std::iter::once(first).chain(more).collect())),
                )),
            });
        op!('(')
            .ignore_then(choice((
                op!(')').map(|_| Ok(Vec::new())),
                inside.then_ignore(op!(')')),
            )))
            .map_with(|form, e| match form {
                Ok(items) => (e.span(), Box::new(Expression::Tuple(items))),
                Err(group) => (e.span(), Box::new(Expression::Group(group))),
            })
            .labelled("tuple")
    }

    /// `( … )` in a type: the unit type `()`, a group `(T)` (so
    /// `(int -> int) -> int` reads as written), a one-element tuple `(T,)` or
    /// a tuple `(A, B, …)`. As [`Self::paren_atom`], the first type is
    /// parsed once and the token after it picks the form (#2643).
    fn paren_type<T>(
        &self,
        type_ann: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    where
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    {
        use chumsky::Parser;
        let tuple_rest = op!(',').ignore_then(
            type_ann
                .clone()
                .separated_by(op!(','))
                .allow_trailing()
                .collect::<Vec<_>>(),
        );
        op!('(')
            .ignore_then(choice((
                op!(')').map(|_| None),
                type_ann.then(tuple_rest.or_not()).then_ignore(op!(')')).map(Some),
            )))
            .map_with(|form, e| match form {
                None => (e.span(), Box::new(Expression::Tuple(Vec::new()))),
                // A group is the type inside, with its own span.
                Some((ty, None)) => ty,
                Some((first, Some(more))) => (
                    e.span(),
                    Box::new(Expression::Tuple(std::iter::once(first).chain(more).collect())),
                ),
            })
            .labelled("tuple")
    }

    /// Anonymous record literal `{ name: expr, ... }`.
    fn dict_atom<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use crate::ast::RecordFieldValue;
        use chumsky::Parser;
        // Each field: `name : expr`.
        let field = text::ident()
            .padded_by(trivia())
            .then_ignore(op!(":"))
            .then(expr)
            .map_with(|(name, value), e| (e.span(), RecordFieldValue { name, value }))
            .labelled("dict field");
        field
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!("{"), op!("}"))
            .validate(|fields, e, emitter| {
                let fs: Vec<RecordFieldValue<'pratt>> =
                    fields.into_iter().map(|(_, f)| f).collect();
                if let Some(err) = duplicate_field_error(fs.iter().map(|f| f.name), e.span()) {
                    emitter.emit(err);
                }
                (e.span(), Box::new(Expression::Dict(fs)))
            })
            .labelled("dict")
    }

    /// Array literal `[a, b, ...]`. Empty `[]` is allowed.
    fn array_atom<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        use chumsky::Parser;
        let inner = expr
            .clone()
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>();
        inner
            .delimited_by(op!('['), op!(']'))
            .map_with(|items, e| (e.span(), Box::new(Expression::Array(items))))
            .labelled("array")
    }

    /// Qualified constructor `EnumName::Variant(...)`. Must appear before `call` in the atom choice.
    fn construct<
        T: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: T,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // Record field: `name : expr`. Duplicate names emit a chumsky
        // error so fmt/parser tooling never round-trips illegal records.
        let record_field = text::ident()
            .padded_by(trivia())
            .then_ignore(op!(":"))
            .then(expr.clone())
            .map_with(|(name, value), e| (e.span(), RecordFieldValue { name, value }))
            .labelled("record field");

        let record_payload = record_field
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!("{"), op!("}"))
            .validate(|fields, e, emitter| {
                let fs: Vec<RecordFieldValue<'pratt>> =
                    fields.into_iter().map(|(_, f)| f).collect();
                if let Some(err) = duplicate_field_error(fs.iter().map(|f| f.name), e.span()) {
                    emitter.emit(err);
                }
                EnumConstructPayload::Record(fs)
            })
            .labelled("record payload");

        // Tuple payload: `(arg1, arg2, ...)`. Empty parens `()` are their
        // own shape: a static method's call, where the bare name is its
        // value (#2746); a unit variant (`Option::None()`) or a static
        // field reads the same either way.
        let tuple_payload = self.params(expr.clone()).map(|opt| match opt {
            Some(args) if !args.is_empty() => EnumConstructPayload::Tuple(args),
            _ => EnumConstructPayload::Empty,
        });

        // Shape selector: tuple or record. Both are optional
        // (Unit is the default when nothing matches).
        let shape = choice((tuple_payload, record_payload)).or_not();

        // `Enum::Variant` or `ffi::types::Int` (multi-segment path;
        // last segment is the variant, the rest is the enum/module path).
        text::ident()
            .padded_by(trivia())
            .separated_by(just("::").padded_by(trivia()))
            .at_least(2)
            .collect::<Vec<_>>()
            .then(shape)
            .map_with(|(segments, fields), e| {
                let mut segments = segments;
                let variant_name = segments.pop().unwrap();
                // Last owner segment: `json` in `json::parse`, `Point` in
                // `geo::Point::origin`.
                let owner_leaf = *segments.last().unwrap();
                let enum_name = join_path_segments(segments);
                // `module::fn(...)` when both sides look like module/fn paths
                // (`string::format`, `a::b::parse`). PascalCase owners stay
                // Construct (`Point::new`, `geo::Point::origin`); PascalCase
                // members stay Construct (`ffi::types::Int`, `Option::Some`).
                if owner_leaf
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_lowercase())
                    && variant_name
                        .chars()
                        .next()
                        .is_some_and(|ch| ch.is_ascii_lowercase())
                {
                    let name = (
                        e.span(),
                        Box::new(Expression::QualifiedAccess {
                            owner: enum_name,
                            member: variant_name,
                        }),
                    );
                    return match fields {
                        Some(EnumConstructPayload::Tuple(args)) => (
                            e.span(),
                            Box::new(Expression::Call {
                                name,
                                args: Some(args),
                            }),
                        ),
                        // `m::f()`: empty parens are still a call.
                        Some(EnumConstructPayload::Unit | EnumConstructPayload::Empty) => (
                            e.span(),
                            Box::new(Expression::Call { name, args: None }),
                        ),
                        None => name,
                        Some(EnumConstructPayload::Record(_)) => (
                            e.span(),
                            Box::new(Expression::QualifiedAccess {
                                owner: enum_name,
                                member: variant_name,
                            }),
                        ),
                    };
                }
                (
                    e.span(),
                    Box::new(Expression::Construct {
                        enum_name,
                        variant_name,
                        fields: fields.unwrap_or(EnumConstructPayload::Unit),
                    }),
                )
            })
    }

    /// `match scrutinee { pat => body, ... }` — a pattern-match expression.
    /// Brace bodies accept statements plus an optional trailing expression;
    /// unbraced bodies are expressions. Patterns are parsed by
    /// [`Self::pattern`].
    ///
    /// Takes the recursive `expr` parser as a parameter (rather than
    /// calling `self.expr()`) so nested match expressions share the
    /// outer `recursive` group instead of spawning a fresh one on
    /// every call — which would overflow the stack at construction
    /// time.
    fn match_expr<
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        S: Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: E,
        stmt: S,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        keyword!("match")
            .ignore_then(expr.clone())
            .then(
                self.arm(expr.clone(), stmt)
                    .separated_by(op!(','))
                    .at_least(1)
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!('{'), op!('}')),
            )
            .map_with(|(scrutinee, arms), e| {
                (e.span(), Box::new(Expression::Match { scrutinee, arms }))
            })
    }

    /// `pattern => expr` — one arm inside a `match` block.
    ///
    /// Arm bodies may be a brace block `{ statement; … trailing_expr }` or any
    /// other `expr`. The brace form is tried **before** the general `expr` so
    /// that `{ self.foo(); x }` is a block rather than a dict literal (dicts
    /// require `name: value` fields and would otherwise report `found '.'
    /// expected ':'` on `self.method()`).
    ///
    /// Returns a [`MatchArm`] directly (not an `Output`) because
    /// patterns are not expressions and don't carry a span.
    fn arm<
        E: Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
        S: Parser<'pratt, &'pratt str, BodyItem<'pratt>, extra::Err<Rich<'pratt, char>>>
            + Clone
            + 'pratt,
    >(
        &self,
        expr: E,
        stmt: S,
    ) -> impl Parser<'pratt, &'pratt str, MatchArm<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        // Use only handles built inside the surrounding `recursive(|expr| …)`.
        let brace_body = self.brace_body(stmt);

        self.pattern()
            .then_ignore(op!("=>"))
            .then(choice((brace_body, expr)))
            .map_with(|(pattern, body), _| MatchArm { pattern, body })
    }

    /// A match-arm pattern: wildcard, binding, or qualified constructor (tuple or record payload).
    fn pattern(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, PatternOutput<'pratt>, extra::Err<Rich<'pratt, char>>>
           + Clone
           + 'pratt {
        recursive(|pattern_parser| {
            let record_pattern_field = text::ident()
                .padded_by(trivia())
                .then(op!(":").ignore_then(pattern_parser.clone()).or_not())
                .map_with(|(name, sub_pat), e| {
                    let pattern = match sub_pat {
                        Some(p) => p,
                        None => (e.span(), Pattern::Binding { name }),
                    };
                    PatternField { name, pattern }
                })
                .labelled("record pattern field");

            let record_pattern_payload = record_pattern_field
                .separated_by(op!(','))
                .allow_trailing()
                .collect::<Vec<_>>()
                .delimited_by(op!("{"), op!("}"))
                .validate(|fields, e, emitter| {
                    if let Some(err) =
                        duplicate_field_error(fields.iter().map(|f| f.name), e.span())
                    {
                        emitter.emit(err);
                    }
                    PatternPayload::Record(fields)
                })
                .labelled("record pattern payload");

            // `Enum::Variant(p1, p2, ...)` — the first ident must be
            // followed by `::`, otherwise this alternative fails and
            // the choice falls through to the binding alternative.
            //
            // Shape selector: nothing (Unit), tuple `(p1, p2)`,
            // record `{ name, name: pat, ... }`. Empty parens `()`
            // are treated as Unit (so `Option::None()` is
            // equivalent to `Option::None`).
            let tuple_payload = pattern_parser
                .clone()
                .separated_by(op!(','))
                .allow_trailing()
                .collect::<Vec<_>>()
                .delimited_by(op!('('), op!(')'))
                .map(|parts| {
                    if parts.is_empty() {
                        PatternPayload::Unit
                    } else {
                        PatternPayload::Tuple(parts)
                    }
                });

            let payload_choice = tuple_payload
                .clone()
                .or(record_pattern_payload.clone())
                .or_not()
                .map(|opt| opt.unwrap_or(PatternPayload::Unit));

            // Bare `Variant(p, …)` / `Variant { … }` (#1352): an empty
            // `enum_name` marks it for the checker to resolve, like a bare
            // constructor expression. A bare name with no payload stays a
            // binding here; the checker decides whether it names a case.
            let bare_constructor = text::ident()
                .padded_by(trivia())
                .then(tuple_payload.or(record_pattern_payload))
                .map_with(|(variant_name, payload), e| {
                    (
                        e.span(),
                        Pattern::Constructor {
                            enum_name: "",
                            variant_name,
                            payload,
                        },
                    )
                });

            // `Enum::Variant` or module-qualified `a::b::Enum::Variant`.
            let constructor = text::ident()
                .padded_by(trivia())
                .separated_by(just("::").padded_by(trivia()))
                .at_least(2)
                .collect::<Vec<_>>()
                .map(|mut segments| {
                    let variant_name = segments.pop().unwrap_or_default();
                    (join_path_segments(segments), variant_name)
                })
                .then(payload_choice)
                .map_with(|((enum_name, variant_name), payload), e| {
                    (
                        e.span(),
                        Pattern::Constructor {
                            enum_name,
                            variant_name,
                            payload,
                        },
                    )
                });

            choice((
                wildcard_underscore()
                    .padded_by(trivia())
                    .map_with(|_, e| (e.span(), Pattern::Wildcard)),
                constructor,
                bare_constructor,
                // A negative literal is one pattern (`-1 =>`, #897).
                choice((just('-').ignore_then(int_literal_i64(true)), int_literal_i64(false)))
                    .padded_by(trivia())
                    .map_with(|n, e| (e.span(), Pattern::Integer(n))),
                text::ident().padded_by(trivia()).validate(|name: &str, e, emitter| {
                    // `true` / `false` would bind a variable that matches
                    // anything (#1160); patterns take no bool literals.
                    if name == "true" || name == "false" {
                        emitter.emit(Rich::custom(
                            e.span(),
                            format!("`{name}` is not a pattern: patterns take no bool literals; use `if` / `else` on a bool"),
                        ));
                    }
                    name
                }).map_with(|name, e| {
                    let pat = if name == "default" {
                        Pattern::Default
                    } else {
                        Pattern::Binding { name }
                    };
                    (e.span(), pat)
                }),
            ))
        })
    }

    /// `enum Name { Variant1, Variant2(T1, T2), ... }` — a top-level
    /// sum-type declaration. Registered in [`Self::declaration`]
    /// before `variable()` so a leading `enum` keyword isn't
    /// mis-parsed as `let`.
    ///
    /// Optional derive attribute: `#[derive(Show, Eq)] enum Name { … }`.
    fn enum_decl(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        self.docs_prefix()
            .then(self.attr_list())
            .then(keyword!("enum"))
            .then(text::ident().padded_by(trivia()))
            .then(self.type_param_list())
            .then(
                self.enum_variant()
                    .separated_by(op!(','))
                    .allow_trailing()
                    .collect::<Vec<_>>()
                    .delimited_by(op!('{'), op!('}')),
            )
            .map_with(|(((((docs, attrs), _), name), type_params), variants), e| {
                (
                    e.span(),
                    Box::new(Expression::EnumDecl {
                        docs,
                        attrs,
                        name,
                        type_params,
                        variants,
                    }),
                )
            })
    }

    /// One variant inside an `enum` body (`Variant`, `Variant(T, ...)`, or `Variant { x: T, ... }`).
    fn enum_variant(
        &self,
    ) -> impl Parser<'pratt, &'pratt str, Output<'pratt>, extra::Err<Rich<'pratt, char>>> + Clone + 'pratt
    {
        // Record field: `name : Type` — the type is parsed via
        // `type_annotation()` so it can be generic (`Inner<T>`), an array,
        // or a tuple. Duplicate names are rejected at parse time.
        let record_field_decl = text::ident()
            .padded_by(trivia())
            .then_ignore(op!(":"))
            .then(self.type_annotation().padded_by(trivia()))
            .map_with(|(name, value), _| RecordFieldDecl { name, value })
            .labelled("record field declaration");

        let record_payload_decl = record_field_decl
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!("{"), op!("}"))
            .validate(|fields, e, emitter| {
                if let Some(err) = duplicate_field_error(fields.iter().map(|f| f.name), e.span()) {
                    emitter.emit(err);
                }
                EnumVariantPayload::Record(fields)
            })
            .labelled("record variant payload");

        // Tuple payload: each element is a full type annotation so that
        // generic payloads like `Node(Tree<T>, Tree<T>)` are accepted.
        let tuple_payload_decl = self
            .type_annotation()
            .padded_by(trivia())
            .separated_by(op!(','))
            .allow_trailing()
            .collect::<Vec<_>>()
            .delimited_by(op!('('), op!(')'))
            .map(EnumVariantPayload::Tuple);

        let payload_choice = tuple_payload_decl
            .or(record_payload_decl)
            .or_not()
            .map(|opt| opt.unwrap_or(EnumVariantPayload::Unit));

        let scalar_lit = choice((
            op!("-")
                .ignore_then(self.int())
                .map_with(|inner, e| (e.span(), Box::new(Expression::Negate(inner)))),
            self.float(),
            self.int(),
            self.string(),
            keyword!("true").map_with(|_, e| (e.span(), Box::new(Expression::Bool(true)))),
            keyword!("false").map_with(|_, e| (e.span(), Box::new(Expression::Bool(false)))),
        ));

        let discriminant = op!("=").ignore_then(scalar_lit).or_not();

        self.docs_prefix()
            .then(self.attr_list())
            .then(text::ident().padded_by(trivia()))
            .then(payload_choice)
            .then(discriminant)
            .validate(|((((docs, attrs), name), payload), discriminant), e, emitter| {
                if discriminant.is_some() && !matches!(payload, EnumVariantPayload::Unit) {
                    emitter.emit(Rich::custom(
                        e.span(),
                        "scalar discriminant `=` cannot mix with a tuple or record payload",
                    ));
                }
                (
                    e.span(),
                    Box::new(Expression::EnumVariant {
                        docs,
                        attrs,
                        name,
                        payload,
                        discriminant,
                    }),
                )
            })
    }

    pub fn parse(&self, input: &'pratt str) -> Result<Output<'pratt>, Message> {
        self.parse_at(input, 0)
    }

    /// Parse `input` as the text at byte `offset` of a larger one: every
    /// span of the tree, and every range of a parse error, is `offset` bytes
    /// later. The same as parsing `input` behind `offset` bytes of
    /// whitespace, without the padding (macro output, coil-lang#1398).
    pub fn parse_at(&self, input: &'pratt str, offset: usize) -> Result<Output<'pratt>, Message> {
        let shift = |r: std::ops::Range<usize>| r.start + offset..r.end + offset;
        // Each level of nesting is frames of the parser and of every pass
        // that walks the tree: far past what any program the checker
        // accepts can nest, it stops here, before the stack does (#2655).
        if let Some((at, kind)) = nesting_past(input, PARSE_NESTING_LIMIT, OPERATOR_CHAIN_LIMIT) {
            let title = match kind {
                NestingKind::Brackets => {
                    format!("expression nested too deeply (over {PARSE_NESTING_LIMIT} brackets) for the parser")
                }
                NestingKind::Levels => format!(
                    "expression nested too deeply (over {PARSE_NESTING_LIMIT} levels of brackets, lambdas, prefix operators and chains) for the parser"
                ),
                NestingKind::Operators => format!(
                    "expression nested too deeply (over {OPERATOR_CHAIN_LIMIT} chained operators) for this target"
                ),
            };
            let mut message = Message::error(ErrorCode::ExpressionNestingTooDeep, title, shift(at..at + 1));
            message.with_help("split the expression into smaller named bindings".to_string());
            return Err(message);
        }
        match trivia()
            .ignore_then(self.declaration().repeated().collect().map_with(output!(Program)))
            .then_ignore(trivia())
            .parse(input)
            .into_result()
        {
            Err(errs) => {
                let primary_err = errs
                    .iter()
                    .find(|err| is_duplicate_field_parse_error(err))
                    .or(errs.first());
                // A string the input never closes reads to the end of the
                // file, so the parser fails there; point at its opening `"`.
                let unclosed = primary_err
                    .filter(|err| err.found().is_none())
                    .and_then(|_| unclosed_string_start(input));
                let primary = match unclosed {
                    Some(at) => shift(at..at + 1),
                    None => primary_err
                        .map(|err| shift(error_range(input, err)))
                        .unwrap_or_default(),
                };
                let title = match unclosed {
                    Some(_) => "unterminated string literal: it has no closing `\"`".to_string(),
                    None => primary_err
                        .map(|err| format_parse_error_title(input, err))
                        .unwrap_or_else(|| "Parse error".to_string()),
                };
                let code = if errs.iter().any(is_duplicate_field_parse_error) {
                    ErrorCode::DuplicateField
                } else {
                    ErrorCode::ParseError
                };
                let mut message = Message::error(code, title, primary.clone());

                if unclosed.is_some() {
                    message.push(Label::new("this string runs to the end of the file".to_string(), primary.clone()));
                    message.with_help("close the string with `\"`; write a `\"` inside a string as `\\\"`".to_string());
                } else {
                    errs.iter().for_each(|err| {
                        message.push(Label::new(
                            format_parse_error_label(input, err),
                            shift(error_range(input, err)),
                        ));
                    });

                    if let Some(help) = primary_err.and_then(|err| parse_error_help(input, err)) {
                        message.with_help(help);
                    }
                }

                Err(message)
            }
            Ok(mut ast) => {
                if offset != 0 {
                    ast::shift_spans(&mut ast, offset);
                }
                Ok(ast)
            }
        }
    }
}

/// Most brackets (`(`, `[`, `{`) a source may nest. Native: twice what the
/// checker takes (`ExpressionNestingTooDeep` past 2000 levels), well below
/// where a release build's stack would end. wasm (#2655): the compiler runs
/// on the host's call stack, which `common::deep_stack` cannot grow, and
/// the parser alone used it up at about 600 levels of `-( … )` and 900 of
/// `( … )` (Node 22's default stack, release `coil.wasm`); 400 leaves a
/// margin of 1.5 for every shape measured (`docs/internals/limitations.md`).
pub const PARSE_NESTING_LIMIT: usize = if cfg!(target_family = "wasm") { 400 } else { 4000 };

/// Most binary operators and `as` casts one expression may chain, summed
/// over the brackets open around it (#2704). The passes after the parser
/// walk a chain `a + b + ...` one level per operator; natively each grows
/// its stack (`common::deep_stack`, #2638), so there is no limit. On wasm
/// the stack cannot grow. Release `coil.wasm` on Node's default stack ran
/// out at 1150 terms of `a + a + ...` and 1175 of `p == p == ...` (MIR
/// lowering), 1230 of `p && p && ...` or `p || p || ...` (the parser, which
/// nests them to the right) and about 2300 of `s + s + ...` or
/// `a as int as int ...` (the AST walks before the checker). 700 leaves a
/// margin of 1.6 below the first (`docs/internals/limitations.md`). The
/// links of a postfix chain (`x.m().m()...`) count too (#2712): about 1170
/// method calls ran out in the macro pass.
pub const OPERATOR_CHAIN_LIMIT: usize = if cfg!(target_family = "wasm") { 700 } else { usize::MAX };

/// What `nesting_past` counted when it passed the limit.
#[derive(Debug, PartialEq, Eq)]
enum NestingKind {
    /// Open brackets alone.
    Brackets,
    /// Brackets together with the forms below.
    Levels,
    /// Binary operators and `as` casts ([`OPERATOR_CHAIN_LIMIT`]).
    Operators,
}

/// What is open at one bracket level of `nesting_past`, besides brackets:
/// constructs the parser enters by recursion with no bracket (#2700).
#[derive(Default)]
struct Open {
    /// Short lambdas `fn (…) => body`: the `=>` stays open until the `;`, `,`
    /// or closing bracket that ends the body.
    lambdas: usize,
    /// Right-associative chains: type arrows `A -> B -> C`, `**` and `=`.
    /// Closed by `;`, `,` and `{`.
    chain: usize,
    /// The `else if`s of one `if` chain (each `else` parses the next `if`
    /// under it).
    elifs: usize,
    /// An `fn` seen with no `=>`, `{`, `;` or `,` since.
    fn_seen: bool,
    /// The word before was `else`.
    after_else: bool,
    /// Binary operators, `as` casts and postfix links since the level's
    /// last `;`, `,` or `{`: an upper bound on how deep the operator nodes
    /// of its expression nest (a prefix `-` or `+` counts too).
    ops: usize,
}

impl Open {
    fn count(&self) -> usize {
        self.lambdas + self.chain + self.elifs
    }
}

/// The byte offset of the first token of `input` that nests past `limit`,
/// outside string literals and comments, and what it counted. Levels are
/// the open brackets (`(`, `[`, `{`) plus the constructs of [`Open`], and a
/// run of prefix operators (`- - x`, `!!x`, `readonly mut x`) while it lasts.
/// A binary `-` or `+` before a prefix one counts too, which is
/// conservative, as is a `=>` that is no lambda's: only one after an `fn`
/// of the same level counts, so the arms of a `match` do not add up.
/// Binary operators, `as` casts and postfix links ([`Open::ops`]) are summed
/// over the open levels and checked against `ops_limit` on their own.
fn nesting_past(input: &str, limit: usize, ops_limit: usize) -> Option<(usize, NestingKind)> {
    let b = input.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = 0;
    let mut levels: Vec<Open> = vec![Open::default()];
    // Brackets open, and the sum of `Open::count` over the levels.
    let (mut brackets, mut extra, mut run) = (0usize, 0usize, 0usize);
    let past = |brackets: usize, extra: usize, run: usize| brackets + extra + run > limit;
    // The sum of `Open::ops` over the levels.
    let mut ops = 0usize;
    // One more operator at the top level: past `ops_limit`?
    macro_rules! op {
        ($top:expr) => {{
            levels[$top].ops += 1;
            ops += 1;
            ops > ops_limit
        }};
    }
    while i < b.len() {
        let c = b[i];
        let top = levels.len() - 1;
        if !matches!(c, b' ' | b'\t' | b'\n' | b'\r' | b'+' | b'-' | b'!' | b'~' | b'/' | b'a'..=b'z' | b'A'..=b'Z' | b'_') {
            run = 0;
        }
        match c {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let mut open = 0usize;
                while i < b.len() {
                    if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                        open += 1;
                        i += 2;
                    } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                        open -= 1;
                        i += 2;
                        if open == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            b'/' => {
                run = 0;
                if b.get(i + 1) != Some(&b'=') && op!(top) {
                    return Some((i, NestingKind::Operators));
                }
            }
            // A call or index of what a call or index gave: one more link of
            // a postfix chain (#2712).
            b'(' | b'[' if input[..i].trim_end().ends_with([')', ']']) && op!(top) => {
                return Some((i, NestingKind::Operators));
            }
            // A field read or method call: `.` before a name, not in `..`
            // (a range, a spread) nor before a digit (a float, a tuple field).
            b'.' if i > 0
                && b[i - 1] != b'.'
                && b.get(i + 1).is_some_and(|&n| n.is_ascii_alphabetic() || n == b'_')
                && op!(top) =>
            {
                return Some((i, NestingKind::Operators));
            }
            b'(' | b'[' | b'{' => {
                brackets += 1;
                if brackets > limit {
                    return Some((i, NestingKind::Brackets));
                }
                if past(brackets, extra, run) {
                    return Some((i, NestingKind::Levels));
                }
                levels[top].after_else = false;
                if c == b'{' {
                    extra -= levels[top].chain;
                    levels[top].chain = 0;
                    levels[top].fn_seen = false;
                    ops -= std::mem::take(&mut levels[top].ops);
                }
                levels.push(Open::default());
            }
            b')' | b']' | b'}' => {
                if levels.len() > 1 {
                    let closed = levels.pop().unwrap_or_default();
                    extra -= closed.count();
                    ops -= closed.ops;
                    brackets -= 1;
                }
            }
            b';' | b',' => {
                extra -= levels[top].count();
                ops -= levels[top].ops;
                levels[top] = Open::default();
            }
            b'=' if b.get(i + 1) == Some(&b'>') => {
                if levels[top].fn_seen {
                    levels[top].fn_seen = false;
                    levels[top].lambdas += 1;
                    extra += 1;
                    if past(brackets, extra, 0) {
                        return Some((i, NestingKind::Levels));
                    }
                }
                i += 1;
            }
            // `==`, and `<=`, `>=`, `!=` and the compound assignments, which
            // reach here with their first character already passed.
            b'=' if b.get(i + 1) == Some(&b'=') => {
                i += 1;
                if op!(top) {
                    return Some((i, NestingKind::Operators));
                }
            }
            b'=' if i > 0 && matches!(b[i - 1], b'<' | b'>' | b'!' | b'+' | b'-' | b'*' | b'/' | b'%' | b'&' | b'|' | b'^') => {}
            b'=' | b'*' if c == b'=' || b.get(i + 1) == Some(&b'*') => {
                levels[top].chain += 1;
                extra += 1;
                if c == b'*' {
                    i += 1;
                }
                if past(brackets, extra, 0) {
                    return Some((i, NestingKind::Levels));
                }
            }
            b'-' if b.get(i + 1) == Some(&b'>') => {
                levels[top].chain += 1;
                extra += 1;
                i += 1;
                if past(brackets, extra, 0) {
                    return Some((i, NestingKind::Levels));
                }
            }
            b'!' if b.get(i + 1) == Some(&b'=') => {
                i += 1;
                if op!(top) {
                    return Some((i, NestingKind::Operators));
                }
            }
            b'+' | b'-' | b'!' | b'~' => {
                run += 1;
                if past(brackets, extra, run) {
                    return Some((i, NestingKind::Levels));
                }
                if matches!(c, b'+' | b'-') && op!(top) {
                    return Some((i, NestingKind::Operators));
                }
            }
            // `<` `>` `<<` `>>` `<=` `>=` (the `=` passes above), `&` `&&`
            // `|` `||` `^` `*` `%` and `??`: a `<` of type arguments counts too.
            b'?' if b.get(i + 1) != Some(&b'?') => {}
            b'<' | b'>' | b'&' | b'|' | b'^' | b'*' | b'%' | b'?' => {
                if matches!(c, b'<' | b'>' | b'&' | b'|' | b'?') && b.get(i + 1) == Some(&c) {
                    i += 1;
                }
                if op!(top) {
                    return Some((i, NestingKind::Operators));
                }
            }
            c if c.is_ascii_alphabetic() || c == b'_' => {
                let start = i;
                while i < b.len() && is_word(b[i]) {
                    i += 1;
                }
                let after_else = std::mem::take(&mut levels[top].after_else);
                match &input[start..i] {
                    "fn" => levels[top].fn_seen = true,
                    "else" => levels[top].after_else = true,
                    "if" if after_else => {
                        levels[top].elifs += 1;
                        extra += 1;
                        if past(brackets, extra, 0) {
                            return Some((start, NestingKind::Levels));
                        }
                    }
                    // A new chain.
                    "if" => {
                        extra -= levels[top].elifs;
                        levels[top].elifs = 0;
                    }
                    "readonly" | "mut" | "comptime" | "typeof" => {
                        run += 1;
                        if past(brackets, extra, run) {
                            return Some((start, NestingKind::Levels));
                        }
                    }
                    "as" => {
                        run = 0;
                        if op!(top) {
                            return Some((start, NestingKind::Operators));
                        }
                    }
                    _ => run = 0,
                }
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Where a `"…"` literal opens that the input never closes: a scan of
/// the text that skips `//` and nested `/* */` comments and the escapes in
/// strings (`\"` does not close one). Only asked after the parser stopped
/// at the end of the input.
fn unclosed_string_start(input: &str) -> Option<usize> {
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i = input[i..].find('\n').map_or(bytes.len(), |n| i + n);
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                let mut depth = 1usize;
                i += 2;
                while i < bytes.len() && depth > 0 {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        depth -= 1;
                        i += 2;
                    } else if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                        depth += 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            b'"' => {
                let open = i;
                i += 1;
                loop {
                    match bytes.get(i) {
                        None => return Some(open),
                        Some(b'\\') => i += 2,
                        Some(b'"') => break,
                        Some(_) => i += 1,
                    }
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Item keywords that `pub` may be written before by mistake.
const NOT_PUB_ITEMS: &[&str] = &[
    "const", "static", "let", "class", "fn", "gen", "pure", "enum", "trait", "impl", "type",
    "use", "mod", "extern", "readonly", "test",
];

/// The parser failed at an item keyword right after the word `pub`: the
/// keyword and the range of `pub`. `pub` marks class fields and `impl`
/// methods only; anywhere else the parser read it as an expression and
/// asked for `;` (coil-lang#1725).
fn misplaced_pub<'a>(input: &'a str, err: &Rich<'_, char>) -> Option<(&'a str, std::ops::Range<usize>)> {
    // A custom error (duplicate field) carries its own message; it may
    // start at a `pub static` field without `pub` being misplaced.
    if !matches!(err.reason(), RichReason::ExpectedFound { .. }) {
        return None;
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let word_at = |at: usize| {
        let rest = input.get(at..)?;
        Some(&rest[..rest.find(|c: char| !is_ident(c)).unwrap_or(rest.len())])
    };
    let at = err.span().start;
    let word = word_at(at)?;
    // After doc comments the parser stops at `pub` itself; elsewhere it
    // reads `pub` as an expression and stops at the keyword after it.
    let (kw, start) = if word == "pub" {
        let next = at + 3 + input[at + 3..].len() - input[at + 3..].trim_start().len();
        (word_at(next)?, at)
    } else {
        (word, input[..at].trim_end().strip_suffix("pub")?.len())
    };
    if !NOT_PUB_ITEMS.contains(&kw) || input[..start].chars().next_back().is_some_and(is_ident) {
        return None;
    }
    Some((kw, start..start + 3))
}

/// Where the error points: `pub` itself for a misplaced `pub`.
fn error_range(input: &str, err: &Rich<'_, char>) -> std::ops::Range<usize> {
    misplaced_pub(input, err)
        .map(|(_, r)| r)
        .unwrap_or_else(|| err.span().into_range())
}

/// Prefer custom chumsky messages as the diagnostic title; fall back to a short summary.
fn format_parse_error_title(input: &str, err: &Rich<'_, char>) -> String {
    if let Some(msg) = missing_param_type_message(input, err) {
        return msg;
    }
    if let Some(("use", _)) = misplaced_pub(input, err) {
        return "`pub use` is allowed only at the top level of a module".to_string();
    }
    if let Some((kw, _)) = misplaced_pub(input, err) {
        return format!(
            "`pub` is not allowed on `{kw}`: it marks class fields, `impl` methods and `pub use` only"
        );
    }
    match err.reason() {
        RichReason::Custom(msg) => msg.to_string(),
        RichReason::ExpectedFound { expected, found } => {
            let expected: Vec<String> = expected.iter().map(|p| p.to_string()).collect();
            let wanted = describe_expected(&expected);
            match (found.as_ref().map(|c| found_text(**c)), wanted) {
                (Some(found), Some(exp)) => format!("unexpected {found}, expected {exp}"),
                (None, Some(exp)) => format!("unexpected end of input, expected {exp}"),
                (Some(found), None) => format!("unexpected {found}"),
                (None, None) => "Parse error".to_string(),
            }
        }
    }
}

/// `x` as shown in "unexpected …" (a newline or space is named).
fn found_text(c: char) -> String {
    match c {
        '\n' => "end of line".to_string(),
        ' ' | '\t' => "whitespace".to_string(),
        c => format!("`{c}`"),
    }
}

/// Labels of expression atoms: together they just mean "an expression".
const FN_CONTRACTS: &[ast::ContractKind] = &[ast::ContractKind::Requires, ast::ContractKind::Ensures];
const WHILE_CONTRACTS: &[ast::ContractKind] = &[ast::ContractKind::Invariant, ast::ContractKind::Decreases];
const FOR_CONTRACTS: &[ast::ContractKind] = &[ast::ContractKind::Invariant];
const CLASS_CONTRACTS: &[ast::ContractKind] = &[ast::ContractKind::Invariant];

const EXPRESSION_LABELS: &[&str] = &[
    "array",
    "boolean",
    "dict",
    "float",
    "integer",
    "lambda",
    "string",
    "tuple",
    "done builtin",
    "new",
    "panic",
    "raise",
    "return",
    "qualified access",
    "named argument",
    "quote",
    "region",
];

/// What the parser wanted, in words: `;`, a structural production
/// (`block { ... }`), "an expression", closing delimiters, keywords. Operator
/// continuations (`+`, `.`, `as`, …) are omitted: after a complete
/// expression they are always possible and never the fix.
fn describe_expected(expected: &[String]) -> Option<String> {
    let token = |t: &str| expected.iter().any(|e| e == &format!("'{t}'"));
    let mut parts: Vec<String> = Vec::new();
    if token(";") {
        parts.push("`;`".into());
    }
    for e in expected {
        let is_token = e.starts_with('\'');
        let is_keyword = e.starts_with('"');
        if is_token || is_keyword || EXPRESSION_LABELS.contains(&e.as_str()) {
            continue;
        }
        if matches!(e.as_str(), "something else" | "end of input" | "any") {
            continue;
        }
        let e = if e == "identifier" { "an identifier".to_string() } else { e.clone() };
        if !parts.contains(&e) && parts.len() < 3 {
            parts.push(e);
        }
    }
    if expected.iter().any(|e| EXPRESSION_LABELS.contains(&e.as_str())) {
        // An identifier is an expression too.
        parts.retain(|p| p != "an identifier");
        parts.push("an expression".into());
    }
    for d in [",", ")", "]", "}", ":", "=>"] {
        if token(d) && parts.len() < 4 {
            parts.push(format!("`{d}`"));
        }
    }
    let keywords: Vec<String> = expected
        .iter()
        .filter(|e| e.starts_with('"') && e.len() > 2)
        .map(|e| format!("`{}`", e.trim_matches('"')))
        .take(3)
        .collect();
    if parts.is_empty() {
        parts.extend(keywords);
    }
    match parts.len() {
        0 => None,
        1 => Some(parts.remove(0)),
        _ => {
            let last = parts.pop()?;
            Some(format!("{} or {last}", parts.join(", ")))
        }
    }
}

fn format_parse_error_label(input: &str, err: &Rich<'_, char>) -> String {
    if let Some(msg) = missing_param_type_message(input, err) {
        return msg;
    }
    if let Some(("use", _)) = misplaced_pub(input, err) {
        return "`pub use` re-exports a name from a module".to_string();
    }
    if misplaced_pub(input, err).is_some() {
        return "`pub` is only for class fields, `impl` methods and `pub use`".to_string();
    }
    match err.reason() {
        RichReason::Custom(msg) => msg.to_string(),
        RichReason::ExpectedFound { expected, .. } => {
            let expected: Vec<String> = expected.iter().map(|p| p.to_string()).collect();
            match describe_expected(&expected) {
                Some(exp) => format!("expected {exp} here"),
                None => err.to_string(),
            }
        }
    }
}

fn parse_error_help(input: &str, err: &Rich<'_, char>) -> Option<String> {
    if let Some(("use", _)) = misplaced_pub(input, err) {
        return Some(
            "move it to the top level of the module, or remove `pub` to import the name in this block only"
                .to_string(),
        );
    }
    if misplaced_pub(input, err).is_some() {
        return Some(
            "remove `pub`: every top-level item can be imported with `use` without it".to_string(),
        );
    }
    if missing_param_type_message(input, err).is_some() {
        return Some(
            "function parameters are written `Type name`, not `name` or `name: Type`".to_string(),
        );
    }
    match err.reason() {
        RichReason::Custom(msg) if msg.starts_with("Duplicate field `") => {
            Some("record fields must have unique names".to_string())
        }
        RichReason::ExpectedFound { expected, found }
            if expected.iter().any(|p| p.to_string() == "';'")
                && matches!(found.as_ref().map(|c| **c), Some('}') | Some('\n') | None) =>
        {
            Some("end the statement with `;`".to_string())
        }
        RichReason::Custom(msg) if msg.contains("missing a type") || msg.contains("name: Type") => {
            Some(
                "function parameters are written `Type name`, not `name` or `name: Type`"
                    .to_string(),
            )
        }
        RichReason::ExpectedFound { expected, .. }
            if expected.iter().any(|p| {
                let s = p.to_string();
                s.contains("block") || s.contains("`{ ... }`")
            }) =>
        {
            Some("control-flow bodies use braces, e.g. `if cond { ... }`".to_string())
        }
        RichReason::ExpectedFound { expected, found }
            if matches!(found.as_ref().map(|c| **c), Some('}'))
                && expected.iter().any(|p| p.to_string().contains(':')) =>
        {
            Some("class fields are written `name: Type`".to_string())
        }
        _ => None,
    }
}

/// Detect missing / Rust-style parameter types from the chumsky failure and nearby source.
fn missing_param_type_message(input: &str, err: &Rich<'_, char>) -> Option<String> {
    match err.reason() {
        RichReason::Custom(msg) if msg.contains("missing a type") || msg.contains("name: Type") => {
            return Some(msg.to_string());
        }
        RichReason::ExpectedFound { expected, found }
            if matches!(found.as_ref().map(|c| **c), Some(')') | Some(','))
                && expected.iter().any(|p| p.to_string() == "identifier")
                && expected.iter().any(|p| {
                    let s = p.to_string();
                    s.contains(':')
                        || s.contains('<')
                        || s.contains('.')
                        || s.contains("something else")
                }) =>
        {
            return Some(
                "function parameter is missing a type; write `Type name` (for example `int n`)"
                    .to_string(),
            );
        }
        _ => {}
    }

    // `fn f(n: int)` often fails after the colon with a confusing token error.
    // Recover the parameter name from the source prefix when it looks like `name:`.
    let start = err.span().start;
    let head = input.get(..start.min(input.len())).unwrap_or("");
    let trimmed = head.trim_end();
    if let Some(before_colon) = trimmed.strip_suffix(':') {
        let named = before_colon.trim_end();
        let name = named
            .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .next()
            .unwrap_or("")
            .trim();
        let prefix = named
            .trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_')
            .trim_end();
        if !name.is_empty()
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && (prefix.ends_with('(') || prefix.ends_with(','))
        {
            return Some(format!(
                "parameter `{name}` uses `name: Type` syntax; write `Type {name}` instead (for example `int {name}`)"
            ));
        }
    }
    None
}

#[cfg(test)]
#[path = "tests/tests.rs"]
mod tests;
#[cfg(test)]
#[path = "tests/tests_classes.rs"]
mod tests_classes;
#[cfg(test)]
#[path = "tests/tests_diagnostics.rs"]
mod tests_diagnostics;
#[cfg(test)]
#[path = "tests/tests_effects.rs"]
mod tests_effects;
#[cfg(test)]
#[path = "tests/tests_contracts.rs"]
mod tests_contracts;
#[cfg(test)]
#[path = "tests/tests_error_handling.rs"]
mod tests_error_handling;
#[cfg(test)]
#[path = "tests/tests_generics.rs"]
mod tests_generics;
#[cfg(test)]
#[path = "tests/tests_lambdas.rs"]
mod tests_lambdas;
#[cfg(test)]
#[path = "tests/tests_macros.rs"]
mod tests_macros;
#[cfg(test)]
#[path = "tests/tests_fn_types.rs"]
mod tests_fn_types;
#[cfg(test)]
#[path = "tests/tests_nesting.rs"]
mod tests_nesting;

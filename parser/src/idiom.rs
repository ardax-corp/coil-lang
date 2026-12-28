//! Idiomatic rewrites: `coil fmt --fix` and the suggestions of the editor.
//!
//! A rule recognizes one longhand spelling and offers the construct Coil has
//! for it. The rules see one parsed file and no types, so each one fires only
//! where the source alone shows that the program does the same after it, and
//! none may cost run time (`docs/internals/fmt.md`, "Rewrites").
//!
//! Code under `#[allow(rule)]` (or `#[allow(rewrites)]`), macro arguments and
//! `quote` templates are left as written.

use std::ops::Range;

use chumsky::span::SimpleSpan;
use reporting::Message;

use crate::Pratt;
use crate::ast::{
    AssignOp, AttrArgs, Attribute, EnumConstructPayload, Expression, LetPattern, MatchArm, Output, Pattern, PatternPayload,
};
use crate::comments::{self, Comment};

/// One rewrite rule, named as `#[allow(name)]` spells it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    /// `x = x + 1;` to `x += 1;`
    CompoundAssign,
    /// `match e { Some(v) => v, None => d }` to `e ?? d`
    Coalesce,
    /// `match e { Ok(v) => v, Err(e) => { return Err(e); } }` to `e?`
    QuestionMark,
    /// A `match` whose second arm does nothing, to `if let`
    IfLet,
    /// `while true` around a `match` that breaks, to `while let`
    WhileLet,
    /// `if c { return true; } else { return false; }` to `return c;`
    NeedlessBool,
    /// `if c == true` to `if c`
    BoolComparison,
    /// `!(a == b)` to `a != b`
    NegatedEquality,
    /// `if a { if b { … } }` to `if a && b { … }`
    CollapsibleIf,
    /// `else { if … }` to `else if …`
    CollapsibleElseIf,
    /// `let x = e; return x;` to `return e;`
    LetReturn,
    /// A counting `while` to `for i in a..b`
    RangeLoop,
    /// `for i in 0..xs.len() { let x = xs[i]; … }` to `for x in xs`
    IterLoop,
}

/// The name that stands for every rule in `#[allow(...)]`.
pub const ALL_RULES: &str = "rewrites";

impl Rule {
    pub const ALL: &[Rule] = &[
        Rule::CompoundAssign,
        Rule::Coalesce,
        Rule::QuestionMark,
        Rule::IfLet,
        Rule::WhileLet,
        Rule::NeedlessBool,
        Rule::BoolComparison,
        Rule::NegatedEquality,
        Rule::CollapsibleIf,
        Rule::CollapsibleElseIf,
        Rule::LetReturn,
        Rule::RangeLoop,
        Rule::IterLoop,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Rule::CompoundAssign => "compound_assign",
            Rule::Coalesce => "coalesce",
            Rule::QuestionMark => "question_mark",
            Rule::IfLet => "if_let",
            Rule::WhileLet => "while_let",
            Rule::NeedlessBool => "needless_bool",
            Rule::BoolComparison => "bool_comparison",
            Rule::NegatedEquality => "negated_equality",
            Rule::CollapsibleIf => "collapsible_if",
            Rule::CollapsibleElseIf => "collapsible_else_if",
            Rule::LetReturn => "let_return",
            Rule::RangeLoop => "range_loop",
            Rule::IterLoop => "iter_loop",
        }
    }

    /// What to write instead, for a suggestion's text.
    pub fn advice(self) -> &'static str {
        match self {
            Rule::CompoundAssign => "use a compound assignment",
            Rule::Coalesce => "use `??` for the fallback",
            Rule::QuestionMark => "use `?` to hand the failure on",
            Rule::IfLet => "use `if let` for a `match` with one arm that does something",
            Rule::WhileLet => "use `while let` for a loop that ends when the pattern does not match",
            Rule::NeedlessBool => "use the condition itself",
            Rule::BoolComparison => "leave out the comparison with a `bool` literal",
            Rule::NegatedEquality => "use the opposite comparison",
            Rule::CollapsibleIf => "join the conditions with `&&`",
            Rule::CollapsibleElseIf => "use `else if`",
            Rule::LetReturn => "return the value itself",
            Rule::RangeLoop => "use `for` over a range",
            Rule::IterLoop => "loop over the values instead of their indices",
        }
    }
}

/// One place a rule fires.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rewrite {
    pub rule: Rule,
    /// The bytes it replaces.
    pub range: Range<usize>,
    /// The new text, not yet laid out.
    pub replacement: String,
}

/// Every place in `src` a rule fires, in source order. Rewrites may nest:
/// apply one, or use [`fix_source`] for all.
pub fn suggestions(src: &str) -> Result<Vec<Rewrite>, Message> {
    Ok(suggestions_in(src, &Pratt::default().parse(src)?))
}

/// [`suggestions`] of a source already parsed: `ast` is `src`'s tree.
pub fn suggestions_in(src: &str, ast: &Output<'_>) -> Vec<Rewrite> {
    let mut finder = Finder { src, comments: comments::collect(src), found: Vec::new(), off: Vec::new(), function: None };
    finder.visit(ast);
    let mut found = finder.found;
    found.sort_by_key(|r| (r.range.start, std::cmp::Reverse(r.range.end)));
    found
}

/// `src` with every rewrite applied, and the rules that fired. The result is
/// not laid out: pass it to [`crate::fmt::format_source`].
pub fn fix_source(src: &str) -> Result<(String, Vec<Rule>), Message> {
    let mut text = src.to_string();
    let mut applied = Vec::new();
    // One rewrite can make room for the next (a `while` becomes a range
    // loop, which becomes a loop over the values). Each shortens the tree,
    // so this ends; the bound only guards against a bug.
    for _ in 0..64 {
        let found = suggestions(&text)?;
        if found.is_empty() {
            break;
        }
        let mut out = String::with_capacity(text.len());
        let mut at = 0;
        for r in found {
            if r.range.start < at {
                continue;
            }
            out.push_str(&text[at..r.range.start]);
            out.push_str(&r.replacement);
            at = r.range.end;
            applied.push(r.rule);
        }
        out.push_str(&text[at..]);
        text = out;
    }
    Ok((text, applied))
}

/// The function whose body is being read.
#[derive(Clone, Copy)]
struct Function<'a, 'e> {
    /// Its parameters (a `Fragment` of `Argument`s) and body.
    args: &'a Output<'e>,
    body: &'a Output<'e>,
    /// The return type; `None` for a lambda, a generator or a test, whose
    /// way of failing the source does not show.
    returns: Option<&'a Output<'e>>,
}

struct Finder<'a, 'e> {
    src: &'a str,
    comments: Vec<Comment<'a>>,
    found: Vec<Rewrite>,
    /// The names of the `#[allow]`s around this code.
    off: Vec<String>,
    function: Option<Function<'a, 'e>>,
}

/// `node` without the wrappers that hold one node and add nothing.
fn peel<'a, 'e>(node: &'a Output<'e>) -> &'a Output<'e> {
    let mut node = node;
    loop {
        node = match node.1.as_ref() {
            // `(e)` holds a list of one.
            Expression::Group(e) => match e.1.as_ref() {
                Expression::Fragment(items) if items.len() == 1 => &items[0],
                _ => e,
            },
            Expression::Expr(e) | Expression::Statement(e) | Expression::ExprStatement(e) => e,
            _ => return node,
        };
    }
}

/// A block's statements.
fn block<'a, 'e>(node: &'a Output<'e>) -> Option<&'a [Output<'e>]> {
    match peel(node).1.as_ref() {
        Expression::Block(items) => Some(items),
        _ => None,
    }
}

fn ident<'e>(node: &Output<'e>) -> Option<&'e str> {
    match peel(node).1.as_ref() {
        Expression::Identifier(name) => Some(name),
        _ => None,
    }
}

/// A number, a `bool` or a string as written.
fn is_literal(node: &Output<'_>) -> bool {
    match peel(node).1.as_ref() {
        Expression::Integer(_) | Expression::Float(_) | Expression::Bool(_) | Expression::String(_) => true,
        Expression::Negate(e) => is_literal(e),
        _ => false,
    }
}

/// `let name = init;` without a type: the name and the value.
fn plain_let<'a, 'e>(node: &'a Output<'e>) -> Option<(&'e str, &'a Output<'e>)> {
    match any_let(node)? {
        (name, None, init) => Some((name, init)),
        _ => None,
    }
}

type Let<'a, 'e> = (&'e str, Option<&'a Output<'e>>, &'a Output<'e>);

fn any_let<'a, 'e>(node: &'a Output<'e>) -> Option<Let<'a, 'e>> {
    let Expression::Fragment(parts) = peel(node).1.as_ref() else { return None };
    let [var, init] = parts.as_slice() else { return None };
    match var.1.as_ref() {
        Expression::Variable(name, ty) => Some((name, ty.as_ref(), init)),
        _ => None,
    }
}

/// `if c { then } else { other }` with exactly these branches (`other` is
/// `None` without an `else`).
type TwoWay<'a, 'e> = (&'a Output<'e>, &'a Output<'e>, Option<&'a Output<'e>>);

fn two_way<'a, 'e>(node: &'a Output<'e>) -> Option<TwoWay<'a, 'e>> {
    let Expression::If(branches) = peel(node).1.as_ref() else { return None };
    let branch = |b: &'a Output<'e>| match b.1.as_ref() {
        Expression::Branch(cond, body) => Some((cond.as_ref(), body)),
        _ => None,
    };
    match branches.as_slice() {
        [one] => {
            let (cond, then) = branch(one)?;
            Some((cond?, then, None))
        }
        [one, two] => {
            let ((cond, then), (none, other)) = (branch(one)?, branch(two)?);
            none.is_none().then_some((cond?, then, Some(other)))
        }
        _ => None,
    }
}

/// The literal a block returns (`{ return true; }`, `ret`) or is worth
/// (`{ true }`).
fn bool_block(node: &Output<'_>, ret: bool) -> Option<bool> {
    let [only] = block(node)? else { return None };
    bool_item(only, ret)
}

fn bool_item(item: &Output<'_>, ret: bool) -> Option<bool> {
    let value = match (peel(item).1.as_ref(), ret) {
        (Expression::Return(value), true) => peel(value).1.as_ref(),
        // `{ true; }` has no value.
        (value, false) if !matches!(item.1.as_ref(), Expression::ExprStatement(_) | Expression::Statement(_)) => value,
        _ => return None,
    };
    match value {
        Expression::Bool(b) => Some(*b),
        _ => None,
    }
}

/// How tightly an operand binds: what may stand beside an operator or before
/// a `?` without parentheses.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Tight {
    Loose,
    /// Comparisons and arithmetic, beside `&&`.
    Compare,
    /// Names, calls, fields, elements, literals.
    Postfix,
}

fn tightness(node: &Output<'_>) -> Tight {
    use Expression as E;
    match node.1.as_ref() {
        E::Expr(e) | E::Statement(e) | E::ExprStatement(e) => tightness(e),
        E::Group(_) | E::Identifier(_) | E::Integer(_) | E::Float(_) | E::String(_) | E::Bool(_) => Tight::Postfix,
        E::Access(..) | E::OptionalAccess(..) | E::Index(..) | E::QualifiedAccess { .. } | E::Construct { .. } | E::Try(_) => Tight::Postfix,
        // `mut x` is a call too.
        E::Call { name, .. } if ident(name) != Some("__mut") => Tight::Postfix,
        E::Eq(..) | E::Neq(..) | E::Leq(..) | E::Geq(..) | E::Le(..) | E::Gt(..) | E::And(..) => Tight::Compare,
        E::LogicalNot(_) => Tight::Compare,
        _ => Tight::Loose,
    }
}

/// Whether `node` is a `bool` whatever its operands are.
fn is_bool(node: &Output<'_>) -> bool {
    use Expression as E;
    matches!(
        peel(node).1.as_ref(),
        E::Eq(..) | E::Neq(..) | E::Leq(..) | E::Geq(..) | E::Le(..) | E::Gt(..) | E::LogicalNot(_) | E::And(..) | E::Or(..)
    )
}

/// `return`, `raise`, `panic`, `break` and the like: no value to coalesce to.
fn diverges(node: &Output<'_>) -> bool {
    use Expression as E;
    matches!(peel(node).1.as_ref(), E::Return(_) | E::Raise(_) | E::Panic(_) | E::Break | E::Continue | E::Yield(_) | E::YieldFrom(_))
}

/// A place read twice with the same result: names, fields and elements at
/// names, numbers and their sums.
fn is_stable_place(node: &Output<'_>) -> bool {
    match peel(node).1.as_ref() {
        Expression::Identifier(_) => true,
        Expression::Access(base, _) => is_stable_place(base),
        Expression::Index(base, Some(at)) => is_stable_place(base) && is_stable_index(at),
        _ => false,
    }
}

fn is_stable_index(node: &Output<'_>) -> bool {
    match peel(node).1.as_ref() {
        Expression::Integer(_) => true,
        Expression::Add(a, b) | Expression::Sub(a, b) | Expression::Mul(a, b) => is_stable_index(a) && is_stable_index(b),
        _ => is_stable_place(node),
    }
}

/// The payload binding of `Some(v)`, `Option::Some(v)`, …: the case's name
/// and the one name it binds (`None` for `_` or no payload).
fn case<'e>(pattern: &Pattern<'e>) -> Option<(&'e str, Option<&'e str>)> {
    match pattern {
        // A bare `None` reads as a name.
        Pattern::Binding { name: "None" } => Some(("None", None)),
        Pattern::Constructor { enum_name, variant_name, payload } => {
            let owner = match *variant_name {
                "Some" | "None" => "Option",
                "Ok" | "Err" => "Result",
                _ => return None,
            };
            if !enum_name.is_empty() && *enum_name != owner {
                return None;
            }
            match payload {
                PatternPayload::Tuple(items) => match items.as_slice() {
                    [(_, Pattern::Binding { name })] if *name != "None" => Some((variant_name, Some(name))),
                    [(_, Pattern::Wildcard)] => Some((variant_name, None)),
                    _ => None,
                },
                PatternPayload::Unit => Some((variant_name, None)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// The two arms of a `match`, the one for `Some` / `Ok` first, with the case
/// names; the second name is `default` for a catch-all.
type Fallible<'a, 'e> = (&'e str, &'e str, &'a Output<'e>, Option<&'e str>, &'a Output<'e>);

fn fallible_arms<'a, 'e>(arms: &'a [MatchArm<'e>]) -> Option<Fallible<'a, 'e>> {
    let [one, two] = arms else { return None };
    let read = |arm: &'a MatchArm<'e>| match &arm.pattern.1 {
        Pattern::Default => Some(("default", None)),
        p => case(p),
    };
    let (a, b) = (read(one)?, read(two)?);
    let (good, bound, good_body, bad, bad_bound, bad_body) = match (a.0, b.0) {
        ("Some", "None" | "default") | ("Ok", "Err" | "default") => (a.0, a.1, &one.body, b.0, b.1, &two.body),
        ("None", "Some") | ("Err", "Ok") => (b.0, b.1, &two.body, a.0, a.1, &one.body),
        _ => return None,
    };
    // The good arm hands its value on unchanged.
    let bound = bound?;
    let value = match block(good_body) {
        Some([only]) if !matches!(only.1.as_ref(), Expression::Statement(_) | Expression::ExprStatement(_)) => only,
        Some(_) => return None,
        None => good_body,
    };
    (ident(value) == Some(bound)).then_some((good, bad, good_body, bad_bound, bad_body))
}

/// Whether `ty` is the generic type `name`, whose first argument is not one
/// the failure could belong to as well.
fn is_type(ty: &Output<'_>, name: &str) -> bool {
    matches!(ty.1.as_ref(), Expression::TypeApp { name: n, args } if *n == name
        && args.first().is_some_and(|a| !matches!(a.1.as_ref(), Expression::TypeApp { name: "Option" | "Result", .. })))
}

/// Calls `f` for `node` and every node under it.
fn walk<'a, 'e>(node: &'a Output<'e>, f: &mut dyn FnMut(&'a Output<'e>)) {
    common::deep_stack(|| {
        f(node);
        node.1.for_each_child(&mut |child| walk(child, f));
    })
}

/// Whether `node` holds a `break` or `continue` that acts on a loop around
/// it: `skip` a `continue`, `!skip` a `break`.
fn jumps_out(node: &Output<'_>, skip: bool) -> bool {
    common::deep_stack(|| match node.1.as_ref() {
        Expression::Continue => skip,
        Expression::Break => !skip,
        Expression::Loop { .. } | Expression::WhileLet { .. } | Expression::Lambda { .. } | Expression::Function { .. } => false,
        _ => {
            let mut found = false;
            node.1.for_each_child(&mut |c| found |= jumps_out(c, skip));
            found
        }
    })
}

/// What a loop body does with the name that bounds it.
#[derive(Default)]
struct Uses {
    /// Reads as `xs[i]`, `xs.len()` and other operands.
    reads: usize,
    /// Anything that may change it, or that the source does not settle.
    other: usize,
}

impl<'a, 'e> Finder<'a, 'e> {
    /// The comment that starts at `at`. They are in source order.
    fn comment_at(&self, at: usize) -> Option<&Comment<'a>> {
        self.comments.binary_search_by_key(&at, |c| c.span.start).ok().map(|i| &self.comments[i])
    }

    /// The comment that ends at `at`.
    fn comment_before(&self, at: usize) -> Option<&Comment<'a>> {
        self.comments.binary_search_by_key(&at, |c| c.span.end).ok().map(|i| &self.comments[i])
    }

    /// The code of `span`, without the blanks and comments around it.
    fn code(&self, span: SimpleSpan) -> Range<usize> {
        let bytes = self.src.as_bytes();
        let (mut start, mut end) = (span.start.min(bytes.len()), span.end.min(bytes.len()));
        loop {
            while start < end && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
            match self.comment_at(start).filter(|c| c.span.end <= end) {
                Some(c) if start < end => start = c.span.end,
                _ => break,
            }
        }
        loop {
            while end > start && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            match self.comment_before(end).filter(|c| c.span.start >= start) {
                Some(c) if end > start => end = c.span.start,
                _ => break,
            }
        }
        start..end
    }

    fn text(&self, node: &Output<'_>) -> &'a str {
        &self.src[self.code(node.0)]
    }

    /// `node`'s text, in parentheses unless it binds at least as `least`.
    fn operand(&self, node: &Output<'_>, least: Tight) -> String {
        let text = self.text(node);
        if tightness(node) >= least { text.to_string() } else { format!("({text})") }
    }

    /// The text between the braces of a block, comments included. A block's
    /// own span covers its statements only, or its braces too.
    fn inside(&self, node: &Output<'_>) -> Option<&'a str> {
        let r = self.braces(node)?;
        Some(&self.src[r.start + 1..r.end - 1])
    }

    /// The range of a block, braces included.
    fn braces(&self, node: &Output<'_>) -> Option<Range<usize>> {
        block(node)?;
        let node = peel(node);
        let bytes = self.src.as_bytes();
        let code = self.code(node.0);
        if bytes.get(code.start) == Some(&b'{') && code.end > code.start + 1 && bytes[code.end - 1] == b'}' && self.closes(&code) {
            return Some(code);
        }
        // Outward over blanks, comments and a `;` to the braces.
        let mut start = code.start;
        loop {
            while start > 0 && bytes[start - 1].is_ascii_whitespace() {
                start -= 1;
            }
            match self.comment_before(start) {
                Some(c) => start = c.span.start,
                None => break,
            }
        }
        let mut end = code.end;
        loop {
            while end < bytes.len() && (bytes[end].is_ascii_whitespace() || bytes[end] == b';') {
                end += 1;
            }
            match self.comment_at(end) {
                Some(c) => end = c.span.end,
                None => break,
            }
        }
        (start > 0 && bytes[start - 1] == b'{' && bytes.get(end) == Some(&b'}')).then(|| start - 1..end + 1)
    }

    /// Whether the brace that opens `range` closes at its end.
    fn closes(&self, range: &Range<usize>) -> bool {
        let bytes = self.src.as_bytes();
        let (mut depth, mut i) = (0usize, range.start);
        while i < range.end {
            if let Some(c) = self.comment_at(i) {
                i = c.span.end;
                continue;
            }
            match bytes[i] {
                b'"' => {
                    i += 1;
                    while i < range.end && bytes[i] != b'"' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'{' => depth += 1,
                b'}' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + 1 == range.end;
                    }
                }
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// How often the word `name` stands in `range`, outside comments and
    /// strings. A field `a.name` counts too: a rule that asks only wants to
    /// be sure there is none.
    fn mentions(&self, range: Range<usize>, name: &str) -> usize {
        let bytes = self.src.as_bytes();
        let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
        let mut count = 0;
        let mut i = range.start;
        while i < range.end {
            if let Some(c) = self.comment_at(i) {
                i = c.span.end;
            } else if bytes[i] == b'"' {
                i += 1;
                while i < range.end && bytes[i] != b'"' {
                    i += if bytes[i] == b'\\' { 2 } else { 1 };
                }
                i += 1;
            } else if word(bytes[i]) {
                let start = i;
                while i < range.end && word(bytes[i]) {
                    i += 1;
                }
                count += usize::from(&self.src[start..i] == name);
            } else {
                i += 1;
            }
        }
        count
    }

    fn mentions_in(&self, node: &Output<'_>, name: &str) -> usize {
        self.mentions(self.code(node.0), name)
    }

    fn offer(&mut self, rule: Rule, range: Range<usize>, replacement: String) {
        if self.off.iter().any(|n| n == ALL_RULES || n == rule.name()) {
            return;
        }
        // A rewrite never drops a comment.
        let held = self.comments[self.comments.partition_point(|c| c.span.start < range.start)..].iter().take_while(|c| c.span.end <= range.end).count();
        if held != 0 && comments::collect(&replacement).len() != held {
            return;
        }
        self.found.push(Rewrite { rule, range, replacement });
    }

    /// Reads `body` with the names of its `#[allow]`s off.
    fn under(&mut self, attrs: &[Attribute<'_>], body: impl FnOnce(&mut Self)) {
        let before = self.off.len();
        for attr in attrs {
            if let ("allow", AttrArgs::Idents(names)) = (attr.name, &attr.args) {
                self.off.extend(names.iter().map(|n| n.to_string()));
            }
        }
        body(self);
        self.off.truncate(before);
    }

    fn visit(&mut self, node: &'a Output<'e>) {
        use Expression as E;
        common::deep_stack(|| match node.1.as_ref() {
            // Templates and what a macro is given are its business.
            E::Quote { .. } | E::MacroCall { .. } => {}
            E::Region { attrs, body, .. } => self.under(attrs, |f| f.visit(body)),
            E::Class { attrs, .. } | E::EnumDecl { attrs, .. } => self.under(attrs, |f| f.children(node)),
            E::Function { attrs, args, returns, body: Some(body), is_coro, .. } => self.under(attrs, |f| {
                let outer = f.function.replace(Function { args, body, returns: returns.as_ref().filter(|_| !is_coro) });
                f.children(node);
                f.function = outer;
            }),
            E::Lambda { args, body, .. } => {
                let outer = self.function.replace(Function { args, body, returns: None });
                self.children(node);
                self.function = outer;
            }
            E::TestCase { name, body } => {
                let outer = self.function.replace(Function { args: name, body, returns: None });
                self.children(node);
                self.function = outer;
            }
            _ => {
                self.rules(node);
                self.children(node);
            }
        })
    }

    fn children(&mut self, node: &'a Output<'e>) {
        node.1.for_each_child(&mut |child| self.visit(child));
    }

    fn rules(&mut self, node: &'a Output<'e>) {
        use Expression as E;
        match node.1.as_ref() {
            E::Assignment(place, value) => self.compound_assign(node, place, value),
            E::Match { scrutinee, arms } => {
                self.coalesce(node, scrutinee, arms);
                self.question_mark(node, scrutinee, arms);
            }
            // A `match` as a statement.
            E::ExprStatement(inner) => {
                if let E::Match { scrutinee, arms } = inner.1.as_ref() {
                    self.if_let(inner, scrutinee, arms);
                }
            }
            E::LogicalNot(inner) => self.negated_equality(node, inner),
            E::If(_) => self.if_rules(node),
            E::Block(items) => self.block_rules(items),
            E::Loop { identifier, pattern, iterable, body, contracts } if contracts.is_empty() => {
                if identifier.is_none() && pattern.is_none() {
                    self.while_let(node, iterable, body);
                    self.bool_comparison(iterable);
                } else if let Some(at) = identifier {
                    self.iter_loop(node, at, iterable, body);
                }
            }
            _ => {}
        }
    }

    // ---- expressions ----------------------------------------------------

    fn compound_assign(&mut self, node: &Output<'e>, place: &Output<'e>, value: &Output<'e>) {
        use Expression as E;
        if !is_stable_place(place) {
            return;
        }
        // `x = (x + 1)` too, but not `x = x + 1 + y`, which adds `1` first.
        let (left, right, op) = match peel(value).1.as_ref() {
            E::Add(a, b) => (a, b, "+="),
            E::Sub(a, b) => (a, b, "-="),
            E::Mul(a, b) => (a, b, "*="),
            E::Div(a, b) => (a, b, "/="),
            E::Mod(a, b) => (a, b, "%="),
            E::Pow(a, b) => (a, b, "**="),
            E::Shl(a, b) => (a, b, "<<="),
            E::Shr(a, b) => (a, b, ">>="),
            E::BitAnd(a, b) => (a, b, "&="),
            E::BitOr(a, b) => (a, b, "|="),
            E::Xor(a, b) => (a, b, "^="),
            _ => return,
        };
        if !same_code(place, left) {
            return;
        }
        let text = format!("{} {op} {}", self.text(place), self.text(peel(right)));
        self.offer(Rule::CompoundAssign, self.code(node.0), text);
    }

    fn negated_equality(&mut self, node: &Output<'e>, inner: &Output<'e>) {
        let (a, b, op) = match peel(inner).1.as_ref() {
            Expression::Eq(a, b) => (a, b, "!="),
            Expression::Neq(a, b) => (a, b, "=="),
            _ => return,
        };
        let text = format!("({} {op} {})", self.text(a), self.text(b));
        self.offer(Rule::NegatedEquality, self.code(node.0), text);
    }

    /// In a condition only: elsewhere `x == true` may be a `bool` made of an
    /// enum backed by one.
    fn bool_comparison(&mut self, cond: &Output<'e>) {
        let cond = peel(cond);
        let (a, b, equal) = match cond.1.as_ref() {
            Expression::Eq(a, b) => (a, b, true),
            Expression::Neq(a, b) => (a, b, false),
            Expression::And(a, b) | Expression::Or(a, b) => {
                self.bool_comparison(a);
                self.bool_comparison(b);
                return;
            }
            _ => return,
        };
        let (value, literal) = match (peel(a).1.as_ref(), peel(b).1.as_ref()) {
            (_, Expression::Bool(lit)) => (a, *lit),
            (Expression::Bool(lit), _) => (b, *lit),
            _ => return,
        };
        let text = if literal == equal { format!("({})", self.text(value)) } else { format!("!{}", self.operand(value, Tight::Postfix)) };
        self.offer(Rule::BoolComparison, self.code(cond.0), text);
    }

    fn coalesce(&mut self, node: &Output<'e>, scrutinee: &Output<'e>, arms: &[MatchArm<'e>]) {
        let Some((good, _, _, bound, fallback)) = fallible_arms(arms) else { return };
        let value = match block(fallback) {
            Some([only]) if !matches!(only.1.as_ref(), Expression::Statement(_) | Expression::ExprStatement(_)) => only,
            Some(_) => return,
            None => fallback,
        };
        // The fallback must not look at the error.
        if diverges(value) || any_let(value).is_some() || bound.is_some_and(|e| self.mentions_in(value, e) != 0) {
            return;
        }
        // `??` takes an `Option`. A `Result` has `unwrap_or`, which evaluates
        // the fallback on success too: only a literal costs nothing there.
        let text = if good == "Some" {
            format!("({} ?? {})", self.operand(scrutinee, Tight::Postfix), self.operand(value, Tight::Postfix))
        } else if is_literal(value) {
            format!("{}.unwrap_or({})", self.operand(scrutinee, Tight::Postfix), self.text(value))
        } else {
            return;
        };
        self.offer(Rule::Coalesce, self.code(node.0), text);
    }

    fn question_mark(&mut self, node: &Output<'e>, scrutinee: &Output<'e>, arms: &[MatchArm<'e>]) {
        let Some((good, bad, _, bound, failure)) = fallible_arms(arms) else { return };
        let Some(returns) = self.function.and_then(|f| f.returns) else { return };
        let failure = match block(failure) {
            Some([only]) => only,
            Some(_) => return,
            None => failure,
        };
        let hands_on = match (good, bad, peel(failure).1.as_ref()) {
            ("Ok", "Err", Expression::Raise(e)) => is_type(returns, "Result") && bound.is_some() && ident(e) == bound,
            ("Ok", "Err", Expression::Return(e)) => is_type(returns, "Result") && bound.is_some() && err_of(e) == bound,
            ("Some", _, Expression::Return(e)) => is_type(returns, "Option") && is_none(e),
            _ => false,
        };
        if hands_on {
            let text = format!("{}?", self.operand(scrutinee, Tight::Postfix));
            self.offer(Rule::QuestionMark, self.code(node.0), text);
        }
    }

    // ---- statements -----------------------------------------------------

    /// The arm of a two-armed `match` that does something, when the other is
    /// `{}`.
    fn if_let(&mut self, node: &Output<'e>, scrutinee: &Output<'e>, arms: &[MatchArm<'e>]) {
        let [one, two] = arms else { return };
        let empty = |arm: &MatchArm<'e>| block(&arm.body).is_some_and(<[_]>::is_empty) && !matches!(arm.pattern.1, Pattern::Binding { name } if name != "None");
        let arm = match (empty(one), empty(two)) {
            (false, true) => one,
            (true, false) => two,
            _ => return,
        };
        if !matches!(arm.pattern.1, Pattern::Constructor { .. }) || !statements_only(&arm.body) {
            return;
        }
        let Some(body) = self.braces(&arm.body) else { return };
        let pattern = &self.src[self.code(arm.pattern.0)];
        let text = format!("if let {pattern} = {} {}", self.head(scrutinee), &self.src[body]);
        self.offer(Rule::IfLet, self.code(node.0), text);
    }

    /// `e` before a `{`: a record or a class literal there would read as the
    /// body.
    fn head(&self, e: &Output<'e>) -> String {
        self.operand(e, Tight::Postfix)
    }

    fn while_let(&mut self, node: &Output<'e>, cond: &Output<'e>, body: &Output<'e>) {
        if !matches!(peel(cond).1.as_ref(), Expression::Bool(true)) {
            return;
        }
        let Some([only]) = block(body) else { return };
        let Expression::Match { scrutinee, arms } = peel(only).1.as_ref() else { return };
        let [one, two] = arms.as_slice() else { return };
        let ends = |arm: &MatchArm<'e>| {
            let last = match block(&arm.body) {
                Some([only]) => only,
                _ => &arm.body,
            };
            matches!(peel(last).1.as_ref(), Expression::Break) && !matches!(arm.pattern.1, Pattern::Binding { name } if name != "None")
        };
        let arm = match (ends(one), ends(two)) {
            (false, true) => one,
            (true, false) => two,
            _ => return,
        };
        if !matches!(arm.pattern.1, Pattern::Constructor { .. }) || !statements_only(&arm.body) {
            return;
        }
        let Some(body) = self.braces(&arm.body) else { return };
        let pattern = &self.src[self.code(arm.pattern.0)];
        let text = format!("while let {pattern} = {} {}", self.head(scrutinee), &self.src[body]);
        self.offer(Rule::WhileLet, self.code(node.0), text);
    }

    fn if_rules(&mut self, node: &'a Output<'e>) {
        let Expression::If(branches) = node.1.as_ref() else { return };
        for branch in branches {
            match branch.1.as_ref() {
                Expression::Branch(Some(cond), _) => self.bool_comparison(cond),
                Expression::Branch(None, body) => {
                    // `else { if … }`
                    if let Some([only]) = block(body)
                        && matches!(peel(only).1.as_ref(), Expression::If(_))
                        && let (Some(range), Some(inside)) = (self.braces(body), self.inside(body))
                        // An `else if` has no braces of its own to take off.
                        && self.src[..range.start].trim_end().ends_with("else")
                    {
                        // Comments would land between `else` and `if`.
                        let inner = self.code(peel(only).0);
                        if comments::collect(inside).len() == comments::collect(&self.src[inner.clone()]).len() {
                            self.offer(Rule::CollapsibleElseIf, range, format!(" {}", &self.src[inner]));
                        }
                    }
                }
                _ => {}
            }
        }
        let Some((cond, then, other)) = two_way(node) else { return };
        if let Some(other) = other {
            for ret in [true, false] {
                if let (Some(yes), Some(no)) = (bool_block(then, ret), bool_block(other, ret))
                    && yes != no
                    && is_bool(cond)
                {
                    let value = self.condition(cond, yes);
                    let text = if ret { format!("return {value};") } else { format!("({value})") };
                    self.offer(Rule::NeedlessBool, self.code(node.0), text);
                }
            }
        } else if let Some([only]) = block(then)
            && let Some((inner, body, None)) = two_way(only)
            && statements_only(body)
            && let Some(body) = self.braces(body)
        {
            let text = format!("if {} && {} {}", self.operand(cond, Tight::Compare), self.operand(inner, Tight::Compare), &self.src[body]);
            self.offer(Rule::CollapsibleIf, self.code(node.0), text);
        }
    }

    /// `cond`, or its opposite.
    fn condition(&self, cond: &Output<'e>, holds: bool) -> String {
        if holds { self.text(cond).to_string() } else { format!("!({})", self.text(cond)) }
    }

    /// Rules over neighbouring statements.
    fn block_rules(&mut self, items: &'a [Output<'e>]) {
        for (i, pair) in items.windows(2).enumerate() {
            let last = i + 2 == items.len();
            // `if c { return true; } return false;`
            if let (Some((cond, then, None)), Some(no)) = (two_way(&pair[0]), bool_item(&pair[1], true))
                && last
                && let Some(yes) = bool_block(then, true)
                && yes != no
                && is_bool(cond)
            {
                let range = self.code(pair[0].0).start..self.statement_end(&pair[1]);
                self.offer(Rule::NeedlessBool, range, format!("return {};", self.condition(cond, yes)));
            }
            // `let x = e; return x;`
            if let (Some((name, value)), Expression::Return(returned)) = (plain_let(&pair[0]), peel(&pair[1]).1.as_ref())
                && ident(returned) == Some(name)
                && !is_borrow(value)
            {
                let range = self.code(pair[0].0).start..self.statement_end(&pair[1]);
                self.offer(Rule::LetReturn, range, format!("return {};", self.text(value)));
            }
        }
        for i in 1..items.len() {
            self.range_loop(items, i);
        }
    }

    /// The end of a statement, its `;` included.
    fn statement_end(&self, node: &Output<'_>) -> usize {
        let end = self.code(node.0).end;
        let rest = &self.src[end..];
        let blanks = rest.len() - rest.trim_start().len();
        if self.src[..end].ends_with(';') || !rest.trim_start().starts_with(';') { end } else { end + blanks + 1 }
    }

    // ---- loops ----------------------------------------------------------

    /// `let i = a; … while i < b { …; i += 1; }` with `i` used nowhere else.
    fn range_loop(&mut self, items: &'a [Output<'e>], at: usize) {
        use Expression as E;
        let E::Loop { identifier: None, pattern: None, iterable, body, contracts } = peel(&items[at]).1.as_ref() else { return };
        if !contracts.is_empty() {
            return;
        }
        let (index, bound, dots) = match peel(iterable).1.as_ref() {
            E::Le(a, b) => (a, b, ".."),
            // Another end may be the largest `int`, and `..=` tests for that
            // on every round. Past the largest one, `i += 1` panics and
            // `..=` ends.
            E::Leq(a, b) if matches!(peel(b).1.as_ref(), E::Integer(n) if *n != i64::MAX) => (a, b, "..="),
            _ => return,
        };
        let Some(i) = ident(index) else { return };
        // The `let` before the loop, with nothing about `i` in between.
        let Some(from) = items[..at].iter().rposition(|s| self.mentions_in(s, i) != 0) else { return };
        let Some((name, ty, start)) = any_let(&items[from]) else { return };
        if name != i || self.mentions_in(start, i) != 0 || ty.is_some_and(|t| !matches!(t.1.as_ref(), E::Type("int"))) {
            return;
        }
        // Its value is read later now, so it has to be one that stays.
        if !matches!(peel(start).1.as_ref(), E::Integer(_)) && from + 1 != at {
            return;
        }
        // An `int`: the source has to show it, since a range of another type
        // steps differently.
        if !matches!(peel(start).1.as_ref(), E::Integer(_)) && ty.is_none() && !self.is_int(start) {
            return;
        }
        // Past the loop, `i` is gone unless a new `let` makes one.
        for after in &items[at + 1..] {
            if any_let(after).is_some_and(|(n, _, init)| n == i && self.mentions_in(init, i) == 0) {
                break;
            }
            if self.mentions_in(after, i) != 0 {
                return;
            }
        }
        let Some([steps @ .., last]) = block(body) else { return };
        if !is_increment(last, i) || steps.is_empty() {
            return;
        }
        // `continue` would skip the increment, and now does not.
        if steps.iter().any(|s| jumps_out(s, true) || self.rebinds(s, i)) {
            return;
        }
        if !self.stays(bound, steps, i) {
            return;
        }
        let Some(inside) = self.braces(body) else { return };
        let kept = &self.src[inside.start + 1..self.code(last.0).start];
        let tail = &self.src[self.statement_end(last)..inside.end - 1];
        let whole = self.code(items[from].0).start..self.code(items[at].0).end;
        let between = &self.src[self.statement_end(&items[from])..self.code(items[at].0).start];
        let text = format!(
            "{}for {i} in {}{dots}{} {{{kept}{tail}}}",
            between.trim_start_matches([' ', '\t', '\n', '\r']),
            self.bound(start),
            self.bound(bound),
        );
        self.offer(Rule::RangeLoop, whole, text);
    }

    /// `e` as an end of a range.
    fn bound(&self, e: &Output<'e>) -> String {
        match peel(e).1.as_ref() {
            Expression::Add(..) | Expression::Sub(..) | Expression::Mul(..) => self.text(e).to_string(),
            _ => self.operand(e, Tight::Postfix),
        }
    }

    /// Whether `e` is an `int` for sure: numbers, lengths, `int` parameters
    /// and locals, and what arithmetic makes of them.
    fn is_int(&self, e: &Output<'e>) -> bool {
        use Expression as E;
        match peel(e).1.as_ref() {
            E::Integer(_) => true,
            E::Identifier(name) => self.declared(name).is_some_and(|d| match d {
                Declared::Type(ty) => matches!(ty.1.as_ref(), E::Type("int")),
                Declared::Value(v) => self.mentions_in(v, name) == 0 && matches!(peel(v).1.as_ref(), E::Integer(_)),
            }),
            E::Add(a, b) | E::Sub(a, b) | E::Mul(a, b) => self.is_int(a) && self.is_int(b),
            _ => len_of(e).is_some_and(|xs| self.is_sequence(xs, true)),
        }
    }

    /// Whether the loop's `bound` is the same on every round of `steps`.
    fn stays(&self, bound: &Output<'e>, steps: &'a [Output<'e>], i: &str) -> bool {
        use Expression as E;
        if let Some(xs) = len_of(bound) {
            if xs == i || !self.is_sequence(xs, true) || self.borrowed(xs) {
                return false;
            }
            let mut uses = Uses::default();
            steps.iter().for_each(|s| sequence_uses(s, xs, &mut uses));
            return uses.other == 0 && steps.iter().all(|s| !self.rebinds(s, xs));
        }
        match peel(bound).1.as_ref() {
            E::Integer(_) => true,
            E::Identifier(n) => *n != i && self.is_int(bound) && !self.borrowed(n) && steps.iter().all(|s| !self.rebinds(s, n)),
            E::Add(a, b) | E::Sub(a, b) | E::Mul(a, b) => self.stays(a, steps, i) && self.stays(b, steps, i),
            _ => false,
        }
    }

    /// Whether `node` assigns `name`, or declares another one.
    fn rebinds(&self, node: &'a Output<'e>, name: &str) -> bool {
        use Expression as E;
        let mut found = false;
        walk(node, &mut |n| {
            found |= match n.1.as_ref() {
                E::Assignment(p, _) | E::CompoundAssign(p, _, _) => ident(p) == Some(name),
                E::Adjust { target, .. } => ident(target) == Some(name),
                E::Variable(n, _) => *n == name,
                E::Argument { name: n, .. } => *n == name,
                E::LetDestructure { pattern, .. } => binds(pattern, name),
                E::Loop { identifier, pattern, .. } => {
                    identifier.as_ref().is_some_and(|x| ident(x) == Some(name)) || pattern.as_ref().is_some_and(|p| binds(p, name))
                }
                E::Match { arms, .. } => arms.iter().any(|a| self.mentions(self.code(a.pattern.0), name) != 0),
                E::IfLet { then_arm: arm, .. } | E::WhileLet { then_arm: arm, .. } => self.mentions(self.code(arm.pattern.0), name) != 0,
                E::Lambda { borrows, .. } | E::Defer { borrows, .. } => borrows.contains(&name),
                // Not read here.
                E::Quote { .. } | E::ComptimeBlock(_) | E::Function { .. } => true,
                _ => false,
            };
        });
        found
    }

    /// Whether anything in the function borrows `name` with `mut`: a write
    /// through the borrow changes it.
    fn borrowed(&self, name: &str) -> bool {
        let Some(f) = self.function else { return true };
        let mut found = false;
        walk(f.body, &mut |n| {
            found |= match n.1.as_ref() {
                Expression::Call { name: callee, args: Some(args) } if ident(callee) == Some("__mut") => {
                    args.iter().any(|a| self.mentions_in(a, name) != 0)
                }
                Expression::Lambda { borrows, .. } | Expression::Defer { borrows, .. } => borrows.contains(&name),
                _ => false,
            };
        });
        found
    }

    /// The one declaration of `name` in this function: a parameter or a
    /// `let`. `None` when there is none or more than one.
    fn declared(&self, name: &str) -> Option<Declared<'a, 'e>> {
        let f = self.function?;
        let mut found = Vec::new();
        let mut unclear = false;
        for part in [f.args, f.body] {
            walk(part, &mut |n| match n.1.as_ref() {
                Expression::Argument { name: a, ty, is_rest, .. } if *a == name => match ty {
                    Some(ty) if !is_rest => found.push(Declared::Type(ty)),
                    _ => unclear = true,
                },
                Expression::Fragment(_) => {
                    if let Some((_, ty, init)) = any_let(n).filter(|l| l.0 == name) {
                        found.push(ty.map_or(Declared::Value(init), Declared::Type));
                    }
                }
                Expression::LetDestructure { pattern, .. } => unclear |= binds(pattern, name),
                Expression::Loop { identifier, pattern, .. } => {
                    unclear |= identifier.as_ref().is_some_and(|x| ident(x) == Some(name)) || pattern.as_ref().is_some_and(|p| binds(p, name));
                }
                Expression::Match { arms, .. } => unclear |= arms.iter().any(|a| self.mentions(self.code(a.pattern.0), name) != 0),
                Expression::IfLet { then_arm: arm, .. } | Expression::WhileLet { then_arm: arm, .. } => {
                    unclear |= self.mentions(self.code(arm.pattern.0), name) != 0;
                }
                _ => {}
            });
        }
        match found.as_slice() {
            [one] if !unclear => Some(*one),
            _ => None,
        }
    }

    /// Whether `name` is a `Vec` or an array (or a `string`, with `text`) by
    /// its declaration: values with one owner, whose length changes only
    /// through that name.
    fn is_sequence(&self, name: &str, text: bool) -> bool {
        use Expression as E;
        match self.declared(name) {
            Some(Declared::Type(ty)) => {
                let ty = match ty.1.as_ref() {
                    E::Readonly(inner) => inner,
                    _ => ty,
                };
                match ty.1.as_ref() {
                    E::TypeApp { name: "Vec", .. } => true,
                    E::Type("string") => text,
                    // `[T; N]`
                    _ => self.text(ty).starts_with('['),
                }
            }
            Some(Declared::Value(v)) => match peel(v).1.as_ref() {
                E::Array(items) => !items.is_empty(),
                E::String(_) => text,
                _ => false,
            },
            None => false,
        }
    }

    /// `for i in 0..xs.len() { let x = xs[i]; … }` with `i` and `xs` used
    /// nowhere else in the body.
    fn iter_loop(&mut self, node: &'a Output<'e>, index: &'a Output<'e>, iterable: &'a Output<'e>, body: &'a Output<'e>) {
        use Expression as E;
        let Some(i) = ident(index) else { return };
        let E::Range { start, end, inclusive: false } = peel(iterable).1.as_ref() else { return };
        let Some(xs) = len_of(end) else { return };
        if !matches!(peel(start).1.as_ref(), E::Integer(0)) || xs == i || !self.is_sequence(xs, false) || self.borrowed(xs) {
            return;
        }
        let Some([first, rest @ ..]) = block(body) else { return };
        let Some((x, value)) = plain_let(first) else { return };
        let E::Index(base, Some(at)) = peel(value).1.as_ref() else { return };
        if ident(base) != Some(xs) || ident(at) != Some(i) || x == xs || x == i || rest.is_empty() {
            return;
        }
        if rest.iter().any(|s| self.mentions_in(s, i) != 0 || self.mentions_in(s, xs) != 0 || self.rebinds(s, x)) {
            return;
        }
        let Some(braces) = self.braces(body) else { return };
        let lead = &self.src[braces.start + 1..self.code(first.0).start];
        let kept = &self.src[self.statement_end(first)..braces.end];
        self.offer(Rule::IterLoop, self.code(node.0), format!("for {x} in {xs} {{{lead}{kept}"));
    }
}

/// How a function declares a name.
#[derive(Clone, Copy)]
enum Declared<'a, 'e> {
    /// `T x` or `let x: T = …`
    Type(&'a Output<'e>),
    /// `let x = value`
    Value(&'a Output<'e>),
}

/// `xs` of `xs.len()`.
fn len_of<'e>(e: &Output<'e>) -> Option<&'e str> {
    let Expression::Call { name, args } = peel(e).1.as_ref() else { return None };
    match name.1.as_ref() {
        Expression::Access(xs, "len") if args.as_ref().is_none_or(Vec::is_empty) => ident(xs),
        _ => None,
    }
}

/// `i += 1;`, `i = i + 1;` or `i++;`
fn is_increment(node: &Output<'_>, i: &str) -> bool {
    use Expression as E;
    let one = |e: &Output<'_>| matches!(peel(e).1.as_ref(), E::Integer(1));
    match peel(node).1.as_ref() {
        E::CompoundAssign(p, AssignOp::Add, by) => ident(p) == Some(i) && one(by),
        E::Assignment(p, v) => ident(p) == Some(i) && matches!(peel(v).1.as_ref(), E::Add(a, b) if ident(a) == Some(i) && one(b)),
        E::Adjust { op: crate::ast::AdjustOp::Inc, target, .. } => ident(target) == Some(i),
        _ => false,
    }
}

/// Counts what `node` does with the sequence `xs`: a read of an element or
/// of its length keeps the length, and so does a store to an element.
fn sequence_uses(node: &Output<'_>, xs: &str, uses: &mut Uses) {
    use Expression as E;
    common::deep_stack(|| {
        match node.1.as_ref() {
            E::Identifier(n) if *n == xs => uses.other += 1,
            E::Index(base, Some(at)) if ident(base) == Some(xs) => {
                uses.reads += 1;
                sequence_uses(at, xs, uses);
            }
            _ if len_of(node) == Some(xs) => uses.reads += 1,
            E::Lambda { captures, .. } | E::Defer { captures, .. } if captures.contains(&xs) => uses.other += 1,
            _ => node.1.for_each_child(&mut |c| sequence_uses(c, xs, uses)),
        }
    })
}

fn binds(pattern: &LetPattern<'_>, name: &str) -> bool {
    match pattern {
        LetPattern::Wildcard => false,
        LetPattern::Binding { name: n } => *n == name,
        LetPattern::Tuple(items) => items.iter().any(|p| binds(p, name)),
        LetPattern::Record(fields) => fields.iter().any(|f| binds(&f.pattern, name)),
    }
}

/// `mut place`
fn is_borrow(e: &Output<'_>) -> bool {
    matches!(peel(e).1.as_ref(), Expression::Call { name, .. } if ident(name) == Some("__mut"))
}

/// `e` of `Err(e)` / `Result::Err(e)`.
fn err_of<'e>(value: &Output<'e>) -> Option<&'e str> {
    match peel(value).1.as_ref() {
        Expression::Call { name, args: Some(args) } if ident(name) == Some("Err") => match args.as_slice() {
            [e] => ident(e),
            _ => None,
        },
        Expression::Construct { enum_name: "Result", variant_name: "Err", fields: EnumConstructPayload::Tuple(args) } => match args.as_slice() {
            [e] => ident(e),
            _ => None,
        },
        _ => None,
    }
}

/// `None` or `Option::None`.
fn is_none(value: &Output<'_>) -> bool {
    matches!(
        peel(value).1.as_ref(),
        Expression::Identifier("None")
            | Expression::Construct { enum_name: "Option", variant_name: "None", .. }
            | Expression::QualifiedAccess { owner: "Option", member: "None" }
    )
}

/// Whether a block ends in a statement rather than a value.
fn statements_only(body: &Output<'_>) -> bool {
    use Expression as E;
    block(body).is_some_and(|items| {
        items.last().is_none_or(|last| {
            matches!(
                last.1.as_ref(),
                E::Statement(_) | E::ExprStatement(_) | E::Fragment(_) | E::Return(_) | E::Raise(_) | E::Panic(_) | E::Break | E::Continue | E::Loop { .. } | E::WhileLet { .. } | E::IfLet { .. } | E::LetDestructure { .. } | E::Defer { .. } | E::Region { .. }
            )
        })
    })
}

/// Whether `a` and `b` are the same place, written the same way but for
/// blanks.
fn same_code(a: &Output<'_>, b: &Output<'_>) -> bool {
    match (peel(a).1.as_ref(), peel(b).1.as_ref()) {
        (Expression::Identifier(x), Expression::Identifier(y)) => x == y,
        (Expression::Integer(x), Expression::Integer(y)) => x == y,
        (Expression::Access(x, f), Expression::Access(y, g)) => f == g && same_code(x, y),
        (Expression::Index(x, Some(i)), Expression::Index(y, Some(j))) => same_code(x, y) && same_code(i, j),
        (Expression::Add(x, i), Expression::Add(y, j)) | (Expression::Sub(x, i), Expression::Sub(y, j)) | (Expression::Mul(x, i), Expression::Mul(y, j)) => {
            same_code(x, y) && same_code(i, j)
        }
        _ => false,
    }
}

#[cfg(test)]
#[path = "idiom.tests.rs"]
mod tests;

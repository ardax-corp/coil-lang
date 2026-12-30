//! `#[allow(…)]`: code the warnings named there, and the rewrites of
//! `coil fmt --fix` (`coil-fmt`, in ardax-corp/spool), leave alone; and the choice to
//! treat what is left as errors (`--deny-warnings`).
//!
//! A warning is matched by where it points in the file as written, when it
//! is about to be reported, so no stage that warns has to know of either.

use std::ops::Range;

use parser::ast::{AttrArgs, Attribute, Expression, Output};
use reporting::{ErrorCode, Message, MessageKind};

/// The name that stands for every warning.
pub(crate) const ALL_WARNINGS: &str = "warnings";

/// The name that stands for every rewrite of the formatter.
const ALL_RULES: &str = "rewrites";

/// The codes that are reported as warnings or hints.
const WARNINGS: &[ErrorCode] = &[
    ErrorCode::GenericTypeError,
    ErrorCode::UnreachableCode,
    ErrorCode::DeferNeverRuns,
    ErrorCode::ByteWrap,
    ErrorCode::UnusedResult,
    ErrorCode::Deprecated,
    ErrorCode::CowCopy,
    ErrorCode::CowDroppedWrite,
    ErrorCode::CaptureAssign,
    ErrorCode::UnclosedStream,
    ErrorCode::CoveredCheck,
    ErrorCode::MonomorphizeCap,
    ErrorCode::ParLockHint,
    ErrorCode::InlineRefused,
    ErrorCode::BoxedResidue,
    ErrorCode::ComptimeFoldBudget,
];

/// What an `#[allow(…)]` covers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Allow {
    range: Range<usize>,
    names: Vec<String>,
}

impl Allow {
    fn covers(&self, message: &Message) -> bool {
        *message.kind() != MessageKind::ERROR
            && self.range.contains(&message.range().start)
            && self.names.iter().any(|n| n == ALL_WARNINGS || message.code().is_some_and(|c| c.as_str() == n))
    }
}

/// The `#[allow(…)]`s of the file `source` that name a warning.
fn allows(source: &str) -> Vec<Allow> {
    // Few files have one: only those are read again.
    if !source.contains("allow") {
        return Vec::new();
    }
    let Ok(ast) = parser::Pratt::default().parse(source) else { return Vec::new() };
    let mut out = Vec::new();
    collect(&ast, &mut out);
    out
}

fn collect(node: &Output<'_>, out: &mut Vec<Allow>) {
    common::deep_stack(|| {
        for attr in attrs_of(node) {
            if let ("allow", AttrArgs::Idents(names)) = (attr.name, &attr.args) {
                out.push(Allow { range: node.0.into_range(), names: names.iter().map(|n| n.to_string()).collect() });
            }
        }
        node.1.for_each_child(&mut |child| collect(child, out));
    })
}

/// The attributes written on a node that can carry `#[allow(…)]`.
fn attrs_of<'n, 'a>(node: &'n Output<'a>) -> &'n [Attribute<'a>] {
    match node.1.as_ref() {
        Expression::Function { attrs, .. }
        | Expression::Class { attrs, .. }
        | Expression::EnumDecl { attrs, .. }
        | Expression::Region { attrs, .. } => attrs,
        _ => &[],
    }
}

/// What is wrong with an `#[allow(…)]`, if anything.
pub(crate) fn check(attr: &Attribute<'_>) -> Option<(String, String)> {
    let AttrArgs::Idents(names) = &attr.args else {
        return Some((
            "`#[allow]` names what it allows".to_string(),
            "write the code of a warning or the name of a rewrite: `#[allow(E0141)]`, `#[allow(range_loop)]`".to_string(),
        ));
    };
    names.iter().find_map(|name| {
        // Codes are checked here. A lower-case name is a rewrite of the
        // formatter, which knows its own.
        let rewrite = name.starts_with(|c: char| c.is_ascii_lowercase());
        let known = rewrite || WARNINGS.iter().any(|c| c.as_str() == *name);
        (!known).then(|| {
            (
                format!("`#[allow({name})]` names no warning and no rewrite"),
                format!(
                    "it takes the code of a warning (`E0141`), a rewrite of `coil fmt --fix` (`range_loop`), `{ALL_WARNINGS}` or `{ALL_RULES}`; an error cannot be allowed"
                ),
            )
        })
    })
}

/// Take the messages an `#[allow(…)]` in the file `source` covers out of
/// `messages`, all of them of that file.
pub fn drop_allowed(source: &str, messages: &mut Vec<Message>) {
    if messages.iter().all(|m| *m.kind() == MessageKind::ERROR) {
        return;
    }
    let allows = allows(source);
    if !allows.is_empty() {
        messages.retain(|m| !allows.iter().any(|a| a.covers(m)));
    }
}

/// `message`, an error when it is a warning (`--deny-warnings`).
pub(crate) fn deny(message: Message) -> Message {
    if *message.kind() != MessageKind::WARNING {
        return message;
    }
    let mut out = Message::new(MessageKind::ERROR, message.message().to_string(), message.range().clone());
    let mut help = message.help().clone().unwrap_or_default();
    if !help.is_empty() {
        help.push('\n');
    }
    match message.code() {
        Some(code) => {
            out.set_code(code);
            help.push_str(&format!("a warning, an error under `--deny-warnings`; `#[allow({})] {{ … }}` around the code allows it", code.as_str()));
        }
        None => help.push_str("a warning, an error under `--deny-warnings`"),
    }
    out.with_help(help);
    for label in message.labels() {
        out.push(label.clone());
    }
    out
}

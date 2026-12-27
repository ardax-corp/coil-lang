//! `comptime if` and the built-in `target` module: code gated by facts of
//! the build target, decided right after parsing.
//!
//! ```coil
//! use target;
//!
//! comptime if target::os() == "linux" {
//!     fn backend() -> string { return "inotify"; }
//! } else {
//!     fn backend() -> string { return "poll"; }
//! }
//! ```
//!
//! [`gate`] runs on every parsed file before macro expansion and module
//! discovery. Each `comptime if` (an item at the top level, a statement in
//! a body) is replaced by the items of its first branch whose condition
//! holds, spliced into the enclosing list without a scope of their own; the
//! other branches are dropped, so they are parsed and formatted but never
//! resolved or typechecked. Every other `target::f()` call becomes the
//! literal it names, and `use target…` items go away.
//!
//! A condition is literals, `target::` calls, `==` `!=` `&&` `||` `!` and
//! parentheses; anything else is E0156. The facts come from the pipeline's
//! [`crate::HostGrants`]: the compiler's own host unless `coil package
//! --target` names another, plus each `--define name[=value]`.

use std::collections::BTreeMap;
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::sync::Mutex;

use parser::SimpleSpan;
use parser::ast::{Expression, Output};
use reporting::{ErrorCode, Message};

/// What a `target::` call can read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetFacts {
    /// `linux`, `macos`, `windows`, `freebsd`, `wasi`, …
    pub os: String,
    /// `x86_64`, `aarch64`, `wasm32`, …
    pub arch: String,
    /// `unix`, `windows` or `wasm`.
    pub family: String,
    /// The C environment: `gnu`, `musl`, `msvc`, or `""`; `threads` for
    /// wasm32-wasip1-threads.
    pub env: String,
    pub pointer_width: i64,
    /// `little` or `big`.
    pub endian: String,
    /// `--define name[=value]`; a bare name has the value `""`.
    pub defines: BTreeMap<String, String>,
}

impl TargetFacts {
    /// The facts of the target this compiler was built for.
    pub fn host() -> Self {
        let os = if cfg!(target_os = "macos") {
            "macos"
        } else if cfg!(target_os = "windows") {
            "windows"
        } else if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "freebsd") {
            "freebsd"
        } else if cfg!(target_os = "wasi") {
            "wasi"
        } else {
            std::env::consts::OS
        };
        let family = if cfg!(target_family = "wasm") {
            "wasm"
        } else if cfg!(windows) {
            "windows"
        } else {
            "unix"
        };
        let env = if cfg!(target_env = "musl") {
            "musl"
        } else if cfg!(target_env = "gnu") {
            "gnu"
        } else if cfg!(target_env = "msvc") {
            "msvc"
        } else {
            ""
        };
        Self {
            os: os.to_string(),
            arch: std::env::consts::ARCH.to_string(),
            family: family.to_string(),
            env: env.to_string(),
            pointer_width: if cfg!(target_pointer_width = "32") { 32 } else { 64 },
            endian: if cfg!(target_endian = "big") { "big" } else { "little" }.to_string(),
            defines: BTreeMap::new(),
        }
    }

    /// The facts of a target triple (`aarch64-apple-darwin`,
    /// `x86_64-pc-windows-gnu`, `wasm32-wasip1`, …), keeping `defines`.
    pub fn for_triple(triple: &str, defines: BTreeMap<String, String>) -> Self {
        let parts: Vec<&str> = triple.split('-').collect();
        let arch = parts.first().copied().unwrap_or("").to_string();
        let has = |s: &str| parts.iter().skip(1).any(|p| p.starts_with(s));
        let os = if has("darwin") || has("macos") {
            "macos"
        } else if has("ios") {
            "ios"
        } else if has("windows") {
            "windows"
        } else if has("android") {
            "android"
        } else if has("linux") {
            "linux"
        } else if has("freebsd") {
            "freebsd"
        } else if has("wasi") {
            "wasi"
        } else {
            parts.get(2).copied().unwrap_or("unknown")
        };
        // A system the runtime has no layer of its own for reaches it only
        // through `coil_platform.h` (docs/internals/platform-layer.md).
        let family = if arch.starts_with("wasm") {
            "wasm"
        } else if os == "windows" {
            "windows"
        } else if KNOWN_UNIX.contains(&os) {
            "unix"
        } else {
            "platform"
        };
        let env = ["musl", "gnu", "msvc", "threads"]
            .into_iter()
            .find(|e| parts.last().is_some_and(|p| p.starts_with(e)) && (parts.len() > 3 || *e == "threads"))
            .unwrap_or("");
        let pointer_width = if arch.starts_with("wasm32") || arch.starts_with("i686") || arch.starts_with("arm") && !arch.starts_with("arm64") {
            32
        } else {
            64
        };
        let endian = if arch.ends_with("be") || arch.starts_with("powerpc") && !arch.ends_with("le") || arch.starts_with("s390x") {
            "big"
        } else {
            "little"
        };
        Self {
            os: os.to_string(),
            arch,
            family: family.to_string(),
            env: env.to_string(),
            pointer_width,
            endian: endian.to_string(),
            defines,
        }
    }
}

/// Parse `--define` text: `NAME` (value `""`) or `NAME=VALUE`.
pub fn parse_define(spec: &str) -> (String, String) {
    let (name, value) = spec.split_once('=').unwrap_or((spec, ""));
    (name.trim().to_string(), value.to_string())
}

/// A fact's value, as the literal a `target::` call is replaced by.
#[derive(Clone, Debug, PartialEq)]
enum Value {
    Str(String),
    Int(i64),
    Bool(bool),
}

impl Value {
    fn describe(&self) -> &'static str {
        match self {
            Value::Str(_) => "string",
            Value::Int(_) => "int",
            Value::Bool(_) => "bool",
        }
    }
}

/// The `target::` functions, by name.
/// The systems the runtime written in Coil reaches with their own C library.
const KNOWN_UNIX: &[&str] = &["linux", "android", "macos", "ios", "freebsd"];

const FUNCTIONS: &[&str] = &["os", "arch", "family", "env", "pointer_width", "endian", "defined", "value"];

/// `&'static` text for a literal made here: one leak per distinct text.
fn intern(text: &str) -> &'static str {
    static TEXTS: Mutex<Option<HashSet<&'static str>>> = Mutex::new(None);
    let mut guard = TEXTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let set = guard.get_or_insert_with(HashSet::default);
    if let Some(found) = set.get(text) {
        return found;
    }
    let leaked: &'static str = Box::leak(text.to_string().into_boxed_str());
    set.insert(leaked);
    leaked
}

/// Quote `text` as the inside of a string literal.
fn escape(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(other) => out.push(other),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// The names a file calls `target` functions by, from its `use target…`
/// items: kept for code its macros generate later.
#[derive(Clone, Debug, Default)]
pub struct TargetNames {
    /// Local name -> `target` function, from `use target::f [as g]`.
    imported: HashMap<String, String>,
    /// Names `target` itself goes by (`target`, and `t` for `use target as t`).
    module_names: HashSet<String>,
}

impl TargetNames {
    fn new() -> Self {
        Self { imported: HashMap::default(), module_names: HashSet::from_iter(["target".to_string()]) }
    }
}

struct Gate<'f> {
    facts: &'f TargetFacts,
    names: TargetNames,
}

fn error(span: SimpleSpan, message: String) -> Message {
    Message::error(ErrorCode::TargetGate, message, span.start..span.end)
}

impl<'f> Gate<'f> {
    /// The `target` function a call's callee names, if it names one.
    /// Matched on the callee's shape, not its text: in `target::os().len()`
    /// the outer call's callee prints as `target::os().len` (#3559).
    fn target_function(&self, callee: &Output<'static>) -> Option<String> {
        match callee.1.as_ref() {
            Expression::QualifiedAccess { owner, member } => {
                self.names.module_names.contains(*owner).then(|| member.to_string())
            }
            Expression::Identifier(name) => self.names.imported.get(*name).cloned(),
            _ => None,
        }
    }

    fn call(&self, span: SimpleSpan, function: &str, args: &[Output<'static>]) -> Result<Value, Message> {
        let facts = self.facts;
        let no_args = |value: Value| {
            if args.is_empty() {
                Ok(value)
            } else {
                Err(error(span, format!("`target::{function}()` takes no arguments")))
            }
        };
        match function {
            "os" => no_args(Value::Str(facts.os.clone())),
            "arch" => no_args(Value::Str(facts.arch.clone())),
            "family" => no_args(Value::Str(facts.family.clone())),
            "env" => no_args(Value::Str(facts.env.clone())),
            "pointer_width" => no_args(Value::Int(facts.pointer_width)),
            "endian" => no_args(Value::Str(facts.endian.clone())),
            "defined" | "value" => {
                let [arg] = args else {
                    return Err(error(span, format!("`target::{function}(name)` takes one string literal")));
                };
                let Expression::String(name) = arg.1.as_ref() else {
                    return Err(error(arg.0, format!("`target::{function}(name)` takes a string literal")));
                };
                let found = facts.defines.get(&unescape(name));
                Ok(if function == "defined" {
                    Value::Bool(found.is_some())
                } else {
                    Value::Str(found.cloned().unwrap_or_default())
                })
            }
            other => Err(error(
                span,
                format!("`target` has no function `{other}` (it has {})", FUNCTIONS.join(", ")),
            )),
        }
    }

    /// The value of a `comptime if` condition.
    fn eval(&self, node: &Output<'static>) -> Result<Value, Message> {
        use Expression as E;
        let bool_of = |node: &Output<'static>| -> Result<bool, Message> {
            match self.eval(node)? {
                Value::Bool(b) => Ok(b),
                other => Err(error(node.0, format!("expected a bool here, found a {}", other.describe()))),
            }
        };
        match node.1.as_ref() {
            E::String(s) => Ok(Value::Str(unescape(s))),
            E::Integer(i) => Ok(Value::Int(*i)),
            E::Bool(b) => Ok(Value::Bool(*b)),
            E::Group(inner) | E::Expr(inner) => self.eval(inner),
            // `( e )` is a `Group` of a one-item `Fragment`.
            E::Fragment(items) if items.len() == 1 => self.eval(&items[0]),
            E::LogicalNot(inner) | E::Not(inner) => Ok(Value::Bool(!bool_of(inner)?)),
            E::And(a, b) => Ok(Value::Bool(bool_of(a)? && bool_of(b)?)),
            E::Or(a, b) => Ok(Value::Bool(bool_of(a)? || bool_of(b)?)),
            E::Eq(a, b) | E::Neq(a, b) => {
                let (left, right) = (self.eval(a)?, self.eval(b)?);
                if std::mem::discriminant(&left) != std::mem::discriminant(&right) {
                    return Err(error(
                        node.0,
                        format!("cannot compare a {} with a {}", left.describe(), right.describe()),
                    ));
                }
                let equal = left == right;
                Ok(Value::Bool(if matches!(node.1.as_ref(), E::Eq(..)) { equal } else { !equal }))
            }
            E::Call { name, args } => match self.target_function(name) {
                Some(function) => self.call(node.0, &function, args.as_deref().unwrap_or(&[])),
                None => Err(error(
                    node.0,
                    format!("`{}` is not a `target::` function: a `comptime if` condition reads only the build target", name.1),
                )),
            },
            _ => Err(error(
                node.0,
                "a `comptime if` condition is literals, `target::` calls, `==`, `!=`, `&&`, `||`, `!` and parentheses"
                    .to_string(),
            )),
        }
    }

    /// The items of the branch a `comptime if` takes (none when no branch
    /// holds).
    fn choose(&self, branches: Vec<Output<'static>>) -> Result<Vec<Output<'static>>, Message> {
        for branch in branches {
            let Expression::Branch(cond, body) = *branch.1 else {
                return Err(error(branch.0, "malformed `comptime if` branch".to_string()));
            };
            let taken = match &cond {
                None => true,
                Some(cond) => match self.eval(cond)? {
                    Value::Bool(b) => b,
                    other => {
                        return Err(error(
                            cond.0,
                            format!("a `comptime if` condition must be a bool, found a {}", other.describe()),
                        ));
                    }
                },
            };
            if taken {
                return Ok(match *body.1 {
                    Expression::Block(items) => items,
                    other => vec![(body.0, Box::new(other))],
                });
            }
        }
        Ok(Vec::new())
    }

    /// A `comptime if` standing as an item of a list, as written or wrapped
    /// as a statement.
    fn as_comptime_if<'a>(item: &'a mut Output<'static>) -> Option<&'a mut Vec<Output<'static>>> {
        match item.1.as_mut() {
            Expression::ComptimeIf(branches) => Some(branches),
            Expression::Statement(inner) | Expression::ExprStatement(inner) => match inner.1.as_mut() {
                Expression::ComptimeIf(branches) => Some(branches),
                _ => None,
            },
            _ => None,
        }
    }

    /// Splice each `comptime if` of `items` (and of the items it splices).
    fn splice(&self, items: &mut Vec<Output<'static>>) -> Result<(), Message> {
        if !items.iter_mut().any(|i| Self::as_comptime_if(i).is_some()) {
            return Ok(());
        }
        let mut out = Vec::with_capacity(items.len());
        let mut work: Vec<Output<'static>> = std::mem::take(items);
        work.reverse();
        while let Some(mut item) = work.pop() {
            if let Some(branches) = Self::as_comptime_if(&mut item) {
                let chosen = self.choose(std::mem::take(branches))?;
                work.extend(chosen.into_iter().rev());
            } else {
                out.push(item);
            }
        }
        *items = out;
        Ok(())
    }

    /// Splice lists and rewrite `target::` calls everywhere under `node`.
    fn walk(&self, node: &mut Output<'static>) -> Result<(), Message> {
        // A tree is as deep as its source (a long operator chain): grow the
        // stack rather than overflow it.
        stacker::maybe_grow(64 * 1024, 1024 * 1024, || self.walk_node(node))
    }

    fn walk_node(&self, node: &mut Output<'static>) -> Result<(), Message> {
        match node.1.as_mut() {
            Expression::Program(items) | Expression::Block(items) => self.splice(items)?,
            Expression::ComptimeIf(_) => {
                return Err(error(
                    node.0,
                    "`comptime if` stands only as an item or a statement, not inside an expression".to_string(),
                ));
            }
            Expression::Call { name, args } => {
                if let Some(function) = self.target_function(name) {
                    let value = self.call(node.0, &function, args.as_deref().unwrap_or(&[]))?;
                    *node.1 = match value {
                        Value::Str(s) => Expression::String(intern(&escape(&s))),
                        Value::Int(i) => Expression::Integer(i),
                        Value::Bool(b) => Expression::Bool(b),
                    };
                    return Ok(());
                }
            }
            _ => {}
        }
        let mut result = Ok(());
        node.1.for_each_child_mut(&mut |child| {
            if result.is_ok() {
                result = self.walk(child);
            }
        });
        result
    }
}

/// Does `item` import the `target` module or one of its functions?
fn target_use(item: &Expression<'_>) -> Option<(Option<String>, String)> {
    match item {
        // `use target [as t];`
        Expression::Use { path, name, alias, .. } if path.is_empty() && name == "target" => {
            Some((None, alias.clone().unwrap_or_else(|| name.clone())))
        }
        // `use target::f [as g];`
        Expression::Use { path, name, alias, .. } if path.len() == 1 && path[0] == "target" => {
            Some((Some(name.clone()), alias.clone().unwrap_or_else(|| name.clone())))
        }
        _ => None,
    }
}

/// Collect and drop the `use target…` items of `items` (a brace group's
/// `Fragment` of uses too).
fn take_target_uses(items: &mut Vec<Output<'static>>, gate: &mut Gate<'_>) {
    items.retain_mut(|item| {
        if let Expression::Fragment(group) = item.1.as_mut()
            && group.iter().all(|u| matches!(u.1.as_ref(), Expression::Use { .. }))
        {
            group.retain(|u| match target_use(u.1.as_ref()) {
                Some(found) => {
                    record_use(gate, found);
                    false
                }
                None => true,
            });
            return !group.is_empty();
        }
        match target_use(item.1.as_ref()) {
            Some(found) => {
                record_use(gate, found);
                false
            }
            None => true,
        }
    });
}

fn record_use(gate: &mut Gate<'_>, (function, local): (Option<String>, String)) {
    match function {
        None => {
            gate.names.module_names.insert(local);
        }
        Some(function) => {
            gate.names.imported.insert(local, function);
        }
    }
}

/// Does the tree mention `comptime if`, `target` or a `use target`?
/// Cheap text test before walking a tree: `use target`, a `target::`
/// path, or `comptime` followed by `if`. A file without any of them has
/// nothing to gate (most files, and the deep generated ones).
fn mentions_target(source: &str) -> bool {
    source.contains("target::")
        || source.contains("use target")
        || source.match_indices("comptime").any(|(at, word)| source[at + word.len()..].trim_start().starts_with("if"))
}

/// Decide every `comptime if` of a parsed file and rewrite its `target::`
/// calls ([module docs](self)). Returns the names the file imported
/// `target` functions by, for [`gate_generated`].
pub fn gate(ast: &mut Output<'static>, source: &str, facts: &TargetFacts) -> Result<TargetNames, Message> {
    if !mentions_target(source) {
        return Ok(TargetNames::new());
    }
    let mut gate = Gate { facts, names: TargetNames::new() };
    if let Expression::Program(items) = ast.1.as_mut() {
        take_target_uses(items, &mut gate);
    }
    gate.walk(ast)?;
    Ok(gate.names)
}

/// [`gate`] for code a macro generated in a file whose `use target…`
/// items gave `names` (a macro's arguments are source text, so a
/// `target::` call in one reaches the tree only here).
pub fn gate_generated(ast: &mut Output<'static>, snippet: &str, facts: &TargetFacts, names: &TargetNames) -> Result<(), Message> {
    let calls_alias = names.module_names.iter().any(|n| snippet.contains(&format!("{n}::")));
    if !calls_alias && !mentions_target(snippet) && names.imported.keys().all(|n| !snippet.contains(n.as_str())) {
        return Ok(());
    }
    let mut gate = Gate { facts, names: names.clone() };
    if let Expression::Program(items) = ast.1.as_mut() {
        take_target_uses(items, &mut gate);
    }
    gate.walk(ast)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn triples_give_their_facts() {
        let mac = TargetFacts::for_triple("aarch64-apple-darwin", BTreeMap::new());
        assert_eq!((mac.os.as_str(), mac.arch.as_str(), mac.family.as_str(), mac.env.as_str()), ("macos", "aarch64", "unix", ""));
        let win = TargetFacts::for_triple("x86_64-pc-windows-gnu", BTreeMap::new());
        assert_eq!((win.os.as_str(), win.family.as_str(), win.env.as_str()), ("windows", "windows", "gnu"));
        let musl = TargetFacts::for_triple("aarch64-unknown-linux-musl", BTreeMap::new());
        assert_eq!((musl.os.as_str(), musl.env.as_str(), musl.pointer_width), ("linux", "musl", 64));
        let wasm = TargetFacts::for_triple("wasm32-wasip1", BTreeMap::new());
        assert_eq!((wasm.os.as_str(), wasm.family.as_str(), wasm.pointer_width), ("wasi", "wasm", 32));
        let android = TargetFacts::for_triple("aarch64-linux-android", BTreeMap::new());
        assert_eq!((android.os.as_str(), android.family.as_str()), ("android", "unix"));
        // A target file's OS the runtime has no layer for.
        let board = TargetFacts::for_triple("x86_64-unknown-freestanding", BTreeMap::new());
        assert_eq!((board.os.as_str(), board.family.as_str()), ("freestanding", "platform"));
    }

    #[test]
    fn host_facts_match_the_compiler() {
        let host = TargetFacts::host();
        assert_eq!(host.arch, std::env::consts::ARCH);
        assert_eq!(host.family == "windows", cfg!(windows));
    }
}

//! Attribute expansion (`#[derive(...)]`, user `attr`, etc.).
//!
//! Runs before the ID pre-walk and typechecking. Every `#[derive(X)]` — the
//! built-ins included, which live in `compiler/src/prelude/derive.coil` — and
//! every attribute macro is recorded as a pending macro for the pipeline to
//! run ([`crate::macros`]); this pass adds the type-name `Show` / `String`
//! defaults and checks attribute placement. Compile-time FFI is
//! `extern "lib" { fn …; }` only — `#[ffi]` is rejected.

use parser::{
    SimpleSpan,
    ast::{
        AttrArgs, Attribute, EnumVariantPayload, Expression, MatchArm, Output, Pattern, PatternField,
        PatternPayload, Visibility,
    },
};
use reporting::{ErrorCode, Message};

use crate::macros::{CallPosition, MacroDecl, MacroKind, PendingMacro};

const KNOWN_ATTRS: &[&str] = &["derive", "ffi", "extern", "test", "repr", "lang", "noescape", "fresh", "shared", "view", "inline", "cold", "hot", "realtime", "no_alloc", "memory", "allocator", "memory_strategy", "doc", "allow"];

/// Optimizer hints: speed only, never behaviour (`docs/internals/opt-hints.md`).
const OPT_HINTS: &[&str] = &["inline", "cold", "hot"];

/// Result of attribute expansion before typechecking.
#[derive(Default, Clone)]
pub struct ExpandResult {
    pub messages: Vec<Message>,
    /// `derive` / macro `attr` items this file declares (lowered to functions).
    pub macro_decls: Vec<MacroDecl>,
    /// Uses of derives / attributes that are not built in: user macros the
    /// pipeline resolves through `use`, or errors if nothing provides them.
    pub pending: Vec<PendingMacro>,
    /// Each `#[memory(Strategy)] region { … }`. The region itself is now
    /// a block; the compile checks these against the program's strategy
    /// and the grants ([`crate::codegen::Compiler::apply_expand_result`]).
    pub regions: Vec<RegionAttr>,
}

/// A `#[memory(Strategy)] region { … }` as attribute expansion found it.
#[derive(Clone, Debug)]
pub struct RegionAttr {
    /// The strategy it names.
    pub strategy: String,
    /// The region's span.
    pub span: SimpleSpan,
    /// The span of the block it became.
    pub body: SimpleSpan,
    /// The first way out of the region other than its end (`return`,
    /// `break` past it, `?`, `yield`, `defer`, …): what it is and where.
    pub exit: Option<(&'static str, SimpleSpan)>,
}

/// Expand every supported attribute on a program AST.
#[cfg(test)]
pub fn expand_program(ast: &mut Output<'_>) -> ExpandResult {
    expand_program_in(ast, "")
}

/// [`expand_program`] for a file of module `module` (lowers macro items first).
pub fn expand_program_in(ast: &mut Output<'_>, module: &str) -> ExpandResult {
    let lowered = crate::macros::lower::lower_program(ast, module);
    let Expression::Program(children) = ast.1.as_mut() else {
        return ExpandResult::default();
    };
    let mut messages = lowered.messages;
    let mut pending = Vec::new();
    messages.extend(expand_decls(children, &mut pending));
    record_macro_calls(children, &mut pending);
    let mut regions = Vec::new();
    for child in children.iter_mut() {
        lower_regions(child, &mut regions, &mut messages);
    }
    ExpandResult {
        messages,
        macro_decls: lowered.decls,
        pending,
        regions,
    }
}

/// [`expand_program_in`] for a file as written (not macro output): also
/// rejects module-qualified `impl` heads, which only macros write.
pub fn expand_source_in(ast: &mut Output<'_>, module: &str) -> ExpandResult {
    let qualified = reject_qualified_impl_heads(ast);
    let mut expand = expand_program_in(ast, module);
    expand.messages.extend(qualified);
    expand
}

/// `impl m::Trait for T` is how generated code names a provider's trait
/// without a `use`; source written by hand imports the trait instead.
fn reject_qualified_impl_heads(ast: &Output<'_>) -> Vec<Message> {
    let Expression::Program(children) = ast.1.as_ref() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for node in children {
        if let Expression::TypeClassImpl { class, .. } = node.1.as_ref()
            && let Some((module, name)) = class.rsplit_once("::")
        {
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!("module-qualified trait `{class}` in an `impl` head is only written by macros"),
                node.0.into_range(),
            );
            msg.with_help(format!("`use {module}::{name};` and write `impl {name} for …`"));
            out.push(msg);
        }
    }
    out
}

/// Record every `name!(…)` call. Only the outermost call of a nest is
/// recorded: calls in its arguments are part of its input, and expand in its
/// output next round.
fn record_macro_calls(children: &[Output<'_>], pending: &mut Vec<PendingMacro>) {
    for child in children {
        if let Expression::ComptimeBlock(_) = child.1.as_ref() {
            push_comptime_block(child, pending);
            continue;
        }
        match statement_call(child) {
            Some(call) => push_call(call, CallPosition::Item, pending),
            None => record_in(child, pending),
        }
    }
}

/// A top-level `comptime { … }` runs like an item-position macro call;
/// diagnostics point at its keyword.
fn push_comptime_block(block: &Output<'_>, pending: &mut Vec<PendingMacro>) {
    let start = block.0.start;
    pending.push(PendingMacro {
        kind: MacroKind::Comptime,
        name: "comptime".to_string(),
        target: block.0,
        position: CallPosition::Item,
        owner: None,
        args: Vec::new(),
        range: start..start + "comptime".len(),
        member_attrs: Vec::new(),
        from_provider: None,
    });
}

fn record_in(node: &Output<'_>, pending: &mut Vec<PendingMacro>) {
    match node.1.as_ref() {
        Expression::MacroCall { .. } => push_call(node, CallPosition::Expr, pending),
        Expression::Block(items) => {
            for item in items {
                match statement_call(item) {
                    Some(call) => push_call(call, CallPosition::Stmt, pending),
                    None => record_in(item, pending),
                }
            }
        }
        _ => node.1.for_each_child(&mut |c| record_in(c, pending)),
    }
}

/// The call of a `name!(…);` statement.
pub(crate) fn statement_call<'b, 'a>(node: &'b Output<'a>) -> Option<&'b Output<'a>> {
    let inner = match node.1.as_ref() {
        Expression::Statement(s) => s,
        _ => node,
    };
    let Expression::ExprStatement(e) = inner.1.as_ref() else {
        return None;
    };
    let mut e = e;
    while let Expression::Expr(inner) = e.1.as_ref() {
        e = inner;
    }
    matches!(e.1.as_ref(), Expression::MacroCall { .. }).then_some(e)
}

fn push_call(call: &Output<'_>, position: CallPosition, pending: &mut Vec<PendingMacro>) {
    let Expression::MacroCall { name, .. } = call.1.as_ref() else {
        return;
    };
    pending.push(PendingMacro {
        kind: MacroKind::Function,
        name: name.to_string(),
        target: call.0,
        position,
        owner: None,
        args: Vec::new(),
        range: call.0.into_range(),
        member_attrs: Vec::new(),
        from_provider: None,
    });
}

/// Diagnostic for a pending macro nothing in scope provides.
pub fn unresolved_macro_message(p: &PendingMacro) -> Message {
    match p.kind {
        MacroKind::Derive => {
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!("Cannot derive unknown or non-derivable trait `{}`", p.name),
                p.range.clone(),
            );
            if p.name == "String" {
                msg.with_help("the `String` derive was removed: derive `Show` and call `show()`".to_string());
                return msg;
            }
            msg.with_help(format!(
                "built-in derives are: {}; or import a `derive {}` with `use`",
                crate::macros::PRELUDE_DERIVES.join(", "),
                p.name
            ));
            msg
        }
        MacroKind::Attr => Message::error(
            ErrorCode::GenericTypeError,
            format!("Unknown attribute `{}`", p.name),
            p.range.clone(),
        ),
        // Never looked up: it is its own program.
        MacroKind::Comptime => Message::error(
            ErrorCode::GenericTypeError,
            "`comptime` block could not be run".to_string(),
            p.range.clone(),
        ),
        MacroKind::Function => {
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!("unknown macro `{}!`", p.name),
                p.range.clone(),
            );
            msg.with_help(format!(
                "import a `macro {}` with `use module::{{{}}};`",
                p.name, p.name
            ));
            msg
        }
    }
}

fn pending_attr(name: &str, args: &AttrArgs<'_>, target: SimpleSpan, owner: Option<&str>) -> PendingMacro {
    PendingMacro {
        kind: MacroKind::Attr,
        name: name.to_string(),
        target,
        position: CallPosition::Decl,
        owner: owner.map(str::to_string),
        args: crate::macros::encode::attr_args(args),
        range: target.into_range(),
        member_attrs: Vec::new(),
        from_provider: None,
    }
}

/// Field / variant attribute names on a class or enum (owned by derives).
fn member_attr_names(members: &[Output<'_>], messages: &mut Vec<Message>) -> Vec<String> {
    let mut out = Vec::new();
    for m in members {
        let attrs = match m.1.as_ref() {
            Expression::Field { attrs, .. } | Expression::EnumVariant { attrs, .. } => attrs,
            _ => continue,
        };
        for a in attrs {
            if a.name == "doc" {
                validate_doc(a, messages, m.0);
                continue;
            }
            // `mut name: T` (a view class's borrow field) is the language's.
            if a.name == "mut" {
                continue;
            }
            if !out.iter().any(|n: &String| n == a.name) {
                out.push(a.name.to_string());
            }
        }
    }
    out
}

fn derive_traits_from_attrs<'a>(attrs: &[Attribute<'a>]) -> Vec<&'a str> {
    let mut out = Vec::new();
    for attr in attrs {
        if attr.name == "derive"
            && let AttrArgs::Idents(idents) = &attr.args {
                out.extend(idents.iter().copied());
            }
    }
    out
}

/// Whether readonly class `name` gets an implied `Hash`: every field's
/// type, as written, hashes. That is a primitive, a tuple of hashing
/// types, one of the class's type parameters (the derived instance is
/// bounded on it), or a class or enum of this module that derives or
/// implements `Hash` or is itself a hashing readonly class. A `Vec`, an
/// array, a map, a function or a type from another module has no `Hash`
/// known here, so such a class implies only `Eq` and can `impl Hash`.
fn readonly_class_hashes<'a>(decls: &[Output<'a>], heads: &ImplHeads<'_>, name: &'a str, seen: &mut Vec<&'a str>) -> bool {
    if seen.contains(&name) {
        return true;
    }
    let Some((fields, type_params)) = decls.iter().find_map(|d| match d.1.as_ref() {
        Expression::Class { name: n, fields, type_params, readonly: true, .. } if *n == name => {
            Some((fields, type_params))
        }
        _ => None,
    }) else {
        return false;
    };
    seen.push(name);
    let params: Vec<&str> = type_params.iter().map(|tp| tp.name).collect();
    let ok = fields.iter().all(|f| match f.1.as_ref() {
        Expression::Field { modifier: parser::ast::FieldModifier::Static, .. } => true,
        Expression::Field { ty, .. } => type_hashes(decls, heads, ty, &params, seen),
        _ => true,
    });
    seen.pop();
    ok
}

/// Whether a written field type hashes, for [`readonly_class_hashes`].
fn type_hashes<'a>(decls: &[Output<'a>], heads: &ImplHeads<'_>, ty: &Output<'a>, params: &[&str], seen: &mut Vec<&'a str>) -> bool {
    match ty.1.as_ref() {
        Expression::Readonly(inner) => type_hashes(decls, heads, inner, params, seen),
        Expression::Tuple(items) => items.iter().all(|t| type_hashes(decls, heads, t, params, seen)),
        Expression::Type(n) => {
            crate::typechecking::ty::BuiltinScalar::named(n).is_some_and(|s| s.traits.contains(&"Hash"))
                || params.contains(n)
                || named_type_hashes(decls, heads, n, seen)
        }
        Expression::TypeApp { name, args } => {
            named_type_hashes(decls, heads, name, seen) && args.iter().all(|t| type_hashes(decls, heads, t, params, seen))
        }
        _ => false,
    }
}

/// Whether this module's class or enum `name` has `Hash`: derived,
/// implemented, or implied as a readonly class.
fn named_type_hashes<'a>(decls: &[Output<'a>], heads: &ImplHeads<'_>, name: &'a str, seen: &mut Vec<&'a str>) -> bool {
    if has_explicit_impl(heads, "Hash", name) {
        return true;
    }
    decls.iter().any(|d| match d.1.as_ref() {
        Expression::Class { name: n, attrs, readonly, .. } if *n == name => {
            derive_traits_from_attrs(attrs).contains(&"Hash") || (*readonly && readonly_class_hashes(decls, heads, name, seen))
        }
        Expression::EnumDecl { name: n, attrs, .. } if *n == name => derive_traits_from_attrs(attrs).contains(&"Hash"),
        _ => false,
    })
}

fn strip_processed_attrs(attrs: &mut Vec<Attribute<'_>>) {
    attrs.retain(|a| a.name != "derive" && a.name != "ffi");
}

fn validate_doc(attr: &Attribute<'_>, messages: &mut Vec<Message>, span: SimpleSpan) {
    if !attr.is_doc_hidden() {
        messages.push(Message::error(
            ErrorCode::GenericTypeError,
            "`#[doc]` takes one argument, `hidden`: `#[doc(hidden)]`".to_string(),
            span.into_range(),
        ));
    }
}

/// Check built-in attribute placement. Returns the attributes that are
/// neither built in nor legacy `attr` decorators: user attribute macros,
/// resolved (or reported) by the pipeline.
fn validate_attrs<'x, 'a>(
    attrs: &'x [Attribute<'a>],
    target: &str,
    messages: &mut Vec<Message>,
    span: SimpleSpan,
    is_ffi: bool,
) -> Vec<&'x Attribute<'a>> {
    let mut unknown = Vec::new();
    for attr in attrs {
        if attr.name == "test" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                "`#[test]` is not supported; use `test(\"desc\") { … }`".to_string(),
                span.into_range(),
            ));
        }
        if matches!(attr.name, "noescape" | "fresh") && target != "function" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("Attribute `{}` is not valid on {}", attr.name, target),
                span.into_range(),
            ));
        }
        let single = matches!(&attr.args, AttrArgs::Idents(names) if names.len() == 1);
        if attr.name == "memory_strategy" && (target != "class" || !single) {
            messages.push(Message::error(ErrorCode::MemoryStrategy,
                "`#[memory_strategy(Name)]` registers one name on a class".to_string(), span.into_range()));
        }
        if attr.name == "allocator" && (target != "function" || !(single || matches!(&attr.args, AttrArgs::Named(..)))) {
            messages.push(Message::error(ErrorCode::MemoryStrategy,
                "`#[allocator(Strategy)]` selects a strategy on `fn main` with optional constant arguments".to_string(), span.into_range()));
        }
        if attr.name == "memory" && !single {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                "`#[memory(Strategy)]` names one memory strategy".to_string(),
                span.into_range(),
            ));
        }
        if matches!(attr.name, "realtime" | "no_alloc") && target != "function" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("`#[{}]` applies to a function or method, not a {}", attr.name, target),
                span.into_range(),
            ));
        } else if matches!(attr.name, "realtime" | "no_alloc") && attr.args != AttrArgs::Empty {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("`#[{}]` takes no arguments", attr.name),
                span.into_range(),
            ));
        }
        if attr.name == "doc" {
            validate_doc(attr, messages, span);
        }
        if attr.name == "derive" && !matches!(target, "class" | "enum") {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("`#[derive]` applies to a class or enum, not a {}", target),
                span.into_range(),
            ));
        }
        if attr.name == "view" && target != "class" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("`view` applies to a class, not a {}", target),
                span.into_range(),
            ));
        }
        if attr.name == "shared" && target != "class" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("`shared` applies to a class, not a {}", target),
                span.into_range(),
            ));
        }
        if attr.name == "lang" && target != "enum" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("Attribute `lang` is not valid on {}", target),
                span.into_range(),
            ));
        }
        if attr.name == "repr" && target != "enum" {
            messages.push(Message::error(
                ErrorCode::GenericTypeError,
                format!("Attribute `repr` is not valid on {}", target),
                span.into_range(),
            ));
        }
        if !KNOWN_ATTRS.contains(&attr.name) {
            if is_ffi {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Attribute macro `{}` cannot be applied to FFI functions",
                        attr.name
                    ),
                    span.into_range(),
                ));
            } else {
                unknown.push(attr);
            }
        }
    }
    check_opt_hints(attrs, target, messages, span);
    unknown
}

/// `#[inline]` / `#[cold]` / `#[hot]`: on a function or method, without
/// arguments but `#[inline(always)]` / `#[inline(never)]`. `#[cold]` goes
/// with `#[inline(never)]` only, and `#[inline(never)]` with nothing that
/// asks for inlining.
fn check_opt_hints(attrs: &[Attribute<'_>], target: &str, messages: &mut Vec<Message>, span: SimpleSpan) {
    fn inline_arg(a: &Attribute<'_>) -> Option<&'static str> {
        match &a.args {
            AttrArgs::Idents(ids) if a.name == "inline" && ids.len() == 1 => ["always", "never"].into_iter().find(|&k| k == ids[0]),
            _ => None,
        }
    }
    for attr in attrs {
        if OPT_HINTS.contains(&attr.name) {
            if target != "function" {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!("`#[{}]` applies to a function or method, not a {}", attr.name, target),
                    span.into_range(),
                ));
            } else if attr.name == "inline" && attr.args != AttrArgs::Empty && inline_arg(attr).is_none() {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    "`#[inline]` takes `always` or `never`: `#[inline(always)]`, `#[inline(never)]`".to_string(),
                    span.into_range(),
                ));
            } else if attr.name != "inline" && attr.args != AttrArgs::Empty {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!("`#[{}]` takes no arguments", attr.name),
                    span.into_range(),
                ));
            }
        }
    }
    if target != "function" {
        return;
    }
    // The spelling of each hint, as written.
    let spell = |a: &Attribute<'_>| inline_arg(a).map_or_else(|| format!("#[{}]", a.name), |arg| format!("#[inline({arg})]"));
    let never = attrs.iter().find(|a| inline_arg(a) == Some("never"));
    let wants = |a: &&Attribute<'_>| (a.name == "inline" && inline_arg(a) != Some("never")) || a.name == "hot";
    let conflict = if let Some(never) = never {
        attrs.iter().find(wants).map(|other| (spell(never), spell(other), "`#[inline(never)]` to keep the calls"))
    } else if let Some(cold) = attrs.iter().find(|a| a.name == "cold") {
        attrs.iter().find(wants).map(|other| (spell(cold), spell(other), "`#[cold]` for a rarely called function"))
    } else {
        None
    };
    if let Some((first, other, keep)) = conflict {
        let mut msg = Message::error(ErrorCode::ConflictingOptHints, format!("a function cannot be both `{first}` and `{other}`"), span.into_range());
        msg.with_help(format!("keep the one that holds: {keep}"));
        messages.push(msg);
    }
}

fn unwrap_disc_expr<'e, 'a>(expr: &'a Expression<'e>) -> &'a Expression<'e> {
    match expr {
        Expression::Expr(e) | Expression::Group(e) | Expression::Positive(e) => {
            unwrap_disc_expr(e.1.as_ref())
        }
        other => other,
    }
}

fn disc_lit_kind(expr: &Expression<'_>) -> Option<&'static str> {
    match unwrap_disc_expr(expr) {
        Expression::Integer(_) => Some("int"),
        Expression::Negate(inner) => match unwrap_disc_expr(inner.1.as_ref()) {
            Expression::Integer(_) => Some("int"),
            Expression::Float(_) => Some("float"),
            _ => None,
        },
        Expression::Float(_) => Some("float"),
        Expression::String(_) => Some("string"),
        Expression::Bool(_) => Some("bool"),
        _ => None,
    }
}

/// The lang item an enum declares with `#[lang(name)]` (`option`,
/// `result`): the core prelude's hook for the enums the compiler builds on.
/// Turn each `region { … }` under `node` into its block, keeping the
/// strategy a `#[memory(Strategy)]` on it names in `regions`, and each
/// `#[allow(…)] { … }` into its block. Neither takes another attribute.
/// Checks what every `#[allow(…)]` under `node` names.
fn lower_regions(node: &mut Output<'_>, regions: &mut Vec<RegionAttr>, messages: &mut Vec<Message>) {
    common::deep_stack(|| {
        if let Expression::Function { attrs, .. } | Expression::Class { attrs, .. } | Expression::EnumDecl { attrs, .. } | Expression::Region { attrs, .. } = node.1.as_ref() {
            for attr in attrs.iter().filter(|a| a.name == "allow") {
                if let Some((text, help)) = crate::allow::check(attr) {
                    let mut msg = Message::error(ErrorCode::GenericTypeError, text, node.0.into_range());
                    msg.with_help(help);
                    messages.push(msg);
                }
            }
        }
        if let Expression::Region { attrs, body, bare } = node.1.as_mut() {
            for attr in attrs.iter() {
                match (attr.name, &attr.args) {
                    ("allow", _) => {}
                    (other, _) if *bare => messages.push(Message::error(
                        ErrorCode::GenericTypeError,
                        if other == "memory" {
                            "`#[memory(Strategy)]` goes on a `region { … }`, not on a plain block".to_string()
                        } else {
                            format!("`#[{other}]` does not apply to a block; only `#[allow(…)]` does")
                        },
                        node.0.into_range(),
                    )),
                    ("memory", AttrArgs::Idents(names)) if names.len() == 1 => regions.push(RegionAttr {
                        strategy: names[0].to_string(),
                        span: node.0,
                        body: body.0,
                        exit: region_exit(body, false),
                    }),
                    ("memory", _) => messages.push(Message::error(
                        ErrorCode::GenericTypeError,
                        "`#[memory(Strategy)]` names one memory strategy".to_string(),
                        node.0.into_range(),
                    )),
                    (other, _) => messages.push(Message::error(
                        ErrorCode::GenericTypeError,
                        format!("`#[{other}]` does not apply to a `region`; only `#[memory(Strategy)]` and `#[allow(…)]` do"),
                        node.0.into_range(),
                    )),
                }
            }
            let body = std::mem::replace(body, (node.0, Box::new(Expression::Block(Vec::new()))));
            *node = body;
        }
        node.1.for_each_child_mut(&mut |child| lower_regions(child, regions, messages));
    })
}

/// The first way out of a region's body `node` other than its end: a
/// `return`, `raise`, `?`, `yield` or `defer` anywhere in it, or a `break`
/// or `continue` outside a loop of its own (`in_loop`). A function or a
/// lambda in it is code of its own.
fn region_exit(node: &Output<'_>, in_loop: bool) -> Option<(&'static str, SimpleSpan)> {
    common::deep_stack(|| {
        let what = match node.1.as_ref() {
            Expression::Function { .. } | Expression::Lambda { .. } => return None,
            Expression::Return(_) | Expression::ImplicitReturn(_) => Some("`return`"),
            Expression::Raise(_) => Some("`raise`"),
            Expression::Try(_) => Some("`?`"),
            Expression::Yield(_) | Expression::YieldFrom(_) => Some("`yield`"),
            Expression::Defer { .. } => Some("`defer`"),
            Expression::Break if !in_loop => Some("`break`"),
            Expression::Continue if !in_loop => Some("`continue`"),
            _ => None,
        };
        if let Some(what) = what {
            return Some((what, node.0));
        }
        let in_loop = in_loop || matches!(node.1.as_ref(), Expression::Loop { .. } | Expression::WhileLet { .. });
        let mut found = None;
        node.1.for_each_child(&mut |child| {
            if found.is_none() {
                found = region_exit(child, in_loop);
            }
        });
        found
    })
}

/// The strategy `#[memory(Strategy)]` on a program's top-level `fn main`
/// names, with the function's span.
pub fn program_memory<'a, 'b>(ast: &'b Output<'a>) -> Option<(&'a str, SimpleSpan, &'b AttrArgs<'a>)> {
    let Expression::Program(children) = ast.1.as_ref() else { return None };
    children.iter().find_map(|d| match d.1.as_ref() {
        Expression::Function { name: "main", attrs, .. } => attrs.iter().find(|a| matches!(a.name, "memory" | "allocator")).and_then(|a| match &a.args {
            AttrArgs::Idents(names) => names.first().map(|n| (*n, d.0, &a.args)),
            AttrArgs::Named(name, _) => Some((*name, d.0, &a.args)),
            _ => None,
        }),
        _ => None,
    })
}

pub(crate) fn lang_item<'a>(attrs: &[Attribute<'a>]) -> Option<&'a str> {
    attrs.iter().find_map(|attr| match &attr.args {
        AttrArgs::Idents(ids) if attr.name == "lang" && ids.len() == 1 => Some(ids[0]),
        _ => None,
    })
}

/// Backing type when every case is a unit `= lit` (inferred or `#[repr]`).
pub(crate) fn scalar_backing_ty_name<'a>(
    attrs: &[Attribute<'a>],
    variants: &[Output<'a>],
) -> Option<&'a str> {
    let mut from_repr = None;
    for attr in attrs {
        if attr.name != "repr" {
            continue;
        }
        if let AttrArgs::Idents(ids) = &attr.args
            && ids.len() == 1
        {
            match ids[0] {
                "int" | "float" | "string" | "bool" => from_repr = Some(ids[0]),
                _ => {}
            }
        }
    }
    if variants.is_empty() {
        return None;
    }
    let mut inferred: Option<&str> = None;
    for v in variants {
        let Expression::EnumVariant {
            payload,
            discriminant,
            ..
        } = v.1.as_ref()
        else {
            continue;
        };
        if !matches!(payload, EnumVariantPayload::Unit) {
            return None;
        }
        let disc = discriminant.as_ref()?;
        let kind = disc_lit_kind(disc.1.as_ref())?;
        match inferred {
            None => inferred = Some(kind),
            Some(k) if k != kind => return None,
            Some(_) => {}
        }
    }
    from_repr.or(inferred)
}

fn expand_decls<'a>(decls: &mut Vec<Output<'a>>, pending: &mut Vec<PendingMacro>) -> Vec<Message> {
    let mut messages = Vec::new();
    let mut heads = ImplHeads::of(decls);
    let mut i = 0;
    while i < decls.len() {
        let span = decls[i].0;

        // Compile-time FFI is `extern "lib" { fn …; }` only.
        // Attribute macros expand outermost first: only an item's first one
        // runs now; the rest stay on the item it is given and expand in the
        // next round (in the macro's output).
        if let Expression::Function { attrs, body, is_coro, name, .. } = decls[i].1.as_mut() {
            let is_ffi_sig = body.is_none();
            let selections = attrs.iter().filter(|a| matches!(a.name, "memory" | "allocator")).count();
            if selections > 1 {
                messages.push(Message::error(ErrorCode::MemoryStrategy,
                    "choose the program allocator only once".to_string(), span.into_range()));
            }
            if *name != "main" && selections != 0 {
                messages.push(Message::error(
                    ErrorCode::MemoryStrategy,
                    "`#[allocator(...)]` or `#[memory(...)]` on a function chooses the program's memory strategy: it goes on the entry module's `fn main`".to_string(),
                    span.into_range(),
                ));
            }
            if *is_coro && let Some(a) = attrs.iter().find(|a| matches!(a.name, "realtime" | "no_alloc")) {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!("`#[{}]` applies to a function, not a generator", a.name),
                    span.into_range(),
                ));
            }
            if let Some(a) = validate_attrs(attrs, "function", &mut messages, span, is_ffi_sig).first() {
                pending.push(pending_attr(a.name, &a.args, span, None));
            }
            if attrs.iter().any(|a| a.name == "ffi") {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    "`#[ffi]` is not supported; use `extern \"lib\" { fn …; }`".to_string(),
                    span.into_range(),
                ));
            } else if is_ffi_sig {
                messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    "Signature-only function requires `extern \"lib\" { fn …; }`".to_string(),
                    span.into_range(),
                ));
            }
        }

        // Attribute macros on impl methods.
        if let Expression::Implementation { methods, owner, .. } = decls[i].1.as_ref() {
            let owner: &str = owner;
            for method in methods {
                if let Expression::Method(_, func_out) = method.1.as_ref()
                    && let Expression::Function { attrs, .. } = func_out.1.as_ref()
                    && let Some(a) = validate_attrs(attrs, "function", &mut messages, span, false).first()
                {
                    pending.push(pending_attr(a.name, &a.args, method.0, Some(owner)));
                }
            }
        }

        // Optimizer hints on trait impl and default methods.
        if let Expression::TypeClassImpl { methods, .. } | Expression::TypeClass { methods, .. } = decls[i].1.as_ref() {
            for method in methods {
                let func = match method.1.as_ref() {
                    Expression::Method(_, f) => f,
                    _ => method,
                };
                if let Expression::Function { attrs, .. } = func.1.as_ref() {
                    check_opt_hints(attrs, "function", &mut messages, method.0);
                }
            }
        }

        /// A class or enum whose derives to record.
        struct Job<'v, 'a> {
            name: &'a str,
            generic: bool,
            derives: Vec<&'a str>,
            scalar_backing: Option<&'a str>,
            variants: &'v [Output<'a>],
        }
        let job = match decls[i].1.as_ref() {
            Expression::EnumDecl {
                docs: _,
                name,
                type_params,
                attrs,
                variants,
            } => {
                // An attribute macro runs before the type's derives, which stay
                // on the item it receives.
                if let Some(a) = validate_attrs(attrs, "enum", &mut messages, span, false).first() {
                    pending.push(pending_attr(a.name, &a.args, span, None));
                    None
                } else {
                let mut derives = derive_traits_from_attrs(attrs);
                let scalar_backing = scalar_backing_ty_name(attrs, variants);
                // A derived `Ord` orders a scalar enum by its backing word,
                // and `bool` has no ordering: reject it here rather than in
                // the derive's output (#1765).
                if scalar_backing == Some("bool") && derives.contains(&"Ord") {
                    derives.retain(|d| *d != "Ord");
                    let mut msg = Message::error(
                        ErrorCode::GenericTypeError,
                        format!("Cannot derive `Ord` for `{name}`: its backing type `bool` has no ordering"),
                        span.into_range(),
                    );
                    msg.with_help(
                        "back the enum with `int` (`#[repr(int)]`, cases `= 0`, `= 1`) or write `impl Lt` / `Le` / `Gt` / `Ge` by hand"
                            .to_string(),
                    );
                    messages.push(msg);
                }
                Some(Job {
                    name,
                    generic: !type_params.is_empty(),
                    derives,
                    scalar_backing,
                    variants,
                })
                }
            }
            Expression::Class {
                docs: _,
                name,
                type_params,
                attrs,
                readonly,
                ..
            } => {
                if let Some(a) = validate_attrs(attrs, "class", &mut messages, span, false).first() {
                    pending.push(pending_attr(a.name, &a.args, span, None));
                    None
                } else {
                let mut derives = derive_traits_from_attrs(attrs);
                // A readonly class is a value: `==` is structural, as if it
                // derived `Eq`, and so is `hash` when its fields hash
                // (#1558).
                if *readonly {
                    for implied in ["Eq", "Hash"] {
                        if !derives.contains(&implied)
                            && !has_explicit_impl(&heads, implied, name)
                            && (implied == "Eq" || readonly_class_hashes(decls, &heads, name, &mut Vec::new()))
                        {
                            derives.push(implied);
                        }
                    }
                }
                Some(Job {
                    name,
                    generic: !type_params.is_empty(),
                    derives,
                    scalar_backing: None,
                    variants: &[],
                })
                }
            }
            _ => None,
        };

        let synthesized = job.map(|job| {
            expand_derives(ExpandDerivesArgs {
                span,
                name: job.name,
                generic: job.generic,
                derives: &job.derives,
                scalar_backing: job.scalar_backing,
                variants: job.variants,
                heads: &heads,
                pending,
            })
        });

        // `#[helper(...)]` on fields / variants belongs to a user derive.
        if let Expression::EnumDecl { variants: members, .. }
        | Expression::Class { fields: members, .. } = decls[i].1.as_ref()
        {
            let member_attrs = member_attr_names(members, &mut messages);
            if !member_attrs.is_empty() {
                let mut owned = false;
                for p in pending
                    .iter_mut()
                    .filter(|p| p.kind == MacroKind::Derive && p.target == span)
                {
                    p.member_attrs = member_attrs.clone();
                    owned = true;
                }
                // An attribute macro on the type expands first and re-emits
                // it (`${raw(t.source)}`); its derives own the attributes on
                // the copy, checked when that is expanded (#1846).
                let rewritten = pending.iter().any(|p| p.kind == MacroKind::Attr && p.target == span);
                if !owned && !rewritten {
                    for name in &member_attrs {
                        let mut msg = Message::error(
                            ErrorCode::GenericTypeError,
                            format!("Unknown attribute `{name}`"),
                            span.into_range(),
                        );
                        msg.with_help(
                            "field and variant attributes belong to a derive macro (`derive D(TypeDecl t) -> Code attrs(name)`)"
                                .to_string(),
                        );
                        messages.push(msg);
                    }
                }
            }
        }

        if let Some(impls) = synthesized {
            if let Expression::EnumDecl { attrs, .. } | Expression::Class { attrs, .. } =
                decls[i].1.as_mut()
            {
                strip_processed_attrs(attrs);
            }
            let n = impls.len();
            for (offset, impl_node) in impls.into_iter().enumerate() {
                heads.add(&impl_node);
                decls.insert(i + 1 + offset, impl_node);
            }
            i += 1 + n;
        } else {
            i += 1;
        }
    }
    messages
}

struct ExpandDerivesArgs<'args, 'a> {
    span: SimpleSpan,
    name: &'a str,
    generic: bool,
    derives: &'args [&'a str],
    scalar_backing: Option<&'a str>,
    /// The enum's variants (empty for a class).
    variants: &'args [Output<'a>],
    heads: &'args ImplHeads<'a>,
    pending: &'args mut Vec<PendingMacro>,
}

/// Record a class / enum's derives as derive macros to run (built-ins live in
/// `compiler/src/prelude/derive.coil`) and add the default `Show` the derives
/// and explicit impls leave uncovered.
fn expand_derives<'a>(args: ExpandDerivesArgs<'_, 'a>) -> Vec<Output<'a>> {
    let ExpandDerivesArgs {
        span,
        name,
        generic,
        derives,
        scalar_backing,
        variants,
        heads,
        pending,
    } = args;
    // A generic type's derives expand to bounded instances
    // (`impl Show for Box<T: Show>`, #552) via `TypeDecl::impl_head`.
    for &trait_name in derives {
        pending.push(pending_derive(trait_name, span));
    }
    // The type-name `Show` default is for non-generic types.
    if generic {
        return Vec::new();
    }
    let mut out = Vec::new();
    push_default_display_impls(span, name, derives, heads, scalar_backing, variants, &mut out);
    out
}

/// Auto-generate a default `Show` when neither derive nor an explicit
/// `impl` covers the type: a class shows its type name (same display as
/// `typeof self` for non-generic types), an enum its qualified variant name
/// `E::V` with any payload elided (#1749), and a scalar enum its backing value.
    ///
/// Inserted beside the type so typecheck sees the instance before later
/// `fn main` / statements. Script-style top-level match/expr after the type
/// should use `fn main` — these impls bind function entries and would
/// otherwise steal `program_start_offset` (DCE then drops the match body).
fn push_default_display_impls<'a>(
    span: SimpleSpan,
    name: &'a str,
    derives: &[&str],
    heads: &ImplHeads<'_>,
    scalar_backing: Option<&'a str>,
    variants: &[Output<'a>],
    out: &mut Vec<Output<'a>>,
) {
    if !derives.contains(&"Show") && !has_explicit_impl(heads, "Show", name) {
        if let Some(backing) = scalar_backing {
            out.push(synth_show_scalar_enum(span, name, backing));
        } else if !variants.is_empty() {
            out.push(synth_show_variant_name(span, name, variants));
        } else {
            out.push(synth_show_type_name(span, name));
        }
    }
}

/// Last `::` segment of a path (`json::Serialize` -> `Serialize`).
fn path_leaf(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// The `impl class for ty_name` heads among a module's items, as
/// (last segment of the trait, the head's name): module-qualified heads
/// (`impl json::Serialize for m::Point`) match on their last segment.
/// Kept in step as [`expand_decls`] inserts items.
struct ImplHeads<'a>(rustc_hash::FxHashSet<(&'a str, &'a str)>);

impl<'a> ImplHeads<'a> {
    fn of(decls: &[Output<'a>]) -> Self {
        let mut heads = Self(rustc_hash::FxHashSet::default());
        for d in decls {
            heads.add(d);
        }
        heads
    }

    fn add(&mut self, decl: &Output<'a>) {
        if let Expression::TypeClassImpl { class, args, .. } = decl.1.as_ref()
            && let Some(name) = args.first().and_then(|a| match a.1.as_ref() {
                Expression::Type(n) | Expression::Identifier(n) => Some(*n),
                Expression::TypeProjection { name, .. } => Some(*name),
                _ => None,
            })
        {
            self.0.insert((path_leaf(class), name));
        }
    }
}

/// A hand-written `impl class for ty_name` among the module's items.
fn has_explicit_impl(heads: &ImplHeads<'_>, class: &str, ty_name: &str) -> bool {
    heads.0.contains(&(path_leaf(class), ty_name))
}

fn synth_show_type_name<'a>(span: SimpleSpan, name: &'a str) -> Output<'a> {
    let p = leak(format!("__show_{}", name));
    let body = str_lit(span, name);
    let show_m = method_fn(
        span,
        "show",
        vec![arg(span, name, p)],
        "string",
        block_return(span, body),
    );
    typeclass_impl(span, "Show", name, vec![show_m])
}

/// `match v { E::A => "E::A", E::B(_) => "E::B", E::C { x: _ } => "E::C" }`.
fn synth_show_variant_name<'a>(span: SimpleSpan, name: &'a str, variants: &[Output<'a>]) -> Output<'a> {
    let p = leak(format!("__show_{}", name));
    let wildcard = || (fresh_span(), Pattern::Wildcard);
    let arms = variants
        .iter()
        .filter_map(|v| match v.1.as_ref() {
            Expression::EnumVariant {
                name: variant_name,
                payload,
                ..
            } => Some((*variant_name, payload)),
            _ => None,
        })
        .map(|(variant_name, payload)| {
            let payload = match payload {
                EnumVariantPayload::Unit => PatternPayload::Unit,
                EnumVariantPayload::Tuple(items) => {
                    PatternPayload::Tuple(items.iter().map(|_| wildcard()).collect())
                }
                EnumVariantPayload::Record(fields) => PatternPayload::Record(
                    fields
                        .iter()
                        .map(|f| PatternField {
                            name: f.name,
                            pattern: wildcard(),
                        })
                        .collect(),
                ),
            };
            MatchArm {
                pattern: (
                    fresh_span(),
                    Pattern::Constructor {
                        enum_name: name,
                        variant_name,
                        payload,
                    },
                ),
                body: str_lit(span, leak(format!("{name}::{variant_name}"))),
            }
        })
        .collect();
    let body = at(
        span,
        Expression::Match {
            scrutinee: ident(span, p),
            arms,
        },
    );
    let show_m = method_fn(
        span,
        "show",
        vec![arg(span, name, p)],
        "string",
        block_return(span, body),
    );
    typeclass_impl(span, "Show", name, vec![show_m])
}

fn pending_derive(trait_name: &str, span: SimpleSpan) -> PendingMacro {
    PendingMacro {
        kind: MacroKind::Derive,
        name: trait_name.to_string(),
        target: span,
        position: CallPosition::Decl,
        owner: None,
        args: Vec::new(),
        range: span.into_range(),
        member_attrs: Vec::new(),
        from_provider: None,
    }
}


pub(crate) fn leak(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Mint a unique span for each synthetic node.
    ///
/// Sharing the owning `enum`/`class` span across every derived expression
/// makes span-keyed codegen lookups (`lookup_for_codegen_span`, `%v` Show
/// lowering) collide and pick up the declaration's `unit` type. Unique
/// micro-spans keep the ID/infer caches aligned; expand diagnostics still
/// use the real header span from `expand_decls`.
pub(crate) fn fresh_span() -> SimpleSpan {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(FRESH_SPAN_BASE);
    let start = NEXT.fetch_add(1, Ordering::Relaxed);
    SimpleSpan::from(start..start + 1)
}

/// Where [`fresh_span`] starts counting.
const FRESH_SPAN_BASE: usize = 0x4000_0000;

/// Whether `start` begins a [`fresh_span`]: a number in the order spans
/// were minted, in this process, not a place in any source.
pub(crate) fn is_fresh_span(start: usize) -> bool {
    (FRESH_SPAN_BASE..crate::variadic::SPAN_BASE).contains(&start)
}

fn at<'a>(_diag_span: SimpleSpan, expr: Expression<'a>) -> Output<'a> {
    (fresh_span(), Box::new(expr))
}

fn ty_name<'a>(span: SimpleSpan, name: &'a str) -> Output<'a> {
    at(span, Expression::Type(name))
}

/// Parse `int` / `string`, `Vec<elem>`, or legacy dynamic `[elem]` (maps to `Vec`).
fn ty_ret<'a>(span: SimpleSpan, ret: &'a str) -> Output<'a> {
    if let Some(elem) = ret
        .strip_prefix("Vec<")
        .and_then(|s| s.strip_suffix('>'))
    {
        return at(
            span,
            Expression::TypeApp {
                name: "Vec",
                args: vec![ty_name(span, leak(elem.to_string()))],
            },
        );
    }
    if ret.len() >= 2 && ret.starts_with('[') && ret.ends_with(']') && !ret.contains(';') {
        let elem = &ret[1..ret.len() - 1];
        return at(
            span,
            Expression::TypeApp {
                name: "Vec",
                args: vec![ty_name(span, elem)],
            },
        );
    }
    ty_name(span, ret)
}

fn ident<'a>(span: SimpleSpan, name: &'a str) -> Output<'a> {
    at(span, Expression::Identifier(name))
}

fn str_lit<'a>(span: SimpleSpan, s: &'a str) -> Output<'a> {
    at(span, Expression::String(s))
}

fn stmt<'a>(span: SimpleSpan, inner: Output<'a>) -> Output<'a> {
    at(span, Expression::Statement(inner))
}

fn block_return<'a>(span: SimpleSpan, value: Output<'a>) -> Output<'a> {
    at(
        span,
        Expression::Block(vec![stmt(span, at(span, Expression::Return(value)))]),
    )
}

fn method_fn<'a>(
    span: SimpleSpan,
    name: &'a str,
    args: Vec<Output<'a>>,
    ret: &'a str,
    body: Output<'a>,
) -> Output<'a> {
    let func = at(
        span,
        Expression::Function {
            docs: vec![],
            attrs: vec![],
            name,
            is_coro: false,
            is_static: false,
            type_params: vec![],
            args: at(span, Expression::Fragment(args)),
            returns: Some(ty_ret(span, ret)),
            where_constraints: vec![],
            effects: None,
            contracts: Vec::new(),
            body: Some(body),
        },
    );
    at(span, Expression::Method(Visibility::Private, func))
}

fn arg<'a>(span: SimpleSpan, ty: &'a str, name: &'a str) -> Output<'a> {
    at(
        span,
        Expression::Argument {
            docs: Vec::new(),
            ty: Some(ty_ret(span, ty)),
            name,
            is_rest: false,
        },
    )
}

fn typeclass_impl<'a>(
    span: SimpleSpan,
    class: &'a str,
    self_ty: &'a str,
    methods: Vec<Output<'a>>,
) -> Output<'a> {
    at(
        span,
        Expression::TypeClassImpl {
            docs: Vec::new(),
            class,
            args: vec![ty_name(span, self_ty)],
            type_params: Vec::new(),
            methods,
        },
    )
}

fn let_bind<'a>(span: SimpleSpan, ty: &'a str, name: &'a str, init: Output<'a>) -> Output<'a> {
    at(
        span,
        Expression::Fragment(vec![
            at(span, Expression::Variable(name, Some(ty_name(span, ty)))),
            init,
        ]),
    )
}

fn block_lets_return<'a>(
    span: SimpleSpan,
    lets: Vec<Output<'a>>,
    value: Output<'a>,
) -> Output<'a> {
    let mut items: Vec<Output<'a>> = lets.into_iter().map(|l| stmt(span, l)).collect();
    items.push(stmt(span, at(span, Expression::Return(value))));
    at(span, Expression::Block(items))
}



fn ufcs_nullary<'a>(span: SimpleSpan, recv: Output<'a>, method: &'a str) -> Output<'a> {
    at(
        span,
        Expression::Call {
            name: at(span, Expression::Access(recv, method)),
            args: None,
        },
    )
}

fn synth_show_scalar_enum<'a>(
    span: SimpleSpan,
    enum_name: &'a str,
    backing: &'a str,
) -> Output<'a> {
    let p = leak(format!("__show_{enum_name}"));
    let n = leak(format!("__show_n_{enum_name}"));
    let body = block_lets_return(
        span,
        vec![let_bind(span, backing, n, ident(span, p))],
        ufcs_nullary(span, ident(span, n), "show"),
    );
    let m = method_fn(
        span,
        "show",
        vec![arg(span, enum_name, p)],
        "string",
        body,
    );
    typeclass_impl(span, "Show", enum_name, vec![m])
}

#[cfg(test)]
#[path = "attrs.tests.rs"]
mod tests;

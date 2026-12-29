//! Prints the tree of each file in a form that `self-hosted/syntax/tools/dump.coil`
//! prints too, one declaration a line, to compare the two parsers. Wrappers
//! that only this parser has (`Fragment`, `Statement`, `Expr`) are left out.
//!
//! `dump_ast OUT_DIR < LIST`: writes `OUT_DIR/<n>` for the n-th path read.

use parser::Pratt;
use parser::ast::*;
use std::io::BufRead;

type E<'a> = Expression<'a>;

struct Dump<'s> {
    src: &'s str,
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\n', "\\n"))
}

fn list<T>(open: &str, xs: &[T], f: impl Fn(&T) -> String) -> String {
    let mut s = open.to_string();
    for x in xs {
        s.push(' ');
        s.push_str(&f(x));
    }
    s
}

fn docs(d: &[&str]) -> String {
    d.iter().map(|l| format!("(doc {}) ", quoted(l))).collect()
}

fn attr_lit(l: &AttrLit) -> String {
    match l {
        AttrLit::String(s) => quoted(s),
        AttrLit::Int(n) => n.to_string(),
        AttrLit::Float(_) => "float".into(),
        AttrLit::Bool(b) => b.to_string(),
    }
}

fn attrs(a: &[Attribute]) -> String {
    a.iter()
        .filter(|a| a.name != "extern" && a.name != "view" && a.name != "shared" && a.name != "mut")
        .map(|a| {
            let kv = |xs: &[(&str, AttrLit)]| list("", xs, |(k, v)| format!("{k}{}{}", if k.is_empty() { "" } else { "=" }, attr_lit(v)));
            let args = match &a.args {
                AttrArgs::Empty => String::new(),
                AttrArgs::Idents(v) => list("", v, |s| s.to_string()),
                AttrArgs::Named(n, v) => format!(" {n}{}", kv(v)),
                AttrArgs::KeyValues(v) => kv(v),
                AttrArgs::Positional(v) => list("", v, attr_lit),
                AttrArgs::String(s) => format!(" {}", quoted(s)),
            };
            format!("#[{}{args}] ", a.name)
        })
        .collect()
}

fn has(a: &[Attribute], name: &str) -> &'static str {
    let on = a.iter().any(|a| a.name == name);
    match name {
        "extern" if on => "extern ",
        "view" if on => "view ",
        "shared" if on => "shared ",
        "mut" if on => "mut ",
        _ => "",
    }
}

fn kind(k: &Kind) -> String {
    match k {
        Kind::Type => "*".into(),
        Kind::Constraint => "Constraint".into(),
        Kind::Arrow(a, b) => format!("({} -> {})", kind(a), kind(b)),
    }
}

fn type_params(ps: &[TypeParam]) -> String {
    if ps.is_empty() {
        return String::new();
    }
    list("<", ps, |p| {
        let k = if p.kind == Kind::Type { String::new() } else { format!(":{}", kind(&p.kind)) };
        format!("{}{k}{}", p.name, list("", &p.bounds, |b| format!("+{b}")))
    }) + ">"
}

fn path(owner: &str, name: &str) -> String {
    if owner.is_empty() { name.into() } else { format!("{owner}::{name}") }
}

fn captures(all: &[&str], borrows: &[&str]) -> String {
    list("[", all, |c| if borrows.contains(c) { format!("mut {c}") } else { c.to_string() }) + "]"
}

fn pattern(p: &Pattern) -> String {
    match p {
        Pattern::Wildcard => "_".into(),
        Pattern::Default => "default".into(),
        Pattern::Binding { name } => name.to_string(),
        Pattern::Integer(n) => n.to_string(),
        Pattern::Constructor { enum_name, variant_name, payload } => {
            let name = path(enum_name, variant_name);
            match payload {
                PatternPayload::Unit => format!("(case {name})"),
                PatternPayload::Tuple(ps) if ps.is_empty() => format!("(case {name})"),
                PatternPayload::Tuple(ps) => list(&format!("(case {name} ("), ps, |p| pattern(&p.1)) + "))",
                PatternPayload::Record(fs) => {
                    list(&format!("(case {name} {{"), fs, |f| format!("{}: {}", f.name, pattern(&f.pattern.1))) + "})"
                }
            }
        }
    }
}

fn let_pattern(p: &LetPattern) -> String {
    match p {
        LetPattern::Wildcard => "_".into(),
        LetPattern::Binding { name } => name.to_string(),
        LetPattern::Tuple(ps) => list("(tuple", ps, let_pattern) + ")",
        LetPattern::Record(fs) => list("(record", fs, |f| format!("{}: {}", f.name, let_pattern(&f.pattern))) + ")",
    }
}

fn strip<'a, 'b>(e: &'b E<'a>) -> &'b E<'a> {
    match e {
        E::Expr(x) | E::ExprStatement(x) | E::Statement(x) | E::Noop(x) | E::Member(x) => strip(&x.1),
        E::Fragment(v) if v.len() == 1 => strip(&v[0].1),
        e => e,
    }
}

impl Dump<'_> {
    fn exprs(&self, open: &str, xs: &[Output]) -> String {
        list(open, xs, |x| self.expr(x)) + ")"
    }

    fn call(&self, name: String, args: &[Output]) -> String {
        self.exprs(&format!("(call {name}"), args)
    }

    fn fields(&self, fs: &[RecordFieldValue]) -> String {
        list("", fs, |f| format!("{}: {}", f.name, self.expr(&f.value)))
    }

    /// The statements of a block; the value of one that has it comes last,
    /// after `=>`. An `if`, `match`, `raise`, `panic` or
    /// `yield` is a statement either way.
    fn block(&self, b: &Output) -> String {
        let E::Block(items) = strip(&b.1) else {
            return self.expr(b);
        };
        let mut s = "{".to_string();
        for x in items {
            s.push(' ');
            let is_stmt = matches!(&*x.1, E::Statement(_) | E::ExprStatement(_));
            let inner = strip(&x.1);
            let alone = matches!(inner, E::If(_) | E::IfLet { .. } | E::Match { .. } | E::Raise(_) | E::Panic(_) | E::Yield(_) | E::YieldFrom(_));
            let expr = !matches!(
                inner,
                E::Fragment(_) | E::Loop { .. } | E::WhileLet { .. } | E::Return(_) | E::Break | E::Continue
                    | E::Defer { .. } | E::Region { .. } | E::ComptimeIf(_) | E::LetDestructure { .. } | E::TypeAlias { .. }
                    | E::Variable(..) | E::StaticDecl { .. } | E::Block(_) | E::Function { .. } | E::Class { .. } | E::EnumDecl { .. }
                    | E::Implementation { .. } | E::TypeClass { .. } | E::TypeClassImpl { .. } | E::Use { .. } | E::ExternBlock { .. }
                    | E::ExternStruct(_) | E::TestCase { .. } | E::ComptimeBlock(_) | E::Module(..)
            );
            if !is_stmt && !alone && expr {
                s.push_str("=> ");
            }
            s.push_str(&self.stmt(x));
        }
        s + " }"
    }

    fn contracts(&self, cs: &[Contract]) -> String {
        cs.iter()
            .map(|c| {
                let m = c.message.map(|m| format!(" {}", quoted(m))).unwrap_or_default();
                format!("({} {}{m}) ", c.kind.keyword(), self.expr(&c.expr))
            })
            .collect()
    }

    fn if_let(&self, scrutinee: &Output, then: &MatchArm, other: &MatchArm) -> String {
        format!(
            "(if (let {} {}) {} else {})",
            pattern(&then.pattern.1),
            self.expr(scrutinee),
            self.block(&then.body),
            self.block(&other.body)
        )
    }

    fn branches(&self, bs: &[Output]) -> String {
        let Some((first, rest)) = bs.split_first() else { return String::new() };
        let E::Branch(cond, body) = strip(&first.1) else { return format!(" else {}", self.block(first)) };
        match cond {
            None => format!(" else {}", self.block(body)),
            Some(c) => {
                let rest = self.branches(rest);
                format!(" else (if {} {}{rest})", self.expr(c), self.block(body))
            }
        }
    }

    fn stmt(&self, x: &Output) -> String {
        match strip(&x.1) {
            E::Block(_) => self.block(x),
            E::Fragment(v) => {
                let init = v.get(1).map(|i| format!(" = {}", self.expr(i))).unwrap_or_default();
                match strip(&v[0].1) {
                    E::Variable(n, t) => format!("(let {n}{}{init})", self.opt_type(t)),
                    E::Constant(n, t, d, a) => {
                        format!("{}{}(const {}{}{init})", docs(d), attrs(a), self.expr(n), self.opt_type(t))
                    }
                    e => format!("??fragment {e:?}"),
                }
            }
            E::Variable(n, t) => format!("(let {n}{})", self.opt_type(t)),
            E::LetDestructure { pattern, rhs } => format!("(let {} = {})", let_pattern(pattern), self.expr(rhs)),
            _ => self.expr(x),
        }
    }

    fn opt_type(&self, t: &Option<Output>) -> String {
        t.as_ref().map(|t| format!(": {}", self.ty(t))).unwrap_or_default()
    }

    fn params(&self, p: &Output) -> String {
        let one = std::slice::from_ref(p);
        let ps = match &*p.1 {
            E::Fragment(v) => v,
            _ => one,
        };
        list("(", ps, |p| match strip(&p.1) {
            E::Argument { docs: d, ty, name, is_rest } => {
                let ty = ty.as_ref().map(|t| self.ty(t)).unwrap_or("?".into());
                format!("{}{ty}{} {}", docs(d), if *is_rest { "..." } else { "" }, if name.is_empty() { "-" } else { name })
            }
            e => format!("??param {e:?}"),
        }) + ")"
    }

    fn ty(&self, t: &Output) -> String {
        match strip(&t.1) {
            E::Type(n) | E::Identifier(n) => n.to_string(),
            E::TypeApp { name, args } if args.is_empty() => name.to_string(),
            E::TypeApp { name, args } => list(&format!("({name}"), args, |a| self.ty(a)) + ")",
            E::TypeProjection { owner, name, args } if args.is_empty() => path(owner, name),
            E::TypeProjection { owner, name, args } => {
                list(&format!("({}", path(owner, name)), args, |a| self.ty(a)) + ")"
            }
            E::TypeFn { params, ret, spelling } => match spelling {
                FnTypeSpelling::Arrow => format!("({} -> {})", self.ty(params), self.ty(ret)),
                FnTypeSpelling::Fn => format!("(fn {} {})", self.params(params), self.ty(ret)),
                FnTypeSpelling::Extern => format!("(extern fn {} {})", self.params(params), self.ty(ret)),
            },
            E::Tuple(v) => list("(tuple", v, |a| self.ty(a)) + ")",
            E::Group(x) => self.ty(x),
            E::Array(v) => match &v[..] {
                [t] => format!("(array {})", self.ty(t)),
                [t, n] => format!("(array {} {})", self.ty(t), self.expr(n)),
                _ => "??array".into(),
            },
            E::Readonly(x) => format!("(readonly {})", self.ty(x)),
            E::Forall { params, ty } => format!("(forall {} {})", type_params(params), self.ty(ty)),
            E::Call { name, args: Some(a) } if matches!(strip(&name.1), E::Identifier("__mut")) => {
                format!("mut {}", self.ty(&a[0]))
            }
            e => format!("??type {e:?}"),
        }
    }

    fn bin(&self, op: &str, a: &Output, b: &Output) -> String {
        format!("({op} {} {})", self.expr(a), self.expr(b))
    }

    fn expr(&self, x: &Output) -> String {
        let un = |op: &str, a: &Output| format!("({op} {})", self.expr(a));
        match strip(&x.1) {
            E::Integer(n) => n.to_string(),
            E::Float(_) => {
                // The digits are in the source, after some space at most.
                let text = self.src[x.0.start..].trim_start();
                let whole = text.find('.').unwrap_or(0);
                let frac = text[whole + 1..].find(|c: char| !c.is_ascii_digit() && c != '_').unwrap_or(text.len() - whole - 1);
                format!("f{}", &text[..whole + 1 + frac])
            }
            E::String(s) => quoted(s),
            E::Bool(b) => b.to_string(),
            E::Identifier(n) | E::Type(n) => n.to_string(),
            E::QualifiedAccess { owner, member } => path(owner, member),
            E::Construct { enum_name, variant_name, fields } => {
                let name = path(enum_name, variant_name);
                match fields {
                    EnumConstructPayload::Unit => name,
                    EnumConstructPayload::Empty => self.call(name, &[]),
                    EnumConstructPayload::Tuple(a) => self.call(name, a),
                    EnumConstructPayload::Record(f) => format!("(construct {name}{})", self.fields(f)),
                }
            }
            E::Call { name, args } => {
                let args = args.as_deref().unwrap_or(&[]);
                match strip(&name.1) {
                    E::Identifier("__mut") => un("mut", &args[0]),
                    _ => self.call(self.expr(name), args),
                }
            }
            E::Done(a) => self.call("done".into(), std::slice::from_ref(a)),
            E::NamedArg(n, v) => format!("{n}: {}", self.expr(v)),
            E::Spread(v) => format!("...{}", self.expr(v)),
            E::MacroCall { name, args } => self.exprs(&format!("(macro {name}"), args),
            E::Quote { kind, parts } => {
                let mut s = format!("(quote {}", kind.as_str());
                let mut text = String::new();
                for p in parts {
                    if !matches!(p, QuotePart::Lit(_)) && !text.is_empty() {
                        s += &format!(" {}", quoted(&std::mem::take(&mut text)));
                    }
                    match p {
                        QuotePart::Lit(t) => text += t,
                        QuotePart::Splice(e) => s += &format!(" (splice {})", self.expr(e)),
                        QuotePart::Repeat { list, sep } => s += &format!(" (repeat {} {})", self.expr(list), quoted(sep)),
                    }
                }
                if !text.is_empty() {
                    s += &format!(" {}", quoted(&text));
                }
                s + ")"
            }
            E::Return(v) => match strip(&v.1) {
                E::Fragment(f) if f.is_empty() => "(return)".into(),
                E::Tuple(f) if f.is_empty() && !self.src[v.0.start..].trim_start().starts_with('(') => "(return)".into(),
                _ => un("return", v),
            },
            E::ImplicitReturn(v) => un("??implicit", v),
            E::Raise(v) => un("raise", v),
            E::Panic(v) => un("panic", v),
            E::Yield(v) => un("yield", v),
            E::YieldFrom(v) => un("yieldfrom", v),
            E::Resume(v, None) => un("resume", v),
            E::Resume(v, Some(w)) => self.bin("resume", v, w),
            E::Try(v) => un("try", v),
            E::Coalesce(a, b) => self.bin("??", a, b),
            E::Cast(a, t) => format!("(as {} {})", self.expr(a), self.ty(t)),
            E::TypeOf(v) => un("typeof", v),
            E::Comptime(v) => un("comptime", v),
            E::ComptimeBlock(b) => format!("(comptime {})", self.block(b)),
            E::OptionalAccess(a, n) => format!("(?. {} {n})", self.expr(a)),
            E::Access(a, n) => format!("(. {} {n})", self.expr(a)),
            E::Negate(v) => un("-", v),
            E::Positive(v) => un("+", v),
            E::Not(v) => un("~", v),
            E::LogicalNot(v) => un("!", v),
            E::Readonly(v) => un("readonly", v),
            E::Group(v) => un("group", v),
            E::CompoundAssign(a, op, b) => {
                let op = match op {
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
                };
                self.bin(op, a, b)
            }
            E::Assignment(a, b) => self.bin("=", a, b),
            E::Adjust { op, prefix, target } => {
                let op = if *op == AdjustOp::Inc { "++" } else { "--" };
                format!("({}{op} {})", if *prefix { "pre" } else { "post" }, self.expr(target))
            }
            E::Add(a, b) => self.bin("+", a, b),
            E::Sub(a, b) => self.bin("-", a, b),
            E::Mul(a, b) => self.bin("*", a, b),
            E::Div(a, b) => self.bin("/", a, b),
            E::Mod(a, b) => self.bin("%", a, b),
            E::Pow(a, b) => self.bin("**", a, b),
            E::Shl(a, b) => self.bin("<<", a, b),
            E::Shr(a, b) => self.bin(">>", a, b),
            E::Xor(a, b) => self.bin("^", a, b),
            E::And(a, b) => self.bin("&&", a, b),
            E::BitAnd(a, b) => self.bin("&", a, b),
            E::Or(a, b) => self.bin("||", a, b),
            E::BitOr(a, b) => self.bin("|", a, b),
            E::Eq(a, b) => self.bin("==", a, b),
            E::Neq(a, b) => self.bin("!=", a, b),
            E::Leq(a, b) => self.bin("<=", a, b),
            E::Geq(a, b) => self.bin(">=", a, b),
            E::Le(a, b) => self.bin("<", a, b),
            E::Gt(a, b) => self.bin(">", a, b),
            E::Range { start, end, inclusive } => self.bin(if *inclusive { "..=" } else { ".." }, start, end),
            E::Array(v) => self.exprs("(array", v),
            E::Tuple(v) => self.exprs("(tuple", v),
            E::Dict(f) => format!("(record{})", self.fields(f)),
            E::Index(a, Some(i)) => self.bin("index", a, i),
            E::Index(a, None) => un("??index", a),
            E::Instantiate(c, args) => {
                let args = args.as_ref().map(|a| self.exprs(" (", a)).unwrap_or_default();
                format!("(new {}{args})", self.expr(c))
            }
            E::Lambda { args, captures: c, borrows, body } => {
                format!("(fn {} {} {})", self.params(args), captures(c, borrows), self.block(body))
            }
            E::Match { scrutinee, arms } => {
                list(&format!("(match {}", self.expr(scrutinee)), arms, |a| {
                    format!("[{} {}]", pattern(&a.pattern.1), self.block(&a.body))
                }) + ")"
            }
            E::If(bs) => self.branches(bs).trim_start_matches(" else ").to_string(),
            E::IfLet { scrutinee, then_arm, else_arm } => self.if_let(scrutinee, then_arm, else_arm),
            E::Block(_) => self.block(x),
            E::Break => "(break)".into(),
            E::Continue => "(continue)".into(),
            E::Loop { identifier, pattern, iterable, body, contracts } => {
                let c = self.contracts(contracts);
                let body = self.block(body);
                let name = match (identifier, pattern) {
                    (Some(i), _) => self.expr(i),
                    (_, Some(p)) => let_pattern(p),
                    _ => return format!("(while {} {c}{body})", self.expr(iterable)),
                };
                format!("(for {name} {} {c}{body})", self.expr(iterable))
            }
            E::WhileLet { scrutinee, then_arm, .. } => format!(
                "(while (let {} {}) {})",
                pattern(&then_arm.pattern.1),
                self.expr(scrutinee),
                self.block(&then_arm.body)
            ),
            E::Defer { captures: c, borrows, body } => format!("(defer {} {})", captures(c, borrows), self.block(body)),
            E::Region { attrs: a, body, bare } => {
                format!("{}({} {})", attrs(a), if *bare { "bare" } else { "region" }, self.block(body))
            }
            E::ComptimeIf(bs) => format!("(comptime{})", self.branches(bs)),
            E::Fragment(_) | E::Variable(..) | E::LetDestructure { .. } => self.stmt(x),
            _ => self.item(x),
        }
    }

    fn constraints(&self, ws: &[WhereConstraint]) -> String {
        ws.iter()
            .map(|w| list(&format!("(where {}", w.class), &w.args, |a| self.ty(a)) + ") ")
            .collect()
    }

    fn returns(&self, t: &Option<Output>) -> String {
        t.as_ref().map(|t| format!("-> {} ", self.ty(t))).unwrap_or_default()
    }

    fn members(&self, ms: &[Output]) -> String {
        list(" {", ms, |m| self.item(m)) + " })"
    }

    fn item(&self, x: &Output) -> String {
        match strip(&x.1) {
            E::Function {
                docs: d,
                attrs: a,
                name,
                is_coro,
                is_static,
                type_params: tp,
                args,
                returns,
                where_constraints,
                effects,
                contracts,
                body,
            } => {
                let effects = effects.as_ref().map(|e| if e.pure { "pure ".into() } else { list("(uses", &e.uses, |u| u.to_string()) + ") " });
                format!(
                    "{}{}({}{}{}function {name}{} {} {}{}{}{}{})",
                    docs(d),
                    attrs(a),
                    has(a, "extern"),
                    if *is_coro { "gen " } else { "" },
                    if *is_static { "static " } else { "" },
                    type_params(tp),
                    self.params(args),
                    self.returns(returns),
                    self.constraints(where_constraints),
                    effects.unwrap_or_default(),
                    self.contracts(contracts),
                    body.as_ref().map(|b| self.block(b)).unwrap_or("{ }".into())
                )
            }
            E::Method(v, f) => format!("{}{}", if *v == Visibility::Public { "pub " } else { "" }, self.item(f)),
            E::Class { docs: d, attrs: a, name, type_params: tp, fields, invariants, readonly } => {
                format!(
                    "{}{}({}{}{}class {name}{} {}{}",
                    docs(d),
                    attrs(a),
                    has(a, "view"),
                    has(a, "shared"),
                    if *readonly { "readonly " } else { "" },
                    type_params(tp),
                    self.contracts(invariants),
                    self.members(fields)
                )
            }
            E::Field { docs: d, attrs: a, visibility, modifier, name, ty, init } => format!(
                "{}{}(field {}{}{}{}: {}{})",
                docs(d),
                attrs(a),
                if *visibility == Visibility::Public { "pub " } else { "" },
                has(a, "mut"),
                match modifier {
                    FieldModifier::Instance => "",
                    FieldModifier::Const => "const ",
                    FieldModifier::Static => "static ",
                },
                self.expr(name),
                self.ty(ty),
                init.as_ref().map(|i| format!(" = {}", self.expr(i))).unwrap_or_default()
            ),
            E::Implementation { docs: d, what, owner, type_params: tp, methods } => {
                format!("{}(impl {what}{owner}{}{}", docs(d), type_params(tp), self.members(methods))
            }
            E::TypeClass { docs: d, name, type_params: tp, methods } => {
                format!("{}(trait {name}{}{}", docs(d), type_params(tp), self.members(methods))
            }
            E::TypeClassImpl { docs: d, class, args, type_params: tp, methods } => {
                let bounded = if tp.iter().any(|p| !p.bounds.is_empty() || p.kind != Kind::Type) { type_params(tp) } else { String::new() };
                format!(
                    "{}(impl {class}{} for {}{bounded}{}",
                    docs(d),
                    list("<", &args[1..], |a| self.ty(a)) + ">",
                    self.ty(&args[0]),
                    self.members(methods)
                )
            }
            E::AssocTypeDecl { name, type_params: tp } => format!("(type {name}{})", type_params(tp)),
            E::AssocTypeDef { name, type_params: tp, ty } => format!("(type {name}{} {})", type_params(tp), self.ty(ty)),
            E::TypeAlias { docs: d, name, type_params: tp, ty } => {
                format!("{}(type {name}{} {})", docs(d), type_params(tp), self.ty(ty))
            }
            E::EnumDecl { docs: d, attrs: a, name, type_params: tp, variants } => {
                format!("{}{}(enum {name}{}{}", docs(d), attrs(a), type_params(tp), self.members(variants))
            }
            E::EnumVariant { docs: d, attrs: a, name, payload, discriminant } => {
                let p = match payload {
                    EnumVariantPayload::Unit => String::new(),
                    EnumVariantPayload::Tuple(ts) => list(" (", ts, |t| self.ty(t)) + ")",
                    EnumVariantPayload::Record(fs) => list(" {", fs, |f| format!("{}: {}", f.name, self.ty(&f.value))) + "}",
                };
                let v = discriminant.as_ref().map(|v| format!(" = {}", self.expr(v))).unwrap_or_default();
                format!("{}{}({name}{p}{v})", docs(d), attrs(a))
            }
            E::StaticDecl { docs: d, attrs: a, is_const, name, ty, init, .. } => format!(
                "{}{}({} {name}{} = {})",
                docs(d),
                attrs(a),
                if *is_const { "static const" } else { "static let" },
                self.opt_type(ty),
                self.expr(init)
            ),
            E::Use { path, name, alias, public, .. } => {
                let mut p = path.join("::");
                if !p.is_empty() {
                    p += "::";
                }
                let alias = alias.as_ref().map(|a| format!(" as {a}")).unwrap_or_default();
                format!("{}(use {p}{name}{alias})", if *public { "pub " } else { "" })
            }
            E::Module(name, _) => format!("(mod {name})"),
            E::ExternBlock { library, declarations } => {
                list(&format!("(extern {}", quoted(library)), declarations, |f| {
                    format!(
                        "{}(function {} {}{}{})",
                        attrs(&f.attrs),
                        f.name,
                        self.params(&f.args),
                        if f.variadic { " variadic " } else { " " },
                        self.returns(&f.returns)
                    )
                }) + ")"
            }
            E::ExternStruct(s) => {
                list(&format!("(extern struct {}", s.name), &s.fields, |(n, t)| format!("{n}: {}", self.ty(t))) + ")"
            }
            E::AttrDecl { docs: d, name, type_params: tp, args, returns, where_constraints, body } => format!(
                "{}(attr {name}{} {} {}{}{})",
                docs(d),
                type_params(tp),
                self.params(args),
                self.returns(returns),
                self.constraints(where_constraints),
                self.block(body)
            ),
            E::DeriveDecl { docs: d, name, args, returns, helpers, body } => format!(
                "{}(derive {name} {} {}{} {})",
                docs(d),
                self.params(args),
                self.returns(returns),
                list("[", helpers, |h| h.to_string()) + "]",
                self.block(body)
            ),
            E::FnMacroDecl { docs: d, name, args, returns, body } => {
                format!("{}(macro {name} {} {}{})", docs(d), self.params(args), self.returns(returns), self.block(body))
            }
            E::TestCase { name, body } => format!("(test {} {})", self.expr(name), self.block(body)),
            E::Fragment(v) if v.iter().all(|u| matches!(&*u.1, E::Use { .. })) => {
                v.iter().map(|u| self.item(u)).collect::<Vec<_>>().join(" ")
            }
            e @ (E::Default(_) | E::Program(_) | E::Argument { .. } | E::Branch(..) | E::Forall { .. }) => {
                format!("??item {e:?}")
            }
            _ => self.stmt(x),
        }
    }
}

fn main() {
    let dir = std::env::args().nth(1).expect("usage: dump_ast OUT_DIR < LIST");
    // The tree is as deep as the source nests.
    let run = move || {
        for (i, file) in std::io::stdin().lock().lines().map_while(Result::ok).enumerate() {
            let Ok(src) = std::fs::read_to_string(&file) else { continue };
            let text = match Pratt::default().parse(&src) {
                Err(e) => {
                    let at = e.labels().first().map(|l| l.range().start).unwrap_or(0);
                    format!("ERROR {at} {}\n", e.message())
                }
                Ok(tree) => {
                    let E::Program(items) = &*tree.1 else { continue };
                    let d = Dump { src: &src };
                    items.iter().map(|x| d.item(x) + "\n").collect()
                }
            };
            std::fs::write(format!("{dir}/{i}"), text).expect("write a dump");
        }
    };
    std::thread::Builder::new().stack_size(1 << 30).spawn(run).unwrap().join().unwrap();
}

//! AST + checker facts to HIR ([`build_module`]).
//!
//! Runs after `check_program` on the same AST. Types come from the
//! [`TypedSidecar`] (by span, then by [`NodeId`]); layouts from
//! [`crate::layout::of`]. Sugar is removed here:
//!
//! - `e?` is a `Match` whose miss arm returns the `None` / `Err`.
//! - `a ?? b` is a `Match` with `b` in the miss arm.
//! - `x op= e` and `x++` are `Assign` of a `Bin`.
//! - `while c { b }` is `Loop { if c { b } else { break } }`;
//!   `while let` and `if let` are `Match`.
//! - `raise e` is `Return(Make Err e)`, and in a Result-mode function a bare
//!   `return v` is `Return(Make Ok v)`.
//!
//! A construct the builder does not cover yet becomes
//! [`HirKind::Unsupported`]; [`super::check::problems`] reports them.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use parser::ast::{
    AdjustOp, AssignOp, Contract, ContractKind, EnumConstructPayload, Expression, LetPattern, MatchArm,
    Output, Pattern, PatternOutput,
    PatternPayload,
};

use crate::layout::{self, Layout};
use super::{
    BinOp, BodyKind, Builtin, Callee, HirArm, HirBody, HirExpr, HirFlags, HirId, HirKind,
    HirLocal, HirModule, HirPat, HirPatFields, IndexKind, Lit, LocalId, LocalKind, MakeKind, Span,
    UnOp,
};
use crate::typechecking::class_facts::{ClassFacts, InvCmp, InvExpr};
use crate::typechecking::infer::{Checker, ForInKind, TypedSidecar};
use crate::typechecking::def_id::{DefId, DefKind};
use crate::typechecking::ty::{
    self as coil_ty, Ty, is_option_ty, option_inner, result_ok_err, result_ty, strip_readonly,
};

/// Build HIR for every body in `ast` (a checked module's `Program`).
/// `module` is the namespace path codegen compiles it under (`""` for the
/// entry file); it prefixes body names and finds the checker's schemes.
pub fn build_module<'a>(checker: &Checker, sidecar: &TypedSidecar, module_path: &str, ast: &'a Output<'a>) -> HirModule {
    let mut module = HirModule::default();
    let mut invariants = HashMap::default();
    class_invariants(ast, &mut invariants);
    let mut cx = Cx {
        checker,
        sidecar,
        module: &mut module,
        invariants,
        entry: module_path.is_empty(),
        module_path: module_path.to_string(),
    };
    let mut top = BodyBuilder::new(&join(module_path, "<top>"), BodyKind::TopLevel, span_of(ast));
    let mut top_stmts = Vec::new();
    cx.items(ast, module_path, &mut top, &mut top_stmts);
    if !top_stmts.is_empty() {
        let root = top.push(
            HirKind::Block {
                stmts: top_stmts,
                tail: None,
            },
            None,
            span_of(ast),
            None,
        );
        let root = cx.free_out_cells(&mut top, root, span_of(ast));
        top.body.root = Some(root);
        let body = top.finish(checker);
        module.bodies.insert(0, body);
        // Lambdas and trait instance methods name their body by index;
        // the top body now comes first.
        for index in module.instance_fns.values_mut().chain(module.default_fns.values_mut()) {
            *index += 1;
        }
        for body in &mut module.bodies {
            for expr in &mut body.exprs {
                if let HirKind::Lambda { body } = &mut expr.kind {
                    *body += 1;
                }
            }
        }
    }
    relay_capture_types(&mut module);
    if module_path.is_empty() {
        proved_bounds(&mut module);
    }
    module
}

/// Type each lambda's capture that has no type of its own from the local
/// it captures, enclosing lambdas first. A capture is typed by its reads,
/// or, one the lambda only calls, by the local it captures when the
/// lambda is built; a lambda that only relays a capture to a lambda inside
/// it has none yet then, so that inner capture stays untyped until its
/// enclosing lambda's capture is typed (#2671).
fn relay_capture_types(module: &mut HirModule) {
    let edges: Vec<(usize, usize)> = module
        .bodies
        .iter()
        .enumerate()
        .flat_map(|(parent, body)| {
            body.exprs.iter().filter_map(move |e| match e.kind {
                HirKind::Lambda { body } => Some((parent, body)),
                _ => None,
            })
        })
        .collect();
    loop {
        let mut changed = false;
        for &(parent, child) in &edges {
            for (outer, inner) in module.bodies[child].captures.clone() {
                if module.bodies[child].local(inner).ty.is_some() {
                    continue;
                }
                let Some(ty) = module.bodies[parent].local(outer).ty.clone() else { continue };
                let body = &mut module.bodies[child];
                for e in &mut body.exprs {
                    if matches!(e.kind, HirKind::Local(l) if l == inner) && e.ty.is_none() {
                        e.ty = Some(ty.clone());
                    }
                }
                body.locals[inner.0 as usize].ty = Some(ty);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
}

/// Mark the `Vec` and array indexes `coil verify` proved in bounds, when it
/// proved the whole module and `requires` (which those proofs assume) are
/// still checked.
fn proved_bounds(module: &mut HirModule) {
    if !super::contract_level().checks_requires() {
        return;
    }
    crate::verify::proof::with_proof(|proof| {
        let Some(proof) = proof.filter(|p| p.complete && !p.bounds.is_empty()) else { return };
        for body in &mut module.bodies {
            let name = body.name.clone();
            for i in 0..body.exprs.len() {
                let HirKind::Index { base, .. } = body.exprs[i].kind else { continue };
                let (start, end) = body.exprs[i].span;
                if !proof.bounds.contains(&(name.clone(), start, end, String::new())) {
                    continue;
                }
                let vec = body.exprs[base.0 as usize].ty.as_ref().is_some_and(|t| {
                    matches!(
                        crate::typechecking::ty::strip_readonly(t),
                        Ty::Array { .. }
                    ) || matches!(t, Ty::App(head, _) if matches!(head.as_ref(), Ty::Con(n) if n == "Vec" || n.ends_with("::Vec")))
                });
                if vec {
                    body.exprs[i].flags.insert(HirFlags::IN_BOUNDS);
                }
            }
        }
    });
}

/// `#[inline]` / `#[inline(always)]` / `#[inline(never)]` / `#[cold]` /
/// `#[hot]` on a function.
fn opt_hints(attrs: &[parser::ast::Attribute<'_>]) -> super::OptHints {
    use parser::ast::AttrArgs;
    let has = |name: &str| attrs.iter().any(|a| a.name == name);
    let inline = |arg: Option<&str>| {
        attrs.iter().any(|a| {
            a.name == "inline"
                && match (&a.args, arg) {
                    (AttrArgs::Empty, None) => true,
                    (AttrArgs::Idents(ids), Some(arg)) => ids.as_slice() == [arg],
                    _ => false,
                }
        })
    };
    super::OptHints { inline: inline(None), always: inline(Some("always")), never: inline(Some("never")), cold: has("cold"), hot: has("hot") }
}

/// `#[noescape(a, b)]` / `#[fresh]` on a function.
fn stated_escape(attrs: &[parser::ast::Attribute<'_>], span: super::Span) -> Option<super::StatedEscape> {
    use parser::ast::{AttrArgs, AttrLit};
    let mut out = super::StatedEscape { span, ..Default::default() };
    let mut any = false;
    for attr in attrs {
        match attr.name {
            "fresh" => {
                any = true;
                out.fresh = true;
            }
            "noescape" => {
                any = true;
                match &attr.args {
                    AttrArgs::Idents(names) => out.noescape.extend(names.iter().map(|n| n.to_string())),
                    AttrArgs::KeyValues(kvs) => out.noescape.extend(kvs.iter().filter_map(|(k, v)| match v {
                        AttrLit::String(n) if k.is_empty() => Some(n.to_string()),
                        _ => None,
                    })),
                    _ => {}
                }
            }
            _ => {}
        }
    }
    any.then_some(out)
}

fn declared_effects(e: &parser::ast::EffectDecl<'_>) -> super::DeclaredEffects {
    super::DeclaredEffects {
        names: e.uses.iter().map(|n| n.to_string()).collect(),
        text: e.to_string(),
        span: (e.span.start, e.span.end),
    }
}

fn span_of(node: &Output<'_>) -> Span {
    (node.0.start, node.0.end)
}

struct Cx<'c, 'm, 'ast> {
    checker: &'c Checker,
    sidecar: &'c TypedSidecar,
    module: &'m mut HirModule,
    /// Each class's `invariant` clauses, by class name.
    invariants: HashMap<String, Vec<&'ast Contract<'ast>>>,
    /// The entry module, which `coil verify`'s proof is about.
    entry: bool,
    /// The module's path, which keys its arena regions
    /// ([`Checker::arena_regions`]).
    module_path: String,
}

/// Collect the `invariant` clauses of every class in `node`.
fn class_invariants<'a>(node: &'a Output<'a>, out: &mut HashMap<String, Vec<&'a Contract<'a>>>) {
    match node.1.as_ref() {
        Expression::Class { name, invariants, .. } => {
            if !invariants.is_empty() {
                out.insert(name.to_string(), invariants.iter().collect());
            }
        }
        Expression::Program(items) | Expression::Block(items) | Expression::Fragment(items) => {
            for item in items {
                class_invariants(item, out);
            }
        }
        Expression::Expr(inner) | Expression::Statement(inner) | Expression::Group(inner) | Expression::Module(_, inner) => {
            class_invariants(inner, out)
        }
        _ => {}
    }
}

/// One body under construction, plus its lexical scopes.
struct BodyBuilder {
    body: HirBody,
    scopes: Vec<HashMap<String, LocalId>>,
    /// Enclosing body's scopes, for lambda captures (innermost last).
    outer: Vec<HashMap<String, LocalId>>,
    /// Result-mode with an `Ok` payload that is itself a `Result`: a
    /// returned `Result::Ok(..)` is the payload, so it is wrapped too.
    ok_is_result: bool,
    /// The function's and its generic class's type parameter names.
    type_params: Vec<String>,
    /// `old(e)` calls in the `ensures` clauses (by node address) and the
    /// local that holds `e` from entry.
    olds: HashMap<usize, LocalId>,
    /// Values written `mut e`: a `let` or `for` binding from one borrows.
    mut_marks: HashSet<HirId>,
    /// What `symbol::fn_key()` hashes in this body: its qualified name and,
    /// for a named function, its arity (overloads differ by arity). `None`
    /// for top-level code and static initializers.
    key_name: Option<String>,
    /// Inside a generic function or a generic class's method (or a lambda
    /// in one): `fn_key()` depends on the instance's types.
    generic: bool,
    /// The cells of its `ffi::out()` calls and their sizes in bytes
    /// ([`Builder::out_cell`]), freed when the body returns.
    out_cells: Vec<(LocalId, i64)>,
}

impl BodyBuilder {
    fn new(name: &str, kind: BodyKind, span: Span) -> Self {
        Self {
            body: HirBody {
                name: name.to_string(),
                kind,
                span,
                params: Vec::new(),
                ret: None,
                ret_layout: Layout::Word,
                result_mode: false,
                is_coro: false,
                is_generic: false,
                pinned_param: false,
                captures: Vec::new(),
                declared: None,
                stated_escape: None,
                hints: Default::default(),
                realtime: false,
                no_alloc: false,
                contract_spans: Vec::new(),
                locals: Vec::new(),
                exprs: Vec::new(),
                root: None,
                aliased_fn_values: Vec::new(),
                fn_key_sites: Vec::new(),
                stray_muts: Vec::new(),
                inline_scopes: Vec::new(),
            },
            scopes: vec![HashMap::default()],
            outer: Vec::new(),
            ok_is_result: false,
            type_params: Vec::new(),
            olds: HashMap::default(),
            mut_marks: HashSet::default(),
            key_name: None,
            generic: false,
            out_cells: Vec::new(),
        }
    }

    fn push(
        &mut self,
        kind: HirKind,
        ty: Option<Ty>,
        span: Span,
        node: Option<crate::typechecking::id::NodeId>,
    ) -> HirId {
        let id = HirId(self.body.exprs.len() as u32);
        self.body.exprs.push(HirExpr {
            kind,
            ty,
            layout: Layout::Word,
            span,
            node,
            flags: HirFlags::default(),
            scope: 0,
            src: None,
        });
        id
    }

    fn local(&mut self, name: &str, ty: Option<Ty>, kind: LocalKind) -> LocalId {
        let id = LocalId(self.body.locals.len() as u32);
        self.body.locals.push(HirLocal {
            name: name.to_string(),
            ty,
            kind,
            captured: false,
            borrow: false,
        });
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), id);
        }
        id
    }

    fn temp(&mut self, name: &str, ty: Option<Ty>) -> LocalId {
        self.body.temp_named(name.to_string(), ty)
    }

    fn lookup(&mut self, name: &str) -> Option<LocalId> {
        for scope in self.scopes.iter().rev() {
            if let Some(id) = scope.get(name) {
                return Some(*id);
            }
        }
        // A name of an enclosing body: capture it.
        for scope in self.outer.iter().rev() {
            if let Some(outer_id) = scope.get(name).copied() {
                let inner = LocalId(self.body.locals.len() as u32);
                self.body.locals.push(HirLocal {
                    name: name.to_string(),
                    ty: None,
                    kind: LocalKind::Capture,
                    captured: false,
                    borrow: false,
                });
                self.body.captures.push((outer_id, inner));
                self.scopes[0].insert(name.to_string(), inner);
                return Some(inner);
            }
        }
        None
    }

    fn finish(mut self, checker: &Checker) -> HirBody {
        runtime_types(&mut self.body, checker);
        // `let x = mut place` and `for mut x in xs` bind borrows.
        if !self.mut_marks.is_empty() {
            let mut borrows = Vec::new();
            for e in &self.body.exprs {
                match &e.kind {
                    HirKind::Let { local, init: Some(v) } if self.mut_marks.contains(v) => borrows.push(*local),
                    HirKind::ForIn { pat, iterable, .. } if self.mut_marks.contains(iterable) => pat.for_each_bind(&mut |l| borrows.push(l)),
                    _ => {}
                }
            }
            let mut consumed: HashSet<HirId> = HashSet::default();
            for e in &self.body.exprs {
                match &e.kind {
                    HirKind::Let { init: Some(v), .. } if self.mut_marks.contains(v) => {
                        consumed.insert(*v);
                    }
                    HirKind::ForIn { iterable, .. } if self.mut_marks.contains(iterable) => {
                        consumed.insert(*iterable);
                    }
                    // `f(mut place)` of an extern's `mut S` parameter: C
                    // writes the struct back into that record (#3272).
                    HirKind::Call { callee: Callee::Named { name, .. }, args } if checker.is_extern_fn(name) || checker.is_imported_extern_with_mut(name) => {
                        for (i, &a) in args.iter().enumerate() {
                            if self.mut_marks.contains(&a) && checker.is_extern_mut_param(name, i) {
                                consumed.insert(a);
                            }
                        }
                    }
                    // `new View(mut place, …)`: the checker matched each
                    // `mut` argument with a view class's `mut` field.
                    HirKind::Make { args, .. } => {
                        for &a in args {
                            let v = match &self.body.exprs[a.0 as usize].kind {
                                HirKind::Named { value, .. } => *value,
                                _ => a,
                            };
                            if self.mut_marks.contains(&v) {
                                consumed.insert(v);
                            }
                        }
                    }
                    _ => {}
                }
            }
            // E0150: a `mut` nothing binds, as in `new Holder(mut n)`.
            let mut stray: Vec<(Span, Option<String>)> = self
                .mut_marks
                .iter()
                .filter(|v| !consumed.contains(v))
                .map(|v| (self.body.exprs[v.0 as usize].span, None))
                .collect();
            for l in borrows {
                let local = &mut self.body.locals[l.0 as usize];
                local.borrow = true;
                // E0150: a borrow of a scalar binds a copy.
                if let Some(ty) = &local.ty
                    && matches!(
                        crate::typechecking::ty::strip_readonly(ty),
                        Ty::Con(n) if crate::typechecking::ty::BuiltinScalar::named(n).is_some_and(|s| s.word)
                    )
                {
                    let ty = ty.to_string();
                    let at = self.body.exprs.iter().find_map(|e| match &e.kind {
                        HirKind::Let { local: x, init: Some(v) } if *x == l => Some(self.body.exprs[v.0 as usize].span),
                        HirKind::ForIn { iterable, .. } if consumed.contains(iterable) => {
                            let mut binds = Vec::new();
                            if let HirKind::ForIn { pat, .. } = &e.kind {
                                pat.for_each_bind(&mut |l| binds.push(l));
                            }
                            binds.contains(&l).then(|| self.body.exprs[iterable.0 as usize].span)
                        }
                        _ => None,
                    });
                    if let Some(at) = at {
                        stray.push((at, Some(ty)));
                    }
                }
            }
            stray.sort_by_key(|(s, _)| (s.0, s.1));
            self.body.stray_muts = stray;
        }
        self.body
    }
}

/// `let g = wrap; g(2.5)` for a generic `wrap` with a type parameter nested
/// in its signature: each call through `g` becomes a call of `wrap` by name,
/// which reaches the mono clone for its argument types (#916). The let
/// generalizes `g`, so it holds a `PolyFn` whose shared body would hand back
/// an `Option` around a boxed `T`. Only when `g` is never assigned and every
/// read of it is a call's callee.
fn alias_generic_fn_calls(body: &mut HirBody, checker: &Checker) {
    let mut aliases: HashMap<LocalId, HirId> = HashMap::default();
    for e in &body.exprs {
        if let HirKind::Let { local, init: Some(init) } = &e.kind
            && let HirKind::Global { name, .. } = &body.expr(*init).kind
            && checker.generic_fn_value_nested(name)
            && matches!(body.local(*local).kind, LocalKind::Let)
        {
            aliases.insert(*local, *init);
        }
    }
    if aliases.is_empty() {
        return;
    }
    let mut callees: HashMap<HirId, LocalId> = HashMap::default();
    for e in &body.exprs {
        if let HirKind::Call { callee: Callee::Value(f), .. } = &e.kind
            && let HirKind::Local(l) = body.expr(*f).kind
        {
            callees.insert(*f, l);
        }
    }
    for (i, e) in body.exprs.iter().enumerate() {
        match &e.kind {
            HirKind::Local(l) if aliases.contains_key(l) && !callees.contains_key(&HirId(i as u32)) => {
                aliases.remove(l);
            }
            HirKind::Assign { place, .. } => {
                if let HirKind::Local(l) = body.expr(*place).kind {
                    aliases.remove(&l);
                }
            }
            _ => {}
        }
    }
    if aliases.is_empty() {
        return;
    }
    for i in 0..body.exprs.len() {
        let HirKind::Call { callee: Callee::Value(f), args } = &body.exprs[i].kind else {
            continue;
        };
        let Some(global) = callees.get(f).and_then(|l| aliases.get(l)) else {
            continue;
        };
        let HirKind::Global { name, def } = &body.exprs[global.0 as usize].kind else {
            continue;
        };
        body.exprs[i].kind = HirKind::Call {
            callee: Callee::Named { name: name.clone(), def: *def, overload: None },
            args: args.clone(),
        };
    }
    body.aliased_fn_values.extend(aliases.into_values());
}

/// Peel `Expr` / `Group` / `Statement` / one-item `Fragment` wrappers.
fn peel<'a, 'e>(node: &'a Output<'e>) -> &'a Output<'e> {
    match node.1.as_ref() {
        Expression::Expr(inner) | Expression::Group(inner) | Expression::Statement(inner) => {
            peel(inner)
        }
        Expression::Fragment(items) if items.len() == 1 => peel(&items[0]),
        _ => node,
    }
}

fn is_result_construct(node: &Output<'_>, ok_is_result: bool) -> bool {
    match peel(node).1.as_ref() {
        Expression::Construct {
            enum_name,
            variant_name,
            ..
        } => {
            (*enum_name == common::BUILTIN_RESULT_ENUM || enum_name.ends_with("::Result"))
                && (*variant_name == "Err" || (*variant_name == "Ok" && !ok_is_result))
        }
        Expression::Call { name, .. } => {
            matches!(peel(name).1.as_ref(), Expression::Identifier(n) if *n == "Err" || (*n == "Ok" && !ok_is_result))
        }
        _ => false,
    }
}

impl<'c, 'm, 'ast> Cx<'c, 'm, 'ast> {
    // ----- facts -------------------------------------------------------

    fn ty_of(&self, node: &Output<'_>) -> Option<Ty> {
        self.sidecar
            .ty_at_span(node.0.start, node.0.end)
            .cloned()
            .or_else(|| {
                let id = self.checker.id_table().id_of_output(node)?;
                self.sidecar.ty(id).cloned().or_else(|| self.checker.lookup_at(id))
            })
    }

    fn node_id(&self, node: &Output<'_>) -> Option<crate::typechecking::id::NodeId> {
        self.checker.id_table().id_of_output(node)
    }

    /// Push a node built from `node`, stamping its type, layout and flags.
    fn emit(&self, b: &mut BodyBuilder, node: &Output<'_>, kind: HirKind) -> HirId {
        let ty = self.ty_of(node);
        self.emit_ty(b, node, kind, ty)
    }

    fn emit_ty(&self, b: &mut BodyBuilder, node: &Output<'_>, kind: HirKind, ty: Option<Ty>) -> HirId {
        let id = self.node_id(node);
        let hir = b.push(kind, ty, span_of(node), id);
        self.stamp(b, hir);
        if let Some(id) = id {
            let flags = &mut b.body.exprs[hir.0 as usize].flags;
            if self.sidecar.is_in_bounds_index(id) {
                flags.insert(HirFlags::IN_BOUNDS);
            }
            if self.sidecar.is_nonneg_expr(id) {
                flags.insert(HirFlags::NONNEG);
            }
        }
        hir
    }

    /// Push a desugaring node with no AST node of its own.
    fn synth(&self, b: &mut BodyBuilder, span: Span, kind: HirKind, ty: Option<Ty>) -> HirId {
        let hir = b.push(kind, ty, span, None);
        self.stamp(b, hir);
        hir
    }

    fn stamp(&self, b: &mut BodyBuilder, hir: HirId) {
        let expr = &mut b.body.exprs[hir.0 as usize];
        if let Some(ty) = &expr.ty {
            expr.layout = layout::of_resolved(self.checker, ty);
        }
    }

    /// Give an untyped node (an assignment place) `from`'s type.
    fn fill_ty(&self, b: &mut BodyBuilder, id: HirId, from: HirId) {
        if b.body.exprs[id.0 as usize].ty.is_none() {
            b.body.exprs[id.0 as usize].ty = self.ty_at(b, from);
            self.stamp(b, id);
        }
    }

    /// The element type an `index` node reads, from its base's type.
    fn element_ty(&self, b: &BodyBuilder, id: HirId) -> Option<Ty> {
        let HirKind::Index { base, .. } = b.body.exprs[id.0 as usize].kind else {
            return None;
        };
        let base_ty = self.ty_at(b, base)?;
        match strip_readonly(&crate::typechecking::subst::apply_ty_prune(self.checker.subst(), &base_ty)) {
            Ty::Array { element, .. } => Some(element.as_ref().clone()),
            Ty::App(head, args) if matches!(head.as_ref(), Ty::Con(n) if n == common::BUILTIN_VEC_TYPE) => args.first().cloned(),
            _ => None,
        }
    }

    fn ty_at(&self, b: &BodyBuilder, id: HirId) -> Option<Ty> {
        b.body.exprs[id.0 as usize].ty.clone()
    }

    /// Whether `id` is a `()` value.
    fn unit_at(&self, b: &BodyBuilder, id: HirId) -> bool {
        self.ty_at(b, id)
            .is_some_and(|t| layout::is_unit(&crate::typechecking::subst::apply_ty_prune(self.checker.subst(), &t)))
    }

    fn unsupported(&self, b: &mut BodyBuilder, node: &Output<'_>, what: &'static str) -> HirId {
        self.emit(b, node, HirKind::Unsupported(what))
    }

    // ----- items -------------------------------------------------------

    /// Walk module-level items, building one body per function; top-level
    /// statements go to `stmts` of the `<top>` body.
    fn items(&mut self, node: &Output<'_>, prefix: &str, top: &mut BodyBuilder, stmts: &mut Vec<HirId>) {
        match node.1.as_ref() {
            Expression::Fragment(items)
                if matches!(
                    items.first().map(|i| i.1.as_ref()),
                    Some(Expression::Variable(..) | Expression::Constant(..))
                ) =>
            {
                let id = self.expr(top, node);
                stmts.push(id);
            }
            Expression::Program(items) | Expression::Block(items) | Expression::Fragment(items) => {
                for item in items {
                    self.items(item, prefix, top, stmts);
                }
            }
            Expression::Expr(inner) | Expression::Statement(inner) | Expression::Group(inner) => {
                self.items(inner, prefix, top, stmts)
            }
            Expression::Module(name, body) => {
                let prefix = join(prefix, name);
                self.items(body, &prefix, top, stmts);
            }
            Expression::Function { name, .. } => {
                let full = join(prefix, name);
                let keys = vec![full.clone(), name.to_string()];
                self.function(node, &full, BodyKind::Function, None, &keys, &[]);
            }
            Expression::Method(_, inner) => self.items(inner, prefix, top, stmts),
            Expression::Implementation { owner, methods, .. } => {
                for method in methods {
                    let Some(m) = fn_name(method) else { continue };
                    let full = join(&join(prefix, owner), m);
                    let keys = vec![full.clone(), format!("{owner}::{m}")];
                    let public = matches!(method.1.as_ref(), Expression::Method(parser::ast::Visibility::Public, _));
                    let invariants = match self.invariants.get(*owner) {
                        Some(inv) if public && m != "drop" => inv.clone(),
                        _ => Vec::new(),
                    };
                    self.function(fn_node(method), &full, BodyKind::Method, Some(owner), &keys, &invariants);
                }
            }
            Expression::TypeClassImpl {
                class,
                args,
                methods,
                ..
            } => {
                let owner = args
                    .first()
                    .map(|a| a.1.to_string())
                    .unwrap_or_default();
                let span = node.0.into_range();
                let generics = self.checker.generics();
                // A package trait's instances are keyed by its path.
                let class = self.checker.impl_trait_key(class);
                let instance = generics
                    .class_instances_at(class, &span)
                    .map(|(_, inst)| inst)
                    .next()
                    .or_else(|| {
                        // Derive-generated impls carry a synthetic span.
                        let mut by_head = generics.class_instances(class).map(|(_, inst)| inst).filter(|inst| {
                            inst.args.first().is_some_and(|a| head_name(a) == head_str(&owner))
                        });
                        let first = by_head.next();
                        if by_head.next().is_some() { None } else { first }
                    });
                let path = join(prefix, &format!("{class} for {owner}"));
                for method in methods {
                    let Some(m) = fn_name(method) else { continue };
                    let mut keys = Vec::new();
                    if let Some(fqn) = instance.and_then(|i| i.method_fqns.get(m)) {
                        keys.push(fqn.clone());
                    }
                    let full = join(&path, m);
                    self.function(fn_node(method), &full, BodyKind::Method, None, &keys, &[]);
                    if let Some(fqn) = keys.pop() {
                        let index = self.module.bodies.len() - 1;
                        self.module.instance_fns.insert(fqn, index);
                    }
                }
            }
            Expression::TypeClass { name, methods, .. } => {
                for method in methods {
                    if let Expression::Function { name: m, effects, .. } = fn_node(method).1.as_ref() {
                        self.module.trait_effects.push(super::TraitEffects {
                            trait_name: name.to_string(),
                            method: m.to_string(),
                            declared: effects.as_ref().map(declared_effects),
                        });
                    }
                }
                // Default method bodies.
                for method in methods {
                    let Some(m) = fn_name(method) else { continue };
                    let keys = vec![crate::typechecking::generics::Generics::default_method_fqn(name, m)];
                    let full = join(&join(prefix, name), m);
                    self.function(fn_node(method), &full, BodyKind::Method, None, &keys, &[]);
                    let has_default = self
                        .checker
                        .generics()
                        .typeclass(name)
                        .is_some_and(|t| t.methods.iter().any(|d| d.name == m && d.has_default));
                    if has_default && let Some(key) = keys.into_iter().next() {
                        self.module.default_fns.insert(key, self.module.bodies.len() - 1);
                    }
                }
            }
            Expression::TestCase { name, body } => {
                let label = match peel(name).1.as_ref() {
                    Expression::String(s) => format!("test {s:?}"),
                    _ => "test".to_string(),
                };
                let mut tb = BodyBuilder::new(&label, BodyKind::Test, span_of(node));
                tb.key_name = Some(join(prefix, &label));
                tb.body.result_mode = true;
                tb.body.ret = Some(result_ty(coil_ty::unit(), coil_ty::string()));
                let root = self.expr(&mut tb, body);
                self.implicit_ok_return(&mut tb, root);
                let root = self.free_out_cells(&mut tb, root, span_of(node));
                tb.body.root = Some(root);
                let mut body = tb.finish(self.checker);
                alias_generic_fn_calls(&mut body, self.checker);
                self.module.bodies.push(body);
            }
            Expression::Class { name: class, fields, .. } => {
                for field in fields {
                    if let Expression::Field {
                        modifier: parser::ast::FieldModifier::Static,
                        init: Some(init),
                        name,
                        ..
                    } = field.1.as_ref()
                    {
                        let full = join(&join(prefix, class), &name.1.to_string());
                        self.static_init(&full, init);
                    }
                }
            }
            // Declarations with no body.
            Expression::EnumDecl { .. }
            | Expression::TypeAlias { .. }
            | Expression::Use { .. }
            | Expression::ExternBlock { .. }
            | Expression::ExternStruct(_)
            | Expression::AttrDecl { .. }
            | Expression::DeriveDecl { .. }
            | Expression::FnMacroDecl { .. }
            | Expression::Noop(_) => {}
            _ => {
                let id = self.expr(top, node);
                stmts.push(id);
            }
        }
    }

    /// A static's initializer as its own body, keyed by the initializer's
    /// span: it returns the value the setup region stores.
    fn static_init(&mut self, name: &str, init: &Output<'_>) {
        let mut b = BodyBuilder::new(&format!("{name}$init"), BodyKind::Static, span_of(init));
        let ty = self.ty_of(init);
        b.body.ret_layout = ty
            .as_ref()
            .map_or(Layout::Word, |ty| layout::of_resolved(self.checker, ty));
        b.body.ret = ty;
        let value = self.expr(&mut b, init);
        let root = b.push(HirKind::Return(Some(value)), Some(coil_ty::never()), span_of(init), None);
        let root = self.free_out_cells(&mut b, root, span_of(init));
        b.body.root = Some(root);
        self.module.bodies.push(b.finish(self.checker));
    }

    /// Build one function body. `owner` is set for inherent methods, whose
    /// `self` is implicit; `keys` are the checker's names for its scheme.
    /// `invariants` are the owning class's clauses, checked on every return
    /// like an `ensures` (a `pub` instance method's).
    fn function(
        &mut self,
        node: &Output<'_>,
        full: &str,
        kind: BodyKind,
        owner: Option<&str>,
        keys: &[String],
        invariants: &[&Contract<'_>],
    ) {
        let Expression::Function {
            attrs,
            is_coro,
            is_static,
            type_params,
            args,
            returns,
            effects,
            contracts,
            body,
            ..
        } = node.1.as_ref()
        else {
            return;
        };
        // A signature without a body (trait declaration, `fn f();`).
        let Some(body) = body else { return };
        let mut b = BodyBuilder::new(full, kind, span_of(node));
        b.key_name = Some(format!("{full}/{}", Self::arg_items(args).len()));
        b.body.is_coro = *is_coro;
        b.body.declared = effects.as_ref().map(declared_effects);
        b.body.stated_escape = stated_escape(attrs, span_of(node));
        b.body.hints = opt_hints(attrs);
        b.body.realtime = attrs.iter().any(|a| a.name == "realtime") && !is_coro;
        b.body.no_alloc = attrs.iter().any(|a| a.name == "no_alloc") && !is_coro;
        b.body.contract_spans = contracts.iter().map(|c| (c.span.start, c.span.end)).collect();
        b.body.is_generic = !type_params.is_empty();
        // A trait's default method body has only the trait method's scheme.
        let default_sig = keys.first().and_then(|k| k.split_once("__default__")).and_then(|(class, m)| {
            let mut ty = &self.checker.typeclass_method_scheme(class, m)?.ty;
            let mut params = Vec::new();
            while let Ty::Fun(p, r) = ty {
                params.push(p.as_ref().clone());
                ty = r;
            }
            Some((params, ty.clone()))
        });
        // Only the declared parameters peel off the curried scheme: a
        // function returning a function keeps that type as its result.
        let arity = Self::arg_items(args).len() + usize::from(owner.is_some() && !is_static);
        let span = span_of(node);
        let sig = keys.iter().find_map(|k| self.checker.fn_signature(k, span, arity));
        let ret = sig
            .as_ref()
            .map(|(_, ret)| ret.clone())
            .or_else(|| default_sig.as_ref().map(|(_, ret)| ret.clone()));
        b.body.ret_layout = ret
            .as_ref()
            .map_or(Layout::Word, |ty| layout::of_resolved(self.checker, ty));
        b.body.ret = ret;
        // Inherent methods take their result mode from the bare method name,
        // as `Compiler::compile_function_decl_into` reads it.
        let bare = full.rsplit("::").next().unwrap_or(full).to_string();
        let mode_keys = if owner.is_some() { std::slice::from_ref(&bare) } else { keys };
        b.body.result_mode = mode_keys.iter().any(|k| self.checker.fn_is_result_mode(k));
        b.ok_is_result = mode_keys.iter().any(|k| self.checker.fn_result_ok_is_result(k));
        if let Some(owner) = owner
            && !is_static
        {
            let id = b.local("self", Some(Ty::Con(owner.to_string())), LocalKind::Param);
            b.body.params.push(id);
        }
        b.type_params = type_params.iter().map(|p| p.name.to_string()).collect();
        if let Some(owner) = owner
            && let Some(params) = self.checker.type_ctor_params(owner)
        {
            b.type_params.extend(params.iter().cloned());
        }
        b.generic = !b.type_params.is_empty();
        let param_tys = sig.map(|(params, _)| params).or_else(|| default_sig.map(|(params, _)| params));
        // A generic enum's `self` is the scheme's `E<T>` (`Option<T>`), so a
        // clone at `T = string` holds it in that type's own layout.
        if let Some(owner) = owner
            && !is_static
            && self.checker.enum_variants(owner).is_some()
            && let Some(self_ty) = param_tys.as_ref().and_then(|tys| tys.first())
            && matches!(self_ty, Ty::App(head, _) if matches!(head.as_ref(), Ty::Con(n) if n == owner))
            && let Some(&this) = b.body.params.first()
        {
            b.body.locals[this.0 as usize].ty = Some(self_ty.clone());
        }
        self.params(&mut b, args, param_tys.as_deref());
        if Self::pinned(&b, returns.as_ref(), b.body.ret.as_ref()) {
            b.body.pinned_param = true;
        }
        let level = super::contract_level();
        let requires: Vec<HirId> = contracts
            .iter()
            .filter(|c| c.kind == ContractKind::Requires && level.checks_requires())
            .map(|c| self.contract_check(&mut b, c, full))
            .collect();
        let mut ensures: Vec<&Contract<'_>> = contracts
            .iter()
            .filter(|c| {
                c.kind == ContractKind::Ensures
                    && !is_coro
                    && (level.checks_ensures() || level.checks_requires() && crate::typechecking::class_facts::is_result_floor(&c.expr))
            })
            .collect();
        // A readonly class whose clauses every `new` checks ([`Self::checked_new`])
        // holds them for good: its fields never change, so a method's return
        // has nothing to re-check (and the check would keep `len` / `get`
        // from inlining at `--contracts=all`).
        // The class's key is module-qualified once its module is checked
        // (`thread_locks::SharedBuffer`, the method's path less its name).
        let qualified = full.rsplit_once("::").map(|(class, _)| class);
        let checked_at_new = owner.is_some()
            && [owner, qualified].into_iter().flatten().any(|k| self.checker.class_facts(k).is_some());
        if level.checks_ensures() && !is_coro && !is_static && !checked_at_new {
            ensures.extend(invariants.iter().copied());
            b.body.contract_spans.extend(invariants.iter().map(|c| (c.span.start, c.span.end)));
        }
        let mut entry = requires;
        entry.extend(self.old_values(&mut b, &ensures));
        let root = self.expr(&mut b, body);
        self.implicit_ok_return(&mut b, root);
        let root = self.generator_steps(&mut b, root);
        if let HirKind::Block { stmts, .. } = &mut b.body.exprs[root.0 as usize].kind {
            stmts.splice(0..0, entry);
        }
        if !ensures.is_empty() {
            self.check_ensures(&mut b, root, &ensures, full);
        }
        let root = self.free_out_cells(&mut b, root, span_of(node));
        let root = if b.body.realtime {
            self.realtime_entry(&mut b, root, full, span_of(node))
        } else {
            root
        };
        b.body.root = Some(root);
        // In a generic class's shared method body `self` is the one object
        // word for every instance: its reads take the bare class type, not
        // the scheme's open `C<T>`. A generic enum's `self` keeps `E<T>`, so
        // a `match self` sees the payloads.
        if let Some(owner) = owner
            && !is_static
            && crate::hir::classify::is_generic_class(self.checker, owner)
            && self.checker.enum_variants(owner).is_none()
            && let Some(&this) = b.body.params.first()
        {
            let key = self.checker.resolve_class_key(owner).unwrap_or_else(|| owner.to_string());
            for e in &mut b.body.exprs {
                if matches!(e.kind, HirKind::Local(l) if l == this) {
                    e.ty = Some(Ty::Con(key.clone()));
                }
            }
        }
        let mut body = b.finish(self.checker);
        alias_generic_fn_calls(&mut body, self.checker);
        self.module.bodies.push(body);
    }

    /// A `#[realtime]` function's entry:
    /// `let token = realtime_enter("name"); defer { realtime_exit(token) }`
    /// first in its body, so every return, `?` and fall-through leaves
    /// through the exit. Returns the body's root.
    fn realtime_entry(&mut self, b: &mut BodyBuilder, root: HirId, name: &str, span: Span) -> HirId {
        let host = |n: &str| Callee::Named { name: n.to_string(), def: None, overload: None };
        let lit = self.synth(b, span, HirKind::Lit(Lit::Str(name.to_string())), Some(coil_ty::string()));
        let enter = self.synth(b, span, HirKind::Call { callee: host(common::REALTIME_ENTER_NATIVE), args: vec![lit] }, Some(coil_ty::int()));
        let token = b.local("realtime$token", Some(coil_ty::int()), LocalKind::Let);
        // The defer's thunk reads it as one word, as a capture.
        b.body.locals[token.0 as usize].captured = true;
        let bind = self.synth(b, span, HirKind::Let { local: token, init: Some(enter) }, Some(coil_ty::unit()));
        let read = self.synth(b, span, HirKind::Local(token), Some(coil_ty::int()));
        let exit = self.synth(b, span, HirKind::Call { callee: host(common::REALTIME_EXIT_NATIVE), args: vec![read] }, Some(coil_ty::unit()));
        let body = self.synth(b, span, HirKind::Block { stmts: vec![exit], tail: None }, Some(coil_ty::unit()));
        let defer = self.synth(b, span, HirKind::Defer { captures: vec![Some(token)], body }, Some(coil_ty::unit()));
        if let HirKind::Block { stmts, .. } = &mut b.body.exprs[root.0 as usize].kind {
            stmts.splice(0..0, [bind, defer]);
            return root;
        }
        let ty = b.body.exprs[root.0 as usize].ty.clone();
        self.synth(b, span, HirKind::Block { stmts: vec![bind, defer], tail: Some(root) }, ty)
    }

    /// `ffi::out()`: a zeroed C cell of the size of what its `ptr<T>`
    /// points at, from the host allocator (`mem::host`). Each call site has
    /// one cell for each call of the function, as a C local has: a loop
    /// zeroes and hands out the same one each time round, and the cell is
    /// freed when the function returns ([`Self::free_out_cells`]).
    fn out_cell(&mut self, b: &mut BodyBuilder, node: &Output<'_>) -> HirId {
        let span = span_of(node);
        let int = coil_ty::int();
        let ty = self.ty_of(node).unwrap_or_else(|| Ty::Con(coil_ty::FFI_PTR.into()));
        let pointee = coil_ty::ptr_pointee(&ty).unwrap_or("int").to_string();
        // Whole words, so it is zeroed word by word.
        let size = (self.c_size_of(&pointee).max(1) + 7) / 8 * 8;
        let cell = b.local(&format!("ffi$out{}", b.out_cells.len()), Some(int.clone()), LocalKind::Let);
        // The defer's thunk reads it as one word, as a capture.
        b.body.locals[cell.0 as usize].captured = true;
        b.out_cells.push((cell, size));
        let lit = |this: &mut Self, b: &mut BodyBuilder, n: i64| this.synth(b, span, HirKind::Lit(Lit::Int(n)), Some(coil_ty::int()));
        // `if cell == 0 { cell = alloc(size) }`
        let read = self.synth(b, span, HirKind::Local(cell), Some(int.clone()));
        let zero = lit(self, b, 0);
        let cond = self.synth(b, span, HirKind::Bin { op: BinOp::Eq, lhs: read, rhs: zero }, Some(coil_ty::boolean()));
        let n = lit(self, b, size);
        let alloc = self.native_call(b, span, common::MEM_HOST_ALLOC_NATIVE, vec![n], int.clone());
        let place = self.synth(b, span, HirKind::Local(cell), Some(int.clone()));
        let assign = self.synth(b, span, HirKind::Assign { place, value: alloc }, Some(coil_ty::unit()));
        let then = self.synth(b, span, HirKind::Block { stmts: vec![assign], tail: None }, Some(coil_ty::unit()));
        let mut stmts = vec![self.synth(b, span, HirKind::If { cond, then, els: None }, Some(coil_ty::unit()))];
        for off in (0..size).step_by(8) {
            let at = self.ptr_offset(b, span, cell, off);
            let zero = lit(self, b, 0);
            stmts.push(self.native_call(b, span, "mem_store64", vec![at, zero], coil_ty::unit()));
        }
        let read = self.synth(b, span, HirKind::Local(cell), Some(int));
        let tail = self.synth(b, span, HirKind::Cast { value: read }, Some(ty.clone()));
        self.emit_ty(b, node, HirKind::Block { stmts, tail: Some(tail) }, Some(ty))
    }

    /// The body's `ffi::out()` cells ([`Self::out_cell`]): each starts at 0
    /// on entry, and a `defer` frees the ones that were handed out, on
    /// every way out. Returns the body's root.
    fn free_out_cells(&mut self, b: &mut BodyBuilder, root: HirId, span: Span) -> HirId {
        if b.out_cells.is_empty() {
            return root;
        }
        let cells = std::mem::take(&mut b.out_cells);
        let mut entry = Vec::new();
        let mut frees = Vec::new();
        for &(cell, size) in &cells {
            let zero = self.synth(b, span, HirKind::Lit(Lit::Int(0)), Some(coil_ty::int()));
            entry.push(self.synth(b, span, HirKind::Let { local: cell, init: Some(zero) }, Some(coil_ty::unit())));
            let read = self.synth(b, span, HirKind::Local(cell), Some(coil_ty::int()));
            let zero = self.synth(b, span, HirKind::Lit(Lit::Int(0)), Some(coil_ty::int()));
            let cond = self.synth(b, span, HirKind::Bin { op: BinOp::Ne, lhs: read, rhs: zero }, Some(coil_ty::boolean()));
            let addr = self.synth(b, span, HirKind::Local(cell), Some(coil_ty::int()));
            let n = self.synth(b, span, HirKind::Lit(Lit::Int(size)), Some(coil_ty::int()));
            let free = self.native_call(b, span, common::MEM_HOST_FREE_NATIVE, vec![addr, n], coil_ty::unit());
            let then = self.synth(b, span, HirKind::Block { stmts: vec![free], tail: None }, Some(coil_ty::unit()));
            frees.push(self.synth(b, span, HirKind::If { cond, then, els: None }, Some(coil_ty::unit())));
        }
        let body = self.synth(b, span, HirKind::Block { stmts: frees, tail: None }, Some(coil_ty::unit()));
        let captures = cells.iter().map(|&(cell, _)| Some(cell)).collect();
        entry.push(self.synth(b, span, HirKind::Defer { captures, body }, Some(coil_ty::unit())));
        if let HirKind::Block { stmts, .. } = &mut b.body.exprs[root.0 as usize].kind {
            stmts.splice(0..0, entry);
            return root;
        }
        let ty = b.body.exprs[root.0 as usize].ty.clone();
        self.synth(b, span, HirKind::Block { stmts: entry, tail: Some(root) }, ty)
    }

    /// A Result-mode body with a unit `Ok` that can fall off its end returns
    /// `Ok(())` there; make that return explicit.
    /// `let old$k = e` at entry for every `old(e)` in the `ensures` clauses;
    /// the clauses then read the local (see `call`).
    fn old_values(&mut self, b: &mut BodyBuilder, ensures: &[&Contract<'_>]) -> Vec<HirId> {
        fn find<'n, 's>(node: &'n Output<'s>, out: &mut Vec<&'n Output<'s>>) {
            if let Expression::Call { name, args: Some(args) } = node.1.as_ref()
                && matches!(name.1.as_ref(), Expression::Identifier("old"))
                && args.len() == 1
            {
                out.push(node);
                return;
            }
            crate::typechecking::id::walk_children(node, &mut |c| find(c, out));
        }
        let mut calls = Vec::new();
        for c in ensures {
            find(&c.expr, &mut calls);
        }
        let mut stmts = Vec::new();
        for call in calls {
            let Expression::Call { args: Some(args), .. } = call.1.as_ref() else { continue };
            let value = self.expr(b, &args[0]);
            let ty = b.body.exprs[value.0 as usize].ty.clone();
            let local = b.local(&format!("old${}", b.olds.len()), ty, LocalKind::Let);
            b.olds.insert(std::ptr::from_ref(call) as usize, local);
            stmts.push(self.synth(b, span_of(call), HirKind::Let { local, init: Some(value) }, Some(coil_ty::unit())));
        }
        stmts
    }

    /// `if !(cond) { panic "contract violated: …" }` for one clause. A
    /// `requires` panic blames the caller (`contract_fail` in the runtime); an
    /// `ensures` panic is reported at its clause.
    fn contract_check(&mut self, b: &mut BodyBuilder, c: &Contract<'_>, fname: &str) -> HirId {
        let span = (c.span.start, c.span.end);
        // A `result` floor stays checked even when proved: its check is
        // the fact later passes fold range checks with.
        let floor = c.kind == ContractKind::Ensures && crate::typechecking::class_facts::is_result_floor(&c.expr);
        if !floor && self.proved(b, c, fname) {
            return self.synth(b, span, HirKind::Block { stmts: Vec::new(), tail: None }, Some(coil_ty::unit()));
        }
        let cond = self.expr(b, &c.expr);
        let not = self.synth(b, span, HirKind::Un { op: UnOp::Not, operand: cond }, Some(coil_ty::boolean()));
        let text = Self::contract_text(c, fname);
        let then = self.contract_panic(b, span, text, c.kind == ContractKind::Requires);
        self.synth(b, span, HirKind::If { cond: not, then, els: None }, Some(coil_ty::unit()))
    }

    /// The [`ClassFacts`] of a readonly class type.
    fn facts_of(&self, ty: Option<&Ty>) -> Option<&'c ClassFacts> {
        let ty = crate::typechecking::subst::apply_ty_prune(self.checker.subst(), ty?);
        let key = match strip_readonly(&ty) {
            Ty::Con(n) => n.clone(),
            Ty::App(head, _) => match head.as_ref() {
                Ty::Con(n) => n.clone(),
                _ => return None,
            },
            _ => return None,
        };
        self.checker.class_facts(&key)
    }

    /// `{ let self = made; checks; self }` with a readonly class's clauses
    /// built from `facts`, so any module can check them.
    fn checked_new(&mut self, b: &mut BodyBuilder, span: Span, made: HirId, facts: &ClassFacts, fname: &str) -> HirId {
        let ty = b.body.exprs[made.0 as usize].ty.clone();
        b.scopes.push(HashMap::default());
        let this = b.local("self", ty.clone(), LocalKind::Let);
        let mut stmts = vec![self.synth(b, span, HirKind::Let { local: this, init: Some(made) }, Some(coil_ty::unit()))];
        for clause in &facts.clauses {
            let cond = self.inv_expr(b, span, this, &clause.expr);
            let not = self.synth(b, span, HirKind::Un { op: UnOp::Not, operand: cond }, Some(coil_ty::boolean()));
            let mut text = format!("contract violated: invariant {}", clause.text);
            if let Some(m) = &clause.message {
                text.push_str(&format!(" (\"{m}\")"));
            }
            text.push_str(&format!(" in {fname}"));
            let then = self.contract_panic(b, span, text, false);
            stmts.push(self.synth(b, span, HirKind::If { cond: not, then, els: None }, Some(coil_ty::unit())));
        }
        b.scopes.pop();
        let tail = self.synth(b, span, HirKind::Local(this), ty.clone());
        self.synth(b, span, HirKind::Block { stmts, tail: Some(tail) }, ty)
    }

    /// `e` over the fields of the object in `this`.
    fn inv_expr(&mut self, b: &mut BodyBuilder, span: Span, this: LocalId, e: &InvExpr) -> HirId {
        let bool_ty = Some(coil_ty::boolean());
        match e {
            InvExpr::Field(name) => {
                let ty = b.body.locals[this.0 as usize].ty.clone();
                let base = self.synth(b, span, HirKind::Local(this), ty);
                self.synth(b, span, HirKind::Field { base, name: name.clone() }, Some(coil_ty::int()))
            }
            InvExpr::Int(k) => self.synth(b, span, HirKind::Lit(Lit::Int(*k)), Some(coil_ty::int())),
            InvExpr::Cmp(op, l, r) => {
                let (lhs, rhs) = (self.inv_expr(b, span, this, l), self.inv_expr(b, span, this, r));
                let op = match op {
                    InvCmp::Lt => BinOp::Lt,
                    InvCmp::Le => BinOp::Le,
                    InvCmp::Gt => BinOp::Gt,
                    InvCmp::Ge => BinOp::Ge,
                    InvCmp::Eq => BinOp::Eq,
                    InvCmp::Ne => BinOp::Ne,
                };
                self.synth(b, span, HirKind::Bin { op, lhs, rhs }, bool_ty)
            }
            InvExpr::And(l, r) | InvExpr::Or(l, r) => {
                let and = matches!(e, InvExpr::And(..));
                let (lhs, rhs) = (self.inv_expr(b, span, this, l), self.inv_expr(b, span, this, r));
                self.synth(b, span, HirKind::Logic { and, lhs, rhs }, bool_ty)
            }
            InvExpr::Not(inner) => {
                let operand = self.inv_expr(b, span, this, inner);
                self.synth(b, span, HirKind::Un { op: UnOp::Not, operand }, bool_ty)
            }
        }
    }

    /// `coil verify` proved this `ensures` / `invariant` check never fails
    /// here (see [`crate::verify::proof`]).
    fn proved(&self, b: &BodyBuilder, c: &Contract<'_>, fname: &str) -> bool {
        if !self.entry || !matches!(c.kind, ContractKind::Ensures | ContractKind::Invariant) {
            return false;
        }
        crate::verify::proof::with_proof(|proof| {
            let Some(proof) = proof else { return false };
            let text = Self::contract_text(c, fname);
            let text = text.strip_prefix("contract violated: ").unwrap_or(&text);
            let name = &b.body.name;
            let clause = text.strip_suffix(&format!(" in {name}")).unwrap_or(text);
            proof.checks.contains(&(name.clone(), c.span.start, c.span.end, clause.to_string()))
        })
    }

    /// `contract violated: <keyword> <clause> ("<message>") in <function>`.
    fn contract_text(c: &Contract<'_>, fname: &str) -> String {
        Self::contract_text_why(c, fname, None)
    }

    fn contract_text_why(c: &Contract<'_>, fname: &str, why: Option<&str>) -> String {
        let mut text = format!("contract violated: {} {}", c.kind.keyword(), c.text);
        if let Some(m) = c.message {
            text.push_str(&format!(" (\"{m}\")"));
        }
        if let Some(why) = why {
            text.push_str(&format!(" ({why})"));
        }
        text.push_str(&format!(" in {fname}"));
        text
    }

    /// `{ panic text }`; `blame_caller` reports the caller's location
    /// (`contract_fail` in the runtime) instead of the clause's.
    fn contract_panic(&mut self, b: &mut BodyBuilder, span: Span, text: String, blame_caller: bool) -> HirId {
        let msg = self.synth(b, span, HirKind::Lit(Lit::Str(text)), Some(coil_ty::string()));
        let mut args = vec![msg];
        if blame_caller {
            // A second argument marks the caller-blaming form.
            args.push(self.synth(b, span, HirKind::Lit(Lit::Bool(true)), Some(coil_ty::boolean())));
        }
        let panic = self.synth(b, span, HirKind::Builtin { op: Builtin::Panic { explicit: true }, args }, Some(coil_ty::never()));
        self.synth(b, span, HirKind::Block { stmts: vec![panic], tail: None }, Some(coil_ty::unit()))
    }

    /// A loop with `invariant` / `decreases` clauses:
    ///
    /// ```text
    /// { let first = true; let prev = 0;
    ///   loop { invariants; let cur = d; cur >= 0; first || cur < prev;
    ///          first = false; prev = cur; if cond { body } else { break } }
    ///   invariants }   // `for` loops: after the last item
    /// ```
    ///
    /// so an invariant holds before every test of the condition and the
    /// `decreases` value is non-negative and falls on every iteration.
    #[allow(clippy::too_many_arguments)]
    fn checked_loop(
        &mut self,
        b: &mut BodyBuilder,
        node: &Output<'_>,
        identifier: Option<&Output<'_>>,
        pattern: Option<&LetPattern<'_>>,
        iterable: &Output<'_>,
        body: &Output<'_>,
        contracts: &[Contract<'_>],
    ) -> HirId {
        let span = span_of(node);
        let fname = b.body.name.clone();
        let unit = Some(coil_ty::unit());
        let boolean = Some(coil_ty::boolean());
        let int = Some(coil_ty::int());
        b.body.contract_spans.extend(contracts.iter().map(|c| (c.span.start, c.span.end)));
        let mut pre = Vec::new();
        let mut checks = Vec::new();
        for c in contracts.iter().filter(|c| c.kind == ContractKind::Invariant) {
            checks.push(self.contract_check(b, c, &fname));
        }
        for c in contracts.iter().filter(|c| c.kind == ContractKind::Decreases) {
            let cs = (c.span.start, c.span.end);
            let first = b.temp("decreases$first", boolean.clone());
            let prev = b.temp("decreases$prev", int.clone());
            let t = self.synth(b, cs, HirKind::Lit(Lit::Bool(true)), boolean.clone());
            pre.push(self.synth(b, cs, HirKind::Let { local: first, init: Some(t) }, unit.clone()));
            let z = self.synth(b, cs, HirKind::Lit(Lit::Int(0)), int.clone());
            pre.push(self.synth(b, cs, HirKind::Let { local: prev, init: Some(z) }, unit.clone()));

            let cur = b.temp("decreases$cur", int.clone());
            let value = self.expr(b, &c.expr);
            checks.push(self.synth(b, cs, HirKind::Let { local: cur, init: Some(value) }, unit.clone()));
            // cur >= 0
            let l = self.synth(b, cs, HirKind::Local(cur), int.clone());
            let z = self.synth(b, cs, HirKind::Lit(Lit::Int(0)), int.clone());
            let neg = self.synth(b, cs, HirKind::Bin { op: BinOp::Lt, lhs: l, rhs: z }, boolean.clone());
            let msg = Self::contract_text_why(c, &fname, Some("went negative"));
            let fail = self.contract_panic(b, cs, msg, false);
            checks.push(self.synth(b, cs, HirKind::If { cond: neg, then: fail, els: None }, unit.clone()));
            // first || cur < prev
            let l = self.synth(b, cs, HirKind::Local(cur), int.clone());
            let p = self.synth(b, cs, HirKind::Local(prev), int.clone());
            let ge = self.synth(b, cs, HirKind::Bin { op: BinOp::Ge, lhs: l, rhs: p }, boolean.clone());
            let msg = Self::contract_text_why(c, &fname, Some("did not decrease"));
            let fail = self.contract_panic(b, cs, msg, false);
            let not_first = {
                let f = self.synth(b, cs, HirKind::Local(first), boolean.clone());
                self.synth(b, cs, HirKind::Un { op: UnOp::Not, operand: f }, boolean.clone())
            };
            let inner = self.synth(b, cs, HirKind::If { cond: ge, then: fail, els: None }, unit.clone());
            let inner = self.synth(b, cs, HirKind::Block { stmts: vec![inner], tail: None }, unit.clone());
            checks.push(self.synth(b, cs, HirKind::If { cond: not_first, then: inner, els: None }, unit.clone()));
            // first = false; prev = cur
            let place = self.synth(b, cs, HirKind::Local(first), boolean.clone());
            let f = self.synth(b, cs, HirKind::Lit(Lit::Bool(false)), boolean.clone());
            checks.push(self.synth(b, cs, HirKind::Assign { place, value: f }, unit.clone()));
            let place = self.synth(b, cs, HirKind::Local(prev), int.clone());
            let l = self.synth(b, cs, HirKind::Local(cur), int.clone());
            checks.push(self.synth(b, cs, HirKind::Assign { place, value: l }, unit.clone()));
        }
        let is_for = identifier.is_some() || pattern.is_some();
        let lp = self.loop_(b, node, identifier, pattern, iterable, body, &checks);
        let mut stmts = pre;
        stmts.push(lp);
        if is_for {
            for c in contracts.iter().filter(|c| c.kind == ContractKind::Invariant) {
                stmts.push(self.contract_check(b, c, &fname));
            }
        }
        self.synth(b, span, HirKind::Block { stmts, tail: None }, unit)
    }

    /// The `ensures` clauses, with `result` bound to the returned value: a
    /// returned value `v` becomes `{ let result = v; checks; result }`, at
    /// every `return` (`?` included) and at the body's end.
    fn check_ensures(&mut self, b: &mut BodyBuilder, root: HirId, ensures: &[&Contract<'_>], fname: &str) {
        let returns: Vec<HirId> = (0..b.body.exprs.len() as u32)
            .map(HirId)
            .filter(|&id| matches!(b.body.exprs[id.0 as usize].kind, HirKind::Return(_)))
            .collect();
        for id in returns {
            let HirKind::Return(value) = b.body.exprs[id.0 as usize].kind else { continue };
            let span = b.body.exprs[id.0 as usize].span;
            let checked = self.ensured_value(b, value, span, ensures, fname);
            b.body.exprs[id.0 as usize].kind = HirKind::Return(Some(checked));
        }
        let HirKind::Block { mut stmts, tail } = b.body.exprs[root.0 as usize].kind.clone() else { return };
        let end = (b.body.span.1, b.body.span.1);
        let ty = |b: &BodyBuilder, id: HirId| b.body.exprs[id.0 as usize].ty.clone();
        match tail {
            Some(t) if matches!(b.body.exprs[t.0 as usize].kind, HirKind::Return(_)) => {}
            // The body's value (a unit function's tail is a statement).
            Some(t)
                if b.body.ret.as_ref().is_some_and(|r| !layout::is_unit(r))
                    && ty(b, t).is_some_and(|t| t != Ty::Never && !layout::is_unit(&t)) =>
            {
                let checked = self.ensured_value(b, Some(t), end, ensures, fname);
                if let HirKind::Block { tail, .. } = &mut b.body.exprs[root.0 as usize].kind {
                    *tail = Some(checked);
                }
            }
            // A unit body that runs off its end. A body of another type
            // cannot (it ends in `while true` with every exit a `return`).
            tail => {
                stmts.extend(tail);
                let diverges = stmts
                    .last()
                    .is_some_and(|&last| matches!(ty(b, last), Some(Ty::Never)));
                let unit = b.body.ret.as_ref().is_none_or(layout::is_unit);
                if !diverges && unit {
                    let checked = self.ensured_value(b, None, end, ensures, fname);
                    stmts.push(checked);
                }
                b.body.exprs[root.0 as usize].kind = HirKind::Block { stmts, tail: None };
            }
        }
    }

    /// `{ let result = value; checks; result }` (`value: None` is unit).
    fn ensured_value(
        &mut self,
        b: &mut BodyBuilder,
        value: Option<HirId>,
        span: Span,
        ensures: &[&Contract<'_>],
        fname: &str,
    ) -> HirId {
        let ret = match value {
            Some(v) => b.body.exprs[v.0 as usize].ty.clone().or_else(|| b.body.ret.clone()),
            None => Some(coil_ty::unit()),
        };
        let value = match value {
            Some(v) => v,
            None => self.synth(b, span, HirKind::Lit(Lit::Unit), Some(coil_ty::unit())),
        };
        b.scopes.push(HashMap::default());
        let result = b.local("result", ret.clone(), LocalKind::Let);
        let mut stmts = vec![self.synth(b, span, HirKind::Let { local: result, init: Some(value) }, Some(coil_ty::unit()))];
        for c in ensures {
            stmts.push(self.contract_check(b, c, fname));
        }
        b.scopes.pop();
        let tail = self.synth(b, span, HirKind::Local(result), ret.clone());
        self.synth(b, span, HirKind::Block { stmts, tail: Some(tail) }, ret)
    }

    fn implicit_ok_return(&self, b: &mut BodyBuilder, root: HirId) {
        // A gen fn falling off its end completes with no value, as a bare
        // `return;` there does (#2717).
        if !b.body.result_mode || b.body.is_coro {
            return;
        }
        let Some((ok, _)) = b.body.ret.as_ref().and_then(result_ok_err) else {
            return;
        };
        if !layout::is_unit(&ok) {
            return;
        }
        let unit_body = b.body.exprs[root.0 as usize].ty.as_ref().is_some_and(layout::is_unit);
        let returned = match &b.body.exprs[root.0 as usize].kind {
            HirKind::Block { tail: Some(t), .. } => b.body.exprs[t.0 as usize]
                .ty
                .as_ref()
                .is_some_and(|ty| matches!(ty, Ty::Never) || result_ok_err(ty).is_some()),
            _ => false,
        };
        let HirKind::Block { stmts, tail } = &mut b.body.exprs[root.0 as usize].kind else {
            return;
        };
        // A unit body whose last expression's value it drops (`f()?;`) is
        // that expression as a statement, then the fall-off. So is a tail
        // that is not the function's `Result`, such as a trailing `match`
        // whose arms are `println(…)?` (#1844).
        if let Some(t) = *tail {
            if !unit_body && returned {
                return;
            }
            stmts.push(t);
            *tail = None;
        }
        let last = stmts.last().copied();
        let diverges = last.is_some_and(|last| matches!(b.body.exprs[last.0 as usize].ty.as_ref(), Some(Ty::Never)));
        if diverges {
            return;
        }
        let span = (b.body.span.1, b.body.span.1);
        let unit = self.synth(b, span, HirKind::Lit(Lit::Unit), Some(ok));
        let ret = b.body.ret.clone();
        let ok = self.synth_variant(b, span, common::BUILTIN_RESULT_ENUM, "Ok", vec![unit], ret);
        let r = self.synth(b, span, HirKind::Return(Some(ok)), Some(Ty::Never));
        if let HirKind::Block { stmts, .. } = &mut b.body.exprs[root.0 as usize].kind {
            stmts.push(r);
        }
    }

    /// A signature's declared parameters.
    fn arg_items<'n, 'a>(args: &'n Output<'a>) -> Vec<&'n Output<'a>> {
        let items: Vec<&Output<'_>> = match args.1.as_ref() {
            Expression::Fragment(items) => items.iter().collect(),
            _ => vec![args],
        };
        items.into_iter().filter(|item| matches!(item.1.as_ref(), Expression::Argument { .. })).collect()
    }

    fn params(&mut self, b: &mut BodyBuilder, args: &Output<'_>, tys: Option<&[Ty]>) {
        let items = Self::arg_items(args);
        let skip = b.body.params.len();
        for (i, item) in items.into_iter().enumerate() {
            if let Expression::Argument { name, ty: ty_ann, is_rest, .. } = item.1.as_ref() {
                let ty = tys
                    .and_then(|t| t.get(skip + i).or_else(|| t.get(i)))
                    .cloned()
                    .filter(|t| !matches!(t, Ty::Con(n) if n == coil_ty::UNIT))
                    .or_else(|| self.ty_of(item));
                // `T... xs` declares the pack's element.
                let declared = match (&ty, *is_rest) {
                    (Some(Ty::Array { element: elem, .. }), true) => Some(elem.as_ref()),
                    (_, true) => None,
                    (ty, false) => ty.as_ref(),
                };
                if Self::pinned(b, ty_ann.as_ref(), declared) {
                    b.body.pinned_param = true;
                }
                let id = b.local(name, ty, LocalKind::Param);
                b.body.params.push(id);
            }
        }
    }

    /// A bare type parameter annotation (`K`) the checker typed ground.
    fn pinned(b: &BodyBuilder, ann: Option<&Output<'_>>, ty: Option<&Ty>) -> bool {
        let Some(Expression::Type(declared)) = ann.map(|t| peel(t).1.as_ref()) else {
            return false;
        };
        b.type_params.iter().any(|p| p == declared)
            && ty.is_some_and(|t| !matches!(t, Ty::Var(_)) && !matches!(t, Ty::Con(n) if n == declared))
    }

    // ----- expressions -------------------------------------------------

    fn exprs(&mut self, b: &mut BodyBuilder, items: &[Output<'_>]) -> Vec<HirId> {
        items.iter().map(|item| self.expr(b, item)).collect()
    }

    fn expr(&mut self, b: &mut BodyBuilder, node: &Output<'_>) -> HirId {
        common::deep_stack(|| self.expr_inner(b, node))
    }

    fn expr_inner(&mut self, b: &mut BodyBuilder, node: &Output<'_>) -> HirId {
        use Expression as E;
        match node.1.as_ref() {
            E::Integer(n) => self.emit_ty(b, node, HirKind::Lit(Lit::Int(*n)), self.ty_of(node).or(Some(coil_ty::int()))),
            E::Float(f) => {
                // A literal the checker typed `float32` is its nearest single.
                if is_float32(self.ty_of(node).as_ref()) {
                    return self.emit_ty(b, node, HirKind::Lit(Lit::Float(f64::from(*f as f32))), Some(coil_ty::float32()));
                }
                self.emit_ty(b, node, HirKind::Lit(Lit::Float(*f)), Some(coil_ty::float()))
            }
            E::Bool(v) => self.emit_ty(b, node, HirKind::Lit(Lit::Bool(*v)), Some(coil_ty::boolean())),
            E::String(s) => {
                let ty = self.ty_of(node).or(Some(coil_ty::string()));
                // A literal typed `[byte; N]` is its bytes, an array literal
                // (kept in frame slots, as `let a = [..]`).
                if let Some(Ty::Array {
                    element,
                    length: coil_ty::ArrayLength::Static(n),
                }) = ty.as_ref().map(strip_readonly)
                    && matches!(strip_readonly(element), Ty::Con(e) if e == coil_ty::BYTE)
                {
                    let bytes = crate::codegen::unescape_coil_string(s).into_bytes();
                    if bytes.len() == *n {
                        let span = span_of(node);
                        let args = bytes
                            .iter()
                            .map(|&byte| {
                                let item = b.push(HirKind::Lit(Lit::Int(i64::from(byte))), Some(Ty::Con(coil_ty::BYTE.into())), span, None);
                                self.stamp(b, item);
                                item
                            })
                            .collect();
                        return self.emit_ty(b, node, HirKind::Make { kind: MakeKind::Array, args }, ty);
                    }
                }
                self.emit_ty(b, node, HirKind::Lit(Lit::Str(s.to_string())), ty)
            }
            E::Noop(_) => self.emit_ty(b, node, HirKind::Lit(Lit::Unit), Some(coil_ty::unit())),

            E::Expr(inner) | E::Statement(inner) => self.expr(b, inner),
            E::Group(inner) => self.expr(b, inner),
            E::ExprStatement(inner) => self.expr(b, inner),
            E::NamedArg(name, value) => {
                let value = self.expr(b, value);
                let ty = self.ty_at(b, value);
                self.emit_ty(b, node, HirKind::Named { name: name.to_string(), value }, ty)
            }
            E::Spread(inner) => {
                let inner = self.expr(b, inner);
                self.emit(b, node, HirKind::Spread(inner))
            }

            E::Identifier(name) => self.ident(b, node, name),
            E::QualifiedAccess { owner, member } => {
                if let Some(tag) = self.checker.tag_for(owner, member) {
                    self.emit(
                        b,
                        node,
                        HirKind::Make {
                            kind: MakeKind::Variant {
                                enum_name: owner.to_string(),
                                variant: member.to_string(),
                                tag: Some(tag),
                                fields: None,
                            },
                            args: Vec::new(),
                        },
                    )
                } else {
                    let name = format!("{owner}::{member}");
                    let def = self.node_id(node).and_then(|id| self.sidecar.def_id(id));
                    self.global(b, node, name, def)
                }
            }

            E::Block(items) if self.checker.arena_regions.contains(&(self.module_path.clone(), node.0.start)) => self.region(b, node, items),
            E::Block(items) => self.block(b, node, items, true),
            E::Program(items) => self.block(b, node, items, false),
            E::Fragment(items) => self.fragment(b, node, items),

            E::Variable(name, ann) => {
                // A bare `let x;` (the init, if any, is the next fragment item).
                let ty = self.local_ty(node, name).or_else(|| {
                    let ann = ann.as_ref()?;
                    self.ty_of(ann)
                });
                let local = b.local(name, ty, LocalKind::Let);
                self.emit_ty(b, node, HirKind::Let { local, init: None }, Some(coil_ty::unit()))
            }
            E::Constant(name, ..) => {
                let n = match name.1.as_ref() {
                    E::Identifier(n) => n.to_string(),
                    _ => "<const>".to_string(),
                };
                let ty = self.ty_of(name);
                let local = b.local(&n, ty, LocalKind::Const);
                self.emit_ty(b, node, HirKind::Let { local, init: None }, Some(coil_ty::unit()))
            }
            E::LetDestructure { pattern, rhs } => {
                let init = self.expr(b, rhs);
                let rhs_ty = self.ty_at(b, init);
                let pat = self.let_pattern(b, pattern, rhs_ty.as_ref());
                // A record pattern nested in a record or tuple pattern, or a
                // tuple pattern in a record one, binds a temp that a `let` of
                // its own destructures after this one (#2785).
                let mut rest = Vec::new();
                let pat = split_let_pattern(b, pat, rhs_ty.as_ref(), &mut rest);
                let first = self.emit_ty(b, node, HirKind::LetPat { pat, init }, Some(coil_ty::unit()));
                if rest.is_empty() {
                    return first;
                }
                let span = span_of(node);
                let mut stmts = vec![first];
                for (pat, temp, ty) in rest {
                    let read = self.synth(b, span, HirKind::Local(temp), ty);
                    stmts.push(self.synth(b, span, HirKind::LetPat { pat, init: read }, Some(coil_ty::unit())));
                }
                self.synth(b, span, HirKind::Block { stmts, tail: None }, Some(coil_ty::unit()))
            }
            E::StaticDecl { name, init, .. } => {
                self.static_init(name, init);
                let ty = self.ty_of(init);
                let local = b.local(name, ty, LocalKind::Const);
                let init = self.expr(b, init);
                self.emit_ty(b, node, HirKind::Let { local, init: Some(init) }, Some(coil_ty::unit()))
            }

            E::Assignment(target, value) => {
                if let E::Index(base, None) = peel(target).1.as_ref() {
                    let base = self.expr(b, base);
                    let value = self.expr(b, value);
                    return self.emit(b, node, HirKind::Append { base, value });
                }
                let value = self.expr(b, value);
                let place = self.expr(b, target);
                self.fill_ty(b, place, value);
                self.emit(b, node, HirKind::Assign { place, value })
            }
            E::CompoundAssign(target, op, value) => self.compound_assign(b, node, target, *op, value),
            E::Adjust { op, prefix, target } => self.adjust(b, node, *op, *prefix, target),

            E::Add(l, r) => self.binary(b, node, l, r, "+"),
            E::Sub(l, r) => self.binary(b, node, l, r, "-"),
            E::Mul(l, r) => self.binary(b, node, l, r, "*"),
            E::Div(l, r) => self.binary(b, node, l, r, "/"),
            E::Mod(l, r) => self.binary(b, node, l, r, "%"),
            E::Pow(l, r) => self.binary(b, node, l, r, "**"),
            E::Shl(l, r) => self.binary(b, node, l, r, "<<"),
            E::Shr(l, r) => self.binary(b, node, l, r, ">>"),
            E::Xor(l, r) => self.binary(b, node, l, r, "^"),
            E::BitAnd(l, r) => self.binary(b, node, l, r, "&"),
            E::BitOr(l, r) => self.binary(b, node, l, r, "|"),
            E::Eq(l, r) => self.binary(b, node, l, r, "=="),
            E::Neq(l, r) => self.binary(b, node, l, r, "!="),
            E::Le(l, r) => self.binary(b, node, l, r, "<"),
            E::Leq(l, r) => self.binary(b, node, l, r, "<="),
            E::Gt(l, r) => self.binary(b, node, l, r, ">"),
            E::Geq(l, r) => self.binary(b, node, l, r, ">="),
            E::And(l, r) | E::Or(l, r) => {
                let and = matches!(node.1.as_ref(), E::And(..));
                let lhs = self.expr(b, l);
                let lhs = self.backing(b, lhs);
                let rhs = self.expr(b, r);
                let rhs = self.backing(b, rhs);
                self.emit_ty(b, node, HirKind::Logic { and, lhs, rhs }, Some(coil_ty::boolean()))
            }
            E::Negate(e) => self.unary(b, node, e, UnOp::Neg),
            E::Not(e) => self.unary(b, node, e, UnOp::BitNot),
            E::LogicalNot(e) => self.unary(b, node, e, UnOp::Not),
            E::Positive(e) => self.expr(b, e),
            E::Cast(value, _) => {
                let value = self.expr(b, value);
                if let Some(cast) = self.vec_to_byte_array(b, node, value) {
                    return cast;
                }
                self.emit(b, node, HirKind::Cast { value })
            }

            E::Range { start, end, inclusive } => {
                let args = vec![self.expr(b, start), self.expr(b, end)];
                self.emit(b, node, HirKind::Make { kind: MakeKind::Range { inclusive: *inclusive }, args })
            }
            E::Array(items) => {
                let args = self.exprs(b, items);
                self.emit(b, node, HirKind::Make { kind: MakeKind::Array, args })
            }
            E::Tuple(items) => {
                let args = self.exprs(b, items);
                self.emit(b, node, HirKind::Make { kind: MakeKind::Tuple, args })
            }
            E::Dict(fields) => {
                let names = fields.iter().map(|f| f.name.to_string()).collect();
                let args = fields.iter().map(|f| self.expr(b, &f.value)).collect();
                self.emit(b, node, HirKind::Make { kind: MakeKind::Record(names), args })
            }
            // `m::F(args)` / `C::f(args)` / `C::f()` of a `const` or
            // `static` function value: a call of the value it reads (#1705,
            // #2752).
            E::Construct { enum_name, variant_name, fields: fields @ (EnumConstructPayload::Tuple(_) | EnumConstructPayload::Empty) }
                if self.checker.qualified_value_call_at(node.0.start, node.0.end).is_some() =>
            {
                let items = match fields {
                    EnumConstructPayload::Tuple(items) => items.as_slice(),
                    _ => &[],
                };
                self.qualified_value_call(b, node, enum_name, variant_name, items)
            }
            // A bare `C::f` naming a static method: its function value, a
            // read of the function as a free function's name is (#2746).
            E::Construct {
                enum_name,
                variant_name,
                fields: EnumConstructPayload::Unit,
            } if self.checker.static_method_value_at(node.0.start, node.0.end).is_some() => {
                let def = self.node_id(node).and_then(|id| self.sidecar.def_id(id));
                self.global(b, node, format!("{enum_name}::{variant_name}"), def)
            }
            // `Trait::m(args)`: the call the checker resolved within
            // `Trait`, under the name `qualified_trait_call_at` gives it.
            E::Construct {
                fields: fields @ (EnumConstructPayload::Empty | EnumConstructPayload::Tuple(_)),
                ..
            } if self.checker.qualified_trait_call_at(node.0.start, node.0.end).is_some() => {
                let args = match fields {
                    EnumConstructPayload::Tuple(items) => items.as_slice(),
                    _ => &[],
                };
                self.qualified_trait_call(b, node, args)
            }
            // `C::f(args)` / `C::f()` on a class is a static method call (a
            // bare `C::f` names a static field first, as in codegen).
            E::Construct {
                enum_name,
                variant_name,
                fields: fields @ (EnumConstructPayload::Unit | EnumConstructPayload::Empty | EnumConstructPayload::Tuple(_)),
            } if self.static_call(enum_name, variant_name, matches!(fields, EnumConstructPayload::Unit), node) => {
                let id = self.node_id(node);
                let overload = id.and_then(|i| self.sidecar.overload(i)).map(|o| o.candidate_id);
                let def = id.and_then(|i| self.sidecar.def_id(i));
                let mut args = match fields {
                    EnumConstructPayload::Tuple(items) => self.exprs(b, items),
                    _ => Vec::new(),
                };
                let ahead = self.named_args_in_source_order(b, span_of(node), &mut args);
                let call = self.emit(
                    b,
                    node,
                    HirKind::Call {
                        callee: Callee::Named { name: format!("{enum_name}::{variant_name}"), def, overload },
                        args,
                    },
                );
                self.after(b, span_of(node), ahead, call)
            }
            // `Class::field` of a class `static`: a static read.
            E::Construct {
                enum_name,
                variant_name,
                fields: EnumConstructPayload::Unit,
            } if self.class_static(enum_name, variant_name) => {
                let def = self.node_id(node).and_then(|id| self.sidecar.def_id(id));
                self.global(b, node, format!("{enum_name}::{variant_name}"), def)
            }
            E::Construct { enum_name, variant_name, fields } => {
                let (args, names) = match fields {
                    EnumConstructPayload::Unit | EnumConstructPayload::Empty => (Vec::new(), None),
                    EnumConstructPayload::Tuple(items) => (self.exprs(b, items), None),
                    EnumConstructPayload::Record(fields) => {
                        let src: Vec<HirId> = fields.iter().map(|f| self.expr(b, &f.value)).collect();
                        let names: Vec<String> = fields.iter().map(|f| f.name.to_string()).collect();
                        return self.record_variant(b, node, enum_name, variant_name, src, names);
                    }
                };
                self.make_variant(b, node, enum_name, variant_name, args, names)
            }
            E::Instantiate(class, args) => {
                let name = match peel(class).1.as_ref() {
                    E::Identifier(n) | E::Type(n) => n.to_string(),
                    other => other.to_string(),
                };
                let mut args = args.as_ref().map_or_else(Vec::new, |a| self.exprs(b, a));
                let ahead = self.named_args_in_source_order(b, span_of(node), &mut args);
                let invariants = match self.invariants.get(&name) {
                    Some(inv) if super::contract_level().checks_ensures() => inv.clone(),
                    _ => Vec::new(),
                };
                let fname = format!("new {name}");
                let made = self.emit(b, node, HirKind::Make { kind: MakeKind::Class(name), args });
                let made = self.after(b, span_of(node), ahead, made);
                // A readonly class's clauses, checked in any module whenever
                // contracts are on: the optimizer reads them as facts.
                if super::contract_level().checks_requires()
                    && let Some(facts) = self.facts_of(b.body.exprs[made.0 as usize].ty.as_ref())
                {
                    let facts = facts.clone();
                    return self.checked_new(b, span_of(node), made, &facts, &fname);
                }
                if invariants.is_empty() {
                    return made;
                }
                // `{ let self = new C(…); invariants; self }`
                b.body.contract_spans.extend(invariants.iter().map(|c| (c.span.start, c.span.end)));
                let span = span_of(node);
                let ty = b.body.exprs[made.0 as usize].ty.clone();
                b.scopes.push(HashMap::default());
                let this = b.local("self", ty.clone(), LocalKind::Let);
                let mut stmts = vec![self.synth(b, span, HirKind::Let { local: this, init: Some(made) }, Some(coil_ty::unit()))];
                for c in &invariants {
                    stmts.push(self.contract_check(b, c, &fname));
                }
                b.scopes.pop();
                let tail = self.synth(b, span, HirKind::Local(this), ty.clone());
                self.synth(b, span, HirKind::Block { stmts, tail: Some(tail) }, ty)
            }

            E::Access(base, field) => {
                let base = self.expr(b, base);
                let read = self.emit(b, node, HirKind::Field { base, name: field.to_string() });
                // A field a readonly class's checked clause bounds below
                // by zero (no `new` of the class skips the check).
                if super::contract_level().checks_requires()
                    && self.facts_of(b.body.exprs[base.0 as usize].ty.as_ref()).is_some_and(|f| f.nonneg.contains(*field))
                {
                    b.body.exprs[read.0 as usize].flags.insert(HirFlags::NONNEG);
                }
                read
            }
            E::OptionalAccess(base, field) => self.optional_access(b, node, base, field),
            E::Index(base, Some(index)) => {
                let base_id = self.expr(b, base);
                let index = self.expr(b, index);
                let base_ty = self.ty_at(b, base_id);
                let kind = index_kind(base_ty.as_ref());
                // An index straight into a literal (`[0, 4, 9][i]`) reads it
                // through a local holding the literal, as `let w = [..];
                // w[i]` does (#3118).
                if matches!(kind, IndexKind::Array | IndexKind::Tuple)
                    && matches!(b.body.exprs[base_id.0 as usize].kind, HirKind::Make { kind: MakeKind::Array | MakeKind::Tuple, .. })
                {
                    let span = span_of(node);
                    let local = b.local(&format!("$lit{}", b.body.locals.len()), base_ty.clone(), LocalKind::Let);
                    let bind = self.synth(b, span, HirKind::Let { local, init: Some(base_id) }, Some(coil_ty::unit()));
                    let base = self.synth(b, span, HirKind::Local(local), base_ty);
                    let read = self.emit(b, node, HirKind::Index { base, index, kind });
                    let ty = b.body.exprs[read.0 as usize].ty.clone();
                    return self.synth(b, span, HirKind::Block { stmts: vec![bind], tail: Some(read) }, ty);
                }
                // `[[1, 2], [3, 4]][i][j]`: the outer index goes inside the
                // block the inner one made, onto its read.
                if let HirKind::Block { stmts, tail: Some(inner) } = &b.body.exprs[base_id.0 as usize].kind
                    && stmts.len() == 1
                    && let HirKind::Let { local, .. } = b.body.exprs[stmts[0].0 as usize].kind
                    && b.body.locals[local.0 as usize].name.starts_with("$lit")
                    && matches!(b.body.exprs[inner.0 as usize].kind, HirKind::Index { .. })
                {
                    let (bind, inner) = (stmts[0], *inner);
                    let read = self.emit(b, node, HirKind::Index { base: inner, index, kind });
                    let ty = b.body.exprs[read.0 as usize].ty.clone();
                    let block = &mut b.body.exprs[base_id.0 as usize];
                    block.kind = HirKind::Block { stmts: vec![bind], tail: Some(read) };
                    block.ty = ty;
                    self.stamp(b, base_id);
                    return base_id;
                }
                self.emit(b, node, HirKind::Index { base: base_id, index, kind })
            }
            E::Index(_, None) => self.unsupported(b, node, "append outside assignment"),

            E::Call { name, args } => self.call(b, node, name, args.as_deref().unwrap_or(&[])),

            E::If(branches) => self.if_chain(b, node, branches),
            E::Branch(cond, body) => match cond {
                Some(cond) => {
                    let cond = self.expr(b, cond);
                    let cond = self.backing(b, cond);
                    let then = self.expr(b, body);
                    self.emit(b, node, HirKind::If { cond, then, els: None })
                }
                None => self.expr(b, body),
            },
            E::Loop { identifier, pattern, iterable, body, contracts } => {
                if contracts.is_empty() || !super::contract_level().checks_ensures() {
                    return self.loop_(b, node, identifier.as_ref(), pattern.as_ref(), iterable, body, &[]);
                }
                self.checked_loop(b, node, identifier.as_ref(), pattern.as_ref(), iterable, body, contracts)
            }
            E::Break => self.emit_ty(b, node, HirKind::Break, Some(coil_ty::never())),
            E::Continue => self.emit_ty(b, node, HirKind::Continue, Some(coil_ty::never())),
            E::Return(value) | E::ImplicitReturn(value) => self.return_(b, node, value),
            E::Raise(err) => {
                let err = self.expr(b, err);
                let ok = b.body.ret.as_ref().and_then(result_ok_err).map(|(ok, _)| ok);
                let err_ty = self.ty_at(b, err);
                let ty = match (ok, err_ty) {
                    (Some(ok), Some(e)) => Some(result_ty(ok, e)),
                    _ => b.body.ret.clone(),
                };
                if is_result_main(b) {
                    return self.main_err_panic(b, Some(node), span_of(node), err);
                }
                let make = self.synth_variant(b, span_of(node), common::BUILTIN_RESULT_ENUM, "Err", vec![err], ty);
                self.emit_ty(b, node, HirKind::Return(Some(make)), Some(coil_ty::never()))
            }
            E::Panic(msg) => {
                let msg = self.expr(b, msg);
                self.emit_ty(b, node, HirKind::Builtin { op: Builtin::Panic { explicit: true }, args: vec![msg] }, Some(coil_ty::never()))
            }
            E::Try(inner) => self.try_(b, node, inner),
            E::Coalesce(lhs, rhs) => self.coalesce(b, node, lhs, rhs),

            E::Match { scrutinee, arms } => {
                let arms: Vec<&MatchArm<'_>> = arms.iter().collect();
                self.match_(b, node, scrutinee, &arms)
            }
            E::IfLet { scrutinee, then_arm, else_arm } => {
                self.match_(b, node, scrutinee, &[then_arm, else_arm])
            }
            E::WhileLet { scrutinee, then_arm, on_miss } => {
                let m = self.match_(b, node, scrutinee, &[then_arm, on_miss]);
                let span = span_of(node);
                let body = self.synth(b, span, HirKind::Block { stmts: vec![m], tail: None }, Some(coil_ty::unit()));
                self.emit_ty(b, node, HirKind::Loop { body }, Some(coil_ty::unit()))
            }

            E::Lambda { args, body, borrows, .. } => self.lambda(b, node, args, body, borrows),
            E::Defer { .. } => {
                // A `defer` outside a block's statements: its copies and
                // the defer in a block of their own.
                let (mut stmts, defer) = self.defer(b, node);
                if stmts.is_empty() {
                    return defer;
                }
                stmts.push(defer);
                self.synth(b, span_of(node), HirKind::Block { stmts, tail: None }, Some(coil_ty::unit()))
            }
            E::Yield(value) | E::YieldFrom(value) => {
                let from = matches!(node.1.as_ref(), E::YieldFrom(_));
                let value = self.expr(b, value);
                // A yield's span is its operand's, so the span lookup would
                // give the yielded type: its value is what the next resume
                // sends (#2309).
                let ty = self
                    .node_id(node)
                    .and_then(|id| self.sidecar.ty(id).cloned().or_else(|| self.checker.lookup_at(id)))
                    .or_else(|| self.ty_of(node));
                let zero = if from { None } else { ty.as_ref().and_then(|t| self.zero_value(b, t)) };
                self.emit_ty(b, node, HirKind::Yield { value, from, zero }, ty)
            }
            E::Resume(handle, value) => {
                let handle = self.expr(b, handle);
                let value = value.as_ref().map(|v| {
                    let x = self.expr(b, v);
                    let ty = self.ty_at(b, x).map(coil_ty::option_ty);
                    self.synth_variant(b, span_of(v), common::BUILTIN_OPTION_ENUM, "Some", vec![x], ty)
                });
                self.emit(b, node, HirKind::Resume { handle, value, zero: None })
            }

            E::TypeOf(inner) => self.builtin(b, node, Builtin::TypeOf, std::slice::from_ref(inner)),
            E::Done(inner) => self.builtin(b, node, Builtin::Done, std::slice::from_ref(inner)),
            // `readonly` lives on the type only; the HIR sees the value, so
            // the passes that match an initializer's shape still see it.
            E::Readonly(inner) => self.expr(b, inner),
            E::Default(_) => self.builtin(b, node, Builtin::Default, &[]),

            // Items nested in a body (local functions, impls) build their own
            // bodies; the statement itself is a unit.
            E::Function { name, .. } => {
                let full = join(&b.body.name, name);
                let keys = vec![full.clone(), name.to_string()];
                self.function(node, &full, BodyKind::Function, None, &keys, &[]);
                self.emit_ty(b, node, HirKind::Lit(Lit::Unit), Some(coil_ty::unit()))
            }
            E::Class { .. } | E::EnumDecl { .. } | E::TypeAlias { .. } | E::Use { .. } => {
                self.emit_ty(b, node, HirKind::Lit(Lit::Unit), Some(coil_ty::unit()))
            }

            E::Member(_) => self.unsupported(b, node, "member"),
            E::MacroCall { .. } => self.unsupported(b, node, "unexpanded macro call"),
            E::Quote { .. } => self.unsupported(b, node, "quote"),
            E::Module(..) => self.unsupported(b, node, "nested module"),
            _ => self.unsupported(b, node, "declaration in expression position"),
        }
    }

    fn builtin(&mut self, b: &mut BodyBuilder, node: &Output<'_>, op: Builtin, args: &[Output<'_>]) -> HirId {
        let args = self.exprs(b, args);
        self.emit(b, node, HirKind::Builtin { op, args })
    }

    /// Type of a `let` local: the node's own or, for `let x = …` fragments,
    /// the init's (filled at the fragment).
    /// The trait `id` is packed into as an existential, when it is the
    /// packed value itself (a wrapper sharing its span has another type).
    fn packed_class(&self, b: &BodyBuilder, id: HirId) -> Option<String> {
        let e = &b.body.exprs[id.0 as usize];
        let pack = e
            .node
            .and_then(|n| self.checker.existential_pack_at(n))
            .or_else(|| self.checker.existential_pack_for_span(e.span.0, e.span.1))?;
        let subst = self.checker.subst();
        // `readonly` has no runtime form: a `readonly P` packs as a `P` (#1558).
        let ty = crate::typechecking::subst::apply_ty_prune(subst, e.ty.as_ref()?);
        (strip_readonly(&ty) == &crate::typechecking::subst::apply_ty_prune(subst, &pack.value_ty)).then(|| pack.class.clone())
    }

    fn local_ty(&self, node: &Output<'_>, _name: &str) -> Option<Ty> {
        self.ty_of(node).filter(|ty| !matches!(ty, Ty::Con(n) if n == coil_ty::UNIT))
    }

    fn ident(&mut self, b: &mut BodyBuilder, node: &Output<'_>, name: &str) -> HirId {
        if let Some(local) = b.lookup(name) {
            let ty = self.ty_of(node);
            let slot = &mut b.body.locals[local.0 as usize];
            if slot.ty.is_none() {
                slot.ty.clone_from(&ty);
            }
            // An assignment target has no type of its own: use the local's.
            let ty = ty.or_else(|| slot.ty.clone());
            return self.emit_ty(b, node, HirKind::Local(local), ty);
        }
        if name == "None" {
            return self.make_variant(b, node, common::BUILTIN_OPTION_ENUM, "None", Vec::new(), None);
        }
        // A bare unit variant (`Empty` for `ParseError::Empty`).
        let (start, end) = span_of(node);
        if let Some((enum_name, variant)) = self.checker.bare_construct_at(start, end) {
            let (enum_name, variant) = (enum_name.clone(), variant.clone());
            return self.make_variant(b, node, &enum_name, &variant, Vec::new(), None);
        }
        let def = self.node_id(node).and_then(|id| self.sidecar.def_id(id));
        self.global(b, node, name.to_string(), def)
    }

    /// A global read. An assignment or `++` target has no type of its own:
    /// a static takes its declared one.
    fn global(&self, b: &mut BodyBuilder, node: &Output<'_>, name: String, def: Option<DefId>) -> HirId {
        let own = self.ty_of(node);
        // A read of a `const` or static of type `()` (a unit `comptime`
        // expression's hidden const) is `()`: its initializer already ran
        // while compiling or in the prologue (#1798). An assignment target
        // has no type of its own, so it stays a global. An FFI type tag
        // (`ffi::types::Void`) is a signature operand, not a value.
        if own.as_ref().is_some_and(|t| matches!(strip_readonly(t), Ty::Con(n) if n == coil_ty::UNIT))
            && self.checker.ffi_type_tag_from_name(&name).is_none()
        {
            return self.emit_ty(b, node, HirKind::Lit(Lit::Unit), own);
        }
        let ty = own.or_else(|| self.static_ty(&name));
        self.emit_ty(b, node, HirKind::Global { name, def }, ty)
    }

    fn static_ty(&self, name: &str) -> Option<Ty> {
        let slot = match name.rsplit_once("::") {
            Some((owner, member)) if self.checker.has_impl(owner) => {
                let key = self.checker.resolve_class_key(owner).unwrap_or_else(|| owner.to_string());
                self.checker.static_slot_index(&format!("{key}::{member}"))
            }
            _ => self
                .checker
                .static_slot_index(name)
                .or_else(|| self.checker.static_slot_for_module_name(name)),
        }?;
        self.checker.static_slot_ty(slot).cloned()
    }

    /// `defer use (..) { body }`: the `let`s copying its captures, which
    /// go just before it in its block, and the defer itself.
    fn defer(&mut self, b: &mut BodyBuilder, node: &Output<'_>) -> (Vec<HirId>, HirId) {
        let Expression::Defer { captures, borrows, body } = node.1.as_ref() else {
            unreachable!("defer called on a defer");
        };
        // A capture is copied when the `defer` statement runs, as a
        // lambda's: `let x' = x` before the defer, whose body reads
        // `x'`, which nothing assigns. `use (mut x)` borrows `x`
        // and reads it when the defer runs.
        let span = span_of(node);
        let mut snapshots = Vec::new();
        let mut locals: Vec<Option<LocalId>> = Vec::with_capacity(captures.len());
        let mut copies: Vec<(String, LocalId)> = Vec::new();
        let mut reads: Vec<(LocalId, LocalId, HirId)> = Vec::new();
        for c in captures {
            let Some(src) = b.lookup(c) else {
                locals.push(None);
                continue;
            };
            if borrows.contains(c) {
                locals.push(Some(src));
                continue;
            }
            let ty = b.body.locals[src.0 as usize].ty.clone();
            let read = self.synth(b, span, HirKind::Local(src), ty.clone());
            let copy = b.temp(c, ty);
            b.body.locals[copy.0 as usize].kind = LocalKind::Let;
            snapshots.push(self.synth(b, span, HirKind::Let { local: copy, init: Some(read) }, Some(coil_ty::unit())));
            copies.push((c.to_string(), copy));
            reads.push((src, copy, read));
            locals.push(Some(copy));
        }
        // The thunk's frame copies each capture as one word (#1758):
        // it is never split into slots, as a lambda's capture. Nor is the
        // local a copy is made from: split, the copy would be a new object
        // built from its slots, not the one it names.
        for local in locals.iter().flatten().chain(reads.iter().map(|(src, _, _)| src)) {
            b.body.locals[local.0 as usize].captured = true;
        }
        b.scopes.push(copies.into_iter().collect());
        let body = self.expr(b, body);
        b.scopes.pop();
        // A lambda's capture has no type until a read gives it one:
        // the body's reads of the copy may be the first.
        for (src, copy, read) in reads {
            let ty = b.body.locals[src.0 as usize].ty.clone().or_else(|| b.body.locals[copy.0 as usize].ty.clone());
            for l in [src, copy] {
                let slot = &mut b.body.locals[l.0 as usize];
                if slot.ty.is_none() {
                    slot.ty.clone_from(&ty);
                }
            }
            let e = &mut b.body.exprs[read.0 as usize];
            if e.ty.is_none() {
                e.ty = ty;
            }
        }
        let defer = self.emit_ty(b, node, HirKind::Defer { captures: locals, body }, Some(coil_ty::unit()));
        (snapshots, defer)
    }

    fn block(&mut self, b: &mut BodyBuilder, node: &Output<'_>, items: &[Output<'_>], scoped: bool) -> HirId {
        if scoped {
            b.scopes.push(HashMap::default());
        }
        let mut stmts = Vec::with_capacity(items.len());
        for item in items {
            // A `defer` runs at the end of this block: its capture copies
            // are this block's statements, not a block of their own.
            let mut inner = item;
            while let Expression::ExprStatement(e) | Expression::Statement(e) | Expression::Expr(e) = inner.1.as_ref() {
                inner = e;
            }
            if matches!(inner.1.as_ref(), Expression::Defer { .. }) {
                let (lets, defer) = self.defer(b, inner);
                stmts.extend(lets);
                stmts.push(defer);
                continue;
            }
            stmts.push(self.expr(b, item));
        }
        if scoped {
            b.scopes.pop();
        }
        // The value of a block is its last expression unless it is a
        // `;`-terminated statement (a value block's are wrapped, #3785).
        let mut last = items.last();
        while let Some(Expression::Statement(e)) = last.map(|n| n.1.as_ref()) {
            last = Some(e);
        }
        let tail = match last.map(|n| n.1.as_ref()) {
            Some(Expression::ExprStatement(_)) | None => None,
            Some(_) => self.pop_tail(b, &mut stmts),
        };
        self.emit(b, node, HirKind::Block { stmts, tail })
    }

    /// An arena region's block (`docs/internals/memory-strategy.md`, step
    /// 4c): `{ enter; let r = { … }; exit; r }`, the block's value bound
    /// before the region closes. Which of its allocations the region makes
    /// is decided once the body is optimized (`hir::region`).
    fn region(&mut self, b: &mut BodyBuilder, node: &Output<'_>, items: &[Output<'_>]) -> HirId {
        let span = span_of(node);
        let enter = self.synth(b, span, HirKind::Builtin { op: Builtin::RegionEnter, args: Vec::new() }, Some(coil_ty::unit()));
        let inner = self.block(b, node, items, true);
        let ty = b.body.exprs[inner.0 as usize].ty.clone();
        let unit = ty.as_ref().is_none_or(|t| crate::layout::is_unit(&crate::typechecking::subst::apply_ty_prune(self.checker.subst(), t)) || matches!(t, Ty::Con(n) if n == "never"));
        let exit = self.synth(b, span, HirKind::Builtin { op: Builtin::RegionExit, args: Vec::new() }, Some(coil_ty::unit()));
        if unit {
            return self.synth(b, span, HirKind::Block { stmts: vec![enter, inner, exit], tail: None }, ty);
        }
        let r = b.temp("region", ty.clone());
        let bind = self.synth(b, span, HirKind::Let { local: r, init: Some(inner) }, Some(coil_ty::unit()));
        let read = self.synth(b, span, HirKind::Local(r), ty.clone());
        self.synth(b, span, HirKind::Block { stmts: vec![enter, bind, exit], tail: Some(read) }, ty)
    }

    fn fragment(&mut self, b: &mut BodyBuilder, node: &Output<'_>, items: &[Output<'_>]) -> HirId {
        // `let x[: T] = init` and `const x = init` parse as `[decl, init]`.
        if let [decl, init] = items {
            match decl.1.as_ref() {
                Expression::Variable(name, _) => {
                    let init = self.expr(b, init);
                    // `let x: Show = 1` holds the pack, not the packed `int`.
                    let ty = self
                        .packed_class(b, init)
                        .map(|class| Ty::Existential { class })
                        .or_else(|| self.local_ty(decl, name))
                        .or_else(|| self.ty_at(b, init));
                    let local = b.local(name, ty, LocalKind::Let);
                    return self.emit_ty(b, node, HirKind::Let { local, init: Some(init) }, Some(coil_ty::unit()));
                }
                Expression::Constant(name, ..) => {
                    let n = match name.1.as_ref() {
                        Expression::Identifier(n) => n.to_string(),
                        _ => "<const>".to_string(),
                    };
                    let init = self.expr(b, init);
                    let ty = self.ty_of(name).or_else(|| self.ty_at(b, init));
                    let local = b.local(&n, ty, LocalKind::Const);
                    return self.emit_ty(b, node, HirKind::Let { local, init: Some(init) }, Some(coil_ty::unit()));
                }
                _ => {}
            }
        }
        if let [one] = items {
            return self.expr(b, one);
        }
        let mut stmts = self.exprs(b, items);
        let tail = self.pop_tail(b, &mut stmts);
        self.emit(b, node, HirKind::Block { stmts, tail })
    }

    /// The last statement as the block's value, unless it is a binding.
    fn pop_tail(&self, b: &BodyBuilder, stmts: &mut Vec<HirId>) -> Option<HirId> {
        let last = *stmts.last()?;
        match b.body.exprs[last.0 as usize].kind {
            HirKind::Let { .. } | HirKind::LetPat { .. } | HirKind::Defer { .. } => None,
            _ => stmts.pop(),
        }
    }

    fn binary(&mut self, b: &mut BodyBuilder, node: &Output<'_>, l: &Output<'_>, r: &Output<'_>, op: &'static str) -> HirId {
        let lhs = self.expr(b, l);
        let rhs = self.expr(b, r);
        // `()` has one value: `==` is `true` and `!=` is `false`, once both
        // sides have run for their effects (#1426).
        if matches!(op, "==" | "!=") && self.unit_at(b, lhs) && self.unit_at(b, rhs) {
            let span = span_of(node);
            let value = self.synth(b, span, HirKind::Lit(Lit::Bool(op == "==")), Some(coil_ty::boolean()));
            return self.emit_ty(b, node, HirKind::Block { stmts: vec![lhs, rhs], tail: Some(value) }, Some(coil_ty::boolean()));
        }
        // A scalar-backed enum whose operator the checker typed as its
        // backing's (no instance of its own takes these operands) is that
        // primitive here: the operator is the backing type's (#2463).
        let primitive = !matches!(op, "==" | "!=" | "<" | "<=" | ">" | ">=") && self.ty_of(node).as_ref().is_some_and(is_builtin_scalar);
        let (lhs, rhs) = if primitive { (self.backing(b, lhs), self.backing(b, rhs)) } else { (lhs, rhs) };
        let op = resolve_bin(op, self.ty_at(b, lhs).as_ref(), self.ty_at(b, rhs).as_ref());
        let ty = self.ty_of(node).or_else(|| match op {
            BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => Some(coil_ty::boolean()),
            _ => self.ty_at(b, lhs),
        });
        if op == BinOp::IntPow && is_byte(ty.as_ref()) {
            return self.byte_pow(b, span_of(node), lhs, rhs);
        }
        let id = self.emit_ty(b, node, HirKind::Bin { op, lhs, rhs }, ty);
        let id = self.round_float32(b, id);
        self.wrap_byte(b, id)
    }

    fn unary(&mut self, b: &mut BodyBuilder, node: &Output<'_>, e: &Output<'_>, op: UnOp) -> HirId {
        let operand = self.expr(b, e);
        // As `binary`: `-Status::Ok` the checker typed `int` is on the
        // backing word; with an instance the node has the enum's type.
        let operand = if self.ty_of(node).as_ref().is_some_and(is_builtin_scalar) { self.backing(b, operand) } else { operand };
        let id = self.emit(b, node, HirKind::Un { op, operand });
        self.wrap_byte(b, id)
    }

    /// `id` as its backing word when it is a scalar-backed enum standing
    /// where its primitive is expected (an operand, a condition): the same
    /// word, typed as the backing.
    fn backing(&self, b: &mut BodyBuilder, id: HirId) -> HirId {
        let Some(backing) = self.ty_at(b, id).and_then(|ty| self.checker.scalar_backing_ty_of(&ty)) else {
            return id;
        };
        let span = b.body.exprs[id.0 as usize].span;
        self.synth(b, span, HirKind::Builtin { op: Builtin::Retype, args: vec![id] }, Some(backing))
    }

    /// `byte` `+ - * <<` and negation keep the low 8 bits of the int result
    /// (coil-lang#882): `id & 255`. Anything else is returned as is.
    fn wrap_byte(&self, b: &mut BodyBuilder, id: HirId) -> HirId {
        let e = &b.body.exprs[id.0 as usize];
        let wraps = match &e.kind {
            HirKind::Bin { op, .. } => matches!(op, BinOp::IntAdd | BinOp::IntSub | BinOp::IntMul | BinOp::Shl),
            HirKind::Un { op, .. } => *op == UnOp::Neg,
            _ => false,
        };
        if !wraps || !is_byte(e.ty.as_ref()) {
            return id;
        }
        let (span, ty) = (e.span, e.ty.clone());
        let mask = self.synth(b, span, HirKind::Lit(Lit::Int(255)), ty.clone());
        self.synth(b, span, HirKind::Bin { op: BinOp::BitAnd, lhs: id, rhs: mask }, ty)
    }

    /// `float32` `+ - * / % **`: the `float` op on the `f64`s that hold the
    /// operands, then the result rounded to a single (a cast to `float32`,
    /// `docs/internals/float32.md`). Anything else is returned as is.
    fn round_float32(&self, b: &mut BodyBuilder, id: HirId) -> HirId {
        let e = &b.body.exprs[id.0 as usize];
        let rounds = matches!(
            &e.kind,
            HirKind::Bin { op: BinOp::FloatAdd | BinOp::FloatSub | BinOp::FloatMul | BinOp::FloatDiv | BinOp::FloatRem | BinOp::FloatPow, .. }
        );
        if !rounds || !is_float32(e.ty.as_ref()) {
            return id;
        }
        let (span, ty) = (e.span, e.ty.clone());
        b.body.exprs[id.0 as usize].ty = Some(coil_ty::float());
        self.synth(b, span, HirKind::Cast { value: id }, ty)
    }

    /// `byte` `base ** exp` modulo 256 without an int overflow: square and
    /// multiply over the 8 bits of `exp`, masking every step.
    fn byte_pow(&self, b: &mut BodyBuilder, span: Span, base: HirId, exp: HirId) -> HirId {
        let byte = Some(coil_ty::byte());
        let unit = Some(coil_ty::unit());
        let mut stmts = Vec::new();
        let mut bind = |cx: &Self, b: &mut BodyBuilder, name: &str, init: HirId| {
            let t = b.temp(name, byte.clone());
            stmts.push(cx.synth(b, span, HirKind::Let { local: t, init: Some(init) }, unit.clone()));
            t
        };
        let lit = |cx: &Self, b: &mut BodyBuilder, n: i64| cx.synth(b, span, HirKind::Lit(Lit::Int(n)), Some(coil_ty::byte()));
        let read = |cx: &Self, b: &mut BodyBuilder, t: LocalId| cx.synth(b, span, HirKind::Local(t), Some(coil_ty::byte()));
        let bin = |cx: &Self, b: &mut BodyBuilder, op: BinOp, lhs: HirId, rhs: HirId| {
            cx.synth(b, span, HirKind::Bin { op, lhs, rhs }, Some(coil_ty::byte()))
        };
        let e = bind(self, b, "pow$exp", exp);
        let mut sq = bind(self, b, "pow$sq", base);
        let one = lit(self, b, 1);
        let mut acc = bind(self, b, "pow$acc", one);
        for i in 0..8 {
            // factor = bit * sq + (bit ^ 1): `sq` when bit `i` of `exp` is set, else 1.
            let ev = read(self, b, e);
            let k = lit(self, b, i);
            let shifted = bin(self, b, BinOp::Shr, ev, k);
            let one = lit(self, b, 1);
            let bit = bin(self, b, BinOp::BitAnd, shifted, one);
            let bit = bind(self, b, "pow$bit", bit);
            let bv = read(self, b, bit);
            let sv = read(self, b, sq);
            let taken = bin(self, b, BinOp::IntMul, bv, sv);
            let bv = read(self, b, bit);
            let one = lit(self, b, 1);
            let skipped = bin(self, b, BinOp::BitXor, bv, one);
            let factor = bin(self, b, BinOp::IntAdd, taken, skipped);
            let av = read(self, b, acc);
            let prod = bin(self, b, BinOp::IntMul, av, factor);
            let mask = lit(self, b, 255);
            let next = bin(self, b, BinOp::BitAnd, prod, mask);
            acc = bind(self, b, "pow$acc", next);
            if i < 7 {
                let l = read(self, b, sq);
                let r = read(self, b, sq);
                let prod = bin(self, b, BinOp::IntMul, l, r);
                let mask = lit(self, b, 255);
                let next = bin(self, b, BinOp::BitAnd, prod, mask);
                sq = bind(self, b, "pow$sq", next);
            }
        }
        let tail = read(self, b, acc);
        self.synth(b, span, HirKind::Block { stmts, tail: Some(tail) }, byte)
    }

    /// `x op= e` as `x = x op e`. The place is built twice (read and write);
    /// lowering evaluates a place's base once.
    fn compound_assign(&mut self, b: &mut BodyBuilder, node: &Output<'_>, target: &Output<'_>, op: AssignOp, value: &Output<'_>) -> HirId {
        let sym = match op {
            AssignOp::Add => "+",
            AssignOp::Sub => "-",
            AssignOp::Mul => "*",
            AssignOp::Div => "/",
            AssignOp::Mod => "%",
            AssignOp::Pow => "**",
            AssignOp::Shl => "<<",
            AssignOp::Shr => ">>",
            AssignOp::BitAnd => "&",
            AssignOp::BitOr => "|",
            AssignOp::BitXor => "^",
        };
        let read = self.expr(b, target);
        let rhs = self.expr(b, value);
        let lhs_ty = self.ty_at(b, read);
        // `x += Status::Ok` on an `int` `x` adds the backing word.
        let rhs = if lhs_ty.as_ref().is_some_and(is_builtin_scalar) { self.backing(b, rhs) } else { rhs };
        let bin_op = resolve_bin(sym, lhs_ty.as_ref(), self.ty_at(b, rhs).as_ref());
        let bin = if bin_op == BinOp::IntPow && is_byte(lhs_ty.as_ref()) {
            self.byte_pow(b, span_of(node), read, rhs)
        } else {
            let bin = self.synth(b, span_of(node), HirKind::Bin { op: bin_op, lhs: read, rhs }, lhs_ty);
            let bin = self.round_float32(b, bin);
            self.wrap_byte(b, bin)
        };
        let place = self.expr(b, target);
        self.fill_ty(b, place, bin);
        let id = self.emit(b, node, HirKind::Assign { place, value: bin });
        b.body.exprs[id.0 as usize].flags.insert(HirFlags::COMPOUND);
        self.bind_indices(b, read, place, id)
    }

    /// `id`, a store to `place` whose value reads the same place at `read`,
    /// with each index that must not run twice (`xs[f()] += 1`) bound ahead
    /// of it: `{ let t = f(); xs[t] = xs[t] + 1 }`. Every later pass then
    /// sees a place it can repeat. A computed base (`f(x).a[g()]`) runs
    /// before the indices, so such a place stays as it is.
    fn bind_indices(&mut self, b: &mut BodyBuilder, read: HirId, place: HirId, id: HirId) -> HirId {
        let mut found = Vec::new();
        let (mut r, mut p) = (read, place);
        loop {
            match (&b.body.expr(r).kind, &b.body.expr(p).kind) {
                (HirKind::Local(_), HirKind::Local(_)) | (HirKind::Global { .. }, HirKind::Global { .. }) => break,
                (HirKind::Field { base: rb, .. }, HirKind::Field { base: pb, .. }) => (r, p) = (*rb, *pb),
                (
                    HirKind::Index {
                        base: rb,
                        index,
                        kind: IndexKind::Array | IndexKind::Tuple,
                    },
                    HirKind::Index { base: pb, .. },
                ) => {
                    if !super::query::pure_index(&b.body, *index) {
                        found.push((r, p, *index));
                    }
                    (r, p) = (*rb, *pb);
                }
                _ => return id,
            }
        }
        if found.is_empty() {
            return id;
        }
        let mut stmts = Vec::with_capacity(found.len());
        // The innermost index runs first.
        for (r, p, index) in found.into_iter().rev() {
            let span = b.body.expr(index).span;
            let ty = self.ty_at(b, index);
            let t = b.temp("index", ty.clone());
            stmts.push(self.synth(b, span, HirKind::Let { local: t, init: Some(index) }, Some(coil_ty::unit())));
            for at in [r, p] {
                let local = self.synth(b, span, HirKind::Local(t), ty.clone());
                let HirKind::Index { index, .. } = &mut b.body.exprs[at.0 as usize].kind else {
                    unreachable!("matched above")
                };
                let old = std::mem::replace(index, local);
                if at == p {
                    super::inline::blank_tree(&mut b.body, old);
                }
            }
        }
        let e = b.body.expr(id);
        let (span, ty) = (e.span, e.ty.clone());
        self.synth(b, span, HirKind::Block { stmts, tail: Some(id) }, ty)
    }

    /// `x++` / `--x` as `x = x ± 1`, flagged `ADJUST` (and `PREFIX`): the
    /// node's value is the old or new `x`.
    fn adjust(&mut self, b: &mut BodyBuilder, node: &Output<'_>, op: AdjustOp, prefix: bool, target: &Output<'_>) -> HirId {
        let read = self.expr(b, target);
        // An element or field read may carry no type of its own; the
        // adjust's own value has the place's type.
        let ty = self.ty_at(b, read).or_else(|| self.ty_of(node)).or_else(|| self.element_ty(b, read));
        if b.body.exprs[read.0 as usize].ty.is_none() {
            b.body.exprs[read.0 as usize].ty = ty.clone();
            self.stamp(b, read);
        }
        let is_float = matches!(ty.as_ref().map(strip_readonly), Some(Ty::Con(n)) if coil_ty::is_float_name(n));
        let one = if is_float {
            let float = ty.clone().map(|t| strip_readonly(&t).clone());
            self.synth(b, span_of(node), HirKind::Lit(Lit::Float(1.0)), float)
        } else {
            self.synth(b, span_of(node), HirKind::Lit(Lit::Int(1)), Some(coil_ty::int()))
        };
        let sym = match op {
            AdjustOp::Inc => "+",
            AdjustOp::Dec => "-",
        };
        let bin_op = resolve_bin(sym, ty.as_ref(), ty.as_ref());
        let bin = self.synth(b, span_of(node), HirKind::Bin { op: bin_op, lhs: read, rhs: one }, ty.clone());
        let bin = self.round_float32(b, bin);
        let place = self.expr(b, target);
        self.fill_ty(b, place, bin);
        let id = self.emit_ty(b, node, HirKind::Assign { place, value: bin }, ty);
        let flags = &mut b.body.exprs[id.0 as usize].flags;
        flags.insert(HirFlags::ADJUST);
        flags.insert(HirFlags::COMPOUND);
        if prefix {
            flags.insert(HirFlags::PREFIX);
        }
        self.bind_indices(b, read, place, id)
    }

    /// `f(a, b)` on a named `f` declaring fewer parameters than it is given,
    /// as a curried `fn f(A a) -> B -> C` (its type `A -> B -> C` takes
    /// both): call `f` with the ones it declares, then the function it
    /// returns with the rest, as a closure does at run time (#1550). `keys`
    /// are the names `f`'s declaration may be registered under.
    fn split_over_application(&self, b: &mut BodyBuilder, call: HirId, keys: &[&str]) -> HirId {
        let HirKind::Call { callee: callee @ Callee::Named { .. }, args } = &b.body.exprs[call.0 as usize].kind else {
            return call;
        };
        // The declaration's own candidate, so its parameter count and its
        // scheme agree: a builtin's or a method's names may share the key.
        let Some([candidate]) = keys.iter().find_map(|k| self.checker.overload_candidates(k)) else {
            return call;
        };
        let declared = candidate.fixed_arity;
        let mut arrows = 0;
        let mut ty = &candidate.scheme.ty;
        while let Ty::Fun(_, ret) = strip_readonly(ty) {
            arrows += 1;
            ty = ret;
        }
        // A generic result (`fn id<T>(T x) -> T`) covers the rest when the
        // call instantiates it at a function type: the checker took them.
        let open_result =
            matches!(strip_readonly(ty), Ty::Var(v) if candidate.scheme.bounds.contains(v)) && arrows >= declared;
        if args.len() <= declared
            || candidate.is_rest
            || (arrows < args.len() && !open_result)
            || args.iter().any(|&a| matches!(b.body.exprs[a.0 as usize].kind, HirKind::Named { .. } | HirKind::Spread(_)))
        {
            return call;
        }
        let (callee, args) = (callee.clone(), args.clone());
        let (taken, rest) = args.split_at(declared);
        let Some(ty) = self.ty_at(b, call) else { return call };
        let Some(inner_ty) = rest
            .iter()
            .rev()
            .try_fold(ty.clone(), |acc, &a| Some(Ty::Fun(Box::new(self.ty_at(b, a)?), Box::new(acc))))
        else {
            return call;
        };
        let expr = &mut b.body.exprs[call.0 as usize];
        expr.kind = HirKind::Call { callee, args: taken.to_vec() };
        expr.ty = Some(inner_ty);
        self.stamp(b, call);
        let span = b.body.exprs[call.0 as usize].span;
        self.synth(b, span, HirKind::Call { callee: Callee::Value(call), args: rest.to_vec() }, Some(ty))
    }

    fn call(&mut self, b: &mut BodyBuilder, node: &Output<'_>, name: &Output<'_>, args: &[Output<'_>]) -> HirId {
        // `ffi::out()`: a zeroed C cell for an out-parameter.
        if Checker::is_ffi_out_call(name) && args.is_empty() {
            return self.out_cell(b, node);
        }
        // `ptr::null()`: the address 0.
        if Checker::is_ptr_null_call(name) && args.is_empty() {
            let zero = self.synth(b, span_of(node), HirKind::Lit(Lit::Int(0)), Some(coil_ty::int()));
            return self.emit(b, node, HirKind::Cast { value: zero });
        }
        use Expression as E;
        if let Some(&local) = b.olds.get(&(std::ptr::from_ref(node) as usize)) {
            let ty = b.body.locals[local.0 as usize].ty.clone();
            return self.emit_ty(b, node, HirKind::Local(local), ty);
        }
        let callee_node = peel(name);
        // `mut e` is `e`, marked for the binding it initializes.
        if let E::Identifier("__mut") = callee_node.1.as_ref()
            && let [arg] = args
        {
            let v = self.expr(b, arg);
            b.mut_marks.insert(v);
            return v;
        }
        // `__data(e)` is `e`: only its type differs, and a body's types hold
        // a `Matrix` as its data already.
        if let E::Identifier("__data") = callee_node.1.as_ref()
            && let [arg] = args
        {
            return self.expr(b, arg);
        }
        match callee_node.1.as_ref() {
            E::Identifier(n) if b.lookup(n).is_none() => {
                // `symbol::fn_key()`: this body's key, as a literal, so
                // inlining and mono clones keep the key of the source body.
                if args.is_empty()
                    && self.checker.prelude_fn_in_scope(n) == Some(crate::typechecking::PreludeFn::FnKey)
                    && let Some(name) = b.key_name.clone()
                {
                    if !b.generic {
                        return self.emit_ty(b, node, HirKind::Lit(Lit::Int(fn_key(&name))), Some(coil_ty::int()));
                    }
                    // Generic: each mono clone writes its instance's key here.
                    let span = span_of(node);
                    let text = format!(
                        "fn_key() in `{}` reached without its type arguments (a shared generic body); call it at concrete types",
                        b.body.name
                    );
                    let panic = self.contract_panic(b, span, text, false);
                    let zero = self.synth(b, span, HirKind::Lit(Lit::Int(0)), Some(coil_ty::int()));
                    let site = self.emit_ty(b, node, HirKind::Block { stmts: vec![panic], tail: Some(zero) }, Some(coil_ty::int()));
                    b.body.fn_key_sites.push((site, name));
                    return site;
                }
                if matches!(*n, "Some") {
                    let args = self.exprs(b, args);
                    return self.make_variant(b, node, common::BUILTIN_OPTION_ENUM, "Some", args, None);
                }
                if matches!(*n, "Ok" | "Err") {
                    let args = self.exprs(b, args);
                    return self.make_variant(b, node, common::BUILTIN_RESULT_ENUM, n, args, None);
                }
                // A bare variant constructor (`Bad(s)` for `ParseError::Bad`).
                let (start, end) = span_of(node);
                if let Some((enum_name, variant)) = self.checker.bare_construct_at(start, end) {
                    let (enum_name, variant) = (enum_name.clone(), variant.clone());
                    let args = self.exprs(b, args);
                    return self.make_variant(b, node, &enum_name, &variant, args, None);
                }
                let id = self.node_id(node);
                let def = self
                    .node_id(callee_node)
                    .and_then(|i| self.sidecar.def_id(i))
                    .or_else(|| id.and_then(|i| self.sidecar.def_id(i)));
                // `F(3)` for a `const F = sq` or a `static` holding a
                // function value, own or imported: a call of the value it
                // reads (#1685).
                if self.global_fn_value(n, def) {
                    let callee = self.expr(b, name);
                    // An imported one's type, when the read has none of its own.
                    if b.body.exprs[callee.0 as usize].ty.is_none() {
                        let interner = self.checker.def_interner();
                        let ty = def
                            .or_else(|| self.checker.def_id_of(n))
                            .and_then(|d| interner.info(d))
                            .and_then(|info| Some(format!("{}::{}", interner.module_path(info.module)?, info.name)))
                            .and_then(|fqn| self.checker.module_const_ty(&fqn).cloned().or_else(|| self.static_ty(&fqn)));
                        b.body.exprs[callee.0 as usize].ty = ty;
                    }
                    let args = self.exprs(b, args);
                    return self.emit(b, node, HirKind::Call { callee: Callee::Value(callee), args });
                }
                let overload = id.and_then(|i| self.sidecar.overload(i)).map(|o| o.candidate_id);
                let mut args = self.exprs(b, args);
                let stmts = self.named_args_in_source_order(b, span_of(node), &mut args);
                let call = self.emit(
                    b,
                    node,
                    HirKind::Call {
                        callee: Callee::Named { name: n.to_string(), def, overload },
                        args,
                    },
                );
                // An imported function's candidate is keyed by the module
                // its def names (`use m::adder` registers `m::adder`).
                let interner = self.checker.def_interner();
                let declared = def
                    .or_else(|| self.checker.def_id_of(n))
                    .and_then(|d| interner.info(d))
                    .and_then(|info| Some((interner.module_path(info.module)?, info.name.as_str())))
                    .and_then(|(module, short)| (!module.is_empty()).then(|| format!("{module}::{short}")));
                let keys: Vec<&str> = declared.as_deref().into_iter().chain([*n]).collect();
                let call = self.split_over_application(b, call, &keys);
                self.after(b, span_of(node), stmts, call)
            }
            E::QualifiedAccess { .. } if self.checker.qualified_trait_call_at(node.0.start, node.0.end).is_some() => {
                self.qualified_trait_call(b, node, args)
            }
            E::QualifiedAccess { owner, member } if self.checker.qualified_value_call_at(node.0.start, node.0.end).is_some() => {
                self.qualified_value_call(b, node, owner, member, args)
            }
            E::QualifiedAccess { owner, member } => {
                if self.checker.tag_for(owner, member).is_some() {
                    let args = self.exprs(b, args);
                    return self.make_variant(b, node, owner, member, args, None);
                }
                let id = self.node_id(node);
                let overload = id.and_then(|i| self.sidecar.overload(i)).map(|o| o.candidate_id);
                let def = self.node_id(callee_node).and_then(|i| self.sidecar.def_id(i));
                let mut args = self.exprs(b, args);
                let stmts = self.named_args_in_source_order(b, span_of(node), &mut args);
                let call = self.emit(
                    b,
                    node,
                    HirKind::Call {
                        callee: Callee::Named { name: format!("{owner}::{member}"), def, overload },
                        args,
                    },
                );
                let call = self.split_over_application(b, call, &[&format!("{owner}::{member}"), member]);
                self.after(b, span_of(node), stmts, call)
            }
            // `recv.f(args)` of a field holding a function, with no method
            // `f`: a call of the field's value, as `(recv.f)(args)` is
            // (#2752).
            E::Access(..) if let Some(ty) = self.checker.field_value_call_at(node.0.start, node.0.end).cloned() => {
                let callee = self.expr(b, name);
                b.body.exprs[callee.0 as usize].ty = Some(ty);
                let args = self.exprs(b, args);
                self.emit(b, node, HirKind::Call { callee: Callee::Value(callee), args })
            }
            // `recv.method(args)`. A parenthesized `(recv.field)(args)` is
            // not one: it calls the function the field holds, as the checker
            // typed it (#2472), and takes the last arm.
            E::Access(recv, method) if matches!(name.1.as_ref(), E::Access(..)) => {
                let mut recv = self.expr(b, recv);
                // A typed C pointer's `read`, `write`, `at` and `is_null`:
                // raw loads and stores at its address.
                if let Some(ptr_ty) = self.ty_at(b, recv).map(|t| crate::typechecking::subst::apply_ty_prune(self.checker.subst(), &t))
                    && let Some(pointee) = coil_ty::ptr_pointee(&ptr_ty).map(str::to_string)
                    && matches!(*method, "read" | "write" | "at" | "is_null")
                {
                    let args = self.exprs(b, args);
                    return self.ptr_method(b, node, recv, &ptr_ty, &pointee, method, args);
                }
                // Expose an immediate step projection to the same lowering
                // as an explicit match. A shared generic method would need
                // to reconstruct the enum just to take it apart again.
                if args.is_empty() && matches!(b.body.expr(recv).kind, HirKind::Resume { .. })
                    && let Some(Ty::App(head, slots)) = self.ty_at(b, recv)
                    && matches!(head.as_ref(), Ty::Con(n) if n == "GeneratorStep")
                    && let [item, result] = slots.as_slice()
                    && let Some((variant, ty, message)) = match *method {
                        "expect_yield" => Some(("Yielded", item, "expected a yield, generator finished")),
                        "expect_return" => Some(("Returned", result, "expected completion, generator yielded")),
                        _ => None,
                    }
                    && matches!(ty, Ty::Con(_))
                {
                    let span = span_of(node);
                    let local = b.temp("payload", Some(ty.clone()));
                    let pat = self.variant_pat("GeneratorStep", variant, HirPatFields::Tuple(vec![HirPat::Bind(local)]));
                    let body = self.synth(b, span, HirKind::Local(local), Some(ty.clone()));
                    let text = self.synth(b, span, HirKind::Lit(Lit::Str(message.into())), Some(coil_ty::string()));
                    let kind = HirKind::Builtin { op: Builtin::Panic { explicit: true }, args: vec![text] };
                    let panic = self.synth(b, span, kind, Some(coil_ty::never()));
                    let arms = vec![HirArm { pat, body }, HirArm { pat: HirPat::Wild, body: panic }];
                    return self.emit(b, node, HirKind::Match { scrutinee: recv, arms });
                }
                let mut args = self.exprs(b, args);
                let mut stmts = self.named_args_in_source_order(b, span_of(node), &mut args);
                // The receiver still runs first: one that is not a plain
                // read goes into a temp ahead of the argument temps.
                if !stmts.is_empty() && !Self::place(b, recv) {
                    let span = span_of(node);
                    let ty = self.ty_at(b, recv);
                    let t = b.temp("recv", ty.clone());
                    let init = self.synth(b, span, HirKind::Let { local: t, init: Some(recv) }, Some(coil_ty::unit()));
                    stmts.insert(0, init);
                    recv = self.synth(b, span, HirKind::Local(t), ty);
                }
                // `opt.unwrap_or(0)`: a literal can run in the arm it is for.
                // Passes see the `match`, not a call that hides one.
                if *method == "unwrap_or"
                    && let [fallback] = args.as_slice()
                    && match b.body.expr(*fallback).kind {
                        HirKind::Lit(_) => true,
                        HirKind::Un { op: UnOp::Neg, operand } => matches!(b.body.expr(operand).kind, HirKind::Lit(_)),
                        _ => false,
                    }
                    && self.ok_ty(b, recv).is_some_and(|ty| self.ty_at(b, *fallback).as_ref() == Some(&ty))
                {
                    let call = self.value_or(b, node, recv, *fallback);
                    return self.after(b, span_of(node), stmts, call);
                }
                let mut all = vec![recv];
                all.extend(args);
                let call = self.emit(b, node, HirKind::Call { callee: Callee::Method { name: method.to_string() }, args: all });
                self.after(b, span_of(node), stmts, call)
            }
            _ => {
                let callee = self.expr(b, name);
                let args = self.exprs(b, args);
                self.emit(b, node, HirKind::Call { callee: Callee::Value(callee), args })
            }
        }
    }

    /// `Trait::m(args)`: a named call of the method (the checker recorded
    /// its dictionary or instance at this node).
    fn qualified_trait_call(&mut self, b: &mut BodyBuilder, node: &Output<'_>, args: &[Output<'_>]) -> HirId {
        let (start, end) = span_of(node);
        let name = self.checker.qualified_trait_call_at(start, end).unwrap_or_default().to_string();
        let id = self.node_id(node);
        let def = id.and_then(|i| self.sidecar.def_id(i));
        let overload = id.and_then(|i| self.sidecar.overload(i)).map(|o| o.candidate_id);
        let mut args = self.exprs(b, args);
        let stmts = self.named_args_in_source_order(b, span_of(node), &mut args);
        let call = self.emit(b, node, HirKind::Call { callee: Callee::Named { name, def, overload }, args });
        self.after(b, span_of(node), stmts, call)
    }

    /// `owner::member(args)` the checker typed as a call of the `const` or
    /// `static` function value `owner::member` (#1705): read it, then call
    /// the value, as a bare `F(args)` is.
    fn qualified_value_call(&mut self, b: &mut BodyBuilder, node: &Output<'_>, owner: &str, member: &str, args: &[Output<'_>]) -> HirId {
        let ty = self.checker.qualified_value_call_at(node.0.start, node.0.end).cloned();
        let callee = self.synth(b, span_of(node), HirKind::Global { name: format!("{owner}::{member}"), def: None }, ty);
        let args = self.exprs(b, args);
        self.emit(b, node, HirKind::Call { callee: Callee::Value(callee), args })
    }

    /// Whether the bare `name` (resolved to `def`) reads a `const` or
    /// `static` (whose value a call of `name` calls) rather than naming a
    /// function.
    fn global_fn_value(&self, name: &str, def: Option<DefId>) -> bool {
        if self.checker.static_slot_index(name).is_some() || self.checker.static_slot_for_module_name(name).is_some() {
            return true;
        }
        def.or_else(|| self.checker.def_id_of(name))
            .and_then(|d| self.checker.def_interner().info(d))
            .is_some_and(|info| matches!(info.kind, DefKind::Static | DefKind::Const))
    }

    /// `Owner::member` in construct form calls a class's static method.
    /// `owner::member` names a static field of class `owner`.
    fn class_static(&self, owner: &str, member: &str) -> bool {
        if self.checker.tag_for(owner, member).is_some() {
            return false;
        }
        // `module::NAME`: another module's `const` or `static` (#1207).
        if !self.checker.has_impl(owner) {
            let fqn = format!("{owner}::{member}");
            return self.checker.module_const_ty(&fqn).is_some() || self.checker.static_slot_index(&fqn).is_some();
        }
        let key = self.checker.resolve_class_key(owner).unwrap_or_else(|| owner.to_string());
        self.checker.static_slot_index(&format!("{key}::{member}")).is_some()
    }

    fn static_call(&self, owner: &str, member: &str, bare: bool, node: &Output<'_>) -> bool {
        if self.checker.tag_for(owner, member).is_some() {
            return false;
        }
        // `T::m(..)` / `int::m(..)` on a non-class owner (no static fields,
        // so even the bare form): a static trait method the typechecker
        // dispatched through a bound or a ground instance.
        if !self.checker.has_impl(owner) {
            let (start, end) = (node.0.start, node.0.end);
            return self.node_id(node).is_some_and(|id| {
                self.checker.bound_method_call_at(id).is_some() || self.checker.call_dicts_at(id).is_some()
            }) || self.checker.bound_method_call_for_span(start, end).is_some()
                || self.checker.call_dicts_for_span(start, end).is_some();
        }
        let key = self.checker.resolve_class_key(owner).unwrap_or_else(|| owner.to_string());
        !(bare && self.checker.static_slot_index(&format!("{key}::{member}")).is_some())
    }

    /// `E::V { f: a, .. }`: the payload is in declaration order, whatever
    /// order the call site names the
    /// fields in. Shuffled arguments with effects still run in source order,
    /// through temps.
    fn record_variant(&mut self, b: &mut BodyBuilder, node: &Output<'_>, enum_name: &str, variant: &str, src: Vec<HirId>, names: Vec<String>) -> HirId {
        let decl = self.checker.payload_tys_for(enum_name, variant);
        let order: Option<Vec<usize>> = decl.iter().map(|(d, _)| names.iter().position(|n| n == d)).collect();
        let Some(order) = order.filter(|o| o.len() == src.len() && o.iter().enumerate().any(|(i, &j)| i != j)) else {
            return self.make_variant(b, node, enum_name, variant, src, Some(names));
        };
        let decl_names = order.iter().map(|&j| names[j].clone()).collect();
        let pure = src.iter().all(|&a| matches!(b.body.exprs[a.0 as usize].kind, HirKind::Lit(_) | HirKind::Local(_)));
        if pure {
            let args = order.iter().map(|&j| src[j]).collect();
            return self.make_variant(b, node, enum_name, variant, args, Some(decl_names));
        }
        let span = span_of(node);
        let mut stmts = Vec::with_capacity(src.len());
        let mut reads = Vec::with_capacity(src.len());
        for (&arg, name) in src.iter().zip(&names) {
            let ty = self.ty_at(b, arg);
            let t = b.temp(name, ty.clone());
            stmts.push(self.synth(b, span, HirKind::Let { local: t, init: Some(arg) }, Some(coil_ty::unit())));
            reads.push(self.synth(b, span, HirKind::Local(t), ty));
        }
        let args = order.iter().map(|&j| reads[j]).collect();
        let make = self.make_variant(b, node, enum_name, variant, args, Some(decl_names));
        let ty = self.ty_at(b, make);
        self.synth(b, span, HirKind::Block { stmts, tail: Some(make) }, ty)
    }

    /// Named arguments run in the order they are written (#1365): the
    /// call shapes them into the parameter or field order the checker
    /// matched ([`NamedArgSlots`](crate::typechecking::infer::NamedArgSlots))
    /// later, so when that order differs from the source order each
    /// argument that is not a literal is read into a temp first, in source
    /// order. Returns the `let`s to run ahead of the call.
    fn named_args_in_source_order(&mut self, b: &mut BodyBuilder, span: Span, args: &mut [HirId]) -> Vec<HirId> {
        let named = |b: &BodyBuilder, a: HirId| matches!(b.body.exprs[a.0 as usize].kind, HirKind::Named { .. });
        let lit = |b: &BodyBuilder, a: HirId| matches!(b.body.exprs[a.0 as usize].kind, HirKind::Lit(_));
        // Reads and arithmetic on them: nothing an argument runs can change.
        fn pure(b: &BodyBuilder, a: HirId) -> bool {
            match &b.body.exprs[a.0 as usize].kind {
                HirKind::Lit(_) | HirKind::Local(_) | HirKind::Global { .. } => true,
                HirKind::Named { value, .. } | HirKind::Un { operand: value, .. } | HirKind::Field { base: value, .. } => pure(b, *value),
                HirKind::Bin { lhs, rhs, .. } | HirKind::Logic { lhs, rhs, .. } => pure(b, *lhs) && pure(b, *rhs),
                _ => false,
            }
        }
        let value = |b: &BodyBuilder, a: HirId| match b.body.exprs[a.0 as usize].kind {
            HirKind::Named { value, .. } => value,
            _ => a,
        };
        if !args.iter().any(|&a| named(b, a))
            || args.iter().any(|&a| matches!(b.body.exprs[a.0 as usize].kind, HirKind::Spread(_)))
            || args.iter().filter(|&&a| !lit(b, value(b, a))).count() < 2
            || args.iter().all(|&a| pure(b, a))
            || self
                .checker
                .named_arg_slots(span.0, span.1)
                .is_some_and(|record| record.slots.is_sorted())
        {
            return Vec::new();
        }
        let mut stmts = Vec::new();
        for (i, arg) in args.iter_mut().enumerate() {
            let v = value(b, *arg);
            if lit(b, v) {
                continue;
            }
            let ty = self.ty_at(b, v);
            let t = b.temp(&format!("arg{i}"), ty.clone());
            stmts.push(self.synth(b, span, HirKind::Let { local: t, init: Some(v) }, Some(coil_ty::unit())));
            let read = self.synth(b, span, HirKind::Local(t), ty);
            match &mut b.body.exprs[arg.0 as usize].kind {
                HirKind::Named { value, .. } => *value = read,
                _ => *arg = read,
            }
        }
        stmts
    }

    /// A read of a local, a global or a field of one: a method receiver
    /// that names its object rather than computing it.
    fn place(b: &BodyBuilder, a: HirId) -> bool {
        match &b.body.exprs[a.0 as usize].kind {
            HirKind::Local(_) | HirKind::Global { .. } => true,
            HirKind::Field { base, .. } => Self::place(b, *base),
            _ => false,
        }
    }

    /// `call` run after `stmts` (the source-order argument temps).
    /// `p.read()`, `p.write(v)`, `p.at(i)`, `p.is_null()` on `p: ptr<T>`
    /// (`ptr_ty`, pointing at `pointee`): the address as an `int`, then
    /// `mem::raw` loads and stores of `T`'s C layout, which every engine
    /// lowers to its own loads and stores.
    #[allow(clippy::too_many_arguments)]
    fn ptr_method(&mut self, b: &mut BodyBuilder, node: &Output<'_>, recv: HirId, ptr_ty: &Ty, pointee: &str, method: &str, args: Vec<HirId>) -> HirId {
        let span = span_of(node);
        let int = coil_ty::int();
        let addr = self.synth(b, span, HirKind::Cast { value: recv }, Some(int.clone()));
        let t = b.temp("addr", Some(int.clone()));
        let mut stmts = Vec::new();
        let at = |this: &mut Self, b: &mut BodyBuilder| this.synth(b, span, HirKind::Local(t), Some(coil_ty::int()));
        let value = match method {
            "is_null" => {
                let a = at(self, b);
                let zero = self.synth(b, span, HirKind::Lit(Lit::Int(0)), Some(int.clone()));
                self.synth(b, span, HirKind::Bin { op: BinOp::Eq, lhs: a, rhs: zero }, Some(coil_ty::boolean()))
            }
            "at" => {
                let size = self.c_size_of(pointee);
                let a = at(self, b);
                let i = args.first().copied().unwrap_or_else(|| self.synth(b, span, HirKind::Lit(Lit::Int(0)), Some(coil_ty::int())));
                let n = self.synth(b, span, HirKind::Lit(Lit::Int(size)), Some(int.clone()));
                let off = self.synth(b, span, HirKind::Bin { op: BinOp::IntMul, lhs: i, rhs: n }, Some(int.clone()));
                let sum = self.synth(b, span, HirKind::Bin { op: BinOp::IntAdd, lhs: a, rhs: off }, Some(int.clone()));
                self.synth(b, span, HirKind::Cast { value: sum }, Some(ptr_ty.clone()))
            }
            "read" => self.ptr_load(b, span, t, 0, pointee),
            _ => {
                let v = args.first().copied().unwrap_or_else(|| self.synth(b, span, HirKind::Lit(Lit::Unit), Some(coil_ty::unit())));
                let vty = self.ty_at(b, v);
                let vt = b.temp("value", vty);
                stmts.push(self.synth(b, span, HirKind::Let { local: vt, init: Some(v) }, Some(coil_ty::unit())));
                self.ptr_store(b, span, t, 0, pointee, vt, &mut stmts);
                self.synth(b, span, HirKind::Make { kind: MakeKind::Tuple, args: Vec::new() }, Some(coil_ty::unit()))
            }
        };
        let ty = self.ty_at(b, value);
        let body = if stmts.is_empty() { value } else { self.synth(b, span, HirKind::Block { stmts, tail: Some(value) }, ty.clone()) };
        // The address bound once, as a `match` binds its scrutinee: the
        // value is the node's own, which a field read can take apart.
        let arms = vec![HirArm { pat: HirPat::Bind(t), body }];
        let id = self.emit(b, node, HirKind::Match { scrutinee: addr, arms });
        if b.body.exprs[id.0 as usize].ty.is_none() {
            b.body.exprs[id.0 as usize].ty = ty;
        }
        id
    }

    /// The target's C layouts of the `extern struct`s.
    fn c_layouts(&self) -> Vec<common::CStructLayout> {
        let defs = self.checker.c_structs().iter().map(|d| (d.name.clone(), d.fields.clone()));
        common::compute_c_struct_layouts_for(defs, self.checker.host_grants().target_ptr_bytes()).unwrap_or_default()
    }

    /// The C size in bytes of a pointer's pointee.
    fn c_size_of(&self, pointee: &str) -> i64 {
        let ptr = i64::from(self.checker.host_grants().target_ptr_bytes());
        match pointee {
            "int8" | "uint8" | "bool" | "byte" => 1,
            "int16" | "uint16" => 2,
            "int32" | "uint32" | "float32" => 4,
            "int" | "uint64" | "float" => 8,
            n if n == coil_ty::FFI_PTR || n.starts_with(coil_ty::PTR_TO_PREFIX) => ptr,
            key => self
                .checker
                .c_structs()
                .iter()
                .position(|d| d.key == key)
                .and_then(|id| self.c_layouts().get(id).map(|l| i64::from(l.size)))
                .unwrap_or(ptr),
        }
    }

    /// A call of host native `name` (a `mem::raw` or `prelude::ffi` one).
    fn native_call(&mut self, b: &mut BodyBuilder, span: Span, name: &str, args: Vec<HirId>, ty: Ty) -> HirId {
        let callee = Callee::Named { name: name.to_string(), def: None, overload: None };
        self.synth(b, span, HirKind::Call { callee, args }, Some(ty))
    }

    /// `addr + off` as an `int`, `addr` the local holding the address.
    fn ptr_offset(&mut self, b: &mut BodyBuilder, span: Span, addr: LocalId, off: i64) -> HirId {
        let a = self.synth(b, span, HirKind::Local(addr), Some(coil_ty::int()));
        if off == 0 {
            return a;
        }
        let n = self.synth(b, span, HirKind::Lit(Lit::Int(off)), Some(coil_ty::int()));
        self.synth(b, span, HirKind::Bin { op: BinOp::IntAdd, lhs: a, rhs: n }, Some(coil_ty::int()))
    }

    /// The `(load, store, bytes)` natives of an integer word of `bytes`.
    fn raw_width(bytes: i64) -> (&'static str, &'static str) {
        match bytes {
            1 => ("mem_load8", "mem_store8"),
            2 => ("mem_load16", "mem_store16"),
            4 => ("mem_load32", "mem_store32"),
            _ => ("mem_load64", "mem_store64"),
        }
    }

    /// Read a `pointee` at `addr + off` as its Coil value.
    fn ptr_load(&mut self, b: &mut BodyBuilder, span: Span, addr: LocalId, off: i64, pointee: &str) -> HirId {
        let int = coil_ty::int();
        let lit = |this: &mut Self, b: &mut BodyBuilder, n: i64| this.synth(b, span, HirKind::Lit(Lit::Int(n)), Some(coil_ty::int()));
        let size = self.c_size_of(pointee);
        let at = self.ptr_offset(b, span, addr, off);
        let (load, _) = Self::raw_width(size);
        match pointee {
            // The struct's record, field by field.
            key if self.checker.c_structs().iter().any(|d| d.key == key) => {
                let id = self.checker.c_structs().iter().position(|d| d.key == key).unwrap_or(0);
                let layouts = self.c_layouts();
                let Some(layout) = layouts.get(id) else { return lit(self, b, 0) };
                let def = self.checker.c_structs()[id].clone();
                let mut fields: Vec<(String, HirId)> = Vec::new();
                for ((name, enc), &foff) in layout.fields.iter().zip(&layout.offsets) {
                    let field_pointee = self.field_pointee(&def, name, *enc);
                    let v = self.ptr_load(b, span, addr, off + i64::from(foff), &field_pointee);
                    fields.push((name.clone(), v));
                }
                fields.sort_by(|x, y| x.0.cmp(&y.0));
                let ty = self.checker.c_struct_record(id as u32);
                let (names, args): (Vec<String>, Vec<HirId>) = fields.into_iter().unzip();
                self.synth(b, span, HirKind::Make { kind: MakeKind::Record(names), args }, Some(ty))
            }
            "float" => {
                let bits = self.native_call(b, span, load, vec![at], int);
                self.synth(b, span, HirKind::Builtin { op: Builtin::Retype, args: vec![bits] }, Some(coil_ty::float()))
            }
            "float32" => {
                let bits = self.native_call(b, span, load, vec![at], int);
                let wide = self.native_call(b, span, "ffi_f32_from_bits", vec![bits], coil_ty::float());
                self.synth(b, span, HirKind::Cast { value: wide }, Some(coil_ty::float32()))
            }
            "bool" => {
                let v = self.native_call(b, span, load, vec![at], int);
                let zero = lit(self, b, 0);
                self.synth(b, span, HirKind::Bin { op: BinOp::Ne, lhs: v, rhs: zero }, Some(coil_ty::boolean()))
            }
            "byte" => {
                let v = self.native_call(b, span, load, vec![at], int);
                self.synth(b, span, HirKind::Cast { value: v }, Some(coil_ty::byte()))
            }
            // A signed C integer: sign-extended from its width.
            "int8" | "int16" | "int32" => {
                let v = self.native_call(b, span, load, vec![at], int.clone());
                let shift = 64 - 8 * size;
                let n = lit(self, b, shift);
                let up = self.synth(b, span, HirKind::Bin { op: BinOp::Shl, lhs: v, rhs: n }, Some(int.clone()));
                let n = lit(self, b, shift);
                self.synth(b, span, HirKind::Bin { op: BinOp::Shr, lhs: up, rhs: n }, Some(int))
            }
            n if n == coil_ty::FFI_PTR || n.starts_with(coil_ty::PTR_TO_PREFIX) => {
                let v = self.native_call(b, span, load, vec![at], int);
                self.synth(b, span, HirKind::Cast { value: v }, Some(Ty::Con(n.to_string())))
            }
            _ => self.native_call(b, span, load, vec![at], int),
        }
    }

    /// The pointee name of `def`'s field `name` (encoded tag `enc`), as
    /// [`Self::ptr_load`] and [`Self::ptr_store`] take it.
    fn field_pointee(&self, def: &crate::typechecking::infer::CStructDef, name: &str, enc: u32) -> String {
        use common::tag;
        let (t, aux) = common::decode_tag_operand(enc);
        let named = match t {
            tag::STRUCT => return self.checker.c_structs().get(aux as usize).map_or_else(String::new, |d| d.key.clone()),
            tag::PTR => {
                return def
                    .typed_pointers
                    .iter()
                    .find(|(n, _)| n == name)
                    .and_then(|(_, ty)| match ty {
                        Ty::Con(n) => Some(n.clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| coil_ty::FFI_PTR.to_string());
            }
            tag::INT => "int",
            tag::FLOAT => "float",
            tag::FLOAT32 => "float32",
            tag::BOOL => "bool",
            tag::INT8 => "int8",
            tag::INT16 => "int16",
            tag::INT32 => "int32",
            tag::UINT8 => "uint8",
            tag::UINT16 => "uint16",
            tag::UINT32 => "uint32",
            _ => "uint64",
        };
        named.to_string()
    }

    /// Store local `value`, a `pointee`, at `addr + off` in its C layout.
    #[allow(clippy::too_many_arguments)]
    fn ptr_store(&mut self, b: &mut BodyBuilder, span: Span, addr: LocalId, off: i64, pointee: &str, value: LocalId, stmts: &mut Vec<HirId>) {
        let int = coil_ty::int();
        let vty = b.body.locals.get(value.0 as usize).and_then(|l| l.ty.clone());
        let v = self.synth(b, span, HirKind::Local(value), vty);
        self.ptr_store_value(b, span, addr, off, pointee, v, stmts, &int);
    }

    #[allow(clippy::too_many_arguments)]
    fn ptr_store_value(&mut self, b: &mut BodyBuilder, span: Span, addr: LocalId, off: i64, pointee: &str, v: HirId, stmts: &mut Vec<HirId>, int: &Ty) {
        let size = self.c_size_of(pointee);
        let (_, store) = Self::raw_width(size);
        if let Some(id) = self.checker.c_structs().iter().position(|d| d.key == pointee) {
            let layouts = self.c_layouts();
            let Some(layout) = layouts.get(id) else { return };
            let def = self.checker.c_structs()[id].clone();
            let rec_ty = self.ty_at(b, v);
            let rt = b.temp("record", rec_ty);
            stmts.push(self.synth(b, span, HirKind::Let { local: rt, init: Some(v) }, Some(coil_ty::unit())));
            let record = self.checker.c_struct_record(id as u32);
            for ((name, enc), &foff) in layout.fields.iter().zip(&layout.offsets) {
                let field_pointee = self.field_pointee(&def, name, *enc);
                let base = self.synth(b, span, HirKind::Local(rt), Some(record.clone()));
                let fty = match &record {
                    Ty::Record { fields } => fields.iter().find(|(n, _)| n == name).map(|(_, t)| t.clone()),
                    _ => None,
                };
                let fv = self.synth(b, span, HirKind::Field { base, name: name.clone() }, fty);
                self.ptr_store_value(b, span, addr, off + i64::from(foff), &field_pointee, fv, stmts, int);
            }
            return;
        }
        let word = match pointee {
            "float" => self.synth(b, span, HirKind::Builtin { op: Builtin::Retype, args: vec![v] }, Some(int.clone())),
            "float32" => {
                let wide = self.synth(b, span, HirKind::Cast { value: v }, Some(coil_ty::float()));
                self.native_call(b, span, "ffi_f32_bits", vec![wide], int.clone())
            }
            "bool" | "byte" => self.synth(b, span, HirKind::Cast { value: v }, Some(int.clone())),
            n if n == coil_ty::FFI_PTR || n.starts_with(coil_ty::PTR_TO_PREFIX) => self.synth(b, span, HirKind::Cast { value: v }, Some(int.clone())),
            _ => v,
        };
        let at = self.ptr_offset(b, span, addr, off);
        stmts.push(self.native_call(b, span, store, vec![at, word], coil_ty::unit()));
    }

    fn after(&mut self, b: &mut BodyBuilder, span: Span, stmts: Vec<HirId>, call: HirId) -> HirId {
        if stmts.is_empty() {
            return call;
        }
        let ty = self.ty_at(b, call);
        self.synth(b, span, HirKind::Block { stmts, tail: Some(call) }, ty)
    }

    fn make_variant(&mut self, b: &mut BodyBuilder, node: &Output<'_>, enum_name: &str, variant: &str, args: Vec<HirId>, fields: Option<Vec<String>>) -> HirId {
        let tag = self.checker.tag_for(enum_name, variant);
        self.emit(
            b,
            node,
            HirKind::Make {
                kind: MakeKind::Variant {
                    enum_name: enum_name.to_string(),
                    variant: variant.to_string(),
                    tag,
                    fields,
                },
                args,
            },
        )
    }

    /// The zero of `ty` where it is an object (#2717): see
    /// [`super::synth::zero_value`].
    fn zero_value(&self, b: &mut BodyBuilder, ty: &Ty) -> Option<HirId> {
        let ty = crate::typechecking::subst::apply_ty_prune(self.checker.subst(), ty);
        super::synth::zero_value(self.checker, &mut b.body.exprs, &ty)
    }

    /// Wrap every completion, including returns introduced by ? and raise.
    /// The public handle keeps all three parameters. Its body returns one
    /// ordinary enum object on both suspension and completion.
    fn generator_steps(&self, b: &mut BodyBuilder, root: HirId) -> HirId {
        if !b.body.is_coro {
            return root;
        }
        let Some((y, _, r)) = b.body.ret.as_ref().and_then(Checker::coroutine_parts) else {
            return root;
        };
        let ty = coil_ty::generator_step(y, r.clone());
        for i in 0..b.body.exprs.len() {
            let e = &b.body.exprs[i];
            let span = e.span;
            match e.kind {
                HirKind::Return(v) => {
                    let v = v.unwrap_or_else(|| self.synth(b, span, HirKind::Make { kind: MakeKind::Tuple, args: vec![] }, Some(coil_ty::unit())));
                    let step = self.synth_variant(b, span, "GeneratorStep", "Returned", vec![v], Some(ty.clone()));
                    b.body.exprs[i].kind = HirKind::Return(Some(step));
                }
                HirKind::Yield { value, from: false, zero } => {
                    let step = self.synth_variant(b, span, "GeneratorStep", "Yielded", vec![value], Some(ty.clone()));
                    b.body.exprs[i].kind = HirKind::Yield { value: step, from: false, zero };
                }
                _ => {}
            }
        }
        if !crate::layout::is_unit(&r) {
            return root;
        }
        let span = b.body.expr(root).span;
        let unit = self.synth(b, span, HirKind::Make { kind: MakeKind::Tuple, args: vec![] }, Some(coil_ty::unit()));
        let step = self.synth_variant(b, span, "GeneratorStep", "Returned", vec![unit], Some(ty));
        let ret = self.synth(b, span, HirKind::Return(Some(step)), Some(coil_ty::never()));
        self.synth(b, span, HirKind::Block { stmts: vec![root, ret], tail: None }, Some(coil_ty::never()))
    }

    fn synth_variant(&self, b: &mut BodyBuilder, span: Span, enum_name: &str, variant: &str, args: Vec<HirId>, ty: Option<Ty>) -> HirId {
        let tag = self.checker.tag_for(enum_name, variant);
        self.synth(
            b,
            span,
            HirKind::Make {
                kind: MakeKind::Variant {
                    enum_name: enum_name.to_string(),
                    variant: variant.to_string(),
                    tag,
                    fields: None,
                },
                args,
            },
            ty,
        )
    }

    fn if_chain(&mut self, b: &mut BodyBuilder, node: &Output<'_>, branches: &[Output<'_>]) -> HirId {
        // Build from the last branch backwards so each `else` nests.
        let mut chain_ty = self.ty_of(node);
        // A chain with no final `else` falls through when every condition
        // is false, so it is `()` even where the checker gives it the
        // `never` of its diverging branches (`if c { raise e; }`).
        let has_else = branches.last().is_some_and(|b| !matches!(b.1.as_ref(), Expression::Branch(Some(_), _)));
        if !has_else && matches!(chain_ty, Some(Ty::Never)) {
            chain_ty = Some(coil_ty::unit());
        }
        let mut els: Option<HirId> = None;
        for (i, branch) in branches.iter().enumerate().rev() {
            match branch.1.as_ref() {
                Expression::Branch(Some(cond), body) => {
                    b.scopes.push(HashMap::default());
                    let cond = self.expr(b, cond);
                    let cond = self.backing(b, cond);
                    let then = self.expr(b, body);
                    b.scopes.pop();
                    let kind = HirKind::If { cond, then, els };
                    let at = if i == 0 { node } else { branch };
                    els = Some(self.emit_ty(b, at, kind, chain_ty.clone()));
                }
                Expression::Branch(None, body) => {
                    els = Some(self.expr(b, body));
                }
                _ => els = Some(self.expr(b, branch)),
            }
        }
        els.unwrap_or_else(|| self.emit_ty(b, node, HirKind::Lit(Lit::Unit), Some(coil_ty::unit())))
    }

    /// `checks` are statements run at the start of every iteration, before a
    /// `while` loop's condition and before a `for` loop's next item.
    #[allow(clippy::too_many_arguments)]
    fn loop_(
        &mut self,
        b: &mut BodyBuilder,
        node: &Output<'_>,
        identifier: Option<&Output<'_>>,
        pattern: Option<&LetPattern<'_>>,
        iterable: &Output<'_>,
        body: &Output<'_>,
        checks: &[HirId],
    ) -> HirId {
        let span = span_of(node);
        if identifier.is_none() && pattern.is_none() {
            // `while cond { body }` is `loop { if cond { body } else { break } }`.
            let cond = self.expr(b, iterable);
            let cond = self.backing(b, cond);
            b.scopes.push(HashMap::default());
            let then = self.expr(b, body);
            b.scopes.pop();
            let brk = self.synth(b, span, HirKind::Break, Some(coil_ty::never()));
            let test = self.synth(b, span, HirKind::If { cond, then, els: Some(brk) }, Some(coil_ty::unit()));
            let mut stmts = checks.to_vec();
            stmts.push(test);
            let block = self.synth(b, span, HirKind::Block { stmts, tail: None }, Some(coil_ty::unit()));
            return self.emit_ty(b, node, HirKind::Loop { body: block }, Some(coil_ty::unit()));
        }
        let iter = self.expr(b, iterable);
        let info = self
            .node_id(node)
            .and_then(|id| self.sidecar.for_in(id).cloned())
            .or_else(|| self.checker.for_in_info_for_span(node.0.start, node.0.end).cloned());
        let item_ty = info.as_ref().map(|i| i.item_ty.clone());
        b.scopes.push(HashMap::default());
        let pat = match (identifier, pattern) {
            (_, Some(p)) => self.let_pattern(b, p, item_ty.as_ref()),
            (Some(ident), None) => match peel(ident).1.as_ref() {
                Expression::Identifier(n) | Expression::Variable(n, _) => {
                    HirPat::Bind(b.local(n, item_ty.clone(), LocalKind::Pattern))
                }
                _ => HirPat::Wild,
            },
            (None, None) => HirPat::Wild,
        };
        // `for _ in xs` still steps an item: bind it to a temp.
        let pat = match pat {
            HirPat::Wild => HirPat::Bind(b.temp("item", item_ty.clone())),
            pat => pat,
        };
        // A record pattern anywhere in it (`for {a, b} in xs`): the loop
        // binds a temp, and the body starts with the `let` that destructures
        // it, as `let` does (#2784).
        let mut lets = Vec::new();
        let pat = if has_record_pattern(&pat) {
            let item = b.temp("for$item", item_ty.clone());
            let mut rest = Vec::new();
            let top = split_let_pattern(b, pat, item_ty.as_ref(), &mut rest);
            for (pat, temp, ty) in std::iter::once((top, item, item_ty.clone())).chain(rest) {
                let read = self.synth(b, span, HirKind::Local(temp), ty);
                lets.push(self.synth(b, span, HirKind::LetPat { pat, init: read }, Some(coil_ty::unit())));
            }
            HirPat::Bind(item)
        } else {
            pat
        };
        let mut body = self.expr(b, body);
        b.scopes.pop();
        if !checks.is_empty() || !lets.is_empty() {
            let mut stmts = lets;
            stmts.extend_from_slice(checks);
            stmts.push(body);
            body = self.synth(b, span, HirKind::Block { stmts, tail: None }, Some(coil_ty::unit()));
        }
        // An `Iterator` of a non-generic class steps through its `next` as a
        // call the inliner can splice (string-slices step 4); a generic
        // one's `next` needs the instance the loop's own lowering plans.
        let ground_iter = self.ty_at(b, iter).is_some_and(|t| matches!(strip_readonly(&t), Ty::Con(_)));
        if matches!(info.as_ref().map(|i| &i.kind), Some(ForInKind::Bound))
            || ground_iter
                && matches!(
                    info.as_ref().map(|i| &i.kind),
                    Some(ForInKind::Custom { into_iter_fqn: None, next_fqn: Some(_), counted: None })
                )
        {
            let next = match info.as_ref().map(|i| &i.kind) {
                Some(ForInKind::Custom { next_fqn: Some(f), .. }) => Some(f.clone()),
                _ => None,
            };
            return self.bound_for_in(b, node, pat, iter, body, item_ty, next);
        }
        self.emit_ty(
            b,
            node,
            HirKind::ForIn { pat, iterable: iter, body, kind: info.map(|i| i.kind) },
            Some(coil_ty::unit()),
        )
    }

    /// `v as [byte; N]` of a `Vec<byte>` (#2823): the same array once its
    /// length is checked, `{ let $c = v; if $c.len() != N { panic … }; $c as [byte; N] }`.
    fn vec_to_byte_array(&mut self, b: &mut BodyBuilder, node: &Output<'_>, value: HirId) -> Option<HirId> {
        let to = self.ty_of(node)?;
        let Ty::Array { element, length: coil_ty::ArrayLength::Static(n) } = strip_readonly(&to) else { return None };
        let from = self.ty_at(b, value)?;
        if !super::classify::is_byte(element) || !super::classify::is_byte_vec(&from) || matches!(strip_readonly(&from), Ty::Array { .. }) {
            return None;
        }
        let n = *n;
        let span = span_of(node);
        let c = b.temp("cast", Some(from.clone()));
        let bind = self.synth(b, span, HirKind::Let { local: c, init: Some(value) }, Some(coil_ty::unit()));
        let read = |this: &Self, b: &mut BodyBuilder| this.synth(b, span, HirKind::Local(c), Some(from.clone()));
        let len_of = |this: &Self, b: &mut BodyBuilder| {
            let r = read(this, b);
            this.synth(b, span, HirKind::Call { callee: Callee::Method { name: "len".to_string() }, args: vec![r] }, Some(coil_ty::int()))
        };
        let len = len_of(self, b);
        let want = self.synth(b, span, HirKind::Lit(Lit::Int(n as i64)), Some(coil_ty::int()));
        let differs = self.synth(b, span, HirKind::Bin { op: BinOp::Ne, lhs: len, rhs: want }, Some(coil_ty::boolean()));
        let text = format!("cannot cast a `Vec<byte>` of %i bytes to `[byte; {n}]`");
        let fmt = self.synth(b, span, HirKind::Lit(Lit::Str(text)), Some(coil_ty::string()));
        let got = len_of(self, b);
        let callee = Callee::Named { name: "string::format".into(), def: None, overload: None };
        let msg = self.synth(b, span, HirKind::Call { callee, args: vec![fmt, got] }, Some(coil_ty::string()));
        let panic = self.synth(b, span, HirKind::Builtin { op: Builtin::Panic { explicit: false }, args: vec![msg] }, Some(coil_ty::never()));
        let check = self.synth(b, span, HirKind::If { cond: differs, then: panic, els: None }, Some(coil_ty::unit()));
        let operand = read(self, b);
        let cast = self.synth(b, span, HirKind::Cast { value: operand }, Some(to.clone()));
        Some(self.emit_ty(b, node, HirKind::Block { stmts: vec![bind, check], tail: Some(cast) }, Some(to)))
    }

    /// `for pat in it` over a type parameter's `Iterator` bound (#2820):
    /// `loop { match it.next() { Some(pat) => body, _ => break } }`, the
    /// `next` a dictionary call the checker recorded at the iterable's span.
    /// With `next_fqn` (an `Iterator` of a non-generic class), `next` is a
    /// call of that impl method's key instead, flagged `FOR_NEXT` for the
    /// inliner, its item bound by a `let` first.
    /// A local iterable is the iterator the loop advances, as in a `for`
    /// over any iterator; another value is bound to a temporary first.
    #[allow(clippy::too_many_arguments)]
    fn bound_for_in(
        &mut self,
        b: &mut BodyBuilder,
        node: &Output<'_>,
        pat: HirPat,
        iter: HirId,
        body: HirId,
        item_ty: Option<Ty>,
        next_fqn: Option<String>,
    ) -> HirId {
        let span = b.body.expr(iter).span;
        let it_ty = self.ty_at(b, iter);
        let mut stmts = Vec::new();
        let it = match b.body.expr(iter).kind {
            HirKind::Local(l) => l,
            _ => {
                let t = b.temp("for$it", it_ty.clone());
                stmts.push(self.synth(b, span, HirKind::Let { local: t, init: Some(iter) }, Some(coil_ty::unit())));
                t
            }
        };
        let recv = self.synth(b, span, HirKind::Local(it), it_ty);
        let opt = item_ty.map(coil_ty::option_ty);
        let callee = match next_fqn {
            Some(name) => Callee::Named { name, def: None, overload: None },
            None => Callee::Method { name: "next".to_string() },
        };
        let stepped = matches!(callee, Callee::Named { .. });
        let next = self.synth(b, span, HirKind::Call { callee, args: vec![recv] }, opt);
        if stepped {
            b.body.exprs[next.0 as usize].flags.insert(HirFlags::FOR_NEXT);
        }
        let stop = self.synth(b, span, HirKind::Break, Some(coil_ty::never()));
        let arms = vec![
            HirArm { pat: self.variant_pat(common::BUILTIN_OPTION_ENUM, "Some", HirPatFields::Tuple(vec![pat])), body },
            HirArm { pat: HirPat::Wild, body: stop },
        ];
        // A stepped `next` binds its item to a temp first: the inliner
        // splices a call that is a `let`'s value, not one nested in a
        // `match` (it does not hoist a nested call with a heap result).
        let (scrutinee, bind) = if stepped {
            let opt_ty = b.body.expr(next).ty.clone();
            let t = b.temp("for$next", opt_ty.clone());
            let bind = self.synth(b, span, HirKind::Let { local: t, init: Some(next) }, Some(coil_ty::unit()));
            (self.synth(b, span, HirKind::Local(t), opt_ty), Some(bind))
        } else {
            (next, None)
        };
        let step = self.synth(b, span, HirKind::Match { scrutinee, arms }, Some(coil_ty::unit()));
        let step = match bind {
            Some(bind) => self.synth(b, span, HirKind::Block { stmts: vec![bind, step], tail: None }, Some(coil_ty::unit())),
            None => step,
        };
        stmts.push(self.synth(b, span, HirKind::Loop { body: step }, Some(coil_ty::unit())));
        self.emit_ty(b, node, HirKind::Block { stmts, tail: None }, Some(coil_ty::unit()))
    }

    fn return_(&mut self, b: &mut BodyBuilder, node: &Output<'_>, value: &Output<'_>) -> HirId {
        let is_unit = matches!(peel(value).1.as_ref(), Expression::Noop(_));
        // A gen fn's bare `return;` (the parser's `()`) completes it with no
        // value, whatever its yield type (#2717): nothing to wrap in `Ok`.
        let bare_coro = b.body.is_coro && (is_unit || matches!(peel(value).1.as_ref(), Expression::Tuple(items) if items.is_empty()));
        let wrap = b.body.result_mode
            && !bare_coro
            && !is_result_construct(value, b.ok_is_result)
            && !self.checker.returns_whole_result(value.0.start, value.0.end)
            && miss_ret(b).as_ref().and_then(result_ok_err).is_some();
        // `return e?` (re-wrapped in Ok by result mode) and `return Ok(e?)` /
        // `return Some(e?)` of the function's own type return `e` as is,
        // forwarding the pair.
        if let Some(src) = self.try_forward_src(b, value, wrap) {
            let v = self.expr(b, src);
            return self.emit_ty(b, node, HirKind::Return(Some(v)), Some(coil_ty::never()));
        }
        let v = self.expr(b, value);
        // A coroutine that used `?` is not in the checker's result-mode set
        // (its type is `coroutine<…>`), yet its `return` of the Ok payload
        // is Ok-wrapped as well: the final value is the yielded `Result`.
        let wrap = wrap
            || (b.body.is_coro
                && !bare_coro
                && miss_ret(b).as_ref().and_then(result_ok_err).is_some()
                && self
                    .ty_at(b, v)
                    .is_some_and(|t| !matches!(t, Ty::Never) && result_ok_err(&t).is_none()));
        let v = if wrap {
            // A coroutine's `return` gives its independent completion value.
            let ret = miss_ret(b);
            let span = span_of(value);
            self.synth_variant(b, span, common::BUILTIN_RESULT_ENUM, "Ok", vec![v], ret)
        } else {
            v
        };
        // `return Err(e)` / `return r` from `main` fails the program on an
        // `Err` (#1353).
        if !wrap && !is_unit && is_result_main(b) && self.ty_at(b, v).as_ref().and_then(result_ok_err).is_some() {
            let span = span_of(value);
            let vty = self.ty_at(b, v);
            let (ok_ty, err_ty) = vty.as_ref().and_then(result_ok_err).unzip();
            let e = b.temp("err", err_ty.clone());
            let x = b.temp("ok", ok_ty.clone());
            let read_e = self.synth(b, span, HirKind::Local(e), err_ty);
            // The panic reports the `return`, as `raise` reports itself
            // (#1740).
            let panic = self.main_err_panic(b, None, span_of(node), read_e);
            let read_x = self.synth(b, span, HirKind::Local(x), ok_ty);
            let ok = self.synth_variant(b, span, common::BUILTIN_RESULT_ENUM, "Ok", vec![read_x], miss_ret(b));
            let ret = self.synth(b, span, HirKind::Return(Some(ok)), Some(coil_ty::never()));
            let arms = vec![
                HirArm { pat: self.variant_pat(common::BUILTIN_RESULT_ENUM, "Err", HirPatFields::Tuple(vec![HirPat::Bind(e)])), body: panic },
                HirArm { pat: self.variant_pat(common::BUILTIN_RESULT_ENUM, "Ok", HirPatFields::Tuple(vec![HirPat::Bind(x)])), body: ret },
            ];
            return self.emit_ty(b, node, HirKind::Match { scrutinee: v, arms }, Some(coil_ty::never()));
        }
        let v = if is_unit && !wrap { None } else { Some(v) };
        self.emit_ty(b, node, HirKind::Return(v), Some(coil_ty::never()))
    }

    /// `panic(format("main returned Err(%v)", err))`: how an `Err` that
    /// reaches the end of `main` ends the program (#1353).
    fn main_err_panic(&mut self, b: &mut BodyBuilder, node: Option<&Output<'_>>, span: Span, err: HirId) -> HirId {
        let fmt = self.synth(b, span, HirKind::Lit(Lit::Str("main returned Err(%v)".into())), Some(coil_ty::string()));
        let callee = Callee::Named { name: "string::format".into(), def: None, overload: None };
        let text = self.synth(b, span, HirKind::Call { callee, args: vec![fmt, err] }, Some(coil_ty::string()));
        let kind = HirKind::Builtin { op: Builtin::Panic { explicit: true }, args: vec![text] };
        match node {
            Some(node) => self.emit_ty(b, node, kind, Some(coil_ty::never())),
            None => self.synth(b, span, kind, Some(coil_ty::never())),
        }
    }

    /// The `e` of a returned `e?` that is the identity: `e` has the
    /// function's own return type and the try's hit is re-wrapped in the
    /// same variant (`wrap` for result mode, or a written `Ok` / `Some`).
    fn try_forward_src<'a, 'e>(&self, b: &BodyBuilder, value: &'a Output<'e>, wrap: bool) -> Option<&'a Output<'e>> {
        if b.body.is_coro {
            return None;
        }
        let node = peel(value);
        let try_node = match node.1.as_ref() {
            Expression::Try(_) if wrap => node,
            Expression::Construct {
                enum_name,
                variant_name,
                fields: parser::ast::EnumConstructPayload::Tuple(args),
            } if args.len() == 1
                && ((common::is_builtin_result_enum(enum_name) && *variant_name == "Ok" && !b.ok_is_result)
                    || (common::is_builtin_option_enum(enum_name) && *variant_name == "Some")) =>
            {
                peel(&args[0])
            }
            _ => return None,
        };
        let Expression::Try(inner) = try_node.1.as_ref() else { return None };
        let span = span_of(try_node);
        if self.checker.test_try_at(span.0, span.1).is_some() {
            return None;
        }
        let ret = b.body.ret.as_ref().map(strip_readonly)?;
        let ty = self.ty_of(inner)?;
        (strip_readonly(&ty) == ret).then_some(inner)
    }

    /// `e?`: `match e { Some(x) / Ok(x) => x, miss => return miss }`.
    fn try_(&mut self, b: &mut BodyBuilder, node: &Output<'_>, inner: &Output<'_>) -> HirId {
        let span = span_of(node);
        let scrutinee = self.expr(b, inner);
        let sty = self.ty_at(b, scrutinee);
        let resolved = sty.as_ref().map(strip_readonly);
        let ok_ty = self.ty_of(node);
        let (enum_name, hit, miss) = match resolved {
            Some(t) if is_option_ty(t) => (common::BUILTIN_OPTION_ENUM, "Some", "None"),
            Some(t) if result_ok_err(t).is_some() => (common::BUILTIN_RESULT_ENUM, "Ok", "Err"),
            _ => return self.unsupported(b, node, "`?` on an unresolved type"),
        };
        let x = b.temp("ok", ok_ty.clone());
        let hit_pat = self.variant_pat(enum_name, hit, HirPatFields::Tuple(vec![HirPat::Bind(x)]));
        // The payload read takes the operand's span, not the try's: a pack the
        // checker recorded for `e?` (`let s: Shape = e?`) belongs to the match,
        // and a read sharing its span and type would pack it a second time.
        let hit_body = self.synth(b, span_of(inner), HirKind::Local(x), ok_ty);
        // In a test body the miss arm fails the case with a message (#628).
        let test_try = self.checker.test_try_at(span.0, span.1).cloned();
        // The miss arm re-wraps the error in the function's own return type.
        let (miss_pat, miss_val) = if let Some(kind) = test_try {
            use crate::typechecking::TestTry;
            let ret = miss_ret(b);
            let (pat, text) = match kind {
                TestTry::NoneValue => (
                    self.variant_pat(enum_name, miss, HirPatFields::Unit),
                    self.synth(b, span, HirKind::Lit(Lit::Str("`?` got None".into())), Some(coil_ty::string())),
                ),
                TestTry::ShowErr(err_ty) => {
                    let e = b.temp("err", Some(err_ty.clone()));
                    let read = self.synth(b, span, HirKind::Local(e), Some(err_ty));
                    let fmt = self.synth(b, span, HirKind::Lit(Lit::Str("`?` got Err(%v)".into())), Some(coil_ty::string()));
                    let callee = Callee::Named { name: "string::format".into(), def: None, overload: None };
                    let text = self.synth(b, span, HirKind::Call { callee, args: vec![fmt, read] }, Some(coil_ty::string()));
                    (self.variant_pat(enum_name, miss, HirPatFields::Tuple(vec![HirPat::Bind(e)])), text)
                }
            };
            (pat, self.synth_variant(b, span, common::BUILTIN_RESULT_ENUM, "Err", vec![text], ret))
        } else if enum_name == common::BUILTIN_OPTION_ENUM {
            let ret = miss_ret(b);
            (
                self.variant_pat(enum_name, miss, HirPatFields::Unit),
                self.synth_variant(b, span, enum_name, miss, Vec::new(), ret),
            )
        } else {
            let err_ty = resolved.and_then(result_ok_err).map(|(_, e)| e);
            let e = b.temp("err", err_ty.clone());
            let mut read = self.synth(b, span, HirKind::Local(e), err_ty);
            // `?` converting through `impl Into<FnErr> for Err`.
            if let Some(conv) = self.checker.try_into_at(span.0, span.1).cloned() {
                // A scalar's own conversion is its cast (#3788).
                let kind = if crate::codegen::is_primitive_into(&conv.fqn) {
                    HirKind::Cast { value: read }
                } else {
                    let callee = Callee::Named { name: conv.fqn, def: None, overload: None };
                    HirKind::Call { callee, args: vec![read] }
                };
                read = self.synth(b, span, kind, Some(conv.target));
            }
            let pat = self.variant_pat(enum_name, miss, HirPatFields::Tuple(vec![HirPat::Bind(e)]));
            // An `Err` reaching the end of `main` fails the program (#1353).
            if is_result_main(b) {
                let panic = self.main_err_panic(b, None, span, read);
                let arms = vec![HirArm { pat: hit_pat, body: hit_body }, HirArm { pat, body: panic }];
                return self.emit(b, node, HirKind::Match { scrutinee, arms });
            }
            let ret = miss_ret(b);
            (pat, self.synth_variant(b, span, enum_name, miss, vec![read], ret))
        };
        let ret = self.synth(b, span, HirKind::Return(Some(miss_val)), Some(coil_ty::never()));
        let arms = vec![
            HirArm { pat: hit_pat, body: hit_body },
            HirArm { pat: miss_pat, body: ret },
        ];
        self.emit(b, node, HirKind::Match { scrutinee, arms })
    }

    /// `a ?? b`: `match a { Some(x) => x, None => b }`.
    fn coalesce(&mut self, b: &mut BodyBuilder, node: &Output<'_>, lhs: &Output<'_>, rhs: &Output<'_>) -> HirId {
        let scrutinee = self.expr(b, lhs);
        if self.ok_ty(b, scrutinee).is_none() {
            return self.unsupported(b, node, "`??` on an unresolved type");
        }
        let default = self.expr(b, rhs);
        self.value_or(b, node, scrutinee, default)
    }

    /// The type `opt` holds when it has a value: `T` of an `Option<T>` or a
    /// `Result<T, E>`.
    fn ok_ty(&self, b: &BodyBuilder, opt: HirId) -> Option<Ty> {
        let ty = self.ty_at(b, opt)?;
        let ty = strip_readonly(&ty);
        if is_option_ty(ty) { option_inner(ty) } else { result_ok_err(ty).map(|(ok, _)| ok) }
    }

    /// `opt`'s value, or `default` run when it has none: the `match` a
    /// program would write, so that both compile to the same code.
    fn value_or(&mut self, b: &mut BodyBuilder, node: &Output<'_>, opt: HirId, default: HirId) -> HirId {
        let inner = self.ok_ty(b, opt);
        let x = b.temp("val", inner.clone());
        let hit_body = self.synth(b, span_of(node), HirKind::Local(x), inner);
        let bind = HirPatFields::Tuple(vec![HirPat::Bind(x)]);
        let (hit, miss) = if self.ty_at(b, opt).as_ref().map(strip_readonly).is_some_and(is_option_ty) {
            let of = common::BUILTIN_OPTION_ENUM;
            (self.variant_pat(of, "Some", bind), self.variant_pat(of, "None", HirPatFields::Unit))
        } else {
            let of = common::BUILTIN_RESULT_ENUM;
            (self.variant_pat(of, "Ok", bind), self.variant_pat(of, "Err", HirPatFields::Tuple(vec![HirPat::Wild])))
        };
        let arms = vec![HirArm { pat: hit, body: hit_body }, HirArm { pat: miss, body: default }];
        self.emit(b, node, HirKind::Match { scrutinee: opt, arms })
    }

    /// `e?.f`: `match e { Some(x) => Some(x.f), _ => None }`.
    fn optional_access(&mut self, b: &mut BodyBuilder, node: &Output<'_>, base: &Output<'_>, field: &str) -> HirId {
        let span = span_of(node);
        let scrutinee = self.expr(b, base);
        let inner = self.ty_at(b, scrutinee).as_ref().map(strip_readonly).and_then(option_inner);
        let out_ty = self.ty_of(node);
        let field_ty = out_ty.as_ref().map(strip_readonly).and_then(option_inner);
        let x = b.temp("some", inner.clone());
        let read = self.synth(b, span, HirKind::Local(x), inner);
        let get = self.synth(b, span, HirKind::Field { base: read, name: field.to_string() }, field_ty);
        let some = self.synth_variant(b, span, common::BUILTIN_OPTION_ENUM, "Some", vec![get], out_ty.clone());
        let none = self.synth_variant(b, span, common::BUILTIN_OPTION_ENUM, "None", Vec::new(), out_ty);
        let arms = vec![
            HirArm {
                pat: self.variant_pat(common::BUILTIN_OPTION_ENUM, "Some", HirPatFields::Tuple(vec![HirPat::Bind(x)])),
                body: some,
            },
            HirArm { pat: HirPat::Wild, body: none },
        ];
        self.emit(b, node, HirKind::Match { scrutinee, arms })
    }

    fn match_(&mut self, b: &mut BodyBuilder, node: &Output<'_>, scrutinee: &Output<'_>, arms: &[&MatchArm<'_>]) -> HirId {
        let scrutinee = self.expr(b, scrutinee);
        let sty = self.ty_at(b, scrutinee);
        let mut out = Vec::with_capacity(arms.len());
        for arm in arms {
            b.scopes.push(HashMap::default());
            let pat = self.pattern(b, &arm.pattern, sty.as_ref());
            let body = self.expr(b, &arm.body);
            b.scopes.pop();
            out.push(HirArm { pat, body });
        }
        let out = self.split_nested(b, span_of(node), sty.as_ref(), self.ty_of(node), out);
        // A first arm that matches anything (`x => e`, `default => e`) is
        // the whole match: `{ let x = s; e }`. Lowering dispatches only on
        // an `int` or an enum, so this is how a lone binding arm on a
        // `float`, `string` or class scrutinee lowers (#1658).
        if let Some(first) = out.first()
            && matches!(first.pat, HirPat::Bind(_) | HirPat::Wild)
            && sty.as_ref().is_some_and(|t| !self.dispatchable(t))
        {
            let span = span_of(node);
            let stmt = match first.pat {
                HirPat::Bind(local) => self.synth(b, span, HirKind::Let { local, init: Some(scrutinee) }, Some(coil_ty::unit())),
                _ => scrutinee,
            };
            let tail = first.body;
            return self.emit(b, node, HirKind::Block { stmts: vec![stmt], tail: Some(tail) });
        }
        self.emit(b, node, HirKind::Match { scrutinee, arms: out })
    }

    /// Whether a `match` on `ty` lowers as a dispatch: an `int`, or an
    /// enum (a scalar one included), as `query::is_scalar_match` and
    /// `Walk::match_` take it.
    fn dispatchable(&self, ty: &Ty) -> bool {
        let ty = strip_readonly(ty);
        let scalar_enum = match ty {
            Ty::Constructor { owner, .. } => matches!(owner.as_ref(), Ty::Con(name) | Ty::Sum { name, .. } if self.checker.is_scalar_enum(name)),
            Ty::Con(name) | Ty::Sum { name, .. } => self.checker.is_scalar_enum(name),
            _ => false,
        };
        scalar_enum
            || matches!(ty, Ty::Con(n) if n == coil_ty::INT)
            || super::classify::classify(self.checker, ty) == Some(super::classify::ValueClass::Enum)
    }

    /// Regroup arms with nested payload patterns into one arm per outer
    /// variant over an inner `match` on the payload:
    /// `Ok(None) => a, Ok(Some(n)) => b, Err(e) => c` becomes
    /// `Ok(t) => match t { None => a, Some(n) => b }, Err(e) => c`.
    /// Outer variants are disjoint, so only arm order within a variant
    /// matters. A regrouped variant that is not exhaustive on its own takes
    /// the trailing catch-all as its last inner arm, with a copy of the body,
    /// when that body is shareable; else the arms are left as is.
    fn split_nested(&self, b: &mut BodyBuilder, span: Span, sty: Option<&Ty>, ty: Option<Ty>, mut arms: Vec<HirArm>) -> Vec<HirArm> {
        if !arms.iter().any(|a| nested_payload(&a.pat).is_some_and(|p| !irrefutable(p))) {
            return arms;
        }
        if let Some(i) = arms.iter().position(|a| irrefutable(&a.pat)) {
            arms.truncate(i + 1);
        }
        let catch_all = arms.last().is_some_and(|a| irrefutable(&a.pat)).then(|| arms.pop()).flatten();
        // Arm indices per outer variant, in first-appearance order.
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        for (i, arm) in arms.iter().enumerate() {
            let HirPat::Variant { variant, .. } = &arm.pat else {
                return restore(arms, catch_all);
            };
            match groups.iter_mut().find(|(v, _)| v == variant) {
                Some((_, idx)) => idx.push(i),
                None => groups.push((variant.clone(), vec![i])),
            }
        }
        let Some(sty) = sty else {
            return restore(arms, catch_all);
        };
        let mut plan = Vec::with_capacity(groups.len());
        for (variant, idx) in &groups {
            let first = &arms[idx[0]].pat;
            let split = idx.len() > 1 || nested_payload(first).is_some_and(|p| !irrefutable(p));
            if !split {
                plan.push(None);
                continue;
            }
            let HirPat::Variant { enum_name, .. } = first else {
                unreachable!("grouped arms are variants")
            };
            let Some(subs) = idx.iter().map(|&i| nested_payload(&arms[i].pat)).collect::<Option<Vec<_>>>() else {
                return restore(arms, catch_all);
            };
            let Some(field_ty) = self.variant_field_tys(enum_name, variant, Some(sty)).into_iter().next() else {
                return restore(arms, catch_all);
            };
            let fallthrough = !self.exhaustive(&subs, &field_ty);
            if fallthrough && !catch_all.as_ref().is_some_and(|c| shareable_catch_all(&b.body, c)) {
                return restore(arms, catch_all);
            }
            plan.push(Some((field_ty, fallthrough)));
        }
        let mut slots: Vec<Option<HirArm>> = arms.into_iter().map(Some).collect();
        let mut out = Vec::with_capacity(groups.len() + 1);
        for ((variant, idx), field_ty) in groups.iter().zip(plan) {
            let Some((field_ty, fallthrough)) = field_ty else {
                out.push(slots[idx[0]].take().expect("each arm is used once"));
                continue;
            };
            let mut inner = Vec::with_capacity(idx.len());
            let mut outer = None;
            for &i in idx {
                let arm = slots[i].take().expect("each arm is used once");
                let HirPat::Variant {
                    enum_name,
                    tag,
                    fields: HirPatFields::Tuple(mut parts),
                    ..
                } = arm.pat
                else {
                    unreachable!("split arms carry one payload pattern")
                };
                outer.get_or_insert((enum_name, tag));
                inner.push(HirArm {
                    pat: parts.pop().expect("one payload pattern"),
                    body: arm.body,
                });
            }
            if fallthrough {
                // A copy: a node with two parents would get what a later pass
                // binds ahead of it (an inlined callee's result) in one of
                // the two arms only.
                let shared = catch_all.as_ref().expect("checked shareable catch-all").body;
                inner.push(HirArm {
                    pat: HirPat::Wild,
                    body: super::inline::deep_copy(&mut b.body, shared),
                });
            }
            let (enum_name, tag) = outer.expect("a group has an arm");
            let t = b.temp("nest", Some(field_ty.clone()));
            let scrutinee = self.synth(b, span, HirKind::Local(t), Some(field_ty.clone()));
            let inner = self.split_nested(b, span, Some(&field_ty), ty.clone(), inner);
            let body = self.synth(b, span, HirKind::Match { scrutinee, arms: inner }, ty.clone());
            out.push(HirArm {
                pat: HirPat::Variant {
                    enum_name,
                    variant: variant.clone(),
                    tag,
                    fields: HirPatFields::Tuple(vec![HirPat::Bind(t)]),
                },
                body,
            });
        }
        out.extend(catch_all);
        out
    }

    /// Whether `pats`, tried in order on a value of type `ty`, match every
    /// value: a catch-all, or each variant covered (recursively for its
    /// one payload).
    fn exhaustive(&self, pats: &[&HirPat], ty: &Ty) -> bool {
        if pats.iter().any(|p| irrefutable(p)) {
            return true;
        }
        let Some(HirPat::Variant { enum_name, .. }) = pats.first() else {
            return false;
        };
        let t = strip_readonly(ty);
        let variants: Vec<String> = if is_option_ty(t) {
            vec!["Some".into(), "None".into()]
        } else if result_ok_err(t).is_some() {
            vec!["Ok".into(), "Err".into()]
        } else {
            match self.checker.enum_variants(enum_name) {
                Some(vars) => vars.into_iter().map(|(n, _, _)| n).collect(),
                None => return false,
            }
        };
        variants.iter().all(|v| {
            let mut subs = Vec::new();
            for p in pats {
                let HirPat::Variant { variant, fields, .. } = p else {
                    return false;
                };
                if variant != v {
                    continue;
                }
                match fields {
                    HirPatFields::Unit => return true,
                    HirPatFields::Tuple(parts) if parts.iter().all(irrefutable) => return true,
                    HirPatFields::Tuple(parts) if parts.len() == 1 => subs.push(&parts[0]),
                    _ => return false,
                }
            }
            !subs.is_empty()
                && self
                    .variant_field_tys(enum_name, v, Some(ty))
                    .first()
                    .is_some_and(|field| self.exhaustive(&subs, field))
        })
    }

    fn variant_pat(&self, enum_name: &str, variant: &str, fields: HirPatFields) -> HirPat {
        HirPat::Variant {
            enum_name: enum_name.to_string(),
            variant: variant.to_string(),
            tag: self.checker.tag_for(enum_name, variant),
            fields,
        }
    }

    fn pattern(&mut self, b: &mut BodyBuilder, pat: &PatternOutput<'_>, scrut_ty: Option<&Ty>) -> HirPat {
        // Bare constructor patterns (`Some(v)`, `None`, #1352) take the
        // enum the checker resolved them to.
        let checker = self.checker;
        match checker.resolved_pattern(pat).as_ref() {
            Pattern::Wildcard | Pattern::Default => HirPat::Wild,
            Pattern::Binding { name } => HirPat::Bind(b.local(name, scrut_ty.cloned(), LocalKind::Pattern)),
            Pattern::Integer(n) => HirPat::Int(*n),
            Pattern::Constructor { enum_name, variant_name, payload } => {
                let field_tys = self.variant_field_tys(enum_name, variant_name, scrut_ty);
                let fields = match payload {
                    PatternPayload::Unit => HirPatFields::Unit,
                    PatternPayload::Tuple(items) => HirPatFields::Tuple(
                        items
                            .iter()
                            .enumerate()
                            .map(|(i, p)| {
                                let ty = field_tys.get(i).cloned();
                                self.pattern(b, p, ty.as_ref())
                            })
                            .collect(),
                    ),
                    // Named fields become positional ones in declaration
                    // order (`_` for a field the pattern leaves out), so a
                    // record arm binds its payload like a tuple arm.
                    PatternPayload::Record(fields) => {
                        let decl = self.checker.payload_tys_for(enum_name, variant_name);
                        let known = !decl.is_empty()
                            && fields.iter().all(|f| decl.iter().any(|(n, _)| n == f.name));
                        if known {
                            HirPatFields::Tuple(
                                decl.iter()
                                    .enumerate()
                                    .map(|(i, (name, _))| match fields.iter().find(|f| f.name == name.as_str()) {
                                        Some(f) => {
                                            let ty = field_tys.get(i).cloned();
                                            self.pattern(b, &f.pattern, ty.as_ref())
                                        }
                                        None => HirPat::Wild,
                                    })
                                    .collect(),
                            )
                        } else {
                            HirPatFields::Record(
                                fields
                                    .iter()
                                    .map(|f| (f.name.to_string(), self.pattern(b, &f.pattern, None)))
                                    .collect(),
                            )
                        }
                    }
                };
                self.variant_pat(enum_name, variant_name, fields)
            }
        }
    }

    /// Payload types of `enum_name::variant` at the scrutinee's instance.
    fn variant_field_tys(&self, enum_name: &str, variant: &str, scrut_ty: Option<&Ty>) -> Vec<Ty> {
        // A variant built in place (`match Gen::G("s")`) is typed by its
        // constructor, whose owner is the instance (#2786).
        let scrut = scrut_ty.map(strip_readonly).map(|t| match t {
            Ty::Constructor { owner, .. } => strip_readonly(owner),
            t => t,
        });
        if let Some(t) = scrut {
            if is_option_ty(t) && variant == "Some" {
                return option_inner(t).into_iter().collect();
            }
            if let Some((ok, err)) = result_ok_err(t) {
                return match variant {
                    "Ok" => vec![ok],
                    "Err" => vec![err],
                    _ => Vec::new(),
                };
            }
        }
        // An instance of a generic user enum binds its parameters, one type
        // per field in field order: open in a generic body's own type
        // variables (`Pick<T>`), as `Option<T>`'s is, which its clones bind
        // (#2358).
        if let Some(Ty::App(_, args)) = scrut
            && let Some(payload) = super::classify::generic_enum_payload(self.checker, enum_name, variant, args)
        {
            return payload;
        }
        self.checker
            .enum_variants(enum_name)
            .and_then(|vars| vars.into_iter().find(|(n, _, _)| n == variant))
            .map(|(_, _, payload)| payload)
            .filter(|payload| payload.iter().all(|t| super::classify::closed_field(self.checker, t, &mut super::classify::Seen::default())))
            .unwrap_or_default()
    }

    fn let_pattern(&mut self, b: &mut BodyBuilder, pat: &LetPattern<'_>, ty: Option<&Ty>) -> HirPat {
        let ty = ty.map(strip_readonly);
        match pat {
            LetPattern::Wildcard => HirPat::Wild,
            LetPattern::Binding { name } => HirPat::Bind(b.local(name, ty.cloned(), LocalKind::Pattern)),
            LetPattern::Tuple(items) => {
                let tys: Vec<Ty> = match ty {
                    Some(Ty::Tuple(tys)) => tys.clone(),
                    _ => Vec::new(),
                };
                HirPat::Tuple(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, p)| self.let_pattern(b, p, tys.get(i)))
                        .collect(),
                )
            }
            LetPattern::Record(fields) => {
                let tys: Vec<(String, Ty)> = match ty {
                    Some(Ty::Record { fields }) => fields.clone(),
                    _ => Vec::new(),
                };
                HirPat::Record(
                    fields
                        .iter()
                        .map(|f| {
                            let fty = tys.iter().find(|(n, _)| n == f.name).map(|(_, t)| t.clone());
                            (f.name.to_string(), self.let_pattern(b, &f.pattern, fty.as_ref()))
                        })
                        .collect(),
                )
            }
        }
    }

    fn lambda(&mut self, b: &mut BodyBuilder, node: &Output<'_>, args: &Output<'_>, body: &Output<'_>, borrows: &[&str]) -> HirId {
        let name = format!("{}::<lambda@{}>", b.body.name, node.0.start);
        let mut inner = BodyBuilder::new(&name, BodyKind::Lambda, span_of(node));
        inner.key_name = Some(match &b.key_name {
            Some(outer) => format!("{outer}::<lambda@{}>", node.0.start),
            None => name.clone(),
        });
        inner.generic = b.generic;
        let mode_key = Checker::lambda_mode_key(node.0.start);
        inner.body.result_mode = self.checker.fn_is_result_mode(&mode_key);
        inner.ok_is_result = self.checker.fn_result_ok_is_result(&mode_key);
        inner.outer = b.outer.clone();
        inner.outer.extend(b.scopes.iter().cloned());
        let fn_ty = self.ty_of(node);
        self.params(&mut inner, args, None);
        // A lambda of `n` parameters takes `n` arrows of its curried type
        // (one for none); what is left, a function type too, is its result.
        if let Some(ret) = fn_ty.as_ref().and_then(|t| lambda_ret(t, inner.body.params.len().max(1))) {
            inner.body.ret_layout = layout::of_resolved(self.checker, &ret);
            inner.body.ret = Some(ret);
        }
        let root = self.expr(&mut inner, body);
        let root = self.free_out_cells(&mut inner, root, span_of(node));
        inner.body.root = Some(root);
        // Captures resolved through `outer` refer to `b`'s locals only when
        // they came from `b`'s own scopes; deeper ones are re-captured by `b`.
        let captured: Vec<String> = inner
            .body
            .captures
            .iter()
            .map(|(_, inner_id)| inner.body.locals[inner_id.0 as usize].name.clone())
            .collect();
        for (i, name) in captured.iter().enumerate() {
            // `use (mut x)`: the lambda borrows `x`.
            if borrows.contains(&name.as_str()) {
                let inner_local = inner.body.captures[i].1;
                inner.body.locals[inner_local.0 as usize].borrow = true;
            }
            if let Some(outer) = b.lookup(name) {
                inner.body.captures[i].0 = outer;
                b.body.locals[outer.0 as usize].captured = true;
                // A capture `b` only relays to this lambda has no read of
                // its own to type it.
                let inner_local = inner.body.captures[i].1;
                if b.body.locals[outer.0 as usize].ty.is_none() {
                    b.body.locals[outer.0 as usize].ty = inner.body.locals[inner_local.0 as usize].ty.clone();
                }
                // Nor does a capture the lambda only calls (`f(x)`): it has
                // the outer local's type.
                if inner.body.locals[inner_local.0 as usize].ty.is_none() {
                    let ty = b.body.locals[outer.0 as usize].ty.clone();
                    for e in &mut inner.body.exprs {
                        if matches!(e.kind, HirKind::Local(l) if l == inner_local) && e.ty.is_none() {
                            e.ty.clone_from(&ty);
                        }
                    }
                    inner.body.locals[inner_local.0 as usize].ty = ty;
                }
            }
        }
        let index = self.module.bodies.len();
        self.module.bodies.push(inner.finish(self.checker));
        self.emit(b, node, HirKind::Lambda { body: index })
    }
}

/// The key name of a generic body's instance: `name<A, B>` with the
/// instance's types in the order of the body's type variables.
pub(crate) fn fn_key_instance_name(name: &str, tys: &[String]) -> String {
    format!("{name}<{}>", tys.join(", "))
}

/// The `symbol::fn_key()` value of a body whose key name is `name`: FNV-1a
/// (stable across builds, platforms and compile order), kept non-negative.
pub(crate) fn fn_key(name: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (h >> 1) as i64
}

/// `List<T>` → `List`, for matching an instance head to its source text.
fn head_str(text: &str) -> &str {
    text.split('<').next().unwrap_or(text).trim()
}

fn head_name(ty: &Ty) -> String {
    match strip_readonly(ty) {
        Ty::Con(n) => n.rsplit("::").next().unwrap_or(n).to_string(),
        Ty::App(head, _) => head_name(head),
        other => other.to_string(),
    }
}

/// The `Function` inside a `Method` wrapper.
fn fn_node<'a, 'e>(node: &'a Output<'e>) -> &'a Output<'e> {
    match node.1.as_ref() {
        Expression::Method(_, inner) => fn_node(inner),
        _ => node,
    }
}

fn fn_name<'e>(node: &Output<'e>) -> Option<&'e str> {
    match fn_node(node).1.as_ref() {
        Expression::Function { name, body: Some(_), .. } => Some(name),
        _ => None,
    }
}

/// The result of curried function type `ty` after `n` arguments.
fn lambda_ret(ty: &Ty, n: usize) -> Option<Ty> {
    match strip_readonly(ty) {
        Ty::Fun(_, ret) if n == 1 => Some(ret.as_ref().clone()),
        Ty::Fun(_, ret) => lambda_ret(ret, n - 1),
        _ => None,
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}::{name}")
    }
}

/// HIR carries run-time types: `Matrix<D>` is its data `D` at run time, at
/// any depth of a node's or a local's type, so every later pass and the
/// lowering see the data's own shape (a tuple, an array, a `Vec`). The
/// checker keeps the wrapper: it picked the linear-algebra operators by
/// node, and `typeof` names its operand's checked type.
fn runtime_types(body: &mut HirBody, checker: &Checker) {
    use crate::typechecking::aggregate_arith::{erase_matrix_ty, is_matrix_ty};
    let erase = |ty: &mut Option<Ty>| {
        let Some(t) = ty.as_ref().filter(|t| t.any(|t| matches!(t, Ty::Var(_)) || is_matrix_ty(t))) else {
            return;
        };
        let pruned = crate::typechecking::subst::apply_ty_prune(checker.subst(), t);
        if pruned.any(is_matrix_ty) {
            *ty = Some(erase_matrix_ty(&pruned));
        }
    };
    let mut named: HashSet<HirId> = HashSet::default();
    for e in &body.exprs {
        if let HirKind::Builtin { op: Builtin::TypeOf, args } = &e.kind {
            named.extend(args.iter().copied());
        }
    }
    for (i, e) in body.exprs.iter_mut().enumerate() {
        if !named.contains(&HirId(i as u32)) {
            erase(&mut e.ty);
        }
    }
    for local in &mut body.locals {
        erase(&mut local.ty);
    }
    erase(&mut body.ret);
}

fn index_kind(ty: Option<&Ty>) -> IndexKind {
    // `Matrix<D>` indexes its data.
    if let Some(data) = ty.map(strip_readonly).and_then(crate::typechecking::aggregate_arith::unwrap_matrix_ty) {
        return index_kind(Some(data));
    }
    match ty.map(strip_readonly) {
        Some(Ty::Con(n)) if n == coil_ty::STRING => IndexKind::String,
        Some(Ty::Array { .. }) => IndexKind::Array,
        Some(Ty::App(head, _)) if matches!(head.as_ref(), Ty::Con(n) if n == common::BUILTIN_VEC_TYPE) => {
            IndexKind::Array
        }
        Some(Ty::Record { .. }) => IndexKind::Dict,
        Some(Ty::App(head, _)) if matches!(head.as_ref(), Ty::Con(n) if n == "Dict") => IndexKind::Dict,
        Some(Ty::Tuple(_)) => IndexKind::Tuple,
        _ => IndexKind::Other,
    }
}

/// The primitive lane of `l op r`, or [`BinOp::Overloaded`].
pub(crate) fn resolve_bin(op: &'static str, l: Option<&Ty>, r: Option<&Ty>) -> BinOp {
    #[derive(PartialEq)]
    enum Lane {
        Int,
        Float,
        Str,
        Bool,
        Other,
    }
    let lane = |ty: Option<&Ty>| match ty.map(strip_readonly) {
        Some(Ty::Con(n)) if n == coil_ty::INT || n == coil_ty::BYTE => Lane::Int,
        Some(Ty::Con(n)) if coil_ty::is_float_name(n) => Lane::Float,
        Some(Ty::Con(n)) if n == coil_ty::STRING => Lane::Str,
        Some(Ty::Con(n)) if n == coil_ty::BOOL => Lane::Bool,
        _ => Lane::Other,
    };
    let (l, r) = (lane(l), lane(r));
    let same = |want: Lane| l == want && r == want;
    let cmp = |op: &str| match op {
        "==" => Some(BinOp::Eq),
        "!=" => Some(BinOp::Ne),
        "<" => Some(BinOp::Lt),
        "<=" => Some(BinOp::Le),
        ">" => Some(BinOp::Gt),
        ">=" => Some(BinOp::Ge),
        _ => None,
    };
    if let Some(c) = cmp(op) {
        let primitive = l == r && l != Lane::Other;
        return if primitive { c } else { BinOp::Overloaded(op) };
    }
    if same(Lane::Int) {
        return match op {
            "+" => BinOp::IntAdd,
            "-" => BinOp::IntSub,
            "*" => BinOp::IntMul,
            "/" => BinOp::IntDiv,
            "%" => BinOp::IntRem,
            "**" => BinOp::IntPow,
            "<<" => BinOp::Shl,
            ">>" => BinOp::Shr,
            "&" => BinOp::BitAnd,
            "|" => BinOp::BitOr,
            "^" => BinOp::BitXor,
            _ => BinOp::Overloaded(op),
        };
    }
    if same(Lane::Float) {
        return match op {
            "+" => BinOp::FloatAdd,
            "-" => BinOp::FloatSub,
            "*" => BinOp::FloatMul,
            "/" => BinOp::FloatDiv,
            "%" => BinOp::FloatRem,
            "**" => BinOp::FloatPow,
            _ => BinOp::Overloaded(op),
        };
    }
    if op == "+" && same(Lane::Str) {
        return BinOp::StrConcat;
    }
    if same(Lane::Bool) {
        return match op {
            "&" => BinOp::BitAnd,
            "|" => BinOp::BitOr,
            "^" => BinOp::BitXor,
            _ => BinOp::Overloaded(op),
        };
    }
    BinOp::Overloaded(op)
}

/// `int`, `float`, `float32`, `bool`, `byte` or `string`.
fn is_builtin_scalar(ty: &Ty) -> bool {
    matches!(strip_readonly(ty), Ty::Con(n) if [coil_ty::INT, coil_ty::FLOAT, coil_ty::FLOAT32, coil_ty::BOOL, coil_ty::BYTE, coil_ty::STRING].contains(&n.as_str()))
}

fn is_float32(ty: Option<&Ty>) -> bool {
    matches!(ty.map(strip_readonly), Some(Ty::Con(n)) if n == coil_ty::FLOAT32)
}

fn is_byte(ty: Option<&Ty>) -> bool {
    matches!(ty.map(strip_readonly), Some(Ty::Con(n)) if n == coil_ty::BYTE)
}

/// Whether `pat` holds a record pattern at any depth.
fn has_record_pattern(pat: &HirPat) -> bool {
    match pat {
        HirPat::Record(_) => true,
        HirPat::Tuple(items) => items.iter().any(has_record_pattern),
        _ => false,
    }
}

/// `pat` (a `let` pattern of type `ty`) with each record pattern below the
/// top, and each tuple pattern directly in a record pattern, replaced by a
/// temp; `rest` gets each replaced pattern (split the same way) with its
/// temp and type, in the order the `let`s that read them run. Lowering
/// reads a record pattern's fields only into bindings, and a tuple
/// pattern's items into bindings and tuple patterns (#2785).
fn split_let_pattern(b: &mut BodyBuilder, pat: HirPat, ty: Option<&Ty>, rest: &mut Vec<(HirPat, LocalId, Option<Ty>)>) -> HirPat {
    match (pat, ty.map(strip_readonly)) {
        (HirPat::Record(parts), ty) => {
            let fields: &[(String, Ty)] = match ty {
                Some(Ty::Record { fields }) => fields,
                _ => &[],
            };
            let parts = parts
                .into_iter()
                .map(|(name, p)| {
                    let fty = fields.iter().find(|(n, _)| *n == name).map(|(_, t)| t);
                    let p = match p {
                        p @ (HirPat::Record(_) | HirPat::Tuple(_)) => lift_let_pattern(b, p, fty, rest),
                        p => p,
                    };
                    (name, p)
                })
                .collect();
            HirPat::Record(parts)
        }
        (HirPat::Tuple(items), ty) => {
            let tys: &[Ty] = match ty {
                Some(Ty::Tuple(tys)) => tys,
                _ => &[],
            };
            let items = items
                .into_iter()
                .enumerate()
                .map(|(i, p)| match p {
                    p @ HirPat::Record(_) => lift_let_pattern(b, p, tys.get(i), rest),
                    p @ HirPat::Tuple(_) => split_let_pattern(b, p, tys.get(i), rest),
                    p => p,
                })
                .collect();
            HirPat::Tuple(items)
        }
        (p, _) => p,
    }
}

/// [`split_let_pattern`]'s temp for `pat`, of type `ty`.
fn lift_let_pattern(b: &mut BodyBuilder, pat: HirPat, ty: Option<&Ty>, rest: &mut Vec<(HirPat, LocalId, Option<Ty>)>) -> HirPat {
    let temp = b.temp("let$part", ty.cloned());
    let at = rest.len();
    rest.push((HirPat::Wild, temp, ty.cloned()));
    rest[at].0 = split_let_pattern(b, pat, ty, rest);
    HirPat::Bind(temp)
}

/// A pattern that matches every value.
fn irrefutable(pat: &HirPat) -> bool {
    matches!(pat, HirPat::Wild | HirPat::Bind(_))
}

/// The one payload pattern of a single-field variant pattern.
fn nested_payload(pat: &HirPat) -> Option<&HirPat> {
    match pat {
        HirPat::Variant {
            fields: HirPatFields::Tuple(parts),
            ..
        } if parts.len() == 1 => parts.first(),
        _ => None,
    }
}

/// A catch-all whose body may also run as an inner match's last arm: it
/// binds nothing the body reads, and the body plans nothing per node that
/// two emissions would clash on (lambdas, nested matches, lets, loops).
fn shareable_catch_all(body: &HirBody, arm: &HirArm) -> bool {
    let bound = match arm.pat {
        HirPat::Wild => None,
        HirPat::Bind(l) => Some(l),
        _ => return false,
    };
    let mut ok = true;
    body.visit(arm.body, &mut |e| {
        ok &= !matches!(
            &e.kind,
            HirKind::Lambda { .. }
                | HirKind::Match { .. }
                | HirKind::Let { .. }
                | HirKind::LetPat { .. }
                | HirKind::Loop { .. }
                | HirKind::ForIn { .. }
                | HirKind::Defer { .. }
                | HirKind::Yield { .. }
        ) && !matches!(e.kind, HirKind::Local(l) if Some(l) == bound);
    });
    ok
}

fn restore(mut arms: Vec<HirArm>, catch_all: Option<HirArm>) -> Vec<HirArm> {
    arms.extend(catch_all);
    arms
}

#[cfg(test)]
#[path = "build.tests.rs"]
mod tests;


/// The type a `?` miss returns: the function's own return type, or a
/// coroutine's completion type.
/// The program's `main` in result mode: it returns a `Result` no caller
/// sees.
fn is_result_main(b: &BodyBuilder) -> bool {
    b.body.name == "main" && b.body.kind == BodyKind::Function && b.body.result_mode && !b.body.is_coro
}

fn miss_ret(b: &BodyBuilder) -> Option<Ty> {
    let ret = b.body.ret.clone();
    if !b.body.is_coro {
        return ret;
    }
    match ret.as_ref().map(strip_readonly) {
        Some(Ty::App(head, args)) if matches!(head.as_ref(), Ty::Con(n) if n == "coroutine") && args.len() == 3 => {
            Some(args[2].clone())
        }
        _ => ret,
    }
}

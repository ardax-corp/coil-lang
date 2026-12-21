//! Experimental linear-AOT closure conversion. Plan against checked HIR,
//! then move the original subtrees by NodeId before the normal module check.
//! Only synthesized adapter declarations go through the macro snippet cache.
use crate::{
    ast_cache::CachedAst,
    hir::{self, Callee, HirId, HirKind as H, HirModule, HirPat, HirPatFields},
    typechecking::{Checker, Ty, id::NodeId},
};
use parser::ast::{Expression as E, Output, Pattern, PatternPayload};
use std::collections::{HashMap, HashSet};

pub(super) const ENTRY: &str = include_str!("entry.coil.in");
type Node = Output<'static>;
type Check<T> = Result<T, &'static str>;

pub(super) fn enabled() -> bool {
    crate::mir::linear_capture() && std::env::var("COIL_EXPERIMENTAL_SCOPES").as_deref() == Ok("1")
}

fn imports(n: &Output<'_>, item: &str, names: &mut HashSet<String>) {
    match n.1.as_ref() {
        E::Use {
            path, name, alias, ..
        } if path == &["task"] && name == item => {
            names.insert(alias.as_ref().unwrap_or(name).clone());
        }
        E::Program(items) | E::Fragment(items) => {
            for it in items {
                imports(it, item, names);
            }
        }
        _ => {}
    }
}

pub(super) fn uses_scope(n: &Output<'_>) -> bool {
    let mut names = HashSet::new();
    imports(n, "scope", &mut names);
    !names.is_empty()
}

fn con(t: &Ty, name: &str) -> bool {
    matches!(t,Ty::Con(c) if c==name)
}

fn single<'a>(t: &'a Ty, name: &str) -> Option<&'a Ty> {
    match t {
        Ty::App(c, args) if con(c, name) && args.len() == 1 => args.first(),
        _ => None,
    }
}

fn outcome(t: &Ty) -> bool {
    matches!(t,Ty::App(c,args) if con(c,"Result") && matches!(&args[..],[a,b] if con(a,"int")&&con(b,"string")))
}
/// `Result<int, TaskError>`: a join's own value.
fn task_result(t: &Ty) -> bool {
    matches!(t,Ty::App(c,args) if con(c,"Result") && matches!(&args[..],[a,b] if con(a,"int")&&con(b,"task::TaskError")))
}
fn task(t: &Ty) -> bool {
    single(t, "task::Task").is_some_and(|elem| con(elem, "int") || outcome(elem))
}
fn handles(t: &Ty) -> bool {
    single(t, "Vec").is_some_and(task)
}

fn channel(t: &Ty) -> bool {
    single(t, "task::Channel").is_some_and(|v| con(v, "int"))
}
enum Op {
    SharedNew,
    SharedGet(usize),
    SharedSet(usize),
    Panic,
    InspectScope,
    ErrorPattern(&'static str),
    Direct(&'static str),
    Method(&'static str),
    Lift(usize),
    Take,
    TypedJoin,
    Decode,
    Stop,
    Delay,
}

#[derive(Default)]
struct Plan {
    shared: HashMap<String, Vec<String>>,
    guards: HashMap<NodeId, usize>,
    templates: HashMap<usize, Node>,
    sites: HashMap<NodeId, Op>,
    adapters: String,
    dispatch: String,
    bodies: HashMap<usize, Node>,
}

impl Plan {
    // The task tree is a lifetime proof only for nonescaping captures.
    // Validate every use of each selected class before erasing any type.
    fn shared_records(&mut self, module: &HirModule, ast: &Node, ck: &Checker) -> Check<()> {
        let E::Program(items) = ast.1.as_ref() else {
            return Err("expected program");
        };
        for item in items {
            let E::Class {
                name,
                fields,
                type_params,
                invariants,
                ..
            } = item.1.as_ref()
            else {
                continue;
            };
            if !ck.is_shared_class(name)
                || !module.bodies.iter().any(|b| {
                    b.captures.iter().any(|(_, id)| {
                        b.locals[id.0 as usize]
                            .ty
                            .as_ref()
                            .is_some_and(|t| con(t, name))
                    })
                })
            {
                continue;
            }
            if fields.is_empty()
                || !type_params.is_empty()
                || !invariants.is_empty()
                || ck.class_has_drop(name)
                || items
                    .iter()
                    .any(|it| matches!(it.1.as_ref(),E::Implementation{owner,..} if owner==name))
            {
                return Err("shared capture requires a plain class without methods or drop");
            }
            let mut names = Vec::new();
            for f in fields {
                let E::Field {
                    name,
                    ty,
                    modifier: parser::ast::FieldModifier::Instance,
                    init: None,
                    ..
                } = f.1.as_ref()
                else {
                    return Err("expected shared instance field");
                };
                let E::Identifier(field) = name.1.as_ref() else {
                    return Err("expected field name");
                };
                if !matches!(ty.1.as_ref(), E::Type("int")) {
                    return Err("shared capture requires integer fields");
                }
                names.push(field.to_string());
            }
            self.shared.insert(name.to_string(), names);
        }
        if self.shared.is_empty() {
            return Ok(());
        }
        for b in &module.bodies {
            let layout = |id: HirId| match b.expr(id).ty.as_ref() {
                Some(Ty::Con(c)) => self.shared.get(c),
                _ => None,
            };
            let field = |id: HirId| -> Check<Option<usize>> {
                let H::Field { base, name } = &b.expr(id).kind else {
                    return Ok(None);
                };
                let Some(names) = layout(*base) else {
                    return Ok(None);
                };
                if !matches!(b.expr(*base).kind, H::Local(_)) {
                    return Err("expected shared local receiver");
                }
                Ok(Some(
                    names
                        .iter()
                        .position(|f| f == name)
                        .ok_or("unknown shared field")?,
                ))
            };
            let mut stores = HashSet::new();
            let mut allowed = HashSet::new();
            for (i, e) in b.exprs.iter().enumerate() {
                if let H::Assign { place, .. } = e.kind
                    && let Some(offset) = field(place)?
                {
                    stores.insert(place);
                    self.sites
                        .insert(e.node.ok_or("missing shared store")?, Op::SharedSet(offset));
                }
                for c in b.children(HirId(i as u32)) {
                    if layout(c).is_none() {
                        continue;
                    }
                    match (&e.kind, &b.expr(c).kind) {
                        (H::Field { base, .. }, H::Local(_)) if *base == c => {}
                        (
                            H::Let { init: Some(v), .. },
                            H::Make {
                                kind: hir::MakeKind::Class(_),
                                ..
                            },
                        ) if *v == c => {}
                        _ => return Err("shared capture escaped its task tree"),
                    }
                    allowed.insert(c);
                }
            }
            for (i, e) in b.exprs.iter().enumerate() {
                let id = HirId(i as u32);
                if let Some(fields) = layout(id) {
                    if !allowed.contains(&id) {
                        return Err("shared capture escaped its task tree");
                    }
                    if let H::Make { args, .. } = &e.kind {
                        if args.len() != fields.len()
                            || args
                                .iter()
                                .any(|a| matches!(b.expr(*a).kind, H::Named { .. }))
                        {
                            return Err("expected positional shared fields");
                        }
                        self.sites
                            .insert(e.node.ok_or("missing shared allocation")?, Op::SharedNew);
                    }
                }
                if !stores.contains(&id)
                    && let Some(offset) = field(id)?
                {
                    self.sites
                        .insert(e.node.ok_or("missing shared load")?, Op::SharedGet(offset));
                }
            }
        }
        Ok(())
    }

    fn analyze(&mut self, module: &HirModule, ast: &Node) -> Check<()> {
        let mut scopes = HashSet::new();
        let mut delays = HashSet::new();
        imports(ast, "scope", &mut scopes);
        imports(ast, "sleep", &mut delays);
        let mut children = HashSet::new();
        let mut factories = HashSet::new();
        imports(ast, "channel", &mut factories);
        factories.insert("task::channel".into());
        let mut yields = HashSet::new();
        imports(ast, "yield_now", &mut yields);
        yields.insert("task::yield_now".into());
        for body in &module.bodies {
            for e in &body.exprs {
                if let H::Call {
                    callee: Callee::Method { name },
                    args,
                } = &e.kind
                    && name == "spawn"
                    && let [s, l] = args.as_slice()
                    && body
                        .expr(*s)
                        .ty
                        .as_ref()
                        .is_some_and(|t| con(t, "task::Scope"))
                    && let H::Lambda { body: index } = body.expr(*l).kind
                {
                    children.insert(index);
                }
            }
        }
        for (index, body) in module.bodies.iter().enumerate() {
            // A lexical scope produces only Ok or Panicked in this profile.
            // Never project a plain join this way, since it may be Cancelled.
            let is_scope = |id: HirId| {
                matches!(&body.expr(id).kind,
                H::Call{callee:Callee::Named{name,..},..} if scopes.contains(name))
            };
            let scoped_results: HashSet<_> = body
                .exprs
                .iter()
                .filter_map(|x| match x.kind {
                    H::Let {
                        local,
                        init: Some(id),
                    } if is_scope(id) => Some(local),
                    _ => None,
                })
                .collect();
            let mut projections = HashMap::new();
            let mut cancellations = HashMap::new();
            for e in &body.exprs {
                match &e.kind {
                    H::Call {
                        callee: Callee::Method { name },
                        args,
                    } if name == "unwrap_or" && args.len() == 2 => {
                        projections.insert(args[0], None);
                    }
                    H::Match { scrutinee, arms } if arms.len() == 2 => {
                        let mut success = None;
                        let mut ignored = false;
                        for arm in arms {
                            if let HirPat::Variant {
                                variant,
                                fields: HirPatFields::Tuple(p),
                                ..
                            } = &arm.pat
                            {
                                if variant=="Err" && let [HirPat::Bind(_)] = &p[..]
                                    && let H::Match{arms:cases,..}=&body.expr(arm.body).kind
                                    && cases.iter().any(|c| matches!(
                                        &c.pat,
                                        HirPat::Variant { enum_name, variant, .. }
                                            if enum_name == "TaskError" && variant == "Cancelled"
                                    ))
                                {
                                    cancellations.insert(*scrutinee,e.node.ok_or("missing join match")?);
                                }
                                if variant == "Err" && matches!(&p[..], [HirPat::Wild]) {
                                    ignored = true;
                                }
                                if variant == "Ok"
                                    && let [HirPat::Bind(id)] = &p[..]
                                    && body.expr(arm.body).kind == H::Local(*id)
                                {
                                    success = e.node;
                                }
                            }
                        }
                        if ignored {
                            projections.insert(*scrutinee, success);
                        }
                    }
                    _ => {}
                }
            }
            let mut used = HashSet::new();
            let mut consumed = HashSet::new();
            let local = |id: HirId| match body.expr(id).kind {
                H::Local(l) => Ok(l),
                _ => Err("expected a local task handle"),
            };
            for (pos, e) in body.exprs.iter().enumerate() {
                if let H::Builtin {
                    op: hir::Builtin::Panic { explicit: true },
                    args,
                } = &e.kind
                    && children.contains(&index)
                    && e.node.is_some()
                {
                    if args.len() != 1
                        || !body
                            .expr(args[0])
                            .ty
                            .as_ref()
                            .is_some_and(|t| con(t, "string"))
                        || !body.ret.as_ref().is_some_and(|t| con(t, "int"))
                    {
                        return Err("expected a text panic in an integer child");
                    }
                    self.sites.insert(e.node.unwrap(), Op::Panic);
                    continue;
                }
                if let H::Match { scrutinee, ref arms } = e.kind
                    && (is_scope(scrutinee)
                        || matches!(body.expr(scrutinee).kind,H::Local(k) if scoped_results.contains(&k)))
                    && let Some(node) = e.node
                {
                    // A scope that returns a join's typed value keeps only
                    // its success word: its own `Ok` payload is not read.
                    if let Some(Ty::App(_, args)) = body.expr(scrutinee).ty.as_ref()
                        && args.first().is_some_and(task_result)
                        && arms.iter().any(|arm| {
                            matches!(&arm.pat, HirPat::Variant { variant, fields: HirPatFields::Tuple(p), .. }
                                if variant == "Ok" && !matches!(p.as_slice(), [HirPat::Wild]))
                        })
                    {
                        return Err("a typed scope value can only be matched as Ok(_)");
                    }
                    self.sites.insert(node, Op::InspectScope);
                }
                let H::Call { callee, args } = &e.kind else {
                    if let H::ForIn {
                        pat: HirPat::Bind(_),
                        iterable,
                        ..
                    } = e.kind
                        && body.expr(iterable).ty.as_ref().is_some_and(handles)
                    {
                        if !consumed.insert(local(iterable)?) {
                            return Err("handle vector was already consumed");
                        }
                        used.insert(iterable);
                    }
                    continue;
                };
                let ty = |id: HirId| body.expr(id).ty.as_ref().ok_or("unresolved receiver type");
                let op = match (callee, args.as_slice()) {
                    (Callee::Named { name, .. }, [_])
                        if factories.contains(name) && e.ty.as_ref().is_some_and(channel) =>
                    {
                        Op::Direct("__sc_channel")
                    }
                    (Callee::Named { name, .. }, []) if yields.contains(name) => {
                        Op::Direct("__sc_yield")
                    }
                    (Callee::Method { name }, [ch, ..]) if channel(ty(*ch)?) => {
                        let binding = &body.locals[local(*ch)?.0 as usize].name;
                        match name.as_str() {
                            "close" => Op::Method("__sc_close_channel"),
                            "recv" | "send" => {
                                if !body.ret.as_ref().is_some_and(|t| con(t, "int")) {
                                    return Err("channel wait requires an integer frame");
                                }
                                let writing = name == "send";
                                if writing
                                    && !matches!(body.expr(args[1]).kind, H::Local(_) | H::Lit(_))
                                {
                                    return Err("bind the send value before waiting");
                                }
                                for expr in &body.exprs {
                                    if let H::Match { scrutinee, .. } = expr.kind
                                        && scrutinee == HirId(pos as u32)
                                    {
                                        self.sites.insert(
                                            expr.node.ok_or("missing channel match")?,
                                            Op::ErrorPattern("Closed"),
                                        );
                                    }
                                }
                                let id = self.guards.len();
                                self.guards
                                    .insert(e.node.ok_or("missing channel site")?, id);
                                self.adapters += &format!(
                                    "fn __sc_guard{id}(){{if !__sc_wait({binding},{writing}){{return 0;}}}}"
                                );
                                Op::Method(if writing { "__sc_send" } else { "__sc_recv" })
                            }
                            _ => return Err("unsupported channel method"),
                        }
                    }
                    (Callee::Named { .. }, args)
                        if args
                            .iter()
                            .any(|a| body.expr(*a).ty.as_ref().is_some_and(channel))
                            && body.ret.as_ref().is_some_and(|t| con(t, "int"))
                            && e.ty.as_ref().is_some_and(|t| con(t, "int"))
                            && body.exprs.iter().any(|x| {
                                matches!(
                                    x.kind,
                                    H::Let { init: Some(v), .. } if v == HirId(pos as u32)
                                )
                            }) =>
                    {
                        let id = self.guards.len();
                        self.guards
                            .insert(e.node.ok_or("missing channel caller")?, id);
                        self.adapters +=
                            &format!("fn __sc_guard{id}(){{if __sc_stopped(){{return 0;}}}}");
                        continue;
                    }
                    (Callee::Named { name, .. }, [lambda]) if scopes.contains(name) => {
                        // Cancellation while draining a nested scope waits for
                        // the last child, then exits the parent through its drops.
                        if children.contains(&index) && body.ret.as_ref().is_some_and(|t|con(t,"int"))
                            && body.exprs.iter().any(|x|matches!(x.kind,H::Let{init:Some(v),..} if v==HirId(pos as u32))){
                            let id=self.guards.len();
                            self.guards.insert(e.node.ok_or("missing scope caller")?,id);
                            self.adapters+=&format!("fn __sc_guard{id}(){{if __sc_stopped(){{return 0;}}}}");
                        }
                        let H::Lambda { body: index } = body.expr(*lambda).kind else {
                            return Err("scope requires a closure");
                        };
                        let inner = &module.bodies[index];
                        if inner.params.len() != 1
                            || !inner.locals[inner.params[0].0 as usize]
                                .ty
                                .as_ref()
                                .is_some_and(|t| con(t, "task::Scope"))
                        {
                            return Err("unexpected scope parameter");
                        }
                        self.lift(module, index, false)?
                    }
                    (Callee::Method { name }, [s, lambda])
                        if name == "spawn" && con(ty(*s)?, "task::Scope") =>
                    {
                        let H::Lambda { body: index } = body.expr(*lambda).kind else {
                            return Err("spawn requires a closure");
                        };
                        self.lift(module, index, true)?
                    }
                    (Callee::Method { name }, [handle]) if task(ty(*handle)?) => {
                        let key = local(*handle)?;
                        if consumed.contains(&key) {
                            return Err("task already consumed");
                        }
                        used.insert(*handle);
                        match name.as_str() {
                            "join" => {
                                consumed.insert(key);
                                if let Some(&parent) = cancellations.get(&HirId(pos as u32))
                                    && !single(ty(*handle)?, "task::Task").is_some_and(outcome)
                                {
                                    self.sites.insert(parent, Op::ErrorPattern("Cancelled"));
                                    self.sites.insert(
                                        e.node.ok_or("missing join")?,
                                        Op::Method("__sc_cancel_result"),
                                    );
                                    continue;
                                }
                                let Some(edge) = projections.get(&HirId(pos as u32)) else {
                                    // A scope body returning the join's typed
                                    // value, Result<int, TaskError>, as is.
                                    if single(ty(*handle)?, "task::Task").is_some_and(|t| con(t, "int"))
                                        && e.ty.as_ref().is_some_and(task_result)
                                        && !children.contains(&index)
                                        && body.ret.as_ref().is_some_and(task_result)
                                        && { eprintln!("TMP {} {:?} {pos} {:?}", children.contains(&index), body.ret, body.exprs.iter().enumerate().filter(|(_,x)| matches!(x.kind, H::Return(_)|H::Block{..})).map(|(i,x)| format!("{i}:{:?}", x.kind)).collect::<Vec<_>>()); true }
                                        && (body.exprs.iter().any(|x| matches!(x.kind, H::Return(Some(v)) if v == HirId(pos as u32)))
                                            || body.root.is_some_and(|r| {
                                                matches!(body.expr(r).kind, H::Block { tail: Some(v), .. } if v == HirId(pos as u32))
                                            }))&& { eprintln!("TMPPOS {pos}"); true }
                                    {
                                        self.sites.insert(e.node.ok_or("missing join")?, Op::TypedJoin);
                                        continue;
                                    }
                                    return Err("expected unwrap_or or match ignoring TaskError");
                                };
                                if single(ty(*handle)?, "task::Task").is_some_and(outcome) {
                                    self.sites.insert(
                                        edge.ok_or("nested result requires Ok(value) => value")?,
                                        Op::Decode,
                                    );
                                    continue;
                                } else {
                                    Op::Take
                                }
                            }
                            "cancel" => Op::Stop,
                            _ => return Err("unsupported handle operation"),
                        }
                    }
                    (Callee::Method { name }, [v, x]) if name == "push" && handles(ty(*v)?) => {
                        if consumed.contains(&local(*v)?)
                            || !matches!(body.expr(*x).kind,H::Call{callee:Callee::Method{ref name},..} if name=="spawn")
                        {
                            return Err("only fresh spawns can enter a handle vector");
                        }
                        used.insert(*v);
                        continue;
                    }
                    (Callee::Named { name, .. }, [_])
                        if delays.contains(name)
                            && children.contains(&index)
                            && body.ret.as_ref().is_some_and(|t| con(t, "int")) =>
                    {
                        Op::Delay
                    }
                    _ => continue,
                };
                self.sites
                    .insert(e.node.ok_or("unmapped task expression")?, op);
            }
            for (i, e) in body.exprs.iter().enumerate() {
                if matches!(e.kind, H::Local(_))
                    && e.ty.as_ref().is_some_and(|t| task(t) || handles(t))
                    && !used.contains(&HirId(i as u32))
                {
                    return Err("task handle escaped its consuming operation");
                }
            }
        }
        Ok(())
    }

    fn lift(&mut self, module: &HirModule, index: usize, child: bool) -> Check<Op> {
        let b = &module.bodies[index];
        let result = if b.ret.as_ref().is_some_and(|t| con(t, "int")) {
            "int"
        } else if child && b.ret.as_ref().is_some_and(outcome) {
            "Result<int,string>"
        } else if !child && b.ret.as_ref().is_some_and(task_result) {
            // Its typed joins publish only the success word (`TypedJoin`).
            "int"
        } else {
            return Err("unsupported scope/child result");
        };
        let mut decl = Vec::new();
        let mut args = Vec::new();
        let mut put = format!("let __sc_p: Vec<int> = Vec::new(); __sc_p.push({index});");
        let mut offsets = String::new();
        let mut scalars = String::new();
        let mut managed = String::new();
        let mut at = "1".to_owned();
        for (i, (_, id)) in b.captures.iter().enumerate() {
            let l = &b.locals[id.0 as usize];
            if l.borrow || l.name.starts_with("__sc_") {
                return Err("borrowed or reserved capture");
            }
            let t = l.ty.as_ref().ok_or("unresolved capture")?;
            let n = &l.name;
            let kind = if !child && single(t, "Vec").is_some_and(|v| con(v, "string")) {
                "Vec<string>"
            } else if con(t, "int")
                || channel(t)
                || matches!(t,Ty::Con(c) if self.shared.contains_key(c))
            {
                put += &format!("__sc_p.push({n});");
                scalars += &format!("let {n}=__sc_p[{at}];");
                at += " + 1";
                "int"
            } else {
                let (kind, src, load, cast) = if con(t, "string") {
                    put += &format!("let __sc_b{i}=__sc_bytes({n});");
                    ("string", format!("__sc_b{i}"), "__sc_text", " as int")
                } else if single(t, "Vec").is_some_and(|v| con(v, "int")) {
                    ("Vec<int>", n.clone(), "__sc_words", "")
                } else {
                    return Err("unsupported managed capture type");
                };
                put+=&format!("__sc_p.push({src}.len());let __sc_i{i}=0;
                    while __sc_i{i} < {src}.len() {{__sc_p.push({src}[__sc_i{i}]{cast}); __sc_i{i}+=1;}}");
                managed += &format!("let {n}={load}(__sc_p,{at});");
                if i + 1 < b.captures.len() {
                    offsets += &format!("let __sc_at{i}={at}+1+__sc_p[{at}];");
                    at = format!("__sc_at{i}");
                }
                kind
            };
            decl.push(format!("{kind} {n}"));
            args.push(n.clone());
        }
        let mut body_decl = decl.clone();
        let mut body_args = args.clone();
        if !child {
            body_decl.push(format!("int {}", b.locals[b.params[0].0 as usize].name));
            body_args.push("0".to_owned());
        }
        let body_params = body_decl.join(",");
        let body_names = body_args.join(",");
        let params = decl.join(",");
        let names = args.join(",");
        self.adapters +=
            &format!("#[inline(never)] fn __sc_body{index}({body_params})->{result}{{}}");
        if child {
            self.adapters += &format!(
                "fn __sc_site{index}(){{ __sc_start{index}({names}); }}
                fn __sc_start{index}({params})->int{{ {put} return __sc_launch(__sc_p); }}"
            );
            let finish = if result == "int" {
                format!("__sc_finish(__sc_body{index}({names}));")
            } else {
                format!(
                    "let __sc_value=match __sc_body{index}({names}) {{
                Result::Ok(n)=>n, Result::Err(text)=>{{__sc_error(text);return;}}, }};
                __sc_finish(__sc_value);"
                )
            };
            self.dispatch += &format!(
                "if __sc_p[0]=={index}{{ {offsets} {scalars} {managed}
                {finish} return; }}"
            );
        } else {
            self.adapters += &format!(
                // Evaluate arguments left to right. Only the lifted body takes
                // captures. Result publication consumes two scalar words.
                "fn __sc_site{index}(){{ __sc_close(__sc_open(), __sc_body{index}({body_names})); }}"
            );
        }
        Ok(Op::Lift(index))
    }
}

fn unbox_expr(n: &mut Node) -> &mut Node {
    if matches!(*n.1, E::Statement(_) | E::Expr(_) | E::ExprStatement(_)) {
        let (E::Statement(x) | E::Expr(x) | E::ExprStatement(x)) = n.1.as_mut() else {
            unreachable!()
        };
        return unbox_expr(x);
    }
    n
}

// Only hoist a wait ahead of a direct statement. In particular, never
// speculate a wait from a conditional arm, a loop test or a short circuit.
fn guard_site(n: &Node, ck: &Checker, plan: &Plan) -> Option<NodeId> {
    let mut current = n;
    loop {
        match current.1.as_ref() {
            E::Expr(x) | E::ExprStatement(x) | E::Statement(x) | E::Group(x) | E::Return(x) => {
                current = x
            }
            E::Fragment(items) => current = items.last()?,
            E::Assignment(lhs, rhs) if matches!(*lhs.1, E::Variable(..)) => current = rhs,
            E::Match { scrutinee, .. } => current = scrutinee,
            _ => {
                return ck
                    .id_table()
                    .id_of_output(current)
                    .filter(|key| plan.guards.contains_key(key));
            }
        }
    }
}

/// A rewritten child panic, `return __sc_fail(message)`.
fn failing(n: &Node) -> bool {
    let mut current = n;
    loop {
        match current.1.as_ref() {
            E::Expr(x) | E::ExprStatement(x) | E::Statement(x) => current = x,
            E::Return(x) => {
                return matches!(x.1.as_ref(), E::Call { name, .. }
                    if matches!(name.1.as_ref(), E::Identifier("__sc_fail")));
            }
            _ => return false,
        }
    }
}

fn rewrite(
    n: &mut Node,
    ck: &Checker,
    plan: &mut Plan,
    calls: &mut HashMap<usize, Node>,
    delay: &Node,
) -> Check<()> {
    if let E::Block(lines) = n.1.as_mut() {
        // Rewrite each line where it is: the checker keys nodes by address,
        // and a line moved out first (a tail `t.join()`) would lose its key.
        let mut guards = Vec::with_capacity(lines.len());
        for line in lines.iter_mut() {
            let (mut before, mut after) = (None, None);
            if let Some(key) = guard_site(line, ck, plan) {
                let id = plan.guards.remove(&key).ok_or("missing channel guard")?;
                let guard = plan
                    .templates
                    .remove(&id)
                    .ok_or("missing channel guard body")?;
                if matches!(plan.sites.get(&key), Some(Op::Method(_))) {
                    before = Some(guard);
                } else {
                    after = Some(guard);
                }
            }
            rewrite(line, ck, plan, calls, delay)?;
            guards.push((before, after));
        }
        let mut out = Vec::with_capacity(lines.len());
        for (line, (before, after)) in std::mem::take(lines).into_iter().zip(guards) {
            out.extend(before);
            let fails = failing(&line);
            out.push(line);
            out.extend(after);
            // A child's panic became `return __sc_fail(..)`: the lines
            // after it were already unreachable, and now would warn.
            if fails {
                break;
            }
        }
        *lines = out;
        return Ok(());
    }
    match n.1.as_ref() {
        E::TypeApp {
            name: "Channel" | "Task",
            args,
        } if args.len() == 1 && matches!(*args[0].1, E::Type("int")) => {
            *n.1 = E::Type("int")
        }
        E::Type("Scope") => *n.1 = E::Type("int"),
        _ => {}
    }
    let mut status = Ok(());
    n.1.for_each_child_mut(&mut |x| {
        if status.is_ok() {
            status = rewrite(x, ck, plan, calls, delay)
        }
    });
    status?;
    if let E::ExprStatement(x) = n.1.as_mut() {
        let call = unbox_expr(x);
        if let Some(key) = ck.id_table().id_of_output(call)
            && matches!(plan.sites.get(&key), Some(Op::Delay))
        {
            plan.sites.remove(&key);
            let E::Call {
                args: Some(args), ..
            } = call.1.as_mut()
            else {
                return Err("missing sleep argument");
            };
            let mut guard = delay.clone();
            let E::If(branches) = guard.1.as_mut() else {
                return Err("missing delay guard");
            };
            let E::Branch(Some(cond), _) = branches[0].1.as_mut() else {
                return Err("missing condition");
            };
            let E::LogicalNot(inner) = unbox_expr(cond).1.as_mut() else {
                return Err("missing delay negation");
            };
            let E::Call { args: params, .. } = inner.1.as_mut() else {
                return Err("missing pause call");
            };
            *params = Some(std::mem::take(args));
            *n = guard;
            return Ok(());
        }
    }
    let Some(key) = ck.id_table().id_of_output(n) else {
        return Ok(());
    };
    if matches!(plan.sites.get(&key), Some(Op::Delay)) {
        return Ok(());
    }
    let Some(op) = plan.sites.remove(&key) else {
        return Ok(());
    };
    if matches!(op, Op::SharedNew | Op::SharedGet(_) | Op::SharedSet(_)) {
        let int = |v: usize| (n.0, Box::new(E::Integer(v as i64)));
        let (target, args) = match (op, n.1.as_mut()) {
            (Op::SharedNew, E::Instantiate(_, Some(values))) => {
                // Thread a single ID through the field initializers in source order.
                let call = |name, args| {
                    (
                        n.0,
                        Box::new(E::Call {
                            name: (n.0, Box::new(E::Identifier(name))),
                            args: Some(args),
                        }),
                    )
                };
                let mut row = call("__sc_share", vec![int(values.len())]);
                for (i, value) in values.drain(..).enumerate() {
                    row = call("__sc_init", vec![row, int(i), value]);
                }
                *n = row;
                return Ok(());
            }
            (Op::SharedGet(i), E::Access(base, _)) => ("__sc_get", vec![base.clone(), int(i)]),
            (Op::SharedSet(i), E::Assignment(place, value)) => {
                let E::Access(base, _) = place.1.as_ref() else {
                    return Err("expected shared field assignment");
                };
                ("__sc_set", vec![base.clone(), int(i), value.clone()])
            }
            _ => return Err("unsupported shared operation"),
        };
        *n.1 = E::Call {
            name: (n.0, Box::new(E::Identifier(target))),
            args: Some(args),
        };
        return Ok(());
    }
    if matches!(op, Op::Panic) {
        let E::Panic(msg) = n.1.as_ref() else {
            return Err("expected explicit panic");
        };
        let call = E::Call {
            name: (n.0, Box::new(E::Identifier("__sc_fail"))),
            args: Some(vec![msg.clone()]),
        };
        *n.1 = E::Return((n.0, Box::new(call)));
        return Ok(());
    }
    if matches!(op, Op::InspectScope) {
        let E::Match { arms, .. } = n.1.as_mut() else {
            return Err("expected scope match");
        };
        for arm in arms {
            if let Pattern::Constructor {
                variant_name: "Err",
                payload: PatternPayload::Tuple(ps),
                ..
            } = &mut arm.pattern.1
                && let [(_, inner)] = ps.as_mut_slice()
            {
                if matches!(inner, Pattern::Wildcard) {
                    continue;
                }
                let Pattern::Constructor {
                    variant_name: "Panicked",
                    payload: PatternPayload::Tuple(payload),
                    ..
                } = inner
                else {
                    return Err("only a Panicked scope error can be inspected");
                };
                let [(span, binding)] = payload.as_slice() else {
                    return Err("missing panic payload");
                };
                match binding {
                    Pattern::Wildcard => *inner = Pattern::Wildcard,
                    Pattern::Binding { name } => {
                        let span = *span;
                        let lhs = (span, Box::new(E::Variable(name, None)));
                        let arg = (span, Box::new(E::Identifier("__sc_panic_id")));
                        let call = (
                            span,
                            Box::new(E::Call {
                                name: (span, Box::new(E::Identifier("__sc_message"))),
                                args: Some(vec![arg]),
                            }),
                        );
                        let bind = (span, Box::new(E::Fragment(vec![lhs, call])));
                        *inner = Pattern::Binding {
                            name: "__sc_panic_id",
                        };
                        if let E::Block(lines) = arm.body.1.as_mut() {
                            lines.insert(0, bind);
                        } else {
                            arm.body =
                                (arm.body.0, Box::new(E::Block(vec![bind, arm.body.clone()])));
                        }
                    }
                    _ => return Err("unsupported panic binding"),
                }
            }
        }
        return Ok(());
    }
    // The worker ABI uses distinct CLOSED and CANCELLED words. Keep the
    // caller's pattern test and both arms, without allocating a boxed enum.
    if let Op::ErrorPattern(wanted) = op {
        let E::Match { arms, .. } = n.1.as_mut() else {
            return Err("missing error projection");
        };
        for arm in arms {
            if let Pattern::Constructor {
                variant_name: "Err",
                payload: PatternPayload::Tuple(p),
                ..
            } = &mut arm.pattern.1
                && let [(_, inner)] = p.as_mut_slice()
            {
                match inner {
                    Pattern::Constructor { variant_name, .. } if *variant_name == wanted => {
                        *inner = Pattern::Integer(if wanted == "Closed" { 2 } else { 3 })
                    }
                    Pattern::Wildcard => {}
                    _ => return Err("unsupported managed error projection"),
                }
            }
        }
        return Ok(());
    }
    if matches!(op, Op::Decode) {
        // Fold only the identity success arm and a pure literal fallback.
        // Passing an arbitrary expression eagerly would change its effects.
        let E::Match { scrutinee, arms } = n.1.as_mut() else {
            return Err("expected join match");
        };
        let E::Call { name, .. } = unbox_expr(scrutinee).1.as_ref() else {
            return Err("expected join");
        };
        let E::Access(recv, _) = name.1.as_ref() else {
            return Err("expected local handle");
        };
        let fallback = arms
            .iter_mut()
            .find_map(|a| {
                if let E::Construct {
                    variant_name: "Err",
                    fields: parser::ast::EnumConstructPayload::Tuple(xs),
                    ..
                } = unbox_expr(&mut a.body).1.as_mut()
                    && let [arg] = xs.as_mut_slice()
                    && matches!(*unbox_expr(arg).1, E::String(_))
                {
                    Some(arg.clone())
                } else {
                    None
                }
            })
            .ok_or("expected Err(_) => Result::Err(string literal)")?;
        *n = (
            n.0,
            Box::new(E::Call {
                name: (name.0, Box::new(E::Identifier("__sc_result"))),
                args: Some(vec![recv.clone(), fallback]),
            }),
        );
        return Ok(());
    }
    let E::Call { name, args } = n.1.as_mut() else {
        return Err("expected original typed call");
    };
    match op {
        Op::Direct(target) => *name.1 = E::Identifier(target),
        Op::Method(target) => {
            let E::Access(recv, _) = name.1.as_ref() else {
                return Err("missing method receiver");
            };
            args.get_or_insert_with(Vec::new).insert(0, recv.clone());
            *name.1 = E::Identifier(target);
        }
        Op::Lift(index) => {
            let mut lambda = args
                .as_mut()
                .and_then(Vec::pop)
                .ok_or("missing inline closure")?;
            let E::Lambda { body, borrows, .. } = unbox_expr(&mut lambda).1.as_mut() else {
                return Err("expected lambda");
            };
            if !matches!(*body.1, E::Block(_)) {
                let value = std::mem::replace(body, (n.0, Box::new(E::Integer(0))));
                *body = (
                    n.0,
                    Box::new(E::Block(vec![(n.0, Box::new(E::Return(value)))])),
                );
            }
            // A block lambda may end in an expression. Named functions
            // require the same expression under an explicit return.
            if let E::Block(lines) = body.1.as_mut()
                && let Some(last) = lines.last_mut()
            {
                let tail = unbox_expr(last);
                if !matches!(*tail.1, E::Return(_) | E::ImplicitReturn(_)) {
                    let exp = tail.clone();
                    *last = (exp.0, Box::new(E::Return(exp)));
                }
            }
            if !borrows.is_empty() {
                return Err("expected a by-value block closure");
            }
            plan.bodies.insert(
                index,
                std::mem::replace(body, (n.0, Box::new(E::Integer(0)))),
            );
            *n = calls.remove(&index).ok_or("missing generated site")?;
        }
        Op::Stop | Op::Take | Op::TypedJoin => {
            let E::Access(recv, _) = name.1.as_ref() else {
                return Err("task operation requires a receiver");
            };
            *args = Some(vec![recv.clone()]);
            *name.1 = E::Identifier(match op {
                Op::Stop => "__sc_stop",
                Op::Take => "__sc_take",
                _ => "__sc_join_value",
            });
        }
        Op::SharedNew
        | Op::SharedGet(_)
        | Op::SharedSet(_)
        | Op::InspectScope
        | Op::Panic
        | Op::ErrorPattern(_)
        | Op::Decode
        | Op::Delay => {
            unreachable!()
        }
    }
    Ok(())
}

fn item_id(name: &str, prefix: &str) -> Option<usize> {
    name.strip_prefix(prefix)?.parse().ok()
}

pub(super) fn lower(cache: &mut CachedAst, module: &str, checker: &Checker) -> Check<()> {
    let ast = cache.ast().ok_or("missing module")?;
    if !uses_scope(ast) {
        return Ok(());
    }
    let mut ck = checker.clone();
    ck.set_current_module(module);
    ck.check_program(ast);
    if ck
        .take_messages()
        .iter()
        .any(|m| *m.kind() == reporting::MessageKind::ERROR)
    {
        return Ok(()); // Leave original tree for normal diagnostics.
    }
    let hir = hir::build_module(&ck, &ck.typed_sidecar(), module, ast);
    let mut plan = Plan::default();
    plan.shared_records(&hir, ast, &ck)?;
    plan.analyze(&hir, ast)?;
    if plan.dispatch.is_empty() {
        return Ok(());
    }
    let helper = format!(
        "{ENTRY}\n{}\nfn __sc_dispatch(Vec<int> __sc_p){{ {} __sc_exit(84); }}
        fn __sc_delay() {{ if !__sc_pause(0) {{return 0;}} }}",
        plan.adapters, plan.dispatch
    );
    let (mut generated, _) = cache
        .parse_generated(&helper)
        .map_err(|_| "invalid generated task adapter")?;
    let E::Program(items) = generated.1.as_mut() else {
        return Err("expected task adapter items");
    };
    let mut calls = HashMap::new();
    let mut delay = None;
    let mut helpers = Vec::new();
    for mut item in items.drain(..) {
        if let E::Function {
            name,
            body: Some(block),
            ..
        } = item.1.as_mut()
            && let E::Block(lines) = block.1.as_mut()
        {
            if let Some(index) = item_id(name, "__sc_site") {
                calls.insert(index, unbox_expr(&mut lines[0]).clone());
                continue;
            }
            if let Some(id) = item_id(name, "__sc_guard") {
                plan.templates.insert(id, lines[0].clone());
                continue;
            }
            if *name == "__sc_delay" {
                delay = Some(unbox_expr(&mut lines[0]).clone());
                continue;
            }
        }
        helpers.push(item);
    }
    let tree = cache.ast_mut().ok_or("lost module")?;
    rewrite(
        tree,
        &ck,
        &mut plan,
        &mut calls,
        &delay.ok_or("missing delay template")?,
    )?;
    if !plan.guards.is_empty() {
        return Err("expected a direct channel wait or call statement");
    }
    if !plan.sites.is_empty() {
        return Err("unlowered task operation");
    }
    for helper in &mut helpers {
        if let E::Function { name, body, .. } = helper.1.as_mut()
            && let Some(index) = item_id(name, "__sc_body")
        {
            *body = Some(
                plan.bodies
                    .remove(&index)
                    .ok_or("missing moved closure body")?,
            );
        }
    }
    let E::Program(program) = tree.1.as_mut() else {
        return Err("expected program");
    };
    for it in program.iter_mut() {
        // A `main` returning Result keeps its Err report: HIR treats
        // `__sc_root` as the program's main (`is_result_main`).
        if let E::Function { name, .. } = it.1.as_mut()
            && *name == "main"
        {
            *name = "__sc_root"
        }
    }
    // Lifted bodies need the same module imports as their original closures.
    fn is_import(n: &Node) -> bool {
        match n.1.as_ref() {
            E::Use { .. } => true,
            E::Fragment(items) => items.iter().all(is_import),
            _ => false,
        }
    }
    let at = program.iter().take_while(|node| is_import(node)).count();
    program.splice(at..at, helpers);
    Ok(())
}

//! Experimental linear-AOT closure conversion. Plan against checked HIR,
//! then move the original subtrees by NodeId before the normal module check.
//! Only synthesized adapter declarations go through the macro snippet cache.
use crate::{
    ast_cache::CachedAst,
    hir::{self, Callee, HirId, HirKind as H, HirModule, HirPat, HirPatFields},
    typechecking::{Checker, Ty, id::NodeId},
};
use parser::ast::{Expression as E, Output};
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
fn task(t: &Ty) -> bool {
    single(t, "task::Task").is_some_and(|elem| con(elem, "int") || outcome(elem))
}
fn handles(t: &Ty) -> bool {
    single(t, "Vec").is_some_and(task)
}

enum Op {
    Lift(usize),
    Take,
    Decode,
    Stop,
    Delay,
}

#[derive(Default)]
struct Plan {
    sites: HashMap<NodeId, Op>,
    adapters: String,
    dispatch: String,
    bodies: HashMap<usize, Node>,
}

impl Plan {
    fn analyze(&mut self, module: &HirModule, ast: &Node) -> Check<()> {
        let mut scopes = HashSet::new();
        let mut delays = HashSet::new();
        imports(ast, "scope", &mut scopes);
        imports(ast, "sleep", &mut delays);
        let mut children = HashSet::new();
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
            let mut projections = HashMap::new();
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
                    (Callee::Named { name, .. }, [lambda]) if scopes.contains(name) => {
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
                                let edge = projections
                                    .get(&HirId(pos as u32))
                                    .ok_or("expected unwrap_or or match ignoring TaskError")?;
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
            } else if con(t, "int") {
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
        let params = decl.join(",");
        let names = args.join(",");
        self.adapters += &format!(
            "#[inline(never)] fn __sc_body{index}({params})->{result}{{}}
            fn __sc_site{index}(){{ __sc_start{index}({names}); }}"
        );
        if child {
            self.adapters += &format!(
                "fn __sc_start{index}({params})->int{{ {put} return __sc_launch(__sc_p); }}"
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
                "fn __sc_start{index}({params})->Result<int,int>{{
                let __sc_before=__sc_open();let __sc_value=__sc_body{index}({names});
                __sc_close(__sc_before);return Result::Ok(__sc_value);}}"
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

fn rewrite(
    n: &mut Node,
    ck: &Checker,
    plan: &mut Plan,
    calls: &mut HashMap<usize, Node>,
    delay: &Node,
) -> Check<()> {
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
        Op::Lift(index) => {
            let mut lambda = args
                .as_mut()
                .and_then(Vec::pop)
                .ok_or("missing inline closure")?;
            let E::Lambda { body, borrows, .. } = unbox_expr(&mut lambda).1.as_mut() else {
                return Err("expected lambda");
            };
            if !borrows.is_empty() || !matches!(*body.1, E::Block(_)) {
                return Err("expected a by-value block closure");
            }
            plan.bodies.insert(
                index,
                std::mem::replace(body, (n.0, Box::new(E::Integer(0)))),
            );
            *n = calls.remove(&index).ok_or("missing generated site")?;
        }
        Op::Stop | Op::Take => {
            let E::Access(recv, _) = name.1.as_ref() else {
                return Err("task operation requires a receiver");
            };
            *args = Some(vec![recv.clone()]);
            name.1 = Box::new(E::Identifier(if matches!(op, Op::Stop) {
                "__sc_stop"
            } else {
                "__sc_take"
            }));
        }
        Op::Decode | Op::Delay => unreachable!(),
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
        if let E::Function {
            name,
            returns: None,
            ..
        } = it.1.as_mut()
            && *name == "main"
        {
            *name = "__sc_root"
        }
    }
    helpers.append(program);
    *program = helpers;
    Ok(())
}

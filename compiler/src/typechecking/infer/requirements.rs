//! Requirements on type parameters, checked at every instantiation.
//!
//! Some operations accept only some types, and the checker cannot tell at
//! the operation when the operand's type is a type parameter of the
//! enclosing generic. There the restriction becomes a requirement on that
//! parameter: every instantiation that sets it to a type that fails is
//! refused at the instantiating call, and an instantiation that sets it to
//! another type parameter carries the requirement on to that parameter's
//! own callers (a generic calling a generic that does the operation).
//!
//! One engine serves every such [`Prop`]:
//!
//! - [`Prop::Weakable`]: `gc::weak` takes no readonly class instance and no
//!   value without an object of its own (#1644, #1670; [`weak_check`]).
//! - [`Prop::Thread`]: `spawn`'s argument, result and captures, a channel's
//!   message and a lock's value are `Send`; a `T: Send` or `T: Sync` bound
//!   declares the requirement up front ([`send_sync`],
//!   `docs/internals/send-sync.md`).
//!
//! Everything is resolved once substitution is closed, since a forward call
//! instantiates a generic before its body (and its operations) is checked.
//!
//! [`weak_check`]: super::weak_check
//! [`send_sync`]: super::send_sync

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::ops::Range;

use crate::typechecking::subst::apply_ty_prune;
use crate::typechecking::ty::{Scheme, Ty, TyVarId};

use super::Checker;
use crate::typechecking::env::ClosureJob;
use super::send_sync::ThreadProp;

/// What a requirement asks of a type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(in crate::typechecking::infer) enum Prop {
    /// `gc::weak` may take a value of it.
    Weakable,
    /// It is `Send` or `Sync`.
    Thread(ThreadProp),
}

/// The operation a value is checked for, as diagnostics name it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::typechecking::infer) enum UseKind {
    /// A `gc::weak` argument.
    Weak,
    /// `spawn`'s argument.
    SpawnArg,
    /// What a spawned function returns.
    SpawnResult,
    /// A spawned closure's `use` capture.
    SpawnCapture(String),
    JobCapture(String),
    /// A `signal::on` / `on_each` handler's `use` capture: the handler runs
    /// on the runtime's signal thread.
    SignalCapture(String),
    /// A value `send` / `try_send` puts on a channel (the function's name).
    Sent(String),
    /// A value `mutex` / `rwlock` puts in a lock (the function's name).
    Locked(String),
    /// A declared `T: Send` / `T: Sync` bound.
    Bound,
}

impl UseKind {
    /// What an instantiation that fails the requirement passes its value to.
    pub(super) fn generic_does(&self) -> &'static str {
        match self {
            Self::Weak => "calls `weak()` on it",
            Self::SpawnArg | Self::SpawnCapture(_) | Self::JobCapture(_) | Self::SignalCapture(_) => "hands it to another thread",
            Self::SpawnResult => "returns it from another thread",
            Self::Sent(_) => "sends it on a channel",
            Self::Locked(_) => "puts it in a lock",
            Self::Bound => "declares the bound",
        }
    }
}

/// Resolve names when the closure is created, but require Send only
/// if the closure crosses a thread boundary. An edge always points to
/// an earlier binding, including when a new local shadows a capture.
#[derive(Clone)]
pub(super) enum Capture {
    Value(String, Ty),
    Job(ClosureJob),
}

#[derive(Clone)]
struct Job {
    captures: Vec<Capture>,
    transferred: bool,
    reassigned: bool,
}

/// Requirement checks of the module being checked, plus the requirements
/// found so far (kept across modules: a later module instantiates an earlier
/// one's generics).
#[derive(Clone, Default)]
pub(in crate::typechecking::infer) struct ParamRequirements {
    /// Type variables with requirements: an operation, maybe through other
    /// generics, takes a value of that type, or a bound declares one.
    required: HashMap<TyVarId, Vec<Requirement>>,
    /// A forward stub's type parameter → the parameter of the body it stands for.
    aliases: HashMap<TyVarId, TyVarId>,
    /// A forward stub's scheme type → the type of the scheme that replaced
    /// it (an inherent method called before its impl is checked): an
    /// instantiation of the stub is one of the method.
    scheme_aliases: Vec<(Ty, Ty)>,
    /// Enclosing functions of the recorded sites; `stack` indexes into it.
    fns: Vec<FnCtx>,
    stack: Vec<usize>,
    jobs: Vec<Job>,
    uses: Vec<Use>,
    insts: Vec<Inst>,
    /// The expression being inferred, which a scheme instantiation is for.
    pub(super) range: Range<usize>,
}

#[derive(Clone)]
pub(super) struct Requirement {
    pub(super) prop: Prop,
    /// Set for a parameter of an enclosing scope (an `impl`'s `T`): only the
    /// instantiations of this one function's scheme carry the requirement,
    /// not every method of the impl.
    scheme_ty: Option<Ty>,
    /// The operation (or bound) the requirement comes from, and its module.
    pub(super) origin: Range<usize>,
    pub(super) module: String,
    pub(super) kind: UseKind,
}

#[derive(Clone)]
struct FnCtx {
    own_params: Vec<TyVarId>,
    fun_ty: Ty,
    /// The function this one is declared in.
    parent: Option<usize>,
}

/// A value an operation takes, whose type must have `prop`.
#[derive(Clone)]
struct Use {
    prop: Prop,
    kind: UseKind,
    ty: Ty,
    range: Range<usize>,
    ctx: Option<usize>,
}

#[derive(Clone)]
struct Inst {
    mapping: Vec<(TyVarId, TyVarId)>,
    /// The instantiated scheme's type; `None` for a generic trait instance
    /// (`impl Show for Box<T>`), whose dictionary holds all its methods.
    scheme_ty: Option<Ty>,
    range: Range<usize>,
    ctx: Option<usize>,
}

impl ParamRequirements {
    /// Drop the per-module records; requirements and aliases stay.
    pub(super) fn clear_module(&mut self) {
        self.fns.clear();
        self.stack.clear();
        self.jobs.clear();
        self.uses.clear();
        self.insts.clear();
    }

    pub(super) fn job(&mut self, captures: Vec<Capture>) -> ClosureJob {
        let id = ClosureJob(self.jobs.len());
        self.jobs.push(Job { captures, transferred: false, reassigned: false });
        id
    }

    /// A reassignment invalidates aliases as well as direct transfers.
    pub(super) fn reassign_job(&mut self, id: ClosureJob) -> bool {
        let job = &mut self.jobs[id.0];
        job.reassigned = true;
        job.transferred
    }

    pub(super) fn transfer_job(&mut self, root: ClosureJob, range: &Range<usize>) -> bool {
        let mut pending = vec![root];
        while let Some(id) = pending.pop() {
            let job = &mut self.jobs[id.0];
            if job.reassigned {
                return false;
            }
            if job.transferred {
                continue;
            }
            job.transferred = true;
            for capture in std::mem::take(&mut job.captures) {
                match capture {
                    Capture::Job(child) => pending.push(child),
                    Capture::Value(name, ty) => {
                        self.record_use(Prop::Thread(ThreadProp::Send), UseKind::JobCapture(name), ty, range.clone());
                    }
                }
            }
        }
        true
    }

    pub(super) fn enter_fn(&mut self, own_params: Vec<TyVarId>, fun_ty: Ty) {
        let parent = self.stack.last().copied();
        self.fns.push(FnCtx {
            own_params,
            fun_ty,
            parent,
        });
        self.stack.push(self.fns.len() - 1);
    }

    pub(super) fn leave_fn(&mut self) {
        self.stack.pop();
    }

    /// `stub`'s parameters (a forward stub's scheme) are `params`.
    pub(super) fn alias(&mut self, stub: &[TyVarId], params: &[TyVarId]) {
        for (&s, &p) in stub.iter().zip(params) {
            if s != p {
                self.aliases.insert(s, p);
            }
        }
    }

    /// A method's forward stub scheme `stub` is `real`.
    pub(super) fn alias_scheme(&mut self, stub: &Scheme, real: &Scheme) {
        if stub.bounds.is_empty() || stub.bounds.len() != real.bounds.len() {
            return;
        }
        self.alias(&stub.bounds, &real.bounds);
        if stub.ty != real.ty {
            self.scheme_aliases.push((stub.ty.clone(), real.ty.clone()));
        }
    }

    /// An operation at `range` takes a value of type `ty`, which must have
    /// `prop`.
    pub(super) fn record_use(&mut self, prop: Prop, kind: UseKind, ty: Ty, range: Range<usize>) {
        let ctx = self.stack.last().copied();
        self.uses.push(Use {
            prop,
            kind,
            ty,
            range,
            ctx,
        });
    }

    pub(super) fn record_inst(&mut self, scheme: &Scheme, mapping: impl IntoIterator<Item = (TyVarId, TyVarId)>) {
        if scheme.bounds.is_empty() {
            return;
        }
        let mapping: Vec<(TyVarId, TyVarId)> = mapping.into_iter().collect();
        self.insts.push(Inst {
            mapping,
            scheme_ty: Some(scheme.ty.clone()),
            range: self.range.clone(),
            ctx: self.stack.last().copied(),
        });
    }

    /// A generic trait instance selected for a goal at `range`.
    pub(super) fn record_instance(&mut self, mapping: Vec<(TyVarId, TyVarId)>, range: &Range<usize>) {
        if mapping.is_empty() {
            return;
        }
        self.insts.push(Inst {
            mapping,
            scheme_ty: None,
            range: range.clone(),
            ctx: self.stack.last().copied(),
        });
    }
}

/// Why a type fails a [`Prop`].
pub(super) enum Failure {
    Weak(super::weak_check::Unweakable),
    Thread(super::send_sync::NotThreadSafe),
}

impl Checker {
    fn requirement_root(&self, var: TyVarId) -> TyVarId {
        let var = self.param_reqs.aliases.get(&var).copied().unwrap_or(var);
        match apply_ty_prune(&self.subst, &Ty::Var(var)) {
            Ty::Var(root) => self.param_reqs.aliases.get(&root).copied().unwrap_or(root),
            _ => var,
        }
    }

    /// Require `var`, seen in the function `ctx`, to have `prop`. Returns
    /// whether this is new.
    fn require(&mut self, var: TyVarId, prop: Prop, ctx: Option<usize>, origin: &Range<usize>, module: &str, kind: &UseKind) -> bool {
        let var = self.requirement_root(var);
        // A function's own parameter is its alone; any other (an impl's
        // `T`) is shared by the impl's methods, so tie the requirement to the
        // outermost enclosing function's scheme.
        let mut scheme_ty = None;
        let mut at = ctx;
        while let Some(c) = at {
            let f = &self.param_reqs.fns[c];
            if f.own_params.contains(&var) {
                scheme_ty = None;
                break;
            }
            scheme_ty = Some(apply_ty_prune(&self.subst, &f.fun_ty));
            at = f.parent;
        }
        let reqs = self.param_reqs.required.entry(var).or_default();
        // A requirement that holds for every instantiation covers one tied
        // to a single scheme.
        if reqs.iter().any(|r| r.prop == prop && (r.scheme_ty.is_none() || r.scheme_ty == scheme_ty)) {
            return false;
        }
        reqs.push(Requirement {
            prop,
            scheme_ty,
            origin: origin.clone(),
            module: module.to_string(),
            kind: kind.clone(),
        });
        true
    }

    /// A declared bound `var: Send` (or `Sync`): every instantiation of a
    /// scheme that quantifies `var` must set it to a type that is.
    pub(super) fn require_declared(&mut self, var: TyVarId, prop: ThreadProp, range: &Range<usize>) {
        let module = self.current_module.clone();
        self.require(var, Prop::Thread(prop), None, range, &module, &UseKind::Bound);
    }

    /// Whether `ty` has `prop`: `Ok` with the type variables in it that must
    /// have a property for it to (each a new requirement), or why not.
    fn satisfies(&self, prop: Prop, ty: &Ty) -> Result<Vec<(TyVarId, Prop)>, Failure> {
        match prop {
            Prop::Weakable => match ty {
                Ty::Var(v) => Ok(vec![(*v, prop)]),
                _ => match self.unweakable(ty) {
                    Some(why) => Err(Failure::Weak(why)),
                    None => Ok(Vec::new()),
                },
            },
            Prop::Thread(p) => self
                .thread_safety_vars(p, ty)
                .map(|vars| vars.into_iter().map(|(v, p)| (v, Prop::Thread(p))).collect())
                .map_err(Failure::Thread),
        }
    }

    /// Check each recorded use, and carry the requirements on type
    /// parameters through every instantiation, reporting the instantiations
    /// that fail them. Runs once substitution is closed.
    pub(super) fn run_pending_requirement_checks(&mut self) {
        let module = self.current_module.clone();
        let uses = std::mem::take(&mut self.param_reqs.uses);
        for u in uses {
            let resolved = apply_ty_prune(&self.subst, &u.ty);
            match self.satisfies(u.prop, &resolved) {
                Ok(vars) => {
                    for (v, prop) in vars {
                        self.require(v, prop, u.ctx, &u.range, &module, &u.kind);
                    }
                }
                Err(why) => self.report_use(&resolved, why, u.prop, &u.kind, u.range),
            }
        }

        let insts = std::mem::take(&mut self.param_reqs.insts);
        let mut reported: HashSet<(usize, usize, Prop)> = HashSet::default();
        let mut changed = true;
        while changed {
            changed = false;
            for inst in &insts {
                for &(bound, fresh) in &inst.mapping {
                    let Some(reqs) = self.param_reqs.required.get(&self.requirement_root(bound)).cloned() else {
                        continue;
                    };
                    for req in reqs {
                        if let (Some(want), Some(have)) = (&req.scheme_ty, &inst.scheme_ty)
                            && self.instantiated_scheme_ty(have) != *want
                        {
                            continue;
                        }
                        let resolved = apply_ty_prune(&self.subst, &Ty::Var(fresh));
                        match self.satisfies(req.prop, &resolved) {
                            Ok(vars) => {
                                for (v, prop) in vars {
                                    changed |= self.require(v, prop, inst.ctx, &req.origin, &req.module, &req.kind);
                                }
                            }
                            Err(why) => {
                                if reported.insert((inst.range.start, inst.range.end, req.prop)) {
                                    self.report_instantiation(&resolved, why, inst.range.clone(), &req, &module);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// The type of the scheme an instantiation was of, a forward stub's
    /// replaced by the real scheme's.
    fn instantiated_scheme_ty(&self, have: &Ty) -> Ty {
        let have = apply_ty_prune(&self.subst, have);
        self.param_reqs
            .scheme_aliases
            .iter()
            .find(|(stub, _)| apply_ty_prune(&self.subst, stub) == have)
            .map_or(have, |(_, real)| apply_ty_prune(&self.subst, real))
    }

    fn report_use(&mut self, ty: &Ty, why: Failure, prop: Prop, kind: &UseKind, range: Range<usize>) {
        match (why, prop) {
            (Failure::Thread(not), Prop::Thread(p)) => self.report_not_thread_safe(ty, not, p, kind, range),
            (Failure::Weak(what), _) => self.report_weak_use(ty, what, range),
            (Failure::Thread(not), Prop::Weakable) => self.report_not_thread_safe(ty, not, ThreadProp::Send, kind, range),
        }
    }

    fn report_instantiation(&mut self, ty: &Ty, why: Failure, range: Range<usize>, req: &Requirement, module: &str) {
        match why {
            Failure::Weak(what) => self.report_weak_instantiation(ty, what, range, req, module),
            Failure::Thread(not) => self.report_thread_instantiation(ty, not, range, req, module),
        }
    }
}

//! The `Send` and `Sync` marker traits: which values may cross threads.
//!
//! Both are structural, worked out from a type's parts, never implemented by
//! hand (`docs/internals/send-sync.md`):
//!
//! - `Send`: a value of the type may be handed to another thread (`spawn`'s
//!   argument and result, a channel message, a lock's value, a spawned
//!   closure's captures).
//! - `Sync`: several threads may read one value of the type through a
//!   shared pointer at the same time, none writing it (an auto-par fork's
//!   heap arguments and captures).
//!
//! Numbers, strings, scalar enums and aggregates of such values are both.
//! A value class, `Vec`, `HashMap`, tuple, record or enum is whatever all its
//! parts are. An identity (`shared`, `view` or `drop`) class is either only
//! when every field is `readonly` and itself `Sync`, or is a thread handle:
//! two threads that hold one identity would otherwise race on its fields.
//! `Mutex<T>`, `RwLock<T>`, `Sender<T>` and `Receiver<T>` are both when `T`
//! is `Send`. Streams, coroutines, join handles, libraries, function values,
//! `gc::Weak`, `gc::Root` and FFI pointers are neither. Directly named
//! jobs are checked at the transfer site. Both ends of their channel
//! can cross threads even though the function type itself is not `Send`.

use rustc_hash::FxHashSet as HashSet;
use std::ops::Range;

use reporting::{ErrorCode, Label, Message};

use crate::typechecking::subst::apply_ty_prune;
use crate::typechecking::ty::{EnumVariantPayloadTy, Ty, TyVarId, nominal_enum};

use super::Checker;
use super::requirements::{Prop, Requirement, UseKind};

/// One of the two marker traits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThreadProp {
    Send,
    Sync,
}

impl ThreadProp {
    /// The trait's name, as a bound spells it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Send => "Send",
            Self::Sync => "Sync",
        }
    }

    /// The marker trait a bound `T: <name>` names, if any.
    pub fn from_bound(name: &str) -> Option<Self> {
        match name {
            "Send" => Some(Self::Send),
            "Sync" => Some(Self::Sync),
            _ => None,
        }
    }
}

/// Why a type is not [`ThreadProp`]: the part of it that is not, and what
/// that part is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotThreadSafe {
    /// The offending part, as the diagnostics show it.
    pub part: String,
    pub why: NotThreadSafeWhy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotThreadSafeWhy {
    /// A stream, coroutine, join handle, library, weak or root handle, or an
    /// FFI pointer: a resource tied to the thread or heap that made it.
    Resource,
    /// A function value whose captures are not known here.
    Function,
    /// An identity class with a field another thread could write.
    MutableIdentity,
    /// A type the checker cannot see into (an existential, a type scheme).
    Opaque,
}

impl NotThreadSafeWhy {
    /// A help line for the diagnostic.
    pub fn help(self, prop: ThreadProp) -> &'static str {
        match (self, prop) {
            (Self::Resource, _) => "streams, coroutines, thread handles, libraries, `gc::Weak`, `gc::Root` and FFI pointers belong to the thread that made them",
            (Self::Function, _) => "pass a fixed-arity closure with sendable, by-value captures or a non-generic top-level function to `send`, `try_send` or `spawn`",
            (Self::MutableIdentity, ThreadProp::Send) => {
                "an instance of a `shared`, `view` or `drop` class is one identity: sending it would let two threads write it. Make every field `readonly`, or hold the mutable state in a `Mutex`"
            }
            (Self::MutableIdentity, ThreadProp::Sync) => {
                "an instance of a `shared`, `view` or `drop` class may be written in place, so threads may not read it at the same time. Make every field `readonly`, or hold the mutable state in a `Mutex`"
            }
            (Self::Opaque, _) => "the type is not known well enough to tell whether it may cross threads",
        }
    }
}

impl Checker {
    /// Whether `ty` is [`ThreadProp`] `prop`; `Err` names the part that is
    /// not. A type variable passes: a generic's requirement is checked where
    /// it is instantiated.
    pub fn thread_safety(&self, prop: ThreadProp, ty: &Ty) -> Result<(), NotThreadSafe> {
        self.thread_safety_vars(prop, ty).map(|_| ())
    }

    /// [`Self::thread_safety`], and on success the type variables in `ty`
    /// with the property each must have for `ty` to have `prop` (`T` of a
    /// `Mutex<T>` is `Send` whatever the lock must be).
    pub(super) fn thread_safety_vars(&self, prop: ThreadProp, ty: &Ty) -> Result<Vec<(TyVarId, ThreadProp)>, NotThreadSafe> {
        let mut walk = Walk { seen: HashSet::default(), vars: Vec::new() };
        self.thread_safety_in(prop, &apply_ty_prune(&self.subst, ty), &mut walk)?;
        Ok(walk.vars)
    }

    /// Whether `ty` is `Send` (`prop` = [`ThreadProp::Send`]) or `Sync`.
    pub fn is_thread_safe(&self, prop: ThreadProp, ty: &Ty) -> bool {
        self.thread_safety(prop, ty).is_ok()
    }

    fn thread_safety_in(&self, prop: ThreadProp, ty: &Ty, walk: &mut Walk) -> Result<(), NotThreadSafe> {
        use crate::typechecking::ty::{FFI_INTS, RECEIVER, SENDER, THREAD, THREAD_HANDLES, is_builtin_scalar};
        let fail = |why| Err(NotThreadSafe { part: self.diag_ty(ty), why });
        match ty {
            Ty::Var(v) => {
                if *v != FIELD_PARAM && !walk.vars.contains(&(*v, prop)) {
                    walk.vars.push((*v, prop));
                }
                Ok(())
            }
            Ty::Never => Ok(()),
            Ty::Readonly(inner) => self.thread_safety_in(prop, inner, walk),
            Ty::Con(name) => {
                let lower = name.to_ascii_lowercase();
                if matches!(lower.as_str(), "stream" | "thread" | "coroutine" | "library" | "root" | "weak" | "ptr") || name.starts_with(crate::typechecking::ty::EXTERN_FN_PREFIX) {
                    return fail(NotThreadSafeWhy::Resource);
                }
                if matches!(lower.as_str(), "fn" | "polyfn") {
                    return fail(NotThreadSafeWhy::Function);
                }
                if is_builtin_scalar(&lower) || lower == "void" || FFI_INTS.contains(&lower.as_str()) || self.is_scalar_enum(name) {
                    return Ok(());
                }
                self.named_thread_safety(prop, name, &[], walk)
            }
            Ty::App(head, args) => {
                let Ty::Con(name) = head.as_ref() else {
                    return fail(NotThreadSafeWhy::Opaque);
                };
                if name == "coroutine" || name == common::BUILTIN_ROOT_TYPE || name == common::BUILTIN_WEAK_TYPE || name == THREAD {
                    return fail(NotThreadSafeWhy::Resource);
                }
                // A channel can carry functions because every send checks
                // the job at the transfer site. All other channel messages
                // and lock contents must be structurally `Send`.
                if matches!(name.as_str(), SENDER | RECEIVER) && matches!(args.as_slice(), [Ty::Fun(_, _)]) {
                    return Ok(());
                }
                if THREAD_HANDLES.contains(&name.as_str()) {
                    for a in args {
                        self.thread_safety_in(ThreadProp::Send, a, walk)?;
                    }
                    return Ok(());
                }
                for a in args {
                    self.thread_safety_in(prop, a, walk)?;
                }
                self.named_thread_safety(prop, name, args, walk)
            }
            Ty::Fun(_, _) => fail(NotThreadSafeWhy::Function),
            Ty::Array { element, .. } => self.thread_safety_in(prop, element, walk),
            Ty::Tuple(items) => items.iter().try_for_each(|t| self.thread_safety_in(prop, t, walk)),
            Ty::Record { fields } => fields.iter().try_for_each(|(_, t)| self.thread_safety_in(prop, t, walk)),
            Ty::Sum { variants, .. } => variants.iter().try_for_each(|(_, p)| self.payload_thread_safety(prop, p, walk)),
            Ty::Constructor { .. } => self.thread_safety_in(prop, &nominal_enum(ty.clone()), walk),
            Ty::Existential { .. } | Ty::Forall { .. } => fail(NotThreadSafeWhy::Opaque),
        }
    }

    fn payload_thread_safety(&self, prop: ThreadProp, p: &EnumVariantPayloadTy, walk: &mut Walk) -> Result<(), NotThreadSafe> {
        match p {
            EnumVariantPayloadTy::Unit => Ok(()),
            EnumVariantPayloadTy::Tuple(items) => items.iter().try_for_each(|t| self.thread_safety_in(prop, t, walk)),
            EnumVariantPayloadTy::Record(fields) => fields.iter().try_for_each(|(_, t)| self.thread_safety_in(prop, t, walk)),
        }
    }

    /// A class or an enum by name (`args` instantiate a generic one; its
    /// own parameters pass, as they were checked as `args`).
    fn named_thread_safety(&self, prop: ThreadProp, name: &str, args: &[Ty], walk: &mut Walk) -> Result<(), NotThreadSafe> {
        // A recursive type (`enum Tree { Node(Tree, Tree) }`) is what its
        // other parts are.
        if !walk.seen.insert(name.to_string()) {
            return Ok(());
        }
        let shown = || if args.is_empty() { name.to_string() } else { self.diag_ty(&Ty::App(Box::new(Ty::Con(name.to_string())), args.to_vec())) };
        if let Some(fields) = self.classes.get(name) {
            let identity = self.is_shared_class(name) || self.is_view_class(name) || self.classes_with_drop.contains(name);
            // A generic class's fields name its parameters by name; they are
            // what `args` are, checked by the caller.
            let params: Vec<String> = self.generics().generic_type_ctors.get(name).cloned().unwrap_or_default();
            let unbound = |t: &Ty| match t {
                Ty::Con(n) if params.contains(n) => Some(Ty::Var(FIELD_PARAM)),
                _ => None,
            };
            // `shared readonly class`: every field is `readonly`.
            let all_readonly = self.is_readonly_class(name);
            for (_, _, field) in fields {
                let field = replace_cons(&apply_ty_prune(&self.subst, field), &unbound);
                if identity && !all_readonly && !matches!(field, Ty::Readonly(_)) && !is_thread_handle(&field) {
                    return Err(NotThreadSafe { part: shown(), why: NotThreadSafeWhy::MutableIdentity });
                }
                // Threads holding one identity read its fields at once.
                self.thread_safety_in(if identity { ThreadProp::Sync } else { prop }, &field, walk)?;
            }
            return Ok(());
        }
        if let Some(variants) = self.instantiated_variants(&Ty::Con(name.to_string())) {
            return variants.iter().try_for_each(|(_, p)| self.payload_thread_safety(prop, p, walk));
        }
        // A builtin collection (`Vec`, `HashMap`, `Option`, ...) is its
        // arguments, checked by the caller; any other named type is not
        // known to be either.
        if !args.is_empty() {
            return Ok(());
        }
        Err(NotThreadSafe { part: shown(), why: NotThreadSafeWhy::Opaque })
    }
}

impl Checker {
    /// The marker trait a bound names: `Send` or `Sync`, unless a trait of
    /// the module's own takes the name. A marker bound is a requirement on
    /// its parameter ([`Checker::require_declared`]), never a dictionary.
    pub(super) fn marker_bound(&self, bound: &str) -> Option<ThreadProp> {
        let prop = ThreadProp::from_bound(bound)?;
        match self.generics().typeclass(bound) {
            Some(class) if class.defined_module != crate::typechecking::virtual_modules::PRELUDE_MODULE => None,
            _ => Some(prop),
        }
    }

    /// ` (`X` in it is not)` when the offending part is not the whole type.
    fn not_thread_safe_detail(&self, shown: &str, not: &NotThreadSafe) -> String {
        if not.part == shown { String::new() } else { format!(" (`{}` in it is not)", not.part) }
    }

    /// E0119 for a value an operation hands to another thread whose type is
    /// not `Send`, or a class argument its `Send` / `Sync` bound refuses.
    pub(super) fn report_not_thread_safe(&mut self, ty: &Ty, not: NotThreadSafe, prop: ThreadProp, kind: &UseKind, range: Range<usize>) {
        let shown = self.diag_ty(ty);
        let detail = self.not_thread_safe_detail(&shown, &not);
        let name = prop.name();
        let text = match kind {
            UseKind::SpawnArg => format!("spawn argument type `{shown}` is not `{name}`{detail}, so it cannot cross threads"),
            UseKind::SpawnResult => {
                format!("the spawned function's result type `{shown}` is not `{name}`{detail}, so it cannot cross threads")
            }
            UseKind::JobCapture(cap) => {
                format!("job capture `{cap}` of type `{shown}` is not `{name}`{detail}, so it cannot cross threads")
            }
            UseKind::SpawnCapture(cap) => {
                format!("spawn closure capture `{cap}` of type `{shown}` is not `{name}`{detail}, so it cannot cross threads")
            }
            UseKind::SignalCapture(cap) => format!(
                "signal handler capture `{cap}` of type `{shown}` is not `{name}`{detail}; the handler runs on the signal thread"
            ),
            UseKind::Sent(f) => format!("{f} sent value type `{shown}` is not `{name}`{detail}, so it cannot cross threads"),
            UseKind::Locked(f) => format!("{f} lock value type `{shown}` is not `{name}`{detail}, so it cannot cross threads"),
            UseKind::Weak | UseKind::Bound => {
                format!("`{shown}` is not `{name}`{detail}, which a `{name}` bound on the class's type parameter requires")
            }
        };
        self.error_with_help(ErrorCode::GenericTypeError, text, range, Some(not.why.help(prop).to_string()));
    }

    /// E0119 for an instantiation that sets a type parameter required to be
    /// `Send` or `Sync` to a type that is not.
    pub(super) fn report_thread_instantiation(
        &mut self,
        ty: &Ty,
        not: NotThreadSafe,
        range: Range<usize>,
        req: &Requirement,
        module: &str,
    ) {
        let Prop::Thread(prop) = req.prop else {
            return;
        };
        let name = prop.name();
        let shown = self.diag_ty(ty);
        let detail = self.not_thread_safe_detail(&shown, &not);
        let text = match req.kind {
            UseKind::Bound => format!(
                "`{shown}` is not `{name}`{detail}, which a `{name}` bound on the type parameter it is passed for requires"
            ),
            _ => format!(
                "`{shown}` is not `{name}`{detail}: this call passes it to a generic that {}",
                req.kind.generic_does()
            ),
        };
        let mut msg = Message::error(ErrorCode::GenericTypeError, text, range.clone());
        msg.push(Label::new(format!("this call sets a type parameter to `{shown}`"), range));
        if req.module == module {
            let label = match req.kind {
                UseKind::Bound => format!("`{name}` is required here"),
                _ => format!("it {} here", req.kind.generic_does()),
            };
            msg.push(Label::new(label, req.origin.clone()));
        }
        msg.with_help(not.why.help(prop).to_string());
        self.messages.push(msg);
    }
}

/// The state of one [`Checker::thread_safety_in`] walk.
struct Walk {
    /// Named types entered: a recursive type is what its other parts are.
    seen: HashSet<String>,
    /// Type variables met, with what each must be.
    vars: Vec<(TyVarId, ThreadProp)>,
}

/// Stands for a generic class's own parameter in its fields: what it is
/// set to is checked as the class's argument.
const FIELD_PARAM: TyVarId = TyVarId(u32::MAX);

/// A lock or a channel end: an identity whose state is guarded.
fn is_thread_handle(ty: &Ty) -> bool {
    use crate::typechecking::ty::{THREAD, THREAD_HANDLES};
    match ty {
        Ty::App(head, _) => matches!(head.as_ref(), Ty::Con(n) if THREAD_HANDLES.contains(&n.as_str()) && n != THREAD),
        _ => false,
    }
}

/// `ty` with each `Con` that `f` maps replaced, at any depth.
fn replace_cons(ty: &Ty, f: &dyn Fn(&Ty) -> Option<Ty>) -> Ty {
    if let Some(t) = f(ty) {
        return t;
    }
    ty.map_children(|c| replace_cons(c, f))
}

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
//! `gc::Weak`, `gc::Root` and FFI pointers are neither (a function value is
//! checked at the call that spawns it, where its captures are known).

use std::collections::HashSet;

use crate::typechecking::subst::apply_ty_prune;
use crate::typechecking::ty::{EnumVariantPayloadTy, Ty, nominal_enum};

use super::Checker;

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
            (Self::Function, _) => "pass a lambda or a named function directly, so its captures can be checked",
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
        let mut seen = HashSet::new();
        self.thread_safety_in(prop, &apply_ty_prune(&self.subst, ty), &mut seen)
    }

    /// Whether `ty` is `Send` (`prop` = [`ThreadProp::Send`]) or `Sync`.
    pub fn is_thread_safe(&self, prop: ThreadProp, ty: &Ty) -> bool {
        self.thread_safety(prop, ty).is_ok()
    }

    fn thread_safety_in(&self, prop: ThreadProp, ty: &Ty, seen: &mut HashSet<String>) -> Result<(), NotThreadSafe> {
        use crate::typechecking::ty::{FFI_INTS, THREAD, THREAD_HANDLES, is_builtin_scalar};
        let fail = |why| Err(NotThreadSafe { part: self.diag_ty(ty), why });
        match ty {
            Ty::Var(_) | Ty::Never => Ok(()),
            Ty::Readonly(inner) => self.thread_safety_in(prop, inner, seen),
            Ty::Con(name) => {
                let lower = name.to_ascii_lowercase();
                if matches!(lower.as_str(), "stream" | "thread" | "coroutine" | "library" | "root" | "weak" | "ptr") {
                    return fail(NotThreadSafeWhy::Resource);
                }
                if matches!(lower.as_str(), "fn" | "polyfn") {
                    return fail(NotThreadSafeWhy::Function);
                }
                if is_builtin_scalar(&lower) || lower == "void" || FFI_INTS.contains(&lower.as_str()) || self.is_scalar_enum(name) {
                    return Ok(());
                }
                self.named_thread_safety(prop, name, &[], seen)
            }
            Ty::App(head, args) => {
                let Ty::Con(name) = head.as_ref() else {
                    return fail(NotThreadSafeWhy::Opaque);
                };
                if name == "coroutine" || name == common::BUILTIN_ROOT_TYPE || name == common::BUILTIN_WEAK_TYPE || name == THREAD {
                    return fail(NotThreadSafeWhy::Resource);
                }
                // A lock or a channel end is one shared handle whatever it
                // carries, and what goes in or out of it is `Send`.
                if THREAD_HANDLES.contains(&name.as_str()) {
                    for a in args {
                        self.thread_safety_in(ThreadProp::Send, a, seen)?;
                    }
                    return Ok(());
                }
                for a in args {
                    self.thread_safety_in(prop, a, seen)?;
                }
                self.named_thread_safety(prop, name, args, seen)
            }
            Ty::Fun(_, _) => fail(NotThreadSafeWhy::Function),
            Ty::Array { element, .. } => self.thread_safety_in(prop, element, seen),
            Ty::Tuple(items) => items.iter().try_for_each(|t| self.thread_safety_in(prop, t, seen)),
            Ty::Record { fields } => fields.iter().try_for_each(|(_, t)| self.thread_safety_in(prop, t, seen)),
            Ty::Sum { variants, .. } => variants.iter().try_for_each(|(_, p)| self.payload_thread_safety(prop, p, seen)),
            Ty::Constructor { .. } => self.thread_safety_in(prop, &nominal_enum(ty.clone()), seen),
            Ty::Existential { .. } | Ty::Forall { .. } => fail(NotThreadSafeWhy::Opaque),
        }
    }

    fn payload_thread_safety(&self, prop: ThreadProp, p: &EnumVariantPayloadTy, seen: &mut HashSet<String>) -> Result<(), NotThreadSafe> {
        match p {
            EnumVariantPayloadTy::Unit => Ok(()),
            EnumVariantPayloadTy::Tuple(items) => items.iter().try_for_each(|t| self.thread_safety_in(prop, t, seen)),
            EnumVariantPayloadTy::Record(fields) => fields.iter().try_for_each(|(_, t)| self.thread_safety_in(prop, t, seen)),
        }
    }

    /// A class or an enum by name (`args` instantiate a generic one; its
    /// own parameters pass, as they were checked as `args`).
    fn named_thread_safety(&self, prop: ThreadProp, name: &str, args: &[Ty], seen: &mut HashSet<String>) -> Result<(), NotThreadSafe> {
        // A recursive type (`enum Tree { Node(Tree, Tree) }`) is what its
        // other parts are.
        if !seen.insert(name.to_string()) {
            return Ok(());
        }
        let shown = || if args.is_empty() { name.to_string() } else { self.diag_ty(&Ty::App(Box::new(Ty::Con(name.to_string())), args.to_vec())) };
        if let Some(fields) = self.classes.get(name) {
            let identity = self.is_shared_class(name) || self.is_view_class(name) || self.classes_with_drop.contains(name);
            // A generic class's fields name its parameters by name; they are
            // what `args` are, checked by the caller.
            let params: Vec<String> = self.generics().generic_type_ctors.get(name).cloned().unwrap_or_default();
            let unbound = |t: &Ty| match t {
                Ty::Con(n) if params.contains(n) => Some(Ty::Var(crate::typechecking::ty::TyVarId(u32::MAX))),
                _ => None,
            };
            for (_, _, field) in fields {
                let field = replace_cons(&apply_ty_prune(&self.subst, field), &unbound);
                if identity && !matches!(field, Ty::Readonly(_)) && !is_thread_handle(&field) {
                    return Err(NotThreadSafe { part: shown(), why: NotThreadSafeWhy::MutableIdentity });
                }
                self.thread_safety_in(prop, &field, seen)?;
            }
            return Ok(());
        }
        if let Some(variants) = self.instantiated_variants(&Ty::Con(name.to_string())) {
            return variants.iter().try_for_each(|(_, p)| self.payload_thread_safety(prop, p, seen));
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

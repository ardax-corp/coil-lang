//! `gc::weak` on readonly class instances (#1644, #1670), two-word values
//! and one-word values (reference-count plan step 7).
//!
//! A weak handle observes an instance's identity and the moment it is
//! collected, so a readonly class instance (a value, #1562) may never be
//! weakened. A direct `weak(p)` is refused at the call. Through generics the
//! argument is a type parameter, so the restriction becomes a requirement on
//! that parameter ([`Prop::Weakable`], checked by the engine in
//! [`requirements`]): every instantiation that sets it to a readonly class is
//! refused at the instantiating call, and an instantiation that sets it to
//! another type parameter carries the requirement on to that parameter's own
//! callers (a generic calling a generic that calls `weak`).
//!
//! [`Prop::Weakable`]: super::requirements::Prop::Weakable
//! [`requirements`]: super::requirements

use std::ops::Range;

use reporting::{ErrorCode, Label, Message};

use crate::typechecking::ty::Ty;

use super::Checker;
use super::requirements::Requirement;

impl Checker {
    /// E0119 for a `gc::weak` argument that resolved to a value with no
    /// object to observe (#1644).
    pub(super) fn report_weak_use(&mut self, ty: &Ty, what: Unweakable, range: Range<usize>) {
        let shown = self.diag_ty(ty);
        self.error_with_help(
            ErrorCode::GenericTypeError,
            format!("`weak()` is not allowed on `{shown}`, {}", what.noun()),
            range,
            Some(what.help(&shown)),
        );
    }

    /// Why a value of `ty` may not be weakened: a readonly class instance
    /// or a two-word value, which have no object of their own to observe.
    pub(super) fn unweakable(&self, ty: &Ty) -> Option<Unweakable> {
        if self.is_readonly_class_ty(ty) {
            return Some(Unweakable::ReadonlyClass);
        }
        if let Ty::Con(n) = ty
            && (n != crate::typechecking::ty::STRING && crate::typechecking::ty::is_builtin_scalar(n)
                || crate::typechecking::ty::FFI_INTS.contains(&n.as_str())
                || self.is_scalar_enum(n))
        {
            return Some(Unweakable::Scalar);
        }
        matches!(crate::layout::of_resolved(self, ty), crate::layout::Layout::Pair(_)).then_some(Unweakable::TwoWord)
    }

    pub(super) fn report_weak_instantiation(&mut self, ty: &Ty, what: Unweakable, range: Range<usize>, req: &Requirement, module: &str) {
        let shown = self.diag_ty(ty);
        let mut msg = Message::error(
            ErrorCode::GenericTypeError,
            format!(
                "`weak()` is not allowed on `{shown}`, {}: this call passes it to a generic that calls `weak()` on it",
                what.noun()
            ),
            range.clone(),
        );
        msg.push(Label::new(format!("this call sets a type parameter to `{shown}`"), range));
        if req.module == module {
            msg.push(Label::new(
                "`weak()` is called on it here".to_string(),
                req.origin.clone(),
            ));
        }
        msg.with_help(match what {
            Unweakable::ReadonlyClass => format!(
                "a readonly class instance is a value, with no identity or lifetime to observe; keep the `{shown}` out of this generic, or make it a plain `class` if you need a weak handle"
            ),
            Unweakable::TwoWord => format!(
                "a value of type `{shown}` is held in its two words, with no object whose identity or lifetime a weak handle could observe; keep it out of this generic, or put it in a `class` field if you need a weak handle"
            ),
            Unweakable::Scalar => format!(
                "a `{shown}` is a value held in its word, with no object whose identity or lifetime a weak handle could observe; keep it out of this generic, or put it in a `class` field if you need a weak handle"
            ),
        });
        self.messages.push(msg);
    }
}

/// A value [`Checker::unweakable`] refuses to `weak()`.
#[derive(Clone, Copy)]
pub(super) enum Unweakable {
    /// A readonly class instance (#1644).
    ReadonlyClass,
    /// A two-word value (`Option<int>`, `(int, float)`, a range, a small
    /// enum): held in its two words, with no box whose identity a weak
    /// handle could observe.
    TwoWord,
    /// A one-word value (`int`, `float`, `bool`, `byte`, `()`, an FFI
    /// integer, a scalar enum): never an object, so a weak handle to it
    /// would always upgrade (reference-count plan step 7).
    Scalar,
}

impl Unweakable {
    fn noun(self) -> &'static str {
        match self {
            Self::ReadonlyClass => "an instance of a readonly class",
            Self::TwoWord => "a two-word value",
            Self::Scalar => "a value with no object",
        }
    }

    fn help(self, shown: &str) -> String {
        match self {
            Self::ReadonlyClass => format!(
                "a readonly class instance is a value, with no identity or lifetime to observe; keep the `{shown}` itself, or make it a plain `class` if you need a weak handle"
            ),
            Self::TwoWord => format!(
                "a value of type `{shown}` is held in its two words, with no object whose identity or lifetime a weak handle could observe; keep the value itself, or put it in a `class` field if you need a weak handle"
            ),
            Self::Scalar => format!(
                "a `{shown}` is a value held in its word, with no object whose identity or lifetime a weak handle could observe; keep the value itself, or put it in a `class` field if you need a weak handle"
            ),
        }
    }
}

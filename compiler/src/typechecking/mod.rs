//! Type inference for coil (explicit generics, monomorphic `let`).
//!
//! Runs after parsing and before code emission. Exposes [`Checker`]
//! for inference, native registration, and span-indexed type lookup.

pub mod aggregate_arith;
pub mod bare_cases;
pub mod class_facts;
pub mod const_eval;
pub mod control_flow;
pub mod covered_checks;
pub mod def_id;
pub mod env;
pub mod fn_value_escape;
pub mod generics;
pub mod id;
pub mod index_facts;
pub mod infer;
pub mod kind;
pub mod pretty;
pub mod purity;
pub mod resolve;
pub mod stamped;
pub mod subst;
pub mod ty;
pub mod unify;
pub mod virtual_modules;

pub use aggregate_arith::{
    AggregateArithInfo, AggregateMode, AggregateOp, AggregateShape, LinearAlgebraKind,
    MatrixCellOp, ScalarSide,
};
#[allow(unused_imports)] // public API for Matrix helpers
pub use aggregate_arith::{is_matrix_ty, unwrap_matrix_ty, wrap_matrix_ty};
pub use def_id::{DefId, DefInterner, DefKind, ModuleId};
#[allow(unused_imports)] // public API re-export
pub use infer::{TestTry, TryInto, 
    CStructDef, Checker, ForInCounted, ForInInfo, ForInKind, InstanceTail, SelectedOverload,
    TypedSidecar,
};
#[allow(unused_imports)] // public API for kind-aware callers / tests
pub use kind::Kind;
#[allow(unused_imports)] // public API re-export
pub use ty::{ScalarBacking, Ty};
#[allow(unused_imports)] // public API for Vec helpers / codegen
pub use ty::{vec_app_ty, vec_element_ty};
pub use virtual_modules::{
    BuiltinExport, PreludeFn, StringBuiltin, VirtualModules,
};
// Re-export for callers / tests that match on GC virtual exports.
#[allow(unused_imports)]
pub use virtual_modules::GcBuiltin;

/// A top-level declaration the checker and code generation take before the
/// rest of its file, so a body above it may name it (#3004): a type alias,
/// and a class with no code of its own to check. A static field's
/// initializer or an `invariant` may name a function, `const` or `static`
/// declared above the class, which the checker has not seen yet when it
/// takes the class first, so such a class stays in place.
pub(crate) fn hoisted_decl(e: &parser::ast::Expression<'_>) -> bool {
    use parser::ast::{Expression, FieldModifier};
    match e {
        Expression::TypeAlias { .. } => true,
        Expression::Class { fields, invariants, .. } => {
            invariants.is_empty()
                && !fields.iter().any(|f| matches!(f.1.as_ref(), Expression::Field { modifier: FieldModifier::Static, init: Some(_), .. }))
        }
        _ => false,
    }
}

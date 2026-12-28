mod allow;
mod ast_cache;
mod attrs;
mod strategy;
pub mod builtin_docs;
pub(crate) mod effects;
pub(crate) mod escape;
pub mod comptime_cache;
mod comptime_expr;
mod const_fold;
#[doc(hidden)]
pub use const_fold::bootstrap_int_constant;
pub use strategy::bootstrap_memory_capabilities;
pub mod debug_vars;
#[cfg(any(test, feature = "dissect"))]
mod dissect;
pub(crate) mod bodies;
pub(crate) mod opt;
pub(crate) mod pure_call;
pub(crate) mod mir;
pub use opt::{OptStats, last_opt_stats};
pub use opt::{BuildProfile, OptLevel};
pub use common::DebugLevel;

/// The name of the body that runs test case `n` as a program's `main`,
/// with `n` after it ([`Pipeline::set_test_wrappers`]).
pub use common::TEST_CASE_WRAPPER;
/// The name of test case `n`'s own body, with `n` after it.
pub const TEST_CASE_BODY: &str = "__zs_test_";
/// What such a body prints last when its case passed.
pub const TEST_CASE_OK: &str = "\u{1}coil-test-ok\n";
/// What it prints before the `Err` text of a case that failed.
pub const TEST_CASE_ERR: &str = "\u{1}coil-test-err:";
pub use common::MemoryStrategy;
pub use allow::drop_allowed;
pub use hir::effects::{
    EffectsCapture, describe_fns, effect_declaration_errors, start_effects_capture, take_effects_capture,
};
pub use hir::{ContractLevel, start_hir_capture, take_hir_capture};
pub use mir::{BoxKind, BoxSite, start_box_capture, take_box_capture};
/// MIR for a native backend (`coil-native`): the capture and the types it reads.
pub mod native_mir {
    pub use crate::bodies::Label;
    pub use crate::mir::alloc_census;
    pub use crate::mir::frame_slots;
    pub use crate::mir::archive;
    pub use crate::mir::coverage;
    pub use crate::mir::{
        BlockId, Dominators, FrameEffect, FrameTransition, LaneExpr, LaneVal, MirAllocKind, MirBlock, MirBinOp, MirCastKind, MirCmpOp, MirConst, MirCStruct, MirExternSig, MirFfiOp, MirFunc, MirGcKind, MirInst, MirLaneShape, MirTy,
        MirUnaryOp, NativeBody, Terminator, ValueId, VectorOp, MAX_RET_MORE, MAX_CALL_RET_MORE, start_native_capture, start_raw_capture, vector_op,
        VecExpr, VecLoopKind, long_headers, spin_headers,
        take_native_capture, without_native_capture, ffi_use, set_native_memory, native_memory, set_coil_runtime, set_wide_twins, coil_runtime,
        alloc_call, AllocCall, allocates, barrier_pairs, heap_word, is_generator, numeric, opaque_words, pointer_words, root_handles, scalar, ty_of, used_params, word_kind, is_tail_call_inst, maybe_obj_words, in_range_steps,
    };
}
pub(crate) mod hir;
mod layout;
mod host_grants;
mod local_scopes;
pub mod macros;
mod module_roots;
mod packages;
mod monomorphize;
mod pipeline;
mod project_index;
mod shadow_traits;
mod static_writes;
mod strip_tests;
mod variadic;
pub mod symbols;
pub mod target_gate;
mod typechecking;
pub mod verify;
#[macro_use]
mod codegen;

#[cfg(any(test, feature = "dissect"))]
pub use dissect::{DissectArtifacts, FnSym, format_symbol_index, matches_fn_pat};
pub use host_grants::{ComptimeGrants, ComptimeLimits, HostGrants, Scoped};
pub use module_roots::{default_module_roots, resolve_use_in_roots};
pub use packages::{install_cli_packages, Packages};
pub use pipeline::*;
pub use project_index::ProjectIndex;

pub use reporting::{ErrorCode, Label, Message, MessageKind};
pub use typechecking::env::{Env, Frame};
pub use typechecking::pretty::format_ty_for_diag;
pub use typechecking::{
    BuiltinExport, CStructDef, Checker, DefId, DefInterner, DefKind,
    ForInCounted, ForInInfo, ForInKind, ModuleId, Ty, VirtualModules,
};

pub use codegen::{Compiler, unescape_coil_string};
pub use local_scopes::{binding_at, local_bindings, local_bindings_in, LocalBinding};
pub use typechecking::bare_cases::BareCases;
pub use symbols::{PathPart, RefSite, SymbolDef, SymbolIndex, SymbolKind};

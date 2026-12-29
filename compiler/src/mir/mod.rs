//! MIR: typed SSA for every function body, lowered from HIR
//! ([`lower_from_hir`]). Passes: CSE (P2), LICM
//! (P6), InstCombine (P7) with float peeps (P11), DestProp (P8), IV
//! strength reduction (P9), cross-block GVN/PRE (P10), saxpy-reduce
//! HostInvoke packs (P12), compiler-only `V*` SIMD (COI-310), and SROA.
//!
//! `CALL` uses the one-word or two-slot typed ABI ([`abi`];
//! COI-291 / B3 / C1). SSA models dest + `dest_hi`, and words 3..4 of a
//! wider direct return in `dest_more` (no lowering makes one yet). Typed HostInvoke boxes at the host edge. Allocating ops pair
//! with a `GcBarrier` safepoint ([`barrier_pairs`]). Impure HostInvoke / CALL are SSA barriers
//! (I6); LICM hoist uses purity bits. Debugger-attached / `-Og` builds use
//! the same tiers. History of each
//! piece: `docs/internals/mir.md`.

pub mod alloc_census;
pub mod frame_slots;
mod box_report;
mod builder;
mod bulk;
mod byte_scan;
mod copy_until;
mod vec_loop;
mod cse;
mod destprop;
mod effects;
mod vector_body;
mod error;
mod host_allow;
mod func;
mod inst;
mod instcombine;
mod interchange;
mod licm;
mod from_hir;
mod prefetch;
mod specialize;
pub(crate) use specialize::verify_asked;
mod sccp;
mod select_form;
mod sroa;
mod string_keep;
mod vectorize;
mod bool_thread;
mod cfg_simplify;
mod exit_thread;
mod unswitch;
mod phi_sroa;
mod cow_motion;
mod ownership;
pub use ownership::{FrameEffect, FrameTransition};
mod rc_insert;
mod rc_reuse;
mod wide_ret;
mod strength;
mod text;
mod ty;

pub use box_report::{BoxKind, BoxSite, start_box_capture, take_box_capture};
pub use builder::{MirBuilder, MirError};
pub use cse::{cse, dead_field_stores, gvn};
pub use destprop::destprop;
pub use from_hir::{lower_body as lower_from_hir, opaque_heap as opaque_heap_ty, scalar as scalar_mir_ty, word as word_mir_ty, HirBoundCall, HirCallSite, HirDictOp, HirFfi, HirFfiOperand, HirFnValue, HirFormatCoil, HirIterLoop, HirPolyCall, HirIterNext, HirLaneCall, HirLaneElem, HirRetItem, HirRetItems, HirOpCall, HirPacks, HirSite, HirParBound, HirParFork, HirParIndex, HirParLoop, HirShow, LowerCx, PairVariants, ScalarLit, HirFieldFact, HirFieldWord, HirHost, HirLaneUses, HirNew, HirSroaClass, LocalFrame, LocalWords};
pub use func::{MirFunc, ValueClass};
pub use licm::Dominators;
pub use func::{MirBlock, is_tail_call_inst};
pub use inst::{MirAllocKind, MirBinOp, MirCastKind, MirConst, EXTERN_CALL_MAX_WORDS, MAX_RET_MORE, MAX_CALL_RET_MORE, MirCStruct, MirExternSig, MirFfiOp, MirGcKind, MirInst, MirLaneShape, ValueId};
pub use inst::{LaneExpr, LaneVal, MirCmpOp, VecExpr, VecLoopKind};
pub use inst::{BlockId, MirUnaryOp, Terminator};
#[cfg(test)]
pub use inst::LocalId;
pub mod archive;
mod frame_words;
mod int_range;
pub use int_range::in_range_steps;
mod range_fold;
pub use range_fold::range_fold;
mod cond_fold;
pub use cond_fold::{cond_fold, cond_fold_with, return_range};
mod native_alloc;
pub use native_alloc::{AllocCall, alloc_call};
mod native_capture;
mod generator_inline;
mod generator_protocol;
mod inline_scopes;
pub(crate) use inline_scopes::InlineScopes;
pub mod coverage;
pub use frame_words::{allocates, barrier_pairs, heap_word, is_generator, numeric, opaque_words, pointer_words, root_handles, scalar, ty_of, used_params, word_kind, maybe_obj_words};
pub(crate) use native_capture::capture_open;
pub use native_capture::{ComptimeCapture, ConstArg, ConstCall, ConstResult, NativeBody, VectorOp, ffi_use, capture_const_calls, replace_const_calls, capture_native_bodies, vector_op, peek_native_capture, start_native_capture, start_raw_capture, take_native_capture, without_native_capture, set_native_memory, native_memory, set_coil_runtime, set_wide_twins, coil_runtime};
pub(crate) use native_capture::finish_for_check;
pub use instcombine::{instcombine, };
pub use licm::{licm, long_headers, mark_frozen_arrays, spin_headers};
pub use cow_motion::{dedup_cow_checks, drop_read_only_uniques, hoist_cow_checks};
pub use sccp::sccp;
pub use select_form::form_selects;
pub use sroa::{forward_tuple_loads, sroa};
pub use bool_thread::thread_bool_phis;
pub use cfg_simplify::cfg_simplify;
pub use exit_thread::thread_loop_exits;
pub use unswitch::unswitch_loops;
pub use phi_sroa::phi_sroa;
pub use bulk::bulk_push;
pub use byte_scan::byte_scan;
pub use copy_until::copy_until;
pub use vec_loop::vec_loops;
pub use prefetch::mark_prefetch_scans;
pub use interchange::interchange_loops;
pub use strength::strength_reduce;
#[cfg(test)]
pub use text::parse_func;
pub use ty::MirTy;

/// Build the Mandelbrot inner iteration in typed SSA (acceptance for COI-267).
///
/// Corresponds to the inner `while iter < max_iter` in
/// `examples/perf/mandelbrot.coil` (`zr`/`zi`/`cr`/`ci` are `f64`, `iter` is
/// language `int` → `i64`). No classes.
#[cfg(test)]
pub fn mandelbrot_inner_loop() -> Result<MirFunc, MirError> {
    let mut b = MirBuilder::new("mandel_inner");
    let zr0 = b.add_param(MirTy::F64)?;
    let zi0 = b.add_param(MirTy::F64)?;
    let cr = b.add_param(MirTy::F64)?;
    let ci = b.add_param(MirTy::F64)?;
    let max_iter = b.add_param(MirTy::I64)?;
    let iter0 = b.ins_const(MirConst::I64(0))?;

    const ZR: LocalId = LocalId(0);
    const ZI: LocalId = LocalId(1);
    const ITER: LocalId = LocalId(2);

    let header = b.create_block();
    let body = b.create_block();
    let update = b.create_block();
    let exit = b.create_block();

    b.def_local(ZR, zr0)?;
    b.def_local(ZI, zi0)?;
    b.def_local(ITER, iter0)?;
    b.jump(header)?;

    b.switch_to_block(header);
    let zr = b.use_local(ZR, MirTy::F64)?;
    let zi = b.use_local(ZI, MirTy::F64)?;
    let iter = b.use_local(ITER, MirTy::I64)?;
    let cont = b.ins_cmp(MirCmpOp::Lt, iter, max_iter)?;
    b.branch(cont, body, exit)?;

    b.switch_to_block(body);
    let zr2 = b.ins_binop(MirBinOp::Mul, zr, zr)?;
    let zi2 = b.ins_binop(MirBinOp::Mul, zi, zi)?;
    let mag = b.ins_binop(MirBinOp::Add, zr2, zi2)?;
    let four = b.ins_const(MirConst::f64(4.0))?;
    let escaped = b.ins_cmp(MirCmpOp::Gt, mag, four)?;
    b.branch(escaped, exit, update)?;

    b.switch_to_block(update);
    let tr0 = b.ins_binop(MirBinOp::Sub, zr2, zi2)?;
    let tr = b.ins_binop(MirBinOp::Add, tr0, cr)?;
    let two = b.ins_const(MirConst::f64(2.0))?;
    let t0 = b.ins_binop(MirBinOp::Mul, two, zr)?;
    let t1 = b.ins_binop(MirBinOp::Mul, t0, zi)?;
    let zi_n = b.ins_binop(MirBinOp::Add, t1, ci)?;
    let one = b.ins_const(MirConst::I64(1))?;
    let iter_n = b.ins_binop(MirBinOp::Add, iter, one)?;
    b.def_local(ZR, tr)?;
    b.def_local(ZI, zi_n)?;
    b.def_local(ITER, iter_n)?;
    b.jump(header)?;

    b.switch_to_block(exit);
    let iter_out = b.use_local(ITER, MirTy::I64)?;
    b.set_ret_ty(MirTy::I64);
    b.ret(Some(iter_out))?;

    b.finish()
}

#[cfg(test)]
#[path = "mod.tests.rs"]
mod tests;

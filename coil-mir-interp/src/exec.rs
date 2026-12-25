//! The interpreter's loop: each op does what `coil_native`'s lowering of it
//! does, through the same helpers.

use compiler::native_mir::{
    AllocCall, MirBinOp, alloc_call, MirCastKind, MirCmpOp, MirConst, MirFunc, MirInst, MirTy, MirUnaryOp, Terminator, ValueId, ty_of, vector_op, word_kind,
};
use machine::native::{
    self as rt, Applied, CANCELLED_STACK_LIMIT, NOT_AN_ENUM, NativeCtx,
    TRAP_BUDGET, TRAP_DIV_ZERO, TRAP_HELPER, TRAP_NEGATIVE_EXPONENT, TRAP_OVERFLOW, TRAP_SHIFT, TRAP_STACK,
};

use crate::frame::{AT_BLOCK_START, Activation, Frame, MAX_WORDS, frame_homes};
use crate::{Body, reg};

/// The [`machine::native::NativeEntryFn`] of every body:
/// [`NativeCtx::entry_data`] says which.
///
/// # Safety
/// `ctx` is the call's live context and its `entry_data` a [`Body`] of a
/// live program; `args` holds the body's arity in words.
pub(crate) unsafe extern "C" fn entry(ctx: *mut NativeCtx, args: *const u64) -> u64 {
    // SAFETY: the ordinary entry has no caller handoff.
    unsafe {
        enter(ctx, args, #[cfg(all(target_arch = "wasm32", target_family = "wasm"))] None)
    }
}

// SAFETY: same entry contract. Only the checked direct WASI wrapper
// can supply a handoff, before any child instructions have executed.
pub(crate) unsafe fn enter(
    ctx: *mut NativeCtx, args: *const u64,
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))] mixed: Option<Box<crate::wasi_chain::Handoff>>,
) -> u64 {
    // SAFETY: as this function's.
    unsafe {
        let body = &*((*ctx).entry_data as *const Body);
        if !(*ctx).resume.is_null() {
            // Compiled code (a wasm package's) parked it: go on there.
            if rt::is_park_record((*ctx).resume) {
                let Some(native) = body.native else {
                    rt::coil_native_unwind(ctx, TRAP_HELPER, u64::from(body.entry_site));
                    return 0;
                };
                return native(ctx, args);
            }
            return resume(ctx);
        }
        // A body that returns more than two words is entered only by a
        // direct call: the entry has no place for its words 3.., so it
        // panics rather than give the runtime part of the result (as
        // native code's entry does).
        if !body.mir.ret_more_tys.is_empty() {
            rt::coil_native_unwind(ctx, TRAP_HELPER, u64::from(body.entry_site));
            return 0;
        }
        // Compiled code (a wasm package's) runs the body where it can.
        if let Some(native) = body.native
            && native_ok()
        {
            return native(ctx, args);
        }
        // Frames cost no thread stack, but a callback nests an activation.
        let marker = 0u8;
        // Another thread may poison the limit to cancel the call.
        let limit = std::sync::atomic::AtomicU64::from_ptr(&raw mut (*ctx).stack_limit).load(std::sync::atomic::Ordering::Relaxed);
        if (std::ptr::addr_of!(marker) as u64) < limit {
            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
            drop(mixed);
            rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(body.entry_site));
            return 0;
        }
        let mut act = Activation::new(ctx);
        act.link();
        let out = match push(&mut act, body, std::ptr::null_mut()) {
            true => {
                let f = &body.mir;
                let base = act.frames[0].base;
                for (i, &p) in f.params.iter().enumerate() {
                    let w = *args.add(i);
                    act.regs[base + reg(p)] = if ty_of(f, p) == MirTy::Bool { as_bool(w) } else { w };
                }
                if body.ops.is_some() && crate::debug::active() {
                    crate::debug::enter(&raw mut act);
                    let out = run::<true>(&raw mut act);
                    crate::debug::leave(&raw mut act);
                    out
                } else {
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    {
                        act.mixed = mixed.or_else(|| crate::wasi_chain::Handoff::applied(&act, body, &*ctx));
                    }
                    run::<false>(&raw mut act)
                }
            }
            false => {
                #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                drop(mixed);
                rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(body.entry_site));
                0
            }
        };
        finish(act, ctx);
        out
    }
}

/// Every direct frame must own at least one bit in the same window.
/// This bounds the walk even before checking individual home offsets.
/// Bits skip each helper's SSA words. One flag withdraws the whole set.
fn wait_slots(act: &Activation, ctx: &NativeCtx) -> Option<(u64, u64)> {
    let entry = act.frames.first()?;
    if ctx.calls != 0 || act.callee.is_some() || act.rerun || act.rerun_op
        || act.frames.len() > u64::BITS as usize || entry.base != 0 || entry.body as u64 != ctx.entry_data
    {
        return None;
    }
    let mut base = None;
    let mut mask = 0u64;
    for (i, frame) in act.frames.iter().enumerate() {
        // SAFETY: the parked activation owns its frames until resume
        // or drop. Their bodies and program outlive the activation.
        let body = unsafe { &*frame.body };
        let f = &body.mir;
        let proof = f.wait_owners.as_ref()?;
        if proof.task_entry != (i == 0) || !frame.homes.is_null()
            || body.native.is_some() || body.ops.is_some() || reg(proof.site) >= f.types.len()
        {
            return None;
        }
        let op = f.blocks.get(frame.block as usize)?.insts.get(frame.ip as usize)?;
        let homes = frame.base.checked_add(f.types.len())?;
        let end = homes.checked_add(f.homes.len())?;
        match (op, act.frames.get(i + 1)) {
            (MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID, dest, dest_hi: None, .. }, None)
                if *dest == proof.site && end == act.regs.len() => {}
            (MirInst::Call { target, dest, dest_hi: None, dest_more, .. }, Some(next))
                if *dest == proof.site && dest_more.is_empty() && next.base == end
                    && std::ptr::eq(program(body).body_at(*target)?, next.body) => {}
            _ => return None,
        }
        let start = *base.get_or_insert(homes);
        mask |= wait_mask(
            &proof.slots, body.exec().counted_homes?, homes - start,
            act.regs.get(frame.base..homes)?, act.regs.get(homes..end)?,
        )?;
    }
    Some((act.regs.get(base?..)?.as_ptr() as u64, mask))
}

/// Check each home in frame coordinates, then place its bit in the
/// activation. Shifting a completed frame mask could silently lose bits.
fn wait_mask(slots: &[(ValueId, u16)], counted: u64, offset: usize, regs: &[u64], homes: &[u64]) -> Option<u64> {
    let mut mask = 0u64;
    for &(owner, home) in slots {
        let slot = *homes.get(usize::from(home))?;
        let index = offset.checked_add(usize::from(home))?;
        let bit = 1u64.checked_shl(u32::try_from(index).ok()?)?;
        if mask & bit != 0 || counted & 1u64.checked_shl(u32::from(home))? == 0
            || slot == 0 || slot != *regs.get(reg(owner))?
        {
            return None;
        }
        mask |= bit;
    }
    (mask != 0).then_some(mask)
}

#[test]
fn wait_mask_requires_the_whole_frame_in_the_shared_window() {
    let pair = [(ValueId(0), 0), (ValueId(1), 1)];
    let words = [10, 11];
    let check = |slots: &[(ValueId, u16)], counted, offset, homes: &[u64]| {
        wait_mask(slots, counted, offset, &words, homes)
    };
    assert_eq!(check(&pair, 3, 62, &words), Some(3 << 62));
    assert_eq!(check(&pair, 3, 63, &words), None);
    assert_eq!(check(&pair, 1, 0, &words), None);
    assert_eq!(check(&pair, 3, 0, &words[..1]), None);
    assert_eq!(check(&pair, 3, 0, &[10, 12]), None);
    assert_eq!(check(&[pair[0], pair[0]], 3, 0, &words), None);
    assert_eq!(check(&[], 3, 0, &words), None);
}

/// Validate the entire suspended register file, including all homes
/// and the leaf scratch vector. This is conservative word coverage:
/// opaque wrapper words are copied, never classified as scalar or
/// used to infer an edge. Only the actual typed leaf supplies an operand.
///
/// # Safety
/// The frames and their bodies belong to this live, just unlinked
/// activation. No callback may run before the inventory is copied.
unsafe fn parked_operand<'a>(
    a: &'a Activation, ctx: &NativeCtx, frames: impl Iterator<Item = &'a Frame>,
) -> Option<u64> {
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    if a.mixed.is_some() { return None }
    if !std::ptr::eq(a.ctx, ctx) || ctx.calls != 0 || a.site_record[0] != 0
        || !ctx.resume.is_null() || ctx.park != 0 || ctx.bail != 0
        || ctx.gen_homes != 0 || ctx.gen_mask != 0
        || a.callee.is_some() || a.rerun || a.rerun_op || a.send.is_some()
        || !a.locals.is_empty() || crate::debug::active()
        || !unsafe { ctx.pads.as_ref() }?.is_empty()
    {
        return None;
    }
    let first = a.frames.first()?;
    if first.body as u64 != ctx.entry_data || first.parked_apply.is_some() { return None }
    // SAFETY: the interpreter owns every body until the call returns.
    let entry = unsafe { &*first.body };
    let program = program(entry);
    if program.bodies.iter().any(|b| b.native.is_some()) { return None }
    let mut end = 0usize;
    let mut frames = frames.enumerate().peekable();
    while let Some((i, frame)) = frames.next() {
        let body = unsafe { &*frame.body };
        let f = &body.mir;
        if frame.base != end || !frame.homes.is_null() || f.home_base.is_some()
            || body.program != entry.program || body.is_drop || body.refused
            || !std::ptr::eq(frame, a.frames.get(i)?)
        {
            return None;
        }
        end = end.checked_add(f.types.len())?.checked_add(f.homes.len())?;
        if end > a.regs.len() { return None }
        let op = f.blocks.get(frame.block as usize)?.insts.get(frame.ip as usize)?;
        if let Some((_, next)) = frames.peek() {
            let child = match (op, next.parked_apply) {
                (MirInst::Call { target, .. }, None) => program.body_at(*target)?,
                (MirInst::CallIndirect { dicts: 0, pair: None, .. }, Some((pc, block, ip)))
                    if (block, ip) == (frame.block, frame.ip) => program.body_at_pc(pc)?,
                _ => return None,
            };
            if !std::ptr::eq(child, next.body) { return None }
            continue;
        }
        if i.checked_add(1)? != a.frames.len() || end != a.regs.len() || f.opaque_words { return None }
        let word = |v| a.regs.get(frame.base.checked_add(reg(v))?).copied();
        return match (ctx.park_kind, op, a.scratch.as_slice()) {
            (rt::PARK_BELOW, MirInst::ResumeCoro { handle, send: None, .. }, _)
                if ty_of(f, *handle) == MirTy::HeapRef => word(*handle),
            (rt::PARK_WAIT, MirInst::HostInvoke {
                native_id: common::TASK_COND_WAIT_ID, args, dest_hi: None, ..
            }, [key]) if args.len() == 1 && ty_of(f, args[0]) == MirTy::I64
                && word(args[0]) == Some(*key) => Some(*key),
            _ => None,
        };
    }
    None
}

// SAFETY: finish just boxed this activation. Its compiled callee
// belongs to that box and the enclosing direct caller is still live.
#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
unsafe fn offer_mir_wait(a: &Activation, c: &NativeCtx, record: u64) {
    let [frame] = a.frames.as_slice() else { return };
    let Some(child) = &a.callee else { return };
    if c.park_kind != rt::PARK_WAIT || record == 0 || c.calls == 0
        || c.calls != a.site_record[0] || a.site_record[1] != rt::SITES_SCAN
        || frame.body as u64 != c.entry_data || frame.base != 0 || !frame.homes.is_null()
        || !std::ptr::eq(a.ctx, c) || c.park != 0 || c.bail != 0 || !c.resume.is_null()
        || c.gen_homes != 0 || c.gen_mask != 0 || a.rerun || a.rerun_op || a.send.is_some()
        || !a.locals.is_empty() || !a.scratch.is_empty() || a.mixed.is_some()
        || frame.applied.is_some() || frame.parked_apply.is_some() || !native_ok() || crate::debug::active()
        || !unsafe { c.pads.as_ref() }.is_some_and(Vec::is_empty)
    {
        return;
    }
    // SAFETY: the parked frame and its immutable program are live.
    let b = unsafe { &*frame.body };
    let f = &b.mir;
    let [param] = f.params.as_slice() else { return };
    if b.native.is_some() || b.refused || b.is_drop || f.opaque_words || f.home_base.is_some()
        || ty_of(f, *param) != MirTy::HeapRef || f.ret_hi_ty.is_none() || !f.ret_more_tys.is_empty()
        || f.types.len().checked_add(f.homes.len()) != Some(a.regs.len())
    {
        return;
    }
    let Some(MirInst::Call { target, args, dest_hi: None, dest_more, .. }) =
        f.blocks.get(frame.block as usize).and_then(|block| block.insts.get(frame.ip as usize))
        else { return };
    let [arg] = args.as_slice() else { return };
    let Some(leaf) = program(b).body_at(*target) else { return };
    if !dest_more.is_empty() || ty_of(f, *arg) != MirTy::I64 || leaf.native.is_none()
        || leaf.program != b.program || leaf.pc == u32::MAX || b.pc == u32::MAX
    {
        return;
    }
    let Some(&key) = a.regs.get(reg(*arg)) else { return };
    // SAFETY: one complete activation, no unrecorded scratch or
    // outstanding result. The leaf and wrapper remain separate proofs.
    unsafe { machine::conservative::wasi::offer_mir_wait(c, &a.regs, b.pc, record, child.identity(), leaf.pc, key) }
}

/// The activation is done with this call: gone, or parked for the host to
/// resume.
unsafe fn finish(mut act: Activation, ctx: *mut NativeCtx) {
    // SAFETY: the activation of the call `ctx` belongs to.
    unsafe {
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        let record = (*ctx).calls;
        act.unlink();
        if act.parked {
            act.parked = false;
            let mut state = Box::new(Parked { tag: 0, act, roots: None });
            if !cfg!(target_family = "wasm") && matches!((*ctx).park_kind, rt::PARK_YIELD | rt::PARK_WAIT | rt::PARK_BELOW)
                && (*ctx).heap.as_ref().is_some_and(|h| h.memory() == common::MemoryStrategy::MarkSweep)
                && state.act.callee.is_none() && !state.act.frames.is_empty()
                && state.act.frames.iter().all(|frame| frame.homes.is_null())
            {
                let key = std::ptr::from_ref(&*state) as usize;
                let a = &state.act;
                let operand = if matches!((*ctx).park_kind, rt::PARK_BELOW | rt::PARK_WAIT) {
                    parked_operand(a, &*ctx, a.frames.iter())
                } else {
                    None
                };
                // Pair only a fully checked resume with its condition wait.
                // Existing direct waits and yields still copy all words.
                state.roots = machine::conservative::ParkedWords::publish_stop(
                    key, &a.regs, &a.scratch, a.send, operand,
                );
            }
            let parked = Box::into_raw(state);
            (*ctx).parked = parked.cast();
            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
            if matches!((*ctx).park_kind, rt::PARK_YIELD | rt::PARK_WAIT) && machine::conservative::on() {
                let a = &(*parked).act;
                if let [frame] = a.frames.as_slice()
                    && (*ctx).calls == 0 && (*ctx).resume.is_null()
                    && (*ctx).pads.as_ref().is_some_and(Vec::is_empty)
                    && frame.body as u64 == (*ctx).entry_data && frame.base == 0 && frame.homes.is_null()
                    && a.callee.is_none() && !a.rerun && !a.rerun_op && a.send.is_none()
                    && a.locals.is_empty() && !crate::debug::active()
                {
                    let body = &*frame.body;
                    let f = &body.mir;
                    let op = f.blocks.get(frame.block as usize).and_then(|b| b.insts.get(frame.ip as usize));
                    if a.regs.len() == f.types.len() + f.homes.len()
                        // Never interpret a compiled park record as an activation.
                        && body.native.is_none()
                    {
                        // An archive has no counted wait proof. For tracing,
                        // copy every word at the actual blocking instruction.
                        match ((*ctx).park_kind, op, a.scratch.as_slice()) {
                            (rt::PARK_YIELD, Some(MirInst::Yield { from: false, .. }), _) => {
                                // A mixed main needs a self-contained park. Check the
                                // actual home span, never infer roots from the count mask.
                                let homes = if f.homes.is_empty() { rt::GEN_FRAME_EMPTY }
                                    else { a.regs[f.types.len()..].as_ptr() as u64 };
                                if a.mixed.is_none() && frame.applied.is_none() && frame.parked_apply.is_none()
                                    && !body.refused && !body.is_drop && body.pc != u32::MAX
                                    && (*ctx).gen_homes == homes && body.exec().counted_homes == Some((*ctx).gen_mask)
                                {
                                    machine::conservative::wasi::offer_mir_yield(&*ctx, &a.regs, &a.scratch);
                                } else {
                                    machine::conservative::wasi::offer(&*ctx, &a.regs, &a.scratch, None);
                                }
                            }
                            (rt::PARK_WAIT, Some(MirInst::HostInvoke {
                                native_id: common::TASK_COND_WAIT_ID | common::TASK_JOIN_ID, args, dest_hi: None, ..
                            }), [key]) if f.params.len() == 1 && args.as_slice() == f.params.as_slice()
                                && ty_of(f, f.params[0]) == MirTy::I64 && !f.opaque_words
                                && a.regs.get(reg(f.params[0])) == Some(key) => {
                                machine::conservative::wasi::offer(&*ctx, &a.regs, &a.scratch, Some(*key as i64));
                            }
                            _ => {}
                        }
                    }
                }
            }
            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
            if matches!((*ctx).park_kind, rt::PARK_WAIT | rt::PARK_BELOW)
                && machine::conservative::on()
            {
                let a = &(*parked).act;
                if a.callee.is_some() {
                    offer_mir_wait(a, &*ctx, record);
                } else if let Some(operand) = parked_operand(a, &*ctx, a.frames.iter()) {
                    machine::conservative::wasi::offer_inventory(&*ctx, &a.regs, &a.scratch, a.frames.len(), operand);
                }
            }
            if (*ctx).park_kind == rt::PARK_WAIT {
                // A wait yields no word. Bind the view to this exact state
                // so a wrapping activation cannot publish its callee's map.
                (*ctx).park_word = 0;
                if let Some((base, mask)) = wait_slots(&(*parked).act, &*ctx) {
                    (*ctx).gen_homes = base;
                    (*ctx).gen_mask = mask;
                    (*ctx).park_word = parked as u64;
                }
            }
            (*ctx).park_free = Some(free_parked);
            // Not a panic: a compiled caller leaves its frame with this one.
            (*ctx).bail = rt::BAIL_PARKED;
        } else {
            act.release();
        }
    }
}

/// A parked activation: `tag` is never [`rt::PARK_MAGIC`], which marks
/// compiled code's park records.
#[repr(C)]
struct Parked {
    tag: u64,
    act: Activation,
    roots: Option<machine::conservative::ParkedWords>,
}

/// Drop a parked activation that will not run again.
unsafe fn free_parked(state: *mut std::ffi::c_void) {
    // SAFETY: what [`finish`] boxed.
    drop(unsafe { Box::from_raw(state.cast::<Parked>()) });
}

/// Go on with the activation `ctx` resumes.
unsafe fn resume(ctx: *mut NativeCtx) -> u64 {
    // SAFETY: what [`finish`] boxed, and the op it parked at.
    unsafe {
        let mut state = Box::from_raw((*ctx).resume.cast::<Parked>());
        drop(state.roots.take());
        let mut act = state.act;
        (*ctx).resume = std::ptr::null_mut();
        act.ctx = ctx;
        act.link();
        let out = if let Some(callee) = act.callee.take() {
            // It parked in compiled code it called: that call runs again
            // and goes on with the callee's state, which takes the resume.
            (*ctx).resume = callee.into_raw();
            act.rerun = true;
            run::<false>(&raw mut act)
        } else {
            match (*ctx).resume_how {
                rt::RESUME_CLOSE => {
                    act.rerun_op = false;
                    rt::raise_close(ctx);
                    unwind(&raw mut act, TRAP_HELPER)
                }
                rt::RESUME_CANCEL => {
                    act.rerun_op = false;
                    rt::raise_cancel(ctx);
                    unwind(&raw mut act, TRAP_HELPER)
                }
                rt::RESUME_RETRY => {
                    act.rerun = true;
                    run::<false>(&raw mut act)
                }
                _ => {
                    let word = (*ctx).resume_word;
                    if std::mem::take(&mut act.rerun_op) {
                        act.send = ((*ctx).ret_hi == 0).then_some(word);
                        act.rerun = true;
                    } else {
                        let top = act.frames.last().expect("a parked frame");
                        let f = &(*top.body).mir;
                        let dest = f.blocks[top.block as usize].insts[top.ip as usize].dest();
                        let regs = act.regs.as_mut_ptr().add(top.base);
                        set_word(f, regs, dest, word);
                        if let MirInst::Yield { missing: Some(flag), .. } = f.blocks[top.block as usize].insts[top.ip as usize] {
                            set_word(f, regs, flag, (*ctx).ret_hi);
                        }
                    }
                    run::<false>(&raw mut act)
                }
            }
        };
        finish(act, ctx);
        out
    }
}

/// The [`machine::native::NativePadFn`] of every cleanup pad.
///
/// # Safety
/// As [`entry`]; `homes` holds the pad's body's homes.
unsafe extern "C" fn pad_entry(ctx: *mut NativeCtx, homes: *const u64) -> u64 {
    // SAFETY: as this function's.
    unsafe {
        let body = &*((*ctx).entry_data as *const Body);
        let mut act = Activation::new(ctx);
        act.link();
        let out = if push(&mut act, body, homes.cast_mut()) { run::<false>(&raw mut act) } else { 0 };
        act.unlink();
        act.release();
        out
    }
}

/// At a panic in compiled code (a wasm package's) of the body with entry id
/// `pc`, which has `defer`s: hand its cleanup pad the `n` homes at `homes`,
/// as [`unwind`] does for a frame of its own. The pad runs here.
///
/// # Safety
/// `ctx` is the call's live context, unwinding; `homes` holds `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_defer_pc(ctx: *mut NativeCtx, pc: u64, homes: *const u64, n: u64) {
    // SAFETY: as this function's; a mixed program's entries keep their
    // `Body` in `data` (`prepare_mixed`).
    unsafe {
        let Some(e) = rt::entry_of(ctx, pc) else { return };
        if e.data == 0 {
            return;
        }
        let body = &*(e.data as *const Body);
        if let Some(pad) = &body.pad {
            rt::defer_pad(ctx, pad_entry, std::ptr::from_ref::<Body>(pad) as usize, homes, n);
        }
    }
}

thread_local! {
    /// Set while compiled code that ran out of engine stack runs a call
    /// here: its calls stay here too.
    static NO_NATIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Optional packaged-WASI helper. Use the ordinary host invocation even
/// when the proof fails, so host dispatch, status and bail stay identical.
///
/// # Safety
/// The package supplies its live mixed context, a null or complete spill
/// of this sole frame in the package data, and its linked call record
/// (null if the site has none). The caller has checked the Wasm budget
/// and excluded mixed code before publishing a non-null spill.
#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_collect_main_v1(
    ctx: *mut NativeCtx, pc: u64, layout: u64, words: *const u64, n: usize, record: *const u64,
) -> u64 {
    // SAFETY: this entry publishes a single complete main frame.
    unsafe { collect_wasi(ctx, pc, layout, words, n, record, None) }
}

/// # Safety
/// As for coil_wasi_collect_main_v1, but outer is a dedicated two-word
/// site record followed by n words. Only a direct main call to the
/// verified leaf can link it. The leaf links record for its host call.
#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_collect_pair_v1(
    ctx: *mut NativeCtx, pc: u64, layout: u64, outer: *const u64, n: usize, record: *const u64, leaf: u64,
) -> u64 {
    // SAFETY: the caller supplies the reserved record, checked below.
    unsafe { collect_wasi(ctx, pc, layout, outer, n, record, Some(leaf)) }
}

#[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
unsafe fn collect_wasi(
    ctx: *mut NativeCtx, pc: u64, layout: u64, words: *const u64, n: usize, record: *const u64, leaf: Option<u64>,
) -> u64 {
    let id = common::host_native_id(common::GC_COLLECT_NATIVE).expect("gc_collect is a standard native");
    // SAFETY: the same mixed-program entry contract as coil_native_defer_pc.
    unsafe {
        let invoke = || rt::coil_native_host(ctx, id as u64, layout, std::ptr::NonNull::<u64>::dangling().as_ptr(), 0);
        let Some(e) = rt::entry_of(ctx, pc) else { return invoke() };
        let c = &*ctx;
        if !machine::conservative::wasi::take_spill(ctx, pc, words, n) || n == 0
            || (leaf.is_some() && n > 512) || e.data == 0 || e.data as u64 != c.entry_data
            || c.calls != record as u64
            || c.bail != 0 || c.park != 0 || !c.parked.is_null() || !c.resume.is_null()
            || c.gen_homes != 0 || !c.pads.as_ref().is_some_and(Vec::is_empty)
            || !native_ok() || crate::debug::active()
        {
            return invoke();
        }
        let body = &*(e.data as *const Body);
        if body.native.is_none() || body.pc as u64 != pc || !body.mir.params.is_empty()
            || n != body.mir.types.len() + body.mir.homes.len() + usize::from(leaf.is_some())
        {
            return invoke();
        }
        let (words, route) = if let Some(leaf) = leaf {
            if record.is_null() || *record != words as u64 || *words != 0 || leaf == pc { return invoke() }
            let Some(child) = rt::entry_of(ctx, leaf).filter(|e| e.data != 0) else { return invoke() };
            let child = &*(child.data as *const Body);
            if child.native.is_none() || child.pc as u64 != leaf || child.program != body.program
                || !child.mir.is_collect_leaf() { return invoke() }
            (words.add(2), "caller")
        } else {
            if !record.is_null() && *record != 0 { return invoke() }
            (words, "main")
        };
        if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            eprintln!("coil roots: wasi compiled {route} words={n}");
        }
        // Only the sole compiled main can admit parked snapshots.
        if !(&*body.program).compiled_application {
            if leaf.is_none() {
                return machine::conservative::wasi::publish_mixed_main(
                    ctx, e.data, std::slice::from_raw_parts(words, n), invoke,
                );
            }
            let _guard = machine::conservative::wasi::publish_chain(
                ctx, e.data, &[], std::slice::from_raw_parts(words, n), None,
            );
            return invoke();
        }
        let frames = leaf.is_none().then_some(1);
        machine::conservative::wasi::publish(ctx, e.data, std::slice::from_raw_parts(words, n), frames, invoke)
    }
}

/// Whether compiled code may run a call here: not past its stack budget
/// ([`coil_native_interp_pc`]).
#[inline(always)]
pub(crate) fn native_ok() -> bool {
    !NO_NATIVE.get()
}

/// From compiled code (a wasm package's) past its stack budget: run the body
/// with entry id `pc` here on the `n` words at `args`, with every call it
/// makes, compiled or not. As [`machine::native::coil_native_call_pc`].
///
/// # Safety
/// `ctx` is the call's live context and `args` holds `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_native_interp_pc(ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64) -> u64 {
    // SAFETY: as this function's; a mixed program's entries keep their
    // `Body` in `data` (`prepare_mixed`).
    unsafe {
        let Some(e) = rt::entry_of(ctx, pc).filter(|e| e.data != 0) else {
            (*ctx).bail = 1;
            return 0;
        };
        let words = std::slice::from_raw_parts(args, n as usize);
        let prev = NO_NATIVE.replace(true);
        let saved = (*ctx).entry_data;
        (*ctx).entry_data = e.data as u64;
        let out = entry(ctx, words.as_ptr());
        (*ctx).entry_data = saved;
        NO_NATIVE.set(prev);
        out
    }
}

/// `COIL_ALLOC_CENSUS`: count the allocation `dest` of `f` by its fate.
fn census(f: &MirFunc, dest: ValueId, w: u64, depth: usize) {
    use compiler::native_mir::alloc_census::{tally, Fate};
    static REPORT: std::sync::Once = std::sync::Once::new();
    REPORT.call_once(|| {
        extern "C" fn report() {
            tally::report();
        }
        unsafe extern "C" {
            fn atexit(f: extern "C" fn()) -> i32;
        }
        // SAFETY: registers a plain function.
        unsafe { atexit(report) };
    });
    let fate = fate_of(f, dest);
    tally::add(fate);
    if fate == Fate::Escapes || fate == Fate::Call {
        why(f, dest, "made, then");
    }
    if fate == Fate::Returned {
        CENSUS_LIVE.with(|l| l.borrow_mut().insert(w, depth));
    }
}

thread_local! {
    /// Returned objects of `COIL_ALLOC_CENSUS` on their way up: address to
    /// the depth of the frame that made them.
    static CENSUS_LIVE: std::cell::RefCell<std::collections::HashMap<u64, usize>> = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn fate_of(f: &MirFunc, dest: ValueId) -> compiler::native_mir::alloc_census::Fate {
    use compiler::native_mir::alloc_census::{fates, Fate};
    use std::collections::HashMap;
    thread_local! {
        static FATES: std::cell::RefCell<HashMap<usize, rustc_hash::FxHashMap<ValueId, Fate>>> = std::cell::RefCell::new(HashMap::new());
    }
    FATES.with(|c| {
        let mut c = c.borrow_mut();
        let m = c.entry(std::ptr::from_ref(f) as usize).or_insert_with(|| fates(f));
        m.get(&dest).copied().unwrap_or(Fate::Escapes)
    })
}

fn why(f: &MirFunc, dest: ValueId, how: &str) {
    use compiler::native_mir::alloc_census::{tally, WHY};
    if std::env::var_os("COIL_ALLOC_CENSUS_WHY").is_none() {
        return;
    }
    let w = WHY.with(|w| w.borrow().get(&(f.name.clone(), dest)).cloned()).unwrap_or_else(|| "?".into());
    tally::add_why(&format!("{how} {w}"));
}

/// `COIL_ALLOC_CENSUS`: a body returned `w` to the call `dest` of `caller`
/// at frame depth `depth`.
fn census_return(caller: &MirFunc, dest: ValueId, w: u64, depth: usize) {
    use compiler::native_mir::alloc_census::{tally, Fate};
    CENSUS_LIVE.with(|l| {
        let mut l = l.borrow_mut();
        let Some(&made) = l.get(&w) else { return };
        if made <= depth {
            // An address reused by another object.
            l.remove(&w);
            return;
        }
        let fate = fate_of(caller, dest);
        if fate != Fate::Returned {
            l.remove(&w);
            tally::add_up(fate, made - depth);
            if fate == Fate::Escapes {
                why(caller, dest, "returned, then");
            }
        }
    });
}

/// The runtime reads a bool word's low byte: `== 1` is true.
fn as_bool(w: u64) -> u64 {
    u64::from(w & 0xff == 1)
}

/// Open a frame of `body` at its entry. `false` when the stack is full.
/// [`push`] `body` with its parameters `words`.
fn push_with(act: &mut Activation, body: &Body, words: &[u64]) -> bool {
    if !push(act, body, std::ptr::null_mut()) {
        return false;
    }
    let f = &body.mir;
    let base = act.frames.last().expect("the frame just pushed").base;
    for (&p, &w) in f.params.iter().zip(words) {
        let w = if ty_of(f, p) == MirTy::Bool { as_bool(w) } else { w };
        // SAFETY: `push` sized the register file for the frame.
        unsafe { *act.regs.as_mut_ptr().add(base + reg(p)) = w };
    }
    true
}

fn push(act: &mut Activation, body: &Body, homes: *mut u64) -> bool {
    let f = &body.mir;
    let base = act.regs.len();
    let words = f.types.len() + if homes.is_null() { f.homes.len() } else { 0 };
    if base + words > MAX_WORDS {
        return false;
    }
    // Zeroed: homes start disarmed, and a word no path defined reads `0`.
    act.resize_regs(base + words);
    let exec = body.exec();
    act.frames.push(Frame {
        body, base, block: exec.entry, ip: AT_BLOCK_START, homes,
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        applied: None,
        parked_apply: None,
    });
    true
}

/// A word's kinds for an object's packed kinds.
fn packed_kinds(f: &MirFunc, words: &[ValueId]) -> common::PackedKinds {
    // An opaque body's `int` words may be objects: their kinds stay unknown.
    common::pack_word_kinds(words.iter().map(|w| match ty_of(f, *w) {
        MirTy::I64 | MirTy::MaybeObj if f.opaque_words => common::WORD_UNKNOWN,
        t => word_kind(t),
    }))
}

/// `a op b` on ints, as [`common::int_arith`] defines it (and the constant
/// folders fold it): `Err` is the trap.
#[inline(always)]
pub(super) fn ibin(op: MirBinOp, a: i64, b: i64) -> Result<i64, u64> {
    use common::int_arith::{self as ia, IntTrap};
    let r = match op {
        MirBinOp::Add => ia::add(a, b),
        MirBinOp::Sub => ia::sub(a, b),
        MirBinOp::Mul => ia::mul(a, b),
        MirBinOp::Div => ia::div(a, b),
        MirBinOp::Rem => ia::rem(a, b),
        MirBinOp::Shl => ia::shl(a, b),
        MirBinOp::Shr => ia::shr(a, b),
        MirBinOp::Pow => ia::pow(a, b),
        MirBinOp::BitAnd => Ok(a & b),
        MirBinOp::BitOr => Ok(a | b),
        MirBinOp::Xor => Ok(a ^ b),
    };
    r.map_err(|t| match t {
        IntTrap::Overflow => TRAP_OVERFLOW,
        IntTrap::DivByZero => TRAP_DIV_ZERO,
        IntTrap::NegativeExponent => TRAP_NEGATIVE_EXPONENT,
        IntTrap::ShiftOutOfRange => TRAP_SHIFT,
    })
}

#[inline(always)]
fn fbin(op: MirBinOp, a: f64, b: f64) -> f64 {
    match op {
        MirBinOp::Add => a + b,
        MirBinOp::Sub => a - b,
        MirBinOp::Mul => a * b,
        MirBinOp::Div => a / b,
        MirBinOp::Rem => rt::coil_native_fmod(a, b),
        MirBinOp::Pow => rt::coil_native_powf(a, b),
        // Refused by the type of the op: nothing lowers a float bit op.
        _ => f64::NAN,
    }
}

#[inline(always)]
pub(super) fn icmp(op: MirCmpOp, a: i64, b: i64) -> bool {
    match op {
        MirCmpOp::Lt => a < b,
        MirCmpOp::Le => a <= b,
        MirCmpOp::Gt => a > b,
        MirCmpOp::Ge => a >= b,
        MirCmpOp::Eq => a == b,
        MirCmpOp::Ne => a != b,
        MirCmpOp::ULt => (a as u64) < (b as u64),
        MirCmpOp::ULe => (a as u64) <= (b as u64),
        MirCmpOp::UGt => (a as u64) > (b as u64),
        MirCmpOp::UGe => (a as u64) >= (b as u64),
    }
}

#[inline(always)]
fn fcmp(op: MirCmpOp, a: f64, b: f64) -> bool {
    match op {
        MirCmpOp::Lt => a < b,
        MirCmpOp::Le => a <= b,
        MirCmpOp::Gt => a > b,
        MirCmpOp::Ge => a >= b,
        MirCmpOp::Eq => a == b,
        // `!=` is true when unordered.
        MirCmpOp::Ne => a != b,
        // The verifier refuses an unsigned float compare.
        MirCmpOp::ULt | MirCmpOp::ULe | MirCmpOp::UGt | MirCmpOp::UGe => false,
    }
}

/// How the op ended when it left the straight line.
enum Flow {
    Next,
    /// Unwind from here: the `TRAP_*` code.
    Trap(u64),
    /// A frame was pushed: go on in it.
    Entered,
}

/// Unwind every frame of the activation, innermost first, from the top
/// frame's op, with reason `code`. The frames with `defer`s hand their pad
/// over for the runtime to run.
unsafe fn unwind(act: *mut Activation, code: u64) -> u64 {
    // SAFETY: the running activation.
    unsafe {
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        {
            (*act).mixed = None;
            let park = (*(*act).ctx).park != 0 && (*(*act).ctx).parked.is_null()
                && machine::conservative::on();
            for frame in &mut (*act).frames {
                if park {
                    frame.parked_apply = frame.applied.take().or(frame.parked_apply);
                } else {
                    frame.parked_apply = None;
                    frame.applied = None;
                }
            }
        }
        let ctx = (*act).ctx;
        if (*ctx).park != 0 || !(*ctx).parked.is_null() {
            // No unwind: the frames stay, for a resume. Parked in compiled
            // code the top frame called: its state goes with them.
            if (*ctx).park != 0 {
                (*ctx).park_kind = std::mem::take(&mut (*ctx).park);
            }
            if !(*ctx).parked.is_null() {
                let state = std::mem::replace(&mut (*ctx).parked, std::ptr::null_mut());
                let free = (*ctx).park_free.take().expect("a parked call names its engine's hooks");
                (*act).callee = Some(crate::frame::Callee::new(state, free));
            }
            (*ctx).bail = 0;
            (*act).parked = true;
            return 0;
        }
        crate::debug::panicking(act, code);
        let mut code = code;
        while let Some(frame) = (&(*act).frames).last() {
            let body = &*frame.body;
            let site = if frame.ip == AT_BLOCK_START { body.entry_site } else { body.site_at(frame.block, frame.ip) };
            rt::coil_native_unwind(ctx, code, u64::from(site));
            code = TRAP_HELPER;
            if let Some(pad) = &body.pad {
                let f = &body.mir;
                let regs = (*act).regs.as_mut_ptr().add(frame.base);
                let homes = frame_homes(frame, regs, f);
                rt::defer_pad(ctx, pad_entry, std::ptr::from_ref::<Body>(pad) as usize, homes, f.homes.len() as u64);
            }
            let base = frame.base;
            (*act).frames.pop();
            (*act).regs.truncate(base);
        }
        0
    }
}

/// Yield `word`. Under a debugger the generator's frames leave the task's
/// stack meanwhile: a resume may come from another task, or never. The
/// frame's counted homes go with it, for the cycle collector.
unsafe fn yield_word(act: *mut Activation, ctx: *mut NativeCtx, regs: *mut u64, word: u64) -> u64 {
    // SAFETY: the running activation and its context.
    unsafe {
        let top = (&(*act).frames).last().expect("a running frame");
        let body = &*top.body;
        if let Some(mask) = body.exec().counted_homes {
            let f = &body.mir;
            (*ctx).gen_homes = if f.homes.is_empty() { rt::GEN_FRAME_EMPTY } else { frame_homes(top, regs, f) as u64 };
            (*ctx).gen_mask = mask;
        }
        let debug = crate::debug::active();
        if debug {
            crate::debug::leave(act);
        }
        let send = rt::coil_native_yield(ctx, word);
        if debug {
            crate::debug::enter(act);
        }
        send
    }
}

/// Charge one step (a call or a taken back-edge): `false` when the fuel
/// ran out, which [`rt::coil_native_refuel`] may refill.
#[inline(always)]
unsafe fn charge(ctx: *mut NativeCtx) -> bool {
    // SAFETY: a live context; `fuel` points into the runtime that runs it.
    unsafe {
        let fuel = (*ctx).fuel;
        *fuel = (*fuel).wrapping_sub(1);
        *fuel != 0
    }
}

/// Whether another thread cancelled the call (a stop, or a cancelled
/// speculative job): its stack limit is poisoned. Frames cost no thread
/// stack, so the entry's stack check alone would not see it in a loop or a
/// call made inside the activation.
#[inline(always)]
unsafe fn cancelled(ctx: *mut NativeCtx) -> bool {
    // SAFETY: a live context; another thread may store the word.
    unsafe { std::sync::atomic::AtomicU64::from_ptr(&raw mut (*ctx).stack_limit).load(std::sync::atomic::Ordering::Relaxed) == CANCELLED_STACK_LIMIT }
}

/// Run the activation's top frame until the activation ends.
unsafe fn run<const DEBUG: bool>(act: *mut Activation) -> u64 {
    // SAFETY: `act` is the running activation; `Frame::body` a body of the
    // live program. `regs` is re-read after anything that may grow the
    // register file; a collection rewrites words in place.
    unsafe {
        let ctx = (*act).ctx;
        'frame: loop {
            let top = (&(*act).frames).len() - 1;
            let frame: *mut Frame = (&mut (*act).frames).as_mut_ptr().add(top);
            let body = &*(*frame).body;
            let f = &body.mir;
            let exec = body.exec();
            let mut regs = (*act).regs.as_mut_ptr().add((*frame).base);
            let mut block = (*frame).block as usize;
            // Where the frame stood: at its start, or past the call that
            // just returned.
            let mut ip = if (*frame).ip == AT_BLOCK_START {
                if DEBUG {
                    crate::debug::frame_entered(act);
                }
                if !charge(ctx) && !rt::coil_native_refuel(ctx) {
                    return unwind(act, TRAP_BUDGET);
                }
                if cancelled(ctx) {
                    return unwind(act, TRAP_STACK);
                }
                if (*ctx).gc_due != 0 {
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    { (*act).mixed = None; }
                    rt::coil_native_collect(ctx);
                }
                exec.blocks[block].first as usize
            } else if std::mem::take(&mut (*act).rerun) {
                (*frame).ip as usize
            } else {
                (*frame).ip as usize + 1
            };
            // A `may_release` op's poll: a `drop` its release left due runs
            // where the last owner went (#3524, #3536), once the count
            // bookkeeping after the op is done (`defers_release_poll`).
            let mut owed = false;
            loop {
                let blk = &f.blocks[block];
                while let Some(inst) = blk.insts.get(ip) {
                    (*frame).ip = ip as u32;
                    if owed && !inst.defers_release_poll() {
                        owed = false;
                        if !release_poll(act, ctx) {
                            return unwind(act, TRAP_HELPER);
                        }
                        regs = (*act).regs.as_mut_ptr().add((*frame).base);
                    }
                    if DEBUG {
                        crate::debug::before(act, block, ip);
                    }
                    match step(act, ctx, f, body, block, regs, inst) {
                        Flow::Next => {
                            owed |= (*ctx).has_finalizers != 0 && inst.may_release();
                            ip += 1;
                        }
                        Flow::Trap(code) => return unwind(act, code),
                        Flow::Entered => continue 'frame,
                    }
                }
                (*frame).ip = ip as u32;
                if std::mem::take(&mut owed) {
                    if !release_poll(act, ctx) {
                        return unwind(act, TRAP_HELPER);
                    }
                    regs = (*act).regs.as_mut_ptr().add((*frame).base);
                }
                if DEBUG {
                    crate::debug::before(act, block, ip);
                }
                let term = blk.term.as_ref().expect("a checked body");
                let edge = match term {
                    Terminator::Jump { .. } => 0,
                    Terminator::Br { cond, .. } => usize::from(*regs.add(reg(*cond)) == 0),
                    Terminator::JumpIfMatch { scrutinee, tag, payloads, .. } => {
                        let s = *regs.add(reg(*scrutinee));
                        let taken = match ty_of(f, *scrutinee) {
                            // `None` is 0 (tag 0); `Some` any other word (tag 1).
                            MirTy::NicheOpt => (s == 0) == (*tag == 0),
                            // `Err` has the low bit set (tag 1); `Ok` is aligned (tag 0).
                            MirTy::NicheRes => (s & 1 != 0) == (*tag == 1),
                            _ => {
                                // A boxed enum: `tag | payload length << 32`.
                                let tl = rt::coil_native_enum_tag(s);
                                if tl == NOT_AN_ENUM {
                                    return unwind(act, TRAP_HELPER);
                                }
                                let hit = tl & 0xffff_ffff == u64::from(*tag);
                                if hit && tl >> 32 != payloads.len() as u64 {
                                    return unwind(act, TRAP_HELPER);
                                }
                                hit
                            }
                        };
                        if taken {
                            for (i, p) in payloads.iter().enumerate() {
                                let Some(w) = payload(ctx, f, *scrutinee, s, i as u32) else {
                                    return unwind(act, TRAP_HELPER);
                                };
                                set_word(f, regs, *p, w);
                            }
                        }
                        usize::from(!taken)
                    }
                    Terminator::Return { lo, hi, more } => {
                        let lo = lo.map_or(0, |v| *regs.add(reg(v)));
                        let hi = hi.map(|v| *regs.add(reg(v)));
                        // Words 3.. of a wide return (at most `MAX_CALL_RET_MORE`).
                        let mut words = [0u64; compiler::native_mir::MAX_CALL_RET_MORE];
                        for (w, v) in words.iter_mut().zip(more) {
                            *w = *regs.add(reg(*v));
                        }
                        // A `drop` this body's last owners left due runs
                        // before it returns, at the end of its scope (#3209).
                        if (*ctx).gc_due != 0 {
                            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                            { (*act).mixed = None; }
                            (*frame).ip = AT_BLOCK_START;
                            rt::coil_native_collect(ctx);
                        }
                        let frame = (&(*act).frames).last().expect("the returning frame");
                        let base = frame.base;
                        (&mut (*act).frames).pop();
                        (*act).regs.truncate(base);
                        let Some(caller) = (&(*act).frames).last() else {
                            if let Some(h) = hi {
                                (*ctx).ret_hi = h;
                            }
                            return lo;
                        };
                        // The caller stands at its `Call`.
                        let cf = &(*caller.body).mir;
                        let at = (*act).regs.as_mut_ptr().add(caller.base);
                        match &cf.blocks[caller.block as usize].insts[caller.ip as usize] {
                            MirInst::Call { dest, dest_hi, dest_more, .. } => {
                                *at.add(reg(*dest)) = lo;
                                if compiler::native_mir::alloc_census::tally::on() {
                                    census_return(cf, *dest, lo, (&(*act).frames).len());
                                }
                                if let Some(d) = dest_hi {
                                    *at.add(reg(*d)) = hi.unwrap_or(0);
                                }
                                for (d, w) in dest_more.iter().zip(words) {
                                    *at.add(reg(*d)) = w;
                                }
                            }
                            // A two-word call's callee gave its one word:
                            // `unpair` reads the two from it, and returns
                            // here.
                            MirInst::CallIndirect { pair: Some((_, unpair)), .. } if hi.is_none() => {
                                let Some(un) = program(&*caller.body).body_at(*unpair) else {
                                    return unwind(act, TRAP_HELPER);
                                };
                                if !push_with(&mut *act, un, &[lo]) {
                                    rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(un.entry_site));
                                    return unwind(act, TRAP_HELPER);
                                }
                            }
                            MirInst::CallIndirect { dest, pair, .. } => {
                                set_word(cf, at, *dest, lo);
                                if let Some((h, _)) = pair {
                                    set_word(cf, at, *h, hi.unwrap_or(0));
                                }
                            }
                            _ => {}
                        }
                        continue 'frame;
                    }
                    Terminator::Unreachable => return unwind(act, TRAP_HELPER),
                };
                let Some(e) = &exec.blocks[block].edges[edge] else {
                    return unwind(act, TRAP_HELPER);
                };
                if e.back {
                    if !charge(ctx) && !rt::coil_native_refuel(ctx) {
                        return unwind(act, TRAP_BUDGET);
                    }
                    if cancelled(ctx) {
                        return unwind(act, TRAP_STACK);
                    }
                }
                match e.moves.as_slice() {
                    [] => {}
                    [(d, s)] => *regs.add(*d as usize) = *regs.add(*s as usize),
                    moves => {
                        // Read every source first: one φ may read another
                        // φ of the block.
                        let scratch = &mut (*act).scratch;
                        scratch.clear();
                        scratch.extend(moves.iter().map(|&(_, s)| *regs.add(s as usize)));
                        for (&(d, _), &w) in moves.iter().zip(scratch.iter()) {
                            *regs.add(d as usize) = w;
                        }
                    }
                }
                block = e.to as usize;
                (*frame).block = block as u32;
                let to = &exec.blocks[block];
                ip = to.first as usize;
                if to.header && (*ctx).gc_due != 0 {
                    (*frame).ip = AT_BLOCK_START;
                    // Every edge move has committed. All call results
                    // are in registers, and no host argv is outstanding.
                    // Copy even the parallel-move scratch before polling.
                    // Both the first incoming edge and later back edges
                    // poll here, after the identical move commit. Each
                    // consumes its own generation even on a runnable wait.
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    if let Some(mut ticket) = (*act).mixed.take()
                        && !DEBUG && machine::conservative::on()
                        && let Some((main, words, Some(depth))) = ticket.snapshot(&*act, body, &*ctx, true)
                    {
                        let ((), lease) = machine::conservative::wasi::publish_resolved(
                            ctx, main, &words, depth, ticket.wait_lease, Some(&(*act).scratch),
                            || rt::coil_native_collect(ctx),
                        );
                        if let Some(lease) = lease && (*ctx).bail == 0 && (*ctx).park == 0 && ticket.renew(lease) {
                            (*act).mixed = Some(ticket);
                        }
                        regs = (*act).regs.as_mut_ptr().add((*frame).base);
                        continue;
                    }
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    let _header = if e.back && !DEBUG && machine::conservative::on()
                        && (*ctx).has_finalizers == 0
                    {
                        use machine::conservative::wasi::{Pressure, header};
                        let trigger = if (*act).complete_frames(&*ctx, body) {
                            Some(Pressure::Interpreter)
                        } else if (*act).applied_frames(&*ctx, body) && (*act).transparent_apply() {
                            Some(Pressure::Applied)
                        } else {
                            None
                        };
                        trigger.and_then(|poll| header(ctx, (*ctx).entry_data as usize,
                            &(*act).regs, &(*act).scratch, (*act).frames.len(), poll))
                    } else {
                        None
                    };
                    rt::coil_native_collect(ctx);
                    regs = (*act).regs.as_mut_ptr().add((*frame).base);
                }
            }
        }
    }
}

/// A word as a value of `v`'s type: a `bool` is its low byte.
#[inline(always)]
unsafe fn set_word(f: &MirFunc, regs: *mut u64, v: ValueId, w: u64) {
    let w = if ty_of(f, v) == MirTy::Bool { as_bool(w) } else { w };
    // SAFETY: `v` is a register of the frame.
    unsafe { *regs.add(reg(v)) = w };
}

/// Payload word `index` of the matched `scrutinee` (word `s`): a niche
/// word is its own payload; a boxed enum's comes from its object. `None`:
/// the helper bailed.
#[inline(always)]
unsafe fn payload(ctx: *mut NativeCtx, f: &MirFunc, scrutinee: ValueId, s: u64, index: u32) -> Option<u64> {
    if matches!(ty_of(f, scrutinee), MirTy::NicheOpt | MirTy::NicheRes) {
        return Some(s);
    }
    // SAFETY: `ctx` is live and `s` a heap word.
    unsafe {
        let w = rt::coil_native_product_load(ctx, s, u64::from(index));
        ((*ctx).bail == 0).then_some(w)
    }
}

// A resume or an explicit collect in a single fully resident frame.
// The running interpreter keeps the vectors linked until the host
// returns. Never lend a partial window or infer a caller from its size.
#[cfg(not(target_family = "wasm"))]
unsafe fn active_call(act: *mut Activation, ctx: *mut NativeCtx, body: &Body, resume: Option<u64>, call: impl FnOnce() -> u64) -> u64 {
    if !rt::parks() || !machine::conservative::on()
        || !unsafe { (*ctx).heap.as_ref() }.is_some_and(|h| h.memory() == common::MemoryStrategy::MarkSweep)
    {
        return call();
    }
    // SAFETY: step owns this linked activation at the current instruction.
    let (a, c) = unsafe { (&*act, &*ctx) };
    let f = &body.mir;
    let [frame] = a.frames.as_slice() else { return call() };
    if !std::ptr::eq(frame.body, body) || frame.body as u64 != c.entry_data || a.ctx != ctx
        || frame.base != 0 || !frame.homes.is_null() || frame.parked_apply.is_some()
        || f.home_base.is_some() || f.opaque_words || body.native.is_some() || body.refused || body.is_drop
        || f.types.len().checked_add(f.homes.len()) != Some(a.regs.len())
        || a.site_record[0] != 0 || c.calls != a.site_record.as_ptr() as u64
        || a.parked || a.rerun || a.rerun_op || a.callee.is_some() || a.send.is_some()
        || !a.locals.is_empty() || crate::debug::active() || c.bail != 0 || c.park != 0
        || !c.parked.is_null() || !c.resume.is_null() || c.gen_homes != 0 || c.gen_mask != 0
        || !unsafe { c.pads.as_ref() }.is_some_and(Vec::is_empty)
    {
        return call();
    }
    let Some(words) = a.regs.len().checked_add(a.scratch.len()) else { return call() };
    // SAFETY: the entire inline home range and scratch are registered.
    // No execution can modify this frame during its synchronous call.
    unsafe { machine::conservative::with_active_mir(ctx, [&raw const a.regs, &raw const a.scratch], words, resume, call) }
}

/// One op, not a terminator.
#[inline(always)]
unsafe fn step(act: *mut Activation, ctx: *mut NativeCtx, f: &MirFunc, body: &Body, block: usize, regs: *mut u64, inst: &MirInst) -> Flow {
    // SAFETY: every value an op names is a register of the frame `regs` is.
    unsafe {
        macro_rules! get {
            ($v:expr) => {
                *regs.add(reg($v))
            };
        }
        macro_rules! set {
            ($v:expr, $w:expr) => {
                *regs.add(reg($v)) = $w
            };
        }
        // The bail flag a helper may have set.
        macro_rules! check {
            () => {
                if (*ctx).bail != 0 {
                    return Flow::Trap(TRAP_HELPER);
                }
            };
        }
        // `$vs`' words in the scratch buffer.
        macro_rules! words {
            ($vs:expr) => {{
                let s = &mut (*act).scratch;
                s.clear();
                s.extend($vs.iter().map(|v| get!(*v)));
                s.as_ptr()
            }};
        }
        match inst {
            MirInst::Const { dest, c } => {
                set!(*dest, match *c {
                    MirConst::I64(v) => v as u64,
                    MirConst::F64(bits) => bits,
                    MirConst::Bool(v) => u64::from(v),
                });
            }
            MirInst::Bin { dest, op, ty, lhs, rhs } => {
                let (a, b) = (get!(*lhs), get!(*rhs));
                if *ty == MirTy::F64 {
                    set!(*dest, fbin(*op, f64::from_bits(a), f64::from_bits(b)).to_bits());
                } else {
                    match ibin(*op, a as i64, b as i64) {
                        Ok(x) => set!(*dest, x as u64),
                        Err(trap) => return Flow::Trap(trap),
                    }
                }
            }
            MirInst::Cmp { dest, op, ty, lhs, rhs } => {
                let (a, b) = (get!(*lhs), get!(*rhs));
                let t = if *ty == MirTy::F64 { fcmp(*op, f64::from_bits(a), f64::from_bits(b)) } else { icmp(*op, a as i64, b as i64) };
                set!(*dest, u64::from(t));
            }
            MirInst::Select { dest, cond, then, els, .. } => {
                let w = if get!(*cond) != 0 { get!(*then) } else { get!(*els) };
                set!(*dest, w);
            }
            MirInst::Unary { dest, op, src } => {
                let a = get!(*src);
                let x = match (op, ty_of(f, *src)) {
                    (MirUnaryOp::Neg, MirTy::F64) => (-f64::from_bits(a)).to_bits(),
                    (MirUnaryOp::Neg, _) => {
                        if a as i64 == i64::MIN {
                            return Flow::Trap(TRAP_OVERFLOW);
                        }
                        (a as i64).wrapping_neg() as u64
                    }
                    (MirUnaryOp::Not, _) => u64::from(a == 0),
                };
                set!(*dest, x);
            }
            MirInst::Cast { dest, kind, src, .. } => {
                let a = get!(*src);
                set!(*dest, match kind {
                    MirCastKind::IntToFloat => (a as i64 as f64).to_bits(),
                    // Rust `as`: saturating, NaN is 0, as the runtime.
                    MirCastKind::FloatToInt => f64::from_bits(a) as i64 as u64,
                    MirCastKind::Word => a,
                    MirCastKind::RoundF32 => f64::from(f64::from_bits(a) as f32).to_bits(),
                });
            }
            MirInst::Phi { .. } => {}
            MirInst::CodePtr { dest, target } => {
                let Some(callee) = program(body).body_at(*target).filter(|b| b.pc != u32::MAX) else {
                    return Flow::Trap(TRAP_HELPER);
                };
                set!(*dest, u64::from(callee.pc));
            }
            MirInst::HomeLoad { dest, home } => {
                let top = (&(*act).frames).last().expect("a running frame");
                let w = *frame_homes(top, regs, f).add(usize::from(*home));
                set_word(f, regs, *dest, w);
            }
            MirInst::HomeStore { dest, home, value } => {
                let top = (&(*act).frames).last().expect("a running frame");
                *frame_homes(top, regs, f).add(usize::from(*home)) = get!(*value);
                set!(*dest, 0);
            }
            MirInst::KeepAlive { dest, .. } | MirInst::ClearWord { dest, .. } => set!(*dest, 0),
            MirInst::Probe { dest, id } => {
                rt::coil_native_probe(ctx, u64::from(*id));
                set!(*dest, 0);
            }
            MirInst::Call { dest, dest_hi, dest_more, target, args } => {
                let Some(callee) = program(body).body_at(*target) else {
                    return Flow::Trap(TRAP_HELPER);
                };
                // A `drop` called as a method: claim its finalizer first, and
                // skip the call when it ran.
                if callee.is_drop && args.len() == 1 && callee.pc != u32::MAX && rt::coil_native_claim(ctx, u64::from(callee.pc), get!(args[0])) == 0 {
                    set!(*dest, 0);
                    for h in dest_hi.iter().chain(dest_more) {
                        set!(*h, 0);
                    }
                    return Flow::Next;
                }
                let cf = &callee.mir;
                let mut buf = [0u64; 16];
                let many: Vec<u64>;
                let n = args.len().min(cf.params.len());
                let held: &[u64] = if n <= 16 {
                    for (w, a) in buf.iter_mut().zip(&args[..n]) {
                        *w = get!(*a);
                    }
                    &buf[..n]
                } else {
                    many = args[..n].iter().map(|a| get!(*a)).collect();
                    &many
                };
                // A body with compiled code runs there, nested.
                if let Some(entry) = callee.native
                && native_ok()
            {
                    let mut words = held.to_vec();
                    words.resize(cf.params.len().max(words.len()), 0);
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    let offer = if !args.is_empty() && args.len() == cf.params.len() && dest_hi.is_none() && dest_more.is_empty()
                        && machine::conservative::on()
                    {
                        crate::wasi_chain::lend(&*act, body, callee, &words)
                    } else {
                        None
                    };
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    let ancestor = if offer.is_none() && !args.is_empty() && args.len() == cf.params.len()
                        && dest_more.is_empty() && machine::conservative::on()
                    {
                        crate::wasi_chain::lend_ancestor(&*act, body, callee, &words)
                    } else { None };
                    let saved = (*ctx).entry_data;
                    (*ctx).entry_data = 0;
                    let lo = entry(ctx, words.as_ptr());
                    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                    drop((ancestor, offer));
                    (*ctx).entry_data = saved;
                    if (*ctx).bail != 0 {
                        return Flow::Trap(TRAP_HELPER);
                    }
                    set_word(f, regs, *dest, lo);
                    if let Some(h) = dest_hi {
                        set_word(f, regs, *h, (*ctx).ret_hi);
                    }
                    // Wide results never reach here: wasm code refuses them.
                    for d in dest_more {
                        set!(*d, 0);
                    }
                    return Flow::Next;
                }
                // A tail call takes the frame: a deep
                // tail recursion runs in one frame.
                let top = (&(*act).frames).last().expect("a running frame");
                let last = top.ip as usize + 1 == f.blocks[block].insts.len();
                if last && body.exec().blocks[block].tail && top.homes.is_null() && body.pad.is_none() {
                    let base = top.base;
                    (&mut (*act).frames).pop();
                    (*act).regs.truncate(base);
                }
                if !push(&mut *act, callee, std::ptr::null_mut()) {
                    // No site of its own: the caller's call names the frame.
                    rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(callee.entry_site));
                    return Flow::Trap(TRAP_HELPER);
                }
                let at = (&(*act).frames).last().expect("the frame just pushed").base;
                let new = (*act).regs.as_mut_ptr().add(at);
                for (&p, &w) in cf.params.iter().zip(held) {
                    *new.add(reg(p)) = w;
                }
                return Flow::Entered;
            }
            MirInst::CallIndirect { dest, callee, args, dicts, pair } => {
                let c = get!(*callee);
                // A two-word result: `unpair` on the one word a callee
                // without a two-word twin gives, returning to this call.
                let unpair = |act: *mut Activation, w: u64, unpair: compiler::native_mir::Label| {
                    let Some(un) = program(body).body_at(unpair) else {
                        return Flow::Trap(TRAP_HELPER);
                    };
                    if !push_with(&mut *act, un, &[w]) {
                        rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(un.entry_site));
                        return Flow::Trap(TRAP_HELPER);
                    }
                    Flow::Entered
                };
                // A body runs as a frame of this activation: nothing of the
                // host stands between it and its caller, so it may park.
                match rt::apply_value(ctx, c, words!(args), args.len() as u64, u64::from(*dicts)) {
                    Applied::Value(w) => {
                        if let Some((_, un)) = pair {
                            return unpair(act, w, *un);
                        }
                        set_word(f, regs_now(act), *dest, w);
                        return Flow::Next;
                    }
                    Applied::Call { pc, args } => {
                        let found = program(body).body_at_pc(pc);
                        // The callee's two-word twin returns both words.
                        let twin = pair.and(found).and_then(|b| b.mir.pair_twin).and_then(|t| program(body).body_at(t));
                        // A call of fewer words than the body reads (a wrong
                        // word in a dictionary slot) goes to the driver,
                        // which refuses it as native code does.
                        if let Some(callee) = twin.or(found).filter(|b| args.len() >= b.reads as usize) {
                            if !push(&mut *act, callee, std::ptr::null_mut()) {
                                rt::coil_native_unwind(ctx, TRAP_STACK, u64::from(callee.entry_site));
                                return Flow::Trap(TRAP_HELPER);
                            }
                            let cf = &callee.mir;
                            let at = (&(*act).frames).last().expect("the frame just pushed").base;
                            let new = (*act).regs.as_mut_ptr().add(at);
                            for (i, &p) in cf.params.iter().enumerate() {
                                let w = args.get(i).map_or(0, |v| v.bits());
                                *new.add(reg(p)) = if ty_of(cf, p) == MirTy::Bool { as_bool(w) } else { w };
                            }
                            // apply_value resolved the closure without a driver
                            // continuation. Every argument (including captures)
                            // is now in the activation. Bind the edge to this
                            // child until pop, replacement or unwind.
                            if pair.is_none() && *dicts == 0 && args.len() == cf.params.len()
                                && !callee.is_drop && cf.home_base.is_none()
                                && cf.ret_hi_ty.is_none() && cf.ret_more_tys.is_empty()
                            {
                                let (child, callers) = (*act).frames.split_last_mut().unwrap();
                                let parent = callers.last().unwrap();
                                let edge = Some((pc, parent.block, parent.ip));
                                #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                                { child.applied = edge; }
                                #[cfg(not(all(target_arch = "wasm32", target_family = "wasm")))]
                                { child.parked_apply = edge; }
                            }
                            return Flow::Entered;
                        }
                    }
                    Applied::Other => {}
                }
                let w = rt::coil_native_call_value(ctx, c, words!(args), args.len() as u64, u64::from(*dicts));
                check!();
                if let Some((_, un)) = pair {
                    return unpair(act, w, *un);
                }
                set_word(f, regs_now(act), *dest, w);
            }
            MirInst::ResumeCoro { dest, handle, send } => {
                let (s, has) = send.map_or((0, 0), |s| (get!(s), 1));
                let h = get!(*handle);
                let invoke = || rt::coil_native_resume(ctx, h, s, has);
                #[cfg(not(target_family = "wasm"))]
                let w = if send.is_none() { active_call(act, ctx, body, Some(h), invoke) } else { invoke() };
                #[cfg(target_family = "wasm")]
                let w = invoke();
                check!();
                set_word(f, regs_now(act), *dest, w);
            }
            MirInst::DoneCoro { dest, handle } => {
                let w = rt::coil_native_coro_done(ctx, get!(*handle));
                set_word(f, regs, *dest, w);
            }
            // The context's yield area, as native code uses it.
            MirInst::YieldWord { dest, idx, value } => {
                (*ctx).yield_more[usize::from(*idx) - 1] = get!(*value);
                set_word(f, regs, *dest, 0);
            }
            MirInst::ResumeWord { dest, idx } => {
                let w = std::mem::take(&mut (*ctx).yield_more[usize::from(*idx) - 1]);
                set_word(f, regs, *dest, w);
            }
            MirInst::Yield { dest, value, from: true, receive, .. } => {
                // `yield from h`: resume `h` (sending what this generator's
                // resumer sent) and yield what it yields until it is done.
                let mut send = (*act).send.take();
                let result = loop {
                    let h = get!(*value);
                    let invoke = || rt::coil_native_resume(ctx, h, send.unwrap_or_default(), u64::from(send.is_some()));
                    #[cfg(not(target_family = "wasm"))]
                    let w = if send.is_none() { active_call(act, ctx, body, Some(h), invoke) } else { invoke() };
                    #[cfg(target_family = "wasm")]
                    let w = invoke();
                    check!();
                    if rt::coil_native_coro_done(ctx, get!(*value)) != 0 {
                        break w;
                    }
                    (*act).rerun_op = rt::parks();
                    let reply = yield_word(act, ctx, regs, w);
                    send = ((*ctx).ret_hi == 0).then_some(reply);
                    // A close unwinds from the yield.
                    check!();
                };
                set_word(f, regs, *dest, if *receive { result } else { 0 });
            }
            MirInst::Yield { dest, value, missing, .. } => {
                let w = yield_word(act, ctx, regs, get!(*value));
                check!();
                if let Some(flag) = missing { set_word(f, regs, *flag, (*ctx).ret_hi); }
                set_word(f, regs, *dest, w);
            }
            MirInst::ByteScan { .. } | MirInst::VecLoop { .. } => {
                let Some(op) = vector_op(inst) else { return Flow::Trap(TRAP_HELPER) };
                let mut frame = vec![0u64; op.inputs.len() + 2];
                frame[0] = op.start.map_or(0, |v| get!(v));
                for (i, v) in op.inputs.iter().enumerate() {
                    frame[i + 2] = get!(*v);
                }
                let (lo, hi) = match inst {
                    MirInst::ByteScan { from, bound, .. } => (*from, *bound),
                    MirInst::VecLoop { from, to, .. } => (*from, *to),
                    _ => unreachable!(),
                };
                let w = rt::coil_native_vector(ctx, op.kind, u64::from(op.flags), op.body.as_ptr(), op.body.len() as u64, frame.as_mut_ptr(), frame.len() as u64, get!(lo), get!(hi));
                check!();
                match inst {
                    MirInst::ByteScan { dest, .. } => set!(*dest, w),
                    MirInst::VecLoop { dest, pos, stop, .. } => {
                        set!(*dest, frame[0]);
                        if let Some(p) = pos {
                            set!(*p, frame[1]);
                        }
                        if let Some(s) = stop {
                            set!(*s, w);
                        }
                    }
                    _ => unreachable!(),
                }
            }
            MirInst::Ffi { dest, op, operand, args } => {
                let w = rt::coil_native_ffi(ctx, u64::from(op.code()), u64::from(*operand), words!(args), args.len() as u64);
                check!();
                set!(*dest, w);
            }
            MirInst::ExternCall { dest, sig, args } => {
                // A call through a C function pointer (#3272) has no
                // library: the runtime calls its signature at the address.
                let at = sig.symbol.is_empty();
                let operand = (args.len() as u64 - 3) | if sig.variadic.is_some() { 1 << 16 } else { 0 } | if at { common::FFI_CALL_AT } else { 0 };
                let s = &mut (*act).scratch;
                s.clear();
                if at {
                    s.push(0);
                    s.extend(args.iter().skip(2).map(|v| get!(*v)));
                    s.extend(sig.params.iter().chain([&sig.ret]).map(|&t| u64::from(t)));
                } else {
                    // Library and function id, then the arguments: the
                    // address is for native code.
                    s.extend(args.iter().take(2).chain(args.iter().skip(3)).map(|v| get!(*v)));
                    s.extend(sig.variadic.iter().flatten().map(|&t| u64::from(t)));
                }
                let w = rt::coil_native_ffi(ctx, u64::from(common::FFI_OP_CALL), operand, s.as_ptr(), s.len() as u64);
                check!();
                set_word(f, regs, *dest, w);
            }
            MirInst::Index { dest, array, index, .. } => {
                let w = rt::coil_native_index(ctx, get!(*array), get!(*index) as i64);
                check!();
                set_word(f, regs, *dest, w);
            }
            MirInst::ArrayLen { dest, array } => set!(*dest, rt::coil_native_len(get!(*array))),
            MirInst::ProductLoad { dest, object, slot } => {
                let w = rt::coil_native_product_load(ctx, get!(*object), u64::from(*slot));
                check!();
                set_word(f, regs, *dest, w);
            }
            MirInst::StoreIndex { dest, array, index, value, owned, .. } => {
                let v = get!(*value);
                rt::coil_native_store_index(ctx, get!(*array), get!(*index) as i64, v);
                check!();
                // The array took its own owner of the word: the frame's goes
                // (of the name it counted).
                if let Some(o) = owned {
                    rt::coil_native_rc(ctx, get!(*o), 1);
                }
                set!(*dest, v);
            }
            MirInst::HeapFieldStore { dest, object, value, index, owned, .. } => {
                let v = get!(*value);
                let w = rt::coil_native_set_field(ctx, get!(*object), u64::from(*index), v);
                check!();
                if let Some(o) = owned {
                    rt::coil_native_rc(ctx, get!(*o), 1);
                }
                set!(*dest, w);
            }
            MirInst::Alloc { dest, kind, elems, kinds } | MirInst::AllocAt { dest, kind, elems, kinds, .. } => {
                if let MirInst::AllocAt { slot: Some(slot), .. } = inst {
                    rt::coil_native_offer_slot(ctx, get!(*slot));
                }
                let pc_of = |t| program(body).body_at(t).map(|b| b.pc).filter(|&pc| pc != u32::MAX);
                let Ok(AllocCall { code, n, extra, last }) = alloc_call(*kind, elems.len(), *kinds, || packed_kinds(f, elems), pc_of) else {
                    return Flow::Trap(TRAP_HELPER);
                };
                let s = &mut (*act).scratch;
                s.clear();
                s.extend(elems.iter().map(|v| get!(*v)));
                s.extend(last);
                let w = rt::coil_native_alloc(ctx, code, s.as_ptr(), n, extra);
                check!();
                if compiler::native_mir::alloc_census::tally::on() {
                    census(f, *dest, w, (&(*act).frames).len());
                }
                // The allocation counted each word: an owned one gives the
                // frame's owner back.
                if let MirInst::AllocAt { owned, .. } = inst {
                    for (i, e) in elems.iter().enumerate() {
                        if i < 32 && owned & (1 << i) != 0 {
                            rt::coil_native_rc(ctx, get!(*e), 1);
                        }
                    }
                }
                set!(*dest, w);
            }
            MirInst::ArrayPush { dest, array, value, owned } => {
                let v = get!(*value);
                let w = rt::coil_native_array_push(ctx, get!(*array), v);
                check!();
                // The array took its own owner of the word: the frame's,
                // which the push was handed, goes.
                if let Some(o) = owned {
                    rt::coil_native_rc(ctx, get!(*o), 1);
                }
                set!(*dest, w);
            }
            MirInst::LaneIndex { dest, dest_hi, dest_more, array, index, shape } if !dest_more.is_empty() => {
                // A wide element: its words through a buffer.
                let mut buf = [0u64; common::PACKED_KIND_WORDS + 3];
                let k = rt::wide_lane_k(2 + dest_more.len(), shape.tag_mask, shape.payload_mask, shape.unit_mask, &mut buf, 0);
                rt::coil_native_lane_index_wide(ctx, get!(*array), get!(*index) as i64, k, buf.as_mut_ptr());
                check!();
                for (d, w) in [*dest, *dest_hi].iter().chain(dest_more).zip(buf) {
                    set_word(f, regs, *d, w);
                }
            }
            MirInst::LaneIndex { dest, dest_hi, array, index, .. } => {
                let w = rt::coil_native_lane_index(ctx, get!(*array), get!(*index) as i64);
                check!();
                set_word(f, regs, *dest, w);
                set_word(f, regs, *dest_hi, (*ctx).ret_hi);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, more, shape } if !more.is_empty() => {
                let mut buf = [0u64; common::PACKED_KIND_WORDS + 3];
                for (b, v) in buf.iter_mut().zip([*lo, *hi].iter().chain(more)) {
                    *b = get!(*v);
                }
                let k = rt::wide_lane_k(2 + more.len(), shape.tag_mask, shape.payload_mask, shape.unit_mask, &mut buf, 2 + more.len());
                rt::coil_native_lane_store_wide(ctx, get!(*array), get!(*index) as i64, buf.as_ptr(), k);
                check!();
                set!(*dest, 1);
            }
            MirInst::LaneStore { dest, array, index, lo, hi, shape, .. } => {
                rt::coil_native_lane_store(ctx, get!(*array), get!(*index) as i64, get!(*lo), get!(*hi), shape.tag_mask, shape.payload_mask, shape.unit_mask);
                check!();
                set!(*dest, 1);
            }
            MirInst::LanePush { dest, array, lo, hi, more, shape } if !more.is_empty() => {
                let mut buf = [0u64; common::PACKED_KIND_WORDS + 3];
                for (b, v) in buf.iter_mut().zip([*lo, *hi].iter().chain(more)) {
                    *b = get!(*v);
                }
                let k = rt::wide_lane_k(2 + more.len(), shape.tag_mask, shape.payload_mask, shape.unit_mask, &mut buf, 2 + more.len());
                let w = rt::coil_native_lane_push_wide(ctx, get!(*array), buf.as_ptr(), k);
                check!();
                set!(*dest, w);
            }
            MirInst::LanePush { dest, array, lo, hi, shape, .. } => {
                let w = rt::coil_native_lane_push(ctx, get!(*array), get!(*lo), get!(*hi), shape.tag_mask, shape.payload_mask, shape.unit_mask);
                check!();
                set!(*dest, w);
            }
            MirInst::LanesToWords { dest, array, shape } => {
                let w = rt::coil_native_lanes_to_words(ctx, get!(*array), shape.tag_mask, shape.payload_mask, shape.unit_mask);
                check!();
                set!(*dest, w);
            }
            MirInst::String { dest, idx } => {
                let w = rt::coil_native_string(ctx, u64::from(*idx));
                check!();
                set!(*dest, w);
            }
            // A pad's end: the unwind goes on once the pad returns.
            MirInst::HostInvoke { dest, native_id, .. } if *native_id == common::UNWIND_RESUME_ID => set!(*dest, 0),
            MirInst::HostInvoke { dest, dest_hi, native_id, layout, args } => {
                let argv = words!(args);
                let invoke = || rt::coil_native_host(ctx, u64::from(*native_id), u64::from(*layout), argv, args.len() as u64);
                #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                let collecting = args.is_empty() && machine::conservative::on()
                    && common::host_native_id(common::GC_COLLECT_NATIVE) == Some(usize::from(*native_id));
                #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
                let w = if collecting && let Some(mut ticket) = (*act).mixed.take() {
                    if let Some((main, words, depth)) = ticket.snapshot(&*act, body, &*ctx, false) {
                        if let Some(depth) = depth {
                            let (w, lease) = machine::conservative::wasi::publish_resolved(
                                ctx, main, &words, depth, ticket.wait_lease, None, invoke,
                            );
                            if let Some(lease) = lease && (*ctx).bail == 0 && (*ctx).park == 0 && ticket.renew(lease) {
                                (*act).mixed = Some(ticket);
                            }
                            w
                        } else {
                            machine::conservative::wasi::publish_mixed(ctx, main, &words, invoke)
                        }
                    } else {
                        invoke()
                    }
                } else if collecting && (*act).scratch.is_empty() && (*act).complete_frames(&*ctx, body) {
                    if (*act).frames.len() > 1 && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                        eprintln!("coil roots: wasi interp chain frames={} words={}", (*act).frames.len(), (*act).regs.len());
                    }
                    // SAFETY: the activation owns all registers and homes.
                    // No arguments or external pads. Pair results have been
                    // stored in regs. The driver verifies the outer entry.
                    machine::conservative::wasi::publish_interpreted(ctx, (*ctx).entry_data as usize, &(*act).regs, (*act).frames.len(), invoke)
                } else if collecting && (*act).scratch.is_empty() && (*ctx).has_finalizers == 0
                    && (*act).applied_frames(&*ctx, body)
                {
                    if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                        eprintln!("coil roots: wasi interp apply frames={} words={}", (*act).frames.len(), (*act).regs.len());
                    }
                    // The active depth is not a parked census. Only the
                    // separately validated task/generator pair can use it.
                    if (*act).transparent_apply() {
                        machine::conservative::wasi::publish_applied(ctx, (*ctx).entry_data as usize,
                            &(*act).regs, (*act).frames.len(), invoke)
                    } else {
                        machine::conservative::wasi::publish_mixed(ctx, (*ctx).entry_data as usize, &(*act).regs, invoke)
                    }
                } else if collecting && crate::wasi_chain::sole_mir_entry(&*act, body, &*ctx) {
                    if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                        eprintln!("coil roots: wasi active MIR frames=1 words={}", (*act).regs.len());
                    }
                    // The activation is complete. Match its linked buffers
                    // before asking the driver to check each dormant owner.
                    machine::conservative::wasi::publish_mir_main(
                        ctx, (*ctx).entry_data as usize, &(*act).regs, &(*act).scratch, invoke,
                    )
                } else {
                    invoke()
                };
                #[cfg(all(target_family = "wasm", not(target_family = "wasm")))]
                let w = invoke();
                #[cfg(not(target_family = "wasm"))]
                let w = if args.is_empty() && rt::parks() && machine::conservative::on()
                    && common::host_native_id(common::GC_COLLECT_NATIVE) == Some(usize::from(*native_id))
                {
                    active_call(act, ctx, body, None, invoke)
                } else {
                    invoke()
                };
                check!();
                set!(*dest, w);
                // A two-word result's tag (`HOST_ENUM_LAYOUT_PAIR`).
                if let Some(h) = dest_hi {
                    set!(*h, (*ctx).ret_hi);
                }
            }
            MirInst::Panic { dest, msg, explicit } => {
                rt::coil_native_panic(ctx, get!(*msg), u64::from(*explicit));
                set!(*dest, 0);
                return Flow::Trap(TRAP_HELPER);
            }
            MirInst::Print { dest, src } => {
                let w = rt::coil_native_print(ctx, get!(*src));
                check!();
                set!(*dest, w);
            }
            MirInst::FreeEarly { dest, value, deep } => {
                rt::coil_native_free_early(ctx, get!(*value), u64::from(*deep));
                check!();
                set!(*dest, 0);
            }
            MirInst::Stringify { dest, src, tag } => {
                // The instruction's packed operand.
                let op = common::stringify_instruction_operand(*tag);
                let w = rt::coil_native_stringify(ctx, get!(*src), u64::from(op));
                check!();
                set!(*dest, w);
            }
            MirInst::StrEq { dest, lhs, rhs, ne, .. } => {
                let w = rt::coil_native_eq(ctx, get!(*lhs), get!(*rhs));
                check!();
                set!(*dest, if *ne { w ^ 1 } else { w });
            }
            MirInst::LoadStatic { dest, slot } => {
                if u64::from(*slot) >= (*ctx).statics_len {
                    return Flow::Trap(TRAP_HELPER);
                }
                let w = (*(*ctx).statics.add(*slot as usize)).bits();
                set_word(f, regs, *dest, w);
            }
            MirInst::StoreStatic { dest, slot, value } => {
                if u64::from(*slot) >= (*ctx).statics_len {
                    return Flow::Trap(TRAP_HELPER);
                }
                *(*ctx).statics.add(*slot as usize) = common::Value::from(get!(*value));
                set!(*dest, 0);
            }
            MirInst::MatchPayload { dest, scrutinee, index } => {
                // One the block's `JumpIfMatch` binds belongs to the taken
                // edge, where the terminator binds it: run here, it would read
                // whatever variant the word holds.
                let blk = &f.blocks[block];
                if matches!(&blk.term, Some(Terminator::JumpIfMatch { payloads, .. }) if payloads.contains(dest)) {
                    return Flow::Next;
                }
                let Some(w) = payload(ctx, f, *scrutinee, get!(*scrutinee), *index) else {
                    return Flow::Trap(TRAP_HELPER);
                };
                set_word(f, regs, *dest, w);
            }
            MirInst::GcBarrier { dest, .. } => {
                // It names the object the op right before it made.
                let top = (&(*act).frames).last().expect("a running frame");
                let insts = &f.blocks[block].insts;
                let w = (top.ip as usize).checked_sub(1).and_then(|i| insts.get(i)).map_or(0, |i| get!(i.dest()));
                set!(*dest, w);
            }
            MirInst::Cow { dest, src, unique, field } => {
                let s = get!(*src);
                let mark = rt::cow_report_mark(ctx);
                let w = match field {
                    Some(i) => rt::coil_native_cow_field(ctx, s, u64::from(*i)),
                    None => rt::coil_native_cow(ctx, s, u64::from(*unique)),
                };
                check!();
                if let Some(mark) = mark {
                    let top = (&(*act).frames).last().expect("a running frame");
                    rt::cow_report_note(ctx, mark, body.site_at(top.block, top.ip));
                }
                set_word(f, regs, *dest, w);
            }
            MirInst::CowIndex { dest, array, index } => {
                let a = get!(*array);
                let mark = rt::cow_report_mark(ctx);
                let w = rt::coil_native_cow_index(ctx, a, get!(*index) as i64);
                check!();
                if let Some(mark) = mark {
                    let top = (&(*act).frames).last().expect("a running frame");
                    rt::cow_report_note(ctx, mark, body.site_at(top.block, top.ip));
                }
                set_word(f, regs, *dest, w);
            }
            MirInst::CowPin { dest, src } => {
                let s = get!(*src);
                set!(*dest, rt::cow_pin(ctx, s));
            }
            MirInst::CowUnpin { dest, src, saved } => {
                let (s, saved) = (get!(*src), get!(*saved));
                rt::cow_unpin(ctx, s, saved);
                set!(*dest, 0);
            }
            MirInst::RcReuse { dest, src, moved } => {
                let s = get!(*src);
                set!(*dest, rt::coil_native_rc_reuse(ctx, s, u64::from(*moved)));
            }
            MirInst::RcInc { .. } | MirInst::RcDec { .. } => {
                let Ok(event) = f.frame_transition(inst) else {
                    return Flow::Trap(TRAP_HELPER);
                };
                if let Some(word) = event.resolve(|v| get!(v)) {
                    rt::coil_native_rc(ctx, word, u64::from(event.releases()));
                }
                set!(event.token, 0);
            }
        }
        Flow::Next
    }
}

/// The poll a `may_release` op owes: run the `drop`s due (or a collection)
/// when the context says one is. `false` when that bailed.
#[inline(never)]
unsafe fn release_poll(act: *mut Activation, ctx: *mut NativeCtx) -> bool {
    unsafe {
        if (*ctx).gc_due == 0 {
            return true;
        }
        #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
        { (*act).mixed = None; }
        #[cfg(not(all(target_arch = "wasm32", target_family = "wasm")))]
        let _ = act;
        rt::coil_native_collect(ctx);
        (*ctx).bail == 0
    }
}

/// The top frame's registers now (the op may have run nested code, which
/// leaves them where they were: activations do not share them).
#[inline(always)]
unsafe fn regs_now(act: *mut Activation) -> *mut u64 {
    // SAFETY: the running activation has a frame.
    unsafe {
        let top = (&(*act).frames).last().expect("a running frame");
        (*act).regs.as_mut_ptr().add(top.base)
    }
}

#[inline(always)]
pub(crate) fn program(body: &Body) -> &crate::Program {
    // SAFETY: a body's program outlives it.
    unsafe { &*body.program }
}

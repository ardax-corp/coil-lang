//! Direct compiled calls in a WASI package. Each caller lends
//! its words only until return. Explicit calls and pressure polls
//! independently validate the live chain before copying its words.

use crate::Body;
use machine::native::{self as rt, NativeCtx};
use std::cell::RefCell;

use machine::conservative::wasi::{WORDS, WaitLease, active_limit, take_spill};

#[derive(Clone)]
struct Link {
    ctx: usize,
    entry: u64,
    record: u64,
    site: u64,
    caller: u32,
    child: u32,
    // Only for a resolved function value. The ordinary child remains
    // invalid so a pressure poll or another edge cannot use this link.
    applied: Option<(u32, u64)>,
    base: usize,
    generation: u64,
}

#[derive(Default)]
struct Chain {
    ancestor: Option<Ancestor>,
    generation: u64,
    links: Vec<Link>,
    words: Vec<u64>,
}

thread_local! {
    static CALLERS: RefCell<Chain> = RefCell::new(Chain::default());
}

impl Chain {
    fn resolved_prefix(&self, entry: u64) -> Option<(usize, usize)> {
        match (&self.ancestor, self.links.len()) {
            (None, 2) if entry != 0 => Some((entry as usize, 2)),
            (Some(a), 1) if a.pair && entry == 0 => Some((a.main, a.frames.checked_add(1)?)),
            _ => None,
        }
    }

    // Every extension must follow the actual linked site, on the same
    // live context and in the body the direct caller entered. Unknown
    // records (indirect calls, pads, callbacks) break the chain.
    fn follows(&self, c: &NativeCtx, prev: u64, pc: u32) -> bool {
        self.links.last().is_some_and(|top| top.ctx == std::ptr::from_ref(c) as usize
            && top.entry == c.entry_data && top.record == prev && top.child == pc)
    }

    // SAFETY: prev comes from the current live NativeCtx::calls chain.
    // Follow only that chain, never an address taken from the saved copy.
    unsafe fn complete(&self, c: &NativeCtx, prev: u64, pc: u32) -> bool {
        if !self.follows(c, prev, pc) { return false }
        // SAFETY: prev is the current live predecessor.
        unsafe { self.records(c, prev, c.entry_data) }
    }

    // SAFETY: this is the currently executing compiled body and its
    // linked NativeCtx. call_pc temporarily replaced the main entry.
    unsafe fn applied_poll(&self, c: &NativeCtx, body: &Body, token: u64) -> Option<usize> {
        let top = self.links.last()?;
        let transparent = |b: &Body| b.native.is_some() && !b.refused && !b.is_drop
            && !b.mir.opaque_words && b.mir.home_base.is_none();
        if self.ancestor.is_some() || self.generation != token || top.generation != token
            || top.child != u32::MAX || top.applied != Some((body.pc, c.entry_data))
            || c.entry_data != std::ptr::from_ref(body) as u64 || !transparent(body)
            || !unsafe { self.records(c, c.calls, top.entry) }
        {
            return None;
        }
        // Reconcile every copied caller slice with its compiled body.
        // The resolver appended exactly the argument vector (captures
        // included) after the last caller. The loop spill is separate.
        let program = unsafe { &*body.program };
        let mut end = 0usize;
        for (i, link) in self.links.iter().enumerate() {
            let caller = program.body_at_pc(link.caller as usize)?;
            if link.base != end || link.site == rt::NO_SITE || !transparent(caller) { return None }
            if i == 0 {
                if std::ptr::from_ref(caller) as u64 != top.entry || !caller.mir.params.is_empty() {
                    return None;
                }
            } else {
                let prev = &self.links[i - 1];
                if prev.child != link.caller || prev.applied.is_some() { return None }
            }
            end = end.checked_add(caller.mir.types.len())?.checked_add(caller.mir.homes.len())?;
        }
        (end.checked_add(body.mir.params.len())? == self.words.len()).then_some(top.entry as usize)
    }

    // SAFETY: as for complete. Only the current compiled apply body
    // may have temporarily replaced the original main entry.
    unsafe fn records(&self, c: &NativeCtx, prev: u64, main: u64) -> bool {
        // SAFETY: the live predecessor contract is unchanged.
        unsafe { self.records_at(c, prev, main, self.generation) }
    }

    // SAFETY: as for records. A renewed publication still has to
    // match the original physical link and its suspended predecessor.
    unsafe fn records_at(&self, c: &NativeCtx, mut prev: u64, main: u64, physical: u64) -> bool {
        let mut generation = physical;
        for link in self.links.iter().rev() {
            if prev == 0 || prev != link.record || link.generation > generation
                || link.ctx != std::ptr::from_ref(c) as usize || link.entry != main
            {
                return false;
            }
            // SAFETY: a linked compiled call starts with [previous, site].
            let [next, site] = unsafe { *(prev as *const [u64; 2]) };
            if site != link.site { return false }
            generation = link.generation - 1;
            prev = next;
        }
        match &self.ancestor {
            None => prev == 0,
            Some(a) => main == 0 && self.links.len() == 1 && a.ctx == std::ptr::from_ref(c) as usize
                && prev == a.record && self.links[0].generation == physical
                // SAFETY: the linked predecessor is the synchronous
                // activation record held live by the ancestor guard.
                && unsafe { *(prev as *const [u64; 4]) == a.site },
        }
    }
}

// An immutable copy of the synchronous MIR prefix. The interpreter
// cannot advance, park or run its pads until entry returns. No pointer
// into its registers is retained. Each apply needs a fresh linked site,
// a fresh generation and a fresh comparison of materialized arguments.
struct Ancestor {
    pair: bool,
    ctx: usize,
    main: usize,
    record: u64,
    site: [u64; 4],
    frames: usize,
    child: usize,
    pc: u32,
    args: Arguments,
    words: Vec<u64>,
}

struct EndAncestor;
impl Drop for EndAncestor {
    fn drop(&mut self) {
        CALLERS.with_borrow_mut(|s| {
            s.ancestor = None;
            s.links.clear();
            s.words.clear();
        });
    }
}

// SAFETY: the direct compiled entry is synchronous. Drop the guard
// before any bail, suspension, result write or resumption of MIR.
pub(crate) unsafe fn lend_ancestor(
    a: &crate::frame::Activation, parent: &Body, child: &Body, args: &[u64],
) -> Option<impl Drop + use<>> {
    use compiler::native_mir::{MirInst, MirTy};
    let g = &child.mir;
    // For a two-word result, the wrapper stores ret_hi only on return.
    // Neither destination has been written during this nested call.
    // Keep the full low destination (including MaybeObj) in the caller
    // copy. The ancestor guard expires before either result is stored.
    let pair = g.ret_ty == Some(MirTy::I64) && g.ret_hi_ty == Some(MirTy::I64);
    if (!pair && (g.ret_ty != Some(MirTy::HeapRef) || g.ret_hi_ty.is_some())) || !g.ret_more_tys.is_empty()
        || g.opaque_words || g.home_base.is_some() || child.is_drop || child.refused || child.native.is_none()
        || child.program != parent.program || a.mixed.is_some() || !crate::exec::native_ok()
        || !g.blocks.iter().flat_map(|b| &b.insts).any(|op|
            matches!(op, MirInst::CallIndirect { dicts: 0, pair: None, .. }))
    {
        return None;
    }
    // SAFETY: the running interpreter owns these frames and program.
    let c = unsafe { &*a.ctx };
    if c.has_finalizers != 0 || c.gc_due != 0 || a.site_record[1] != rt::SITES_SCAN
        || a.site_record[3] != std::ptr::from_ref(a) as u64
        || !unsafe { a.active_frames(c, parent) }
        || a.frames.iter().any(|fr| {
            let b = unsafe { &*fr.body };
            b.native.is_some() || b.is_drop || (pair && b.refused) || b.mir.home_base.is_some() || b.mir.opaque_words
        })
    {
        return None;
    }
    let fr = a.frames.last()?;
    let op = parent.mir.blocks.get(fr.block as usize)?.insts.get(fr.ip as usize)?;
    let MirInst::Call { target, args: sources, dest, dest_hi, dest_more, .. } = op else { return None };
    if dest_hi.is_some() != pair || (pair && (!matches!(compiler::native_mir::ty_of(&parent.mir, *dest), MirTy::I64 | MirTy::MaybeObj)
        || dest_hi.is_none_or(|v| compiler::native_mir::ty_of(&parent.mir, v) != MirTy::I64))) { return None }
    let e = unsafe { rt::entry_of(a.ctx, u64::from(child.pc))? };
    if !dest_more.is_empty() || !std::ptr::eq(crate::exec::program(parent).body_at(*target)?, child)
        || e.data != std::ptr::from_ref(child) as usize || e.generator || e.ret_words != 1 + u8::from(pair)
        || e.arity as usize != args.len()
    {
        return None;
    }
    let mut checked = Arguments::check(parent, a.regs.get(fr.base..)?, sources.iter().copied().map(crate::reg), child, args)?;
    for (_, slot) in &mut checked.scalars { *slot += fr.base; }
    let size = a.regs.len().checked_add(a.scratch.len())?;
    if size >= active_limit().min(WORDS) { return None }
    let mut words = Vec::new();
    words.try_reserve_exact(size).ok()?;
    words.extend_from_slice(&a.regs);
    words.extend_from_slice(&a.scratch);
    CALLERS.with_borrow_mut(|s| {
        if s.ancestor.is_some() || !s.links.is_empty() || !s.words.is_empty() { return None }
        s.ancestor = Some(Ancestor {
            pair, ctx: a.ctx as usize, main: c.entry_data as usize, record: c.calls, site: a.site_record,
            frames: a.frames.len(), child: e.data, pc: child.pc, args: checked, words,
        });
        Some(EndAncestor)
    })
}

/// # Safety
/// The package supplies its current context and body. Only generated
/// stores of the complete spill may intervene before the consuming helper.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_wide_spill_v1(ctx: *mut NativeCtx, pc: u32, n: usize) -> *mut u64 {
    let null = std::ptr::null_mut();
    if n <= WORDS { return null }
    // SAFETY: the active program owns the entry and its Body.
    unsafe {
        let Some(e) = rt::entry_of(ctx, u64::from(pc)) else { return null };
        if e.data == 0 || e.generator { return null }
        let body = &*(e.data as *const Body);
        if body.pc != pc || body.native.is_none()
            || body.mir.types.len().checked_add(body.mir.homes.len()) != Some(n)
        {
            return null;
        }
    }
    machine::conservative::wasi::reserve_spill(ctx, pc, n)
}

struct Frame {
    compiled_application: bool,
}

// SAFETY contract of both publishing helpers: ctx and its linked site
// are live. The package installed mixed entries with Body in entry.data.
unsafe fn frame(ctx: *mut NativeCtx, pc: u32, record: *const u64, n: usize, applied: bool) -> Option<Frame> {
    // SAFETY: the active native call owns this context and its entries.
    unsafe {
        let c = &*ctx;
        if n == 0 || record.is_null() || c.calls != record as u64
            || c.park != 0 || !c.parked.is_null() || !c.resume.is_null() || c.gen_homes != 0
            || c.bail != 0 || !c.pads.as_ref().is_some_and(Vec::is_empty)
            || !crate::exec::native_ok() || crate::debug::active()
        {
            return None;
        }
        let e = rt::entry_of(ctx, u64::from(pc)).filter(|e| e.data != 0)?;
        let body = &*(e.data as *const Body);
        (body.pc == pc && body.native.is_some() && !e.generator
            && body.mir.types.len() + body.mir.homes.len() == n
            && if *record == 0 {
                !applied && e.data as u64 == c.entry_data && body.mir.params.is_empty()
            } else {
                (e.data as u64 == c.entry_data) == applied
            }).then(|| Frame { compiled_application: (&*body.program).compiled_application })
    }
}

/// # Safety
/// The compiled direct caller supplies its freshly linked site, its
/// own and the callee's ids and a full spill in package scratch. Only
/// outermost main may pass a site without a previous link. The matching
/// leave runs immediately after the call, including bail and park exits.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_roots_enter_v1(
    ctx: *mut NativeCtx, pc: u32, child: u32, record: *const u64, spill: *const u64, n: usize,
) -> u64 {
    // SAFETY: scratch is read synchronously and never retained.
    unsafe {
        if !take_spill(ctx, u64::from(pc), spill, n) { return 0 }
        let Some(current) = frame(ctx, pc, record, n, false) else { return 0 };
        CALLERS.with_borrow_mut(|s| {
            if let Some(a) = &s.ancestor {
                if child != u32::MAX || pc != a.pc || ctx as usize != a.ctx || (*ctx).entry_data != 0
                    || !s.links.is_empty() || !s.words.is_empty() || *record != a.record || *record.add(1) == rt::NO_SITE
                    || !rt::entry_of(ctx, pc.into()).is_some_and(|e| e.data == a.child)
                {
                    return 0;
                }
                let Some(generation) = s.generation.checked_add(1) else { return 0 };
                let Some(size) = a.words.len().checked_add(n) else { return 0 };
                if size >= active_limit().min(WORDS) || s.links.try_reserve(1).is_err()
                    || s.words.try_reserve(size).is_err() { return 0 }
                s.words.extend_from_slice(&a.words);
                let regs = std::slice::from_raw_parts(spill, n);
                if a.args.append(&*ctx, &mut s.words, &*(a.child as *const Body), regs).is_none() {
                    s.words.clear();
                    return 0;
                }
                s.generation = generation;
                s.links.push(Link { ctx: a.ctx, entry: 0, record: record as u64,
                    site: *record.add(1), caller: pc, child, applied: None, base: 0, generation });
                return generation;
            }
            // A package with interpreted bodies needs the checked
            // prefix for apply. Do not disturb direct generations.
            if child == u32::MAX && !current.compiled_application {
                // Only a compiled entry and its direct caller of the
                // closure. Both physical records must still be linked.
                let [root] = s.links.as_slice() else { return 0 };
                if root.entry == 0 || root.base != 0 || root.applied.is_some()
                    || root.site == rt::NO_SITE || *record.add(1) == rt::NO_SITE
                    || !s.complete(&*ctx, *record, pc)
                {
                    return 0;
                }
                let main = &*(root.entry as *const Body);
                let Some(e) = rt::entry_of(ctx, pc.into()) else { return 0 };
                let caller = &*(e.data as *const Body);
                if main.program != caller.program || [main, caller].iter().any(|b|
                    b.native.is_none() || b.is_drop || b.refused || b.mir.opaque_words || b.mir.home_base.is_some())
                {
                    return 0;
                }
            }
            let linked = if s.links.is_empty() { *record == 0 } else { s.follows(&*ctx, *record, pc) };
            if !linked {
                return 0;
            }
            let Some(generation) = s.generation.checked_add(1) else { return 0 };
            // Reserve space for a nonempty callee. The active chain
            // alone never grants a census or a pressure poll. Every
            // new link has to follow the saved physical top.
            let limit = active_limit();
            let reason = match s.words.len().checked_add(n) {
                None => Some("overflow"),
                Some(end) if end >= limit => Some("budget"),
                _ if s.links.try_reserve(1).is_err() || s.words.try_reserve(n).is_err() => Some("reservation"),
                _ => None,
            };
            if let Some(reason) = reason {
                if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
                    eprintln!("coil roots: wasi caller storage refused reason={reason}");
                }
                return 0;
            }
            s.generation = generation;
            s.links.push(Link { ctx: ctx as usize, entry: (*ctx).entry_data, record: record as u64,
                site: *record.add(1), caller: pc, child, applied: None, base: s.words.len(), generation });
            s.words.extend_from_slice(std::slice::from_raw_parts(spill, n));
            generation
        })
    }
}

/// # Safety
/// As for coil_native_call_apply. The generated caller just spilled
/// all its locals and homes and linked the unresolved apply site. Its
/// leave runs before any return handling, including suspension or bail.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_apply_v1(
    ctx: *mut NativeCtx, callee: u64, args: *const u64, n: u64, dicts: u64, generation: u64,
) -> u64 {
    // SAFETY: the observer runs synchronously before call_pc. Copy
    // argument words, including captures, before releasing the borrow.
    unsafe {
        rt::call_apply_observed(ctx, callee, args, n, dicts, |e, words| {
            let c = &*ctx;
            if generation == 0 || dicts != 0 || e.data == 0 || e.data as u64 == c.entry_data
                || e.generator || e.ret_words != 1 || c.has_finalizers != 0
            {
                return;
            }
            let b = &*(e.data as *const Body);
            // A body may own cleanup code. Its homes are spilled with
            // the frame. Active pads and bail are rejected by frame().
            if b.pc != e.pc || b.is_drop || b.mir.home_base.is_some()
                || !b.mir.ret_more_tys.is_empty() || words.len() != b.mir.params.len()
            {
                return;
            }
            CALLERS.with_borrow_mut(|s| {
                if b.native.is_none() {
                    use compiler::native_mir::{MirTy, ty_of};
                    // Fully materialized managed parameters only. A
                    // captured prefix precedes the explicit arguments.
                    let Some((main, _)) = s.resolved_prefix(c.entry_data) else { return };
                    if main == 0 || e.arity as usize != words.len() || s.generation != generation
                        || b.refused || b.mir.opaque_words || b.mir.ret_hi_ty.is_some()
                        || n == 0 || n >= words.len() as u64 || c.gc_due != 0
                        || !b.mir.params.iter().all(|&p| ty_of(&b.mir, p) == MirTy::HeapRef)
                        || !s.records(c, c.calls, c.entry_data)
                        || (*(main as *const Body)).program != b.program || (*b.program).compiled_application
                    {
                        return;
                    }
                } else if !(&*b.program).compiled_application && (s.ancestor.as_ref().is_none_or(|a| a.pair) || b.mir.opaque_words) { return }
                let Some(top) = s.links.last_mut() else { return };
                if top.generation != generation || top.record != c.calls || top.entry != c.entry_data
                    || top.ctx != ctx as usize || top.child != u32::MAX || top.applied.is_some()
                    || s.words.len().checked_add(words.len()).is_none_or(|end| end >= active_limit())
                    || s.words.try_reserve(words.len()).is_err()
                {
                    return;
                }
                s.words.extend_from_slice(words);
                top.applied = Some((e.pc, e.data as u64));
            });
        })
    }
}

/// Drop the exact generation before unlinking its site. A refused
/// push has no matching state. A mismatch invalidates all callers.
#[unsafe(no_mangle)]
pub extern "C" fn coil_wasi_roots_leave_v1(ctx: *mut NativeCtx, generation: u64) {
    if generation == 0 { return }
    CALLERS.with_borrow_mut(|s| {
        if let Some(top) = s.links.pop()
            && top.ctx == ctx as usize && top.generation == generation
        {
            s.words.truncate(top.base);
        } else {
            s.links.clear();
            s.words.clear();
        }
    });
}

/// # Safety
/// As for enter, at a zero-argument gc_collect. The current frame's
/// scratch is complete and lies outside all borrowed caller snapshots.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_collect_chain_v1(
    ctx: *mut NativeCtx, pc: u32, layout: u64, record: *const u64, spill: *const u64, n: usize,
) -> u64 {
    // SAFETY: v1 uses the same spill and physical record layout.
    unsafe { coil_wasi_collect_chain_v2(ctx, pc, layout, record, spill, n) }
}

/// # Safety
/// Same as v1. A package may also contain MIR bodies. Only a complete
/// compiled stack may publish here, with no parked census in that case.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_collect_chain_v2(
    ctx: *mut NativeCtx, pc: u32, layout: u64, record: *const u64, spill: *const u64, n: usize,
) -> u64 {
    let id = common::host_native_id(common::GC_COLLECT_NATIVE).expect("gc_collect is a standard native");
    // SAFETY: the spill and linked record belong to this host invocation.
    unsafe {
        let invoke = || rt::coil_native_host(ctx, id as u64, layout, std::ptr::NonNull::<u64>::dangling().as_ptr(), 0);
        if !take_spill(ctx, u64::from(pc), spill, n) { return invoke() }
        let snapshot = CALLERS.with_borrow(|s| {
            let top = s.links.last()?;
            let applied = top.applied.is_some();
            let current = frame(ctx, pc, record, n, applied)?;
            if let Some((child, data)) = top.applied {
                // call_pc installs the resolved entry only while it runs.
                // Check that very child, not any nested or resumed suffix.
                if child != pc || data != (*ctx).entry_data || *record != top.record
                    || !s.records(&*ctx, *record, top.entry)
                {
                    return None;
                }
            } else if !s.complete(&*ctx, *record, pc) { return None }
            let mut frames = s.links.len().checked_add(1)?;
            let mut main = top.entry as usize;
            if let Some(a) = &s.ancestor {
                if !applied || (*ctx).gc_due != 0 || (*ctx).has_finalizers != 0 { return None }
                frames = frames.checked_add(a.frames)?;
                main = a.main;
            }
            let total = s.words.len().checked_add(n)?;
            if s.ancestor.is_some() && total > WORDS { return None }
            let current_words = std::slice::from_raw_parts(spill, n);
            // Copy once into owned host storage. No CALLERS borrow or
            // package scratch reference crosses the host invocation.
            let guard = machine::conservative::wasi::publish_chain(
                ctx, main, &s.words, current_words,
                (current.compiled_application && !applied).then_some(frames),
            )?;
            Some((guard, frames, total, applied, s.ancestor.is_some(), top.generation))
        });
        let Some((_guard, frames, total, applied, mixed, generation)) = snapshot else { return invoke() };
        if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            if mixed {
                eprintln!("coil roots: wasi mixed-apply frames={frames} words={total} generation={generation}");
            } else {
                let route = if applied { "apply" } else { "chain" };
                eprintln!("coil roots: wasi compiled {route} frames={frames} words={total}");
            }
        }
        invoke()
    }
}

/// Optional package poll after all phi destinations on a back edge have
/// been assigned. This never invokes the explicit gc_collect host op.
///
/// # Safety
/// The package has verified the stack budget of its sole, unresumed
/// compiled main. The spill is the full set of MIR locals and homes in
/// dedicated package storage. No operand survives across this boundary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_poll_main_v1(ctx: *mut NativeCtx, pc: u64, words: *const u64, n: usize) {
    // SAFETY: the package certifies a sole main.
    unsafe { poll(ctx, pc, words, n, None) }
}

/// # Safety
/// The fully compiled callee has completed all back-edge moves. Its
/// spill includes every local and home. The token was captured on entry
/// from the direct caller, which remains linked until this body returns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_poll_chain_v1(
    ctx: *mut NativeCtx, pc: u32, words: *const u64, n: usize, token: u64,
) {
    // SAFETY: as above. Never reinterpret a refused push as a sole main.
    if token != 0 {
        unsafe { poll(ctx, u64::from(pc), words, n, Some(token)) }
    }
}

// SAFETY: both package helpers supply a full, stable back-edge spill.
unsafe fn poll(ctx: *mut NativeCtx, pc: u64, words: *const u64, n: usize, token: Option<u64>) {
    // SAFETY: the entry and context are those of this mixed-program run.
    // Release all borrows, including CALLERS, before entering the driver.
    let (guard, frames, total, applied) = unsafe {
        let c = &*ctx;
        if !take_spill(ctx, pc, words, n) || n == 0 || c.gc_due == 0
            || c.bail != 0 || c.park != 0 || !c.parked.is_null() || !c.resume.is_null()
            || c.gen_homes != 0 || c.has_finalizers != 0 || !c.pads.as_ref().is_some_and(Vec::is_empty)
            || !crate::exec::native_ok() || crate::debug::active()
        {
            return;
        }
        let Some(e) = rt::entry_of(ctx, pc) else { return };
        if e.generator || e.data == 0 { return }
        let body = &*(e.data as *const Body);
        if body.native.is_none() || body.pc as u64 != pc || !(&*body.program).compiled_application
            || n != body.mir.types.len() + body.mir.homes.len()
        {
            return;
        }
        // The new poll must not dispatch unrelated drops, run scheduler
        // cleanup or change the point at which a hard cap is enforced.
        let Some(heap) = c.heap.as_ref() else { return };
        if heap.memory() != common::MemoryStrategy::MarkSweep || !heap.auto_cycles()
            || !heap.cycles_due() || heap.over_byte_cap() || heap.drops_due()
        {
            return;
        }
        let Some(snapshot) = CALLERS.with_borrow(|s| {
            use machine::conservative::wasi::Pressure;
            let (main, trigger) = match token {
                None if c.calls == 0 && e.data as u64 == c.entry_data && body.mir.params.is_empty()
                    && s.links.is_empty() && s.words.is_empty() => (c.entry_data as usize, Pressure::Compiled),
                Some(generation) if e.data as u64 == c.entry_data =>
                    (s.applied_poll(c, body, generation)?, Pressure::CompiledApply),
                Some(generation) if s.links.last()?.generation == generation && s.complete(c, c.calls, body.pc) =>
                    (c.entry_data as usize, Pressure::Compiled),
                _ => return None,
            };
            let total = s.words.len().checked_add(n)?;
            let current = std::slice::from_raw_parts(words, n);
            // Only the driver can enumerate the independently parked set.
            let frames = s.links.len().checked_add(1)?;
            let guard = machine::conservative::wasi::header(ctx, main, &s.words, current, frames, trigger)?;
            Some((guard, frames, total, trigger == Pressure::CompiledApply))
        }) else { return };
        snapshot
    };
    if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
        if applied {
            eprintln!("coil roots: wasi compiled apply pressure frames={frames} words={total}");
        } else if frames == 1 {
            eprintln!("coil roots: wasi compiled poll words={n}");
        } else {
            eprintln!("coil roots: wasi compiled pressure frames={frames} words={total}");
        }
    }
    // SAFETY: the guard owns the publication until the synchronous poll returns.
    unsafe { rt::coil_native_collect(ctx) };
    drop(guard);
}

/// # Safety
/// The package just filled this coil_native_park_frame record, including
/// all value words and homes. For PARK_BELOW it certifies either a
/// typed no-send resume or a zero-argument apply. For a nested wait it
/// certifies a condition site or a direct call owning a child record.
/// A standalone wait or join still requires a sole integer parameter
/// used directly as the argument.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_offer_park_v1(
    ctx: *mut NativeCtx, rec: *const u64, pc: u32, site: u32, kind: u32,
) {
    // SAFETY: the descriptor came from this compiled park site.
    unsafe { offer_park(ctx, rec, pc, site, kind, None) }
}

/// # Safety
/// As for coil_wasi_offer_park_v1. The emitter passes the exact
/// yield-from handle register of this stopped site, after its resume.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_offer_delegate_v1(
    ctx: *mut NativeCtx, rec: *const u64, pc: u32, site: u32, slot: u32,
) {
    // SAFETY: the same complete park record, with its typed operand.
    unsafe { offer_park(ctx, rec, pc, site, rt::PARK_YIELD as u32, Some(slot as usize)) }
}

unsafe fn offer_park(ctx: *mut NativeCtx, rec: *const u64, pc: u32, site: u32, kind: u32, delegate: Option<usize>) {
    // SAFETY: this is the current compiled frame's record. The caller
    // relinquishes it to run_call only after this synchronous copy.
    unsafe {
        let c = &*ctx;
        if rec.is_null() || c.parked.cast_const().cast::<u64>() != rec || c.park_kind != u64::from(kind)
            || c.bail != rt::BAIL_PARKED || c.park != 0 || !c.resume.is_null()
            || !c.pads.as_ref().is_some_and(Vec::is_empty)
            || !crate::exec::native_ok() || crate::debug::active() || !machine::conservative::on()
        {
            return;
        }
        let Some(e) = rt::entry_of(ctx, u64::from(pc)) else { return };
        if e.data == 0 { return }
        let body = &*(e.data as *const Body);
        let f = &body.mir;
        let n = f.types.len() + f.homes.len();
        let [magic, size, saved, id, child, free] = *rec.cast::<[u64; rt::PARK_HEAD]>();
        if body.pc != pc || body.native.is_none() || n == 0 || site == 0
            || [magic, size, saved, id] != [rt::PARK_MAGIC, n as u64, u64::from(site), u64::from(pc)]
        {
            return;
        }
        let words = std::slice::from_raw_parts(rec.add(rt::PARK_HEAD), n);
        if c.park_kind == rt::PARK_WAIT && (child != 0 || c.calls != 0) {
            use compiler::native_mir::{MirInst, MirTy, ty_of};
            // A direct compiled call keeps the generator entry installed.
            // A compiled leaf called from MIR has no installed entry.
            // Its immediate owner must independently certify the key.
            if (c.entry_data == 0 && (child != 0 || c.calls == 0 || e.arity != 1 || e.ret_words != 1))
                || (e.generator && e.data as u64 != c.entry_data)
                || body.refused || body.is_drop || f.home_base.is_some() || f.opaque_words
                || c.gen_homes != 0 || c.gen_mask != 0 || (child == 0) != (free == 0)
                || usize::try_from(child).is_err() || n > active_limit()
            {
                return;
            }
            let ops = || f.blocks.iter().flat_map(|b| &b.insts);
            let key = if child == 0 {
                // Every possible blocking condition must use the same
                // typed register. A join is never a condition certificate.
                let mut slot = None;
                for op in ops() {
                    match op {
                        MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID, args, dest_hi: None, .. }
                            if args.len() == 1 && ty_of(f, args[0]) == MirTy::I64
                                && slot.is_none_or(|p| p == args[0]) => slot = Some(args[0]),
                        MirInst::HostInvoke { native_id: common::TASK_COND_WAIT_ID | common::TASK_JOIN_ID, .. } => return,
                        _ => {}
                    }
                }
                let Some(slot) = slot else { return };
                if c.entry_data == 0 && f.params.as_slice() != [slot] { return }
                let Some(k) = words.get(crate::reg(slot)) else { return };
                Some(*k)
            } else {
                None
            };
            let calls = |pc, mir| ops().any(|op| matches!(op, MirInst::Call { target, .. }
                if crate::exec::program(body).body_at(*target).is_some_and(|b| b.pc == pc && b.native.is_none() == mir)));
            machine::conservative::wasi::offer_wait_frame(c, words, pc, child as usize, key, e.generator, calls);
            return;
        }
        if e.data as u64 != c.entry_data { return }
        if c.park_kind == rt::PARK_BELOW {
            use compiler::native_mir::{MirInst, MirTy, ty_of};
            if e.generator || body.refused || body.is_drop || f.home_base.is_some()
                || c.gen_homes != 0 || c.gen_mask != 0 || n > active_limit()
            {
                return;
            }
            let ops = || f.blocks.iter().flat_map(|b| &b.insts);
            let handle = if child == 0 {
                // Require the same typed source at every resume. The
                // emitter's site numbers refer to split blocks, not MIR
                // indices. Never guess which handle is active by value.
                if c.calls == 0 || free != 0 || f.opaque_words { return }
                let mut slot = None;
                for op in ops() {
                    match op {
                        MirInst::ResumeCoro { handle, send: None, .. }
                            if ty_of(f, *handle) == MirTy::HeapRef
                                && slot.is_none_or(|p| p == *handle) => slot = Some(*handle),
                        MirInst::ResumeCoro { .. } | MirInst::CallIndirect { .. } => return,
                        _ => {}
                    }
                }
                let Some(h) = slot.and_then(|v| words.get(crate::reg(v))) else { return };
                Some(*h)
            } else {
                // The wrapper may contain erased words. Copy all of
                // them conservatively, deriving no operand from them.
                if c.calls != 0 || free == 0 || ops().any(|op| matches!(op, MirInst::ResumeCoro { .. })) {
                    return;
                }
                None
            };
            machine::conservative::wasi::offer_below(c, words, child as usize, handle);
            return;
        }
        if c.calls != 0 || n > WORDS || child != 0 || free != 0 { return }
        let (route, key) = match c.park_kind {
            rt::PARK_YIELD if e.generator => ("yield", None),
            rt::PARK_WAIT if f.params.len() == 1 && !f.opaque_words && c.gen_homes == 0 && c.gen_mask == 0 => {
                let Some(&key) = words.get(crate::reg(f.params[0])) else { return };
                ("wait", Some(key as i64))
            }
            _ => return,
        };
        if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            eprintln!("coil roots: wasi compiled park {route} pc={pc} site={site} words={n}");
        }
        if let Some(slot) = delegate {
            use compiler::native_mir::{MirInst, MirTy, ty_of};
            // The emitter splits blocks at park sites. Match the sole
            // delegated operand in the runner's original, unsplit MIR.
            let mut delegates = f.blocks.iter().flat_map(|b| &b.insts).filter_map(|op| match op {
                MirInst::Yield { from: true, value, .. } => Some(*value),
                _ => None,
            });
            let Some(value) = delegates.next() else { return };
            if delegates.next().is_some() || f.opaque_words || f.home_base.is_some()
                || crate::reg(value) != slot || ty_of(f, value) != MirTy::HeapRef
            {
                return;
            }
            let Some(&handle) = words.get(slot) else { return };
            machine::conservative::wasi::offer_delegation(c, words, handle);
        } else if key.is_none() {
            machine::conservative::wasi::offer_compiled_yield(c, words);
        } else {
            machine::conservative::wasi::offer(c, words, &[], key);
        }
    }
}

// A plain I64 can carry an erased object. scalar_words is a lowering
// fact, absent in archives. Admit only definitions known to be numbers
// from the archived instruction itself (as in rc_insert).
fn number(body: &Body, slot: usize) -> bool {
    use compiler::native_mir::{MirBinOp, MirConst, MirInst};
    body.mir.blocks.iter().flat_map(|b| &b.insts).any(|i| match i {
        MirInst::Const { dest, c: MirConst::I64(_) } | MirInst::ArrayLen { dest, .. }
        | MirInst::Bin { dest, op: MirBinOp::Add | MirBinOp::Sub | MirBinOp::Mul | MirBinOp::Div
            | MirBinOp::Rem | MirBinOp::Pow, .. } => crate::reg(*dest) == slot,
        _ => false,
    })
}

struct Arguments {
    values: Vec<u64>,
    // (argument position, caller source register), including repeats.
    scalars: Vec<(usize, usize)>,
}

impl Arguments {
    fn check(
        caller: &Body, regs: &[u64], slots: impl ExactSizeIterator<Item = usize>, child: &Body, args: &[u64],
    ) -> Option<Self> {
        use compiler::native_mir::MirTy;
        if !(1..=WORDS).contains(&args.len()) || slots.len() != args.len() || child.mir.params.len() != args.len()
            || caller.mir.opaque_words || child.mir.opaque_words
        {
            return None;
        }
        let mut scalars = Vec::new();
        for (i, slot) in slots.enumerate() {
            let ty = *caller.mir.types.get(slot)?;
            let param = crate::reg(child.mir.params[i]);
            if child.mir.types.get(param) != Some(&ty) || regs.get(slot) != Some(&args[i]) { return None }
            match ty {
                MirTy::HeapRef => {}
                MirTy::I64 if number(caller, slot) => scalars.push((i, slot)),
                MirTy::F64 | MirTy::Bool => scalars.push((i, slot)),
                _ => return None,
            }
        }
        if scalars.len() == args.len() { return None }
        Some(Self { values: args.to_vec(), scalars })
    }

    // Validate original words before filtering. Never clear by value:
    // a managed register may hold exactly the same bits as a number.
    // Preserve the full extent, including homes and scratch, for limits.
    // SAFETY: the running call owns the context and its live heap.
    unsafe fn append(&self, c: &NativeCtx, snapshot: &mut Vec<u64>, child: &Body, regs: &[u64]) -> Option<()> {
        let params = &child.mir.params;
        if params.len() != self.values.len()
            || !params.iter().zip(&self.values).all(|(&p, word)| regs.get(crate::reg(p)) == Some(word))
        {
            return None;
        }
        let base = snapshot.len();
        snapshot.extend_from_slice(regs);
        for &(i, slot) in &self.scalars {
            snapshot[slot] = 0;
            snapshot[base + crate::reg(params[i])] = 0;
        }
        // A cast, home or scratch may still duplicate the number.
        // An independently validated managed argument witnesses a real
        // owner of those bits. Otherwise retain all on an ambiguous copy.
        for &(i, _) in &self.scalars {
            let bits = self.values[i];
            if bits == 0 || !snapshot.contains(&bits) { continue }
            // SAFETY: no host call or allocation spans this range query.
            let heap = unsafe { c.heap.as_ref()? };
            if heap.may_be_ref(bits.into()) && !params.iter().enumerate().any(|(j, &p)| {
                child.mir.types[crate::reg(p)] == compiler::native_mir::MirTy::HeapRef && self.values[j] == bits
            }) {
                return None;
            }
        }
        Some(())
    }

    fn report(&self, route: &str, generation: u64, child: &Body, words: usize) {
        use compiler::native_mir::MirTy;
        let managed = |i: usize| child.mir.types[crate::reg(child.mir.params[i])] == MirTy::HeapRef;
        let aliases = self.values.iter().enumerate().any(|(i, arg)| managed(i)
            && self.values[..i].iter().enumerate().any(|(j, v)| managed(j) && v == arg));
        eprintln!("coil roots: wasi {route} generation={generation} child={} words={words} args={} scalars={} aliases={aliases}",
            child.pc, self.values.len(), self.scalars.len());
    }
}

// A compiled main can lend a spill to a direct MIR child at a checked
// instruction, or a two-frame prefix to a resolved MIR closure. The
// latter rechecks both live records and every managed parameter at
// the first explicit collection. Neither path certifies parked owners.
pub(crate) struct Handoff {
    // Distinct from the physical call generation used by roots_leave.
    publication: u64,
    pub(crate) wait_lease: Option<WaitLease>,
    link: Link,
    child: usize,
    args: Arguments,
    block: u32,
    ip: usize,
    words: Vec<u64>,
}

impl Handoff {
    // SAFETY: the wrapper's argument array and live caller record.
    unsafe fn receive(ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64, generation: u64, slots: &[usize]) -> Option<Self> {
        use compiler::native_mir::MirTy;
        let pc = u32::try_from(pc).ok()?;
        // SAFETY: only mixed program entries with live Body data reach
        // the package wrapper. An accepted link already validated main.
        unsafe {
            let c = &*ctx;
            if n != slots.len() as u64 || slots.len() > WORDS || args.is_null()
                || generation == 0 || c.calls == 0 || c.has_finalizers != 0
                || c.gc_due != 0 || !crate::exec::native_ok() || crate::debug::active()
            {
                return None;
            }
            CALLERS.with_borrow_mut(|s| {
                let [top] = s.links.as_slice() else { return None };
                if s.generation != generation || top.generation != generation || top.site == rt::NO_SITE || top.base != 0
                    || !s.complete(c, c.calls, pc) || top.entry == 0
                {
                    return None;
                }
                let e = rt::entry_of(ctx, u64::from(pc))?;
                if e.data == 0 || e.generator || e.arity as usize != slots.len() || e.ret_words != 1 {
                    return None;
                }
                let main = &*(c.entry_data as *const Body);
                let child = &*(e.data as *const Body);
                let f = &child.mir;
                let actual = std::slice::from_raw_parts(args, slots.len());
                if child.program != main.program || child.pc != pc || child.native.is_some()
                    || child.is_drop || child.refused || f.opaque_words
                    || f.home_base.is_some() || f.ret_ty != Some(MirTy::I64)
                    || s.words.len().checked_add(f.types.len())?.checked_add(f.homes.len())? > WORDS
                {
                    return None;
                }
                let (args, (block, ip)) = if slots.is_empty() {
                    if !f.params.is_empty() || f.ret_hi_ty.is_some() || !f.ret_more_tys.is_empty()
                        || main.mir.opaque_words || main.mir.home_base.is_some() { return None }
                    (Arguments { values: Vec::new(), scalars: Vec::new() }, empty_prefix(child)?)
                } else {
                    (Arguments::check(main, &s.words, slots.iter().copied(), child, actual)?,
                        (child.exec().entry, collect_prefix(child)?))
                };
                Some(Self { wait_lease: None, publication: generation, link: s.links.pop()?, child: e.data, args, block, ip, words: std::mem::take(&mut s.words) })
            })
        }
    }

    // SAFETY: called immediately after materializing a fresh entry's
    // parameters. The physical caller record belongs to that activation.
    pub(crate) unsafe fn applied(a: &crate::frame::Activation, b: &Body, c: &NativeCtx) -> Option<Box<Self>> {
        if b.native.is_some() || a.site_record[0] == 0 || c.entry_data != std::ptr::from_ref(b) as u64
            || c.calls != a.site_record.as_ptr() as u64 || !rt::parks()
        {
            return None;
        }
        CALLERS.with_borrow_mut(|s| {
            let top = s.links.last()?;
            s.resolved_prefix(top.entry)?;
            if top.applied != Some((b.pc, c.entry_data))
                || top.child != u32::MAX || top.generation != s.generation
                || !unsafe { s.records(c, a.site_record[0], top.entry) }
            {
                return None;
            }
            let n = b.mir.params.len();
            let split = s.words.len().checked_sub(n)?;
            let values = &s.words[split..];
            if !b.mir.params.iter().zip(values).all(|(&p, w)| a.regs.get(crate::reg(p)) == Some(w))
                || s.words.len().checked_add(a.regs.len())? > active_limit().min(WORDS)
            {
                return None;
            }
            // Consume the resolution before executing MIR. The two
            // physical records stay linked until their matching leaves.
            let link = top.clone();
            s.links.last_mut()?.applied.take()?;
            Some(Box::new(Self {
                wait_lease: None, publication: link.generation, link, child: c.entry_data as usize,
                args: Arguments { values: values.to_vec(), scalars: Vec::new() },
                block: 0, ip: 0, words: s.words[..split].to_vec(),
            }))
        })
    }

    // SAFETY: a live activation in the synchronous call below.
    pub(crate) unsafe fn snapshot(&mut self, a: &crate::frame::Activation, body: &Body, c: &NativeCtx, pressure: bool) -> Option<(usize, Vec<u64>, Option<usize>)> {
        let [f] = a.frames.as_slice() else { return None };
        if c.calls != a.site_record.as_ptr() as u64 || a.site_record[0] != self.link.record
            || self.link.ctx != std::ptr::from_ref(c) as usize || self.child != c.entry_data as usize
        {
            return None;
        }
        let applied = self.link.applied.is_some();
        // Only the uninterrupted two-link compiled prefix can lend
        // its words to a committed MIR header edge.
        if pressure && (!applied || self.link.entry == 0 || !rt::parks()
            || body.refused || body.is_drop || body.mir.opaque_words || body.mir.home_base.is_some())
        {
            return None;
        }
        let mut main = self.link.entry as usize;
        let mut depth = None;
        let current = CALLERS.with_borrow(|s| {
            if s.generation != self.publication { return false }
            if !applied { return s.links.is_empty() && s.words.is_empty() }
            // SAFETY: the current activation is still the physical
            // head and records walks only its live predecessors.
            let Some((entry, prefix)) = s.resolved_prefix(self.link.entry) else { return false };
            main = entry;
            let Some(total) = prefix.checked_add(1) else { return false };
            depth = Some(total);
            s.words.strip_prefix(self.words.as_slice()) == Some(self.args.values.as_slice())
                && self.link.applied == Some((body.pc, c.entry_data))
                && s.links.last().is_some_and(|l| l.generation == self.link.generation && l.applied.is_none() && l.child == u32::MAX)
                && unsafe { s.records_at(c, a.site_record[0], self.link.entry, self.link.generation) }
        });
        if !current || (applied && (c.has_finalizers != 0 || (c.gc_due != 0) != pressure))
            || (!applied && self.link.child != body.pc) || !std::ptr::eq(f.body, body) || f.body as usize != self.child
            || f.base != 0 || !f.homes.is_null() || (!applied && (f.block != self.block || f.ip as usize != self.ip))
            || (self.args.values.is_empty() && (c.gc_due != 0 || c.has_finalizers != 0))
            || a.regs.len() != body.mir.types.len() + body.mir.homes.len() || (!pressure && !a.scratch.is_empty()) || !a.locals.is_empty()
            || a.parked || a.rerun || a.rerun_op || a.send.is_some() || a.callee.is_some()
            || c.park != 0 || c.bail != 0 || !c.parked.is_null() || !c.resume.is_null() || c.gen_homes != 0
            || !crate::exec::native_ok() || crate::debug::active()
        {
            return None;
        }
        // SAFETY: link() saved the wrapper's still-live direct call site.
        unsafe {
            if (!applied && *(a.site_record[0] as *const [u64; 2]) != [0, self.link.site])
                || !c.pads.as_ref().is_some_and(Vec::is_empty)
            {
                return None;
            }
        }
        // Keep only the frozen compiled prefix between calls. Re-read
        // current MIR registers and check the parameters on every offer.
        let mut words = if applied { self.words.clone() } else { std::mem::take(&mut self.words) };
        // SAFETY: the synchronous activation still owns this context.
        unsafe { self.args.append(c, &mut words, body, &a.regs)? };
        if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            self.args.report(if pressure { "resolved-mir-pressure" } else if applied { "resolved-mir" } else { "mixed" }, self.publication, body, words.len());
        }
        Some((main, words, depth))
    }

    // Each publication is consumed even if a wake prevented reconciliation.
    // A nested generation or a withdrawn link revokes the lease.
    pub(crate) fn renew(&mut self, lease: WaitLease) -> bool {
        CALLERS.with_borrow_mut(|s| {
            if self.link.applied.is_none() || s.generation != self.publication
                || !s.links.last().is_some_and(|l| l.generation == self.link.generation)
            {
                return false;
            }
            let Some(next) = s.generation.checked_add(1) else { return false };
            s.generation = next;
            self.wait_lease = Some(lease);
            self.publication = next;
            true
        })
    }
}

/// # Safety
/// Same as coil_native_call_pc, immediately after roots_enter on a
/// direct main call. The wrapper consumes or revokes the ticket first.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_call_mir_v1(ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64, generation: u64, slot: usize) -> u64 {
    // SAFETY: the original helper passes one source slot.
    unsafe {
        let ticket = Handoff::receive(ctx, pc, args, n, generation, &[slot]);
        call_mir(ctx, pc, args, n, ticket)
    }
}

/// # Safety
/// As for v1. The emitter supplies count ordered source indices in
/// package scratch after copying the caller spill. No slice escapes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_call_mir_v2(
    ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64, generation: u64, slots: *const usize, count: usize,
) -> u64 {
    // SAFETY: only a complete bounded descriptor is read. On refusal
    // call_mir discards the spill and invokes the original call as-is.
    unsafe {
        let indices = if count as u64 == n && (2..=WORDS).contains(&count) && !slots.is_null() {
            std::slice::from_raw_parts(slots, count)
        } else {
            &[]
        };
        // Finish borrowing scratch before the child can reuse it.
        let ticket = if indices.is_empty() { None } else { Handoff::receive(ctx, pc, args, n, generation, indices) };
        call_mir(ctx, pc, args, n, ticket)
    }
}

/// # Safety
/// As for v1, with no argument words and one result. The empty offer
/// is distinct from a missing or malformed array descriptor.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_call_mir_empty_v1(ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64, generation: u64) -> u64 {
    // SAFETY: same linked record and argument area as the direct call.
    unsafe {
        let ticket = Handoff::receive(ctx, pc, args, n, generation, &[]);
        call_mir(ctx, pc, args, n, ticket)
    }
}

unsafe fn call_mir(ctx: *mut NativeCtx, pc: u64, args: *const u64, n: u64, ticket: Option<Handoff>) -> u64 {
    // SAFETY: this is the same live argument array and context. The
    // checked entry has the ordinary mixed-program MIR entry convention.
    unsafe {
        let Some(ticket) = ticket else {
            // No outer spill is valid at this sole-main boundary. Also
            // discard an orphaned link if the supplied token was zero.
            CALLERS.with_borrow_mut(|s| {
                s.links.clear();
                s.words.clear();
            });
            return rt::coil_native_call_pc(ctx, pc, args, n);
        };
        let saved = (*ctx).entry_data;
        (*ctx).entry_data = ticket.child as u64;
        let out = crate::exec::enter(ctx, args, Some(Box::new(ticket)));
        (*ctx).entry_data = saved;
        out
    }
}

// A wide result cannot cross the package ABI. A direct MIR leaf can
// return it inside this same activation. Check every word that run()
// copies from the return buffer before the caller may reach a snapshot.
fn wide_return(body: &Body, op: &compiler::native_mir::MirInst) -> Option<()> {
    use compiler::native_mir::{MirInst, Terminator, MAX_CALL_RET_MORE};
    let MirInst::Call { dest, dest_hi: Some(high), dest_more, target, args } = op else { return None };
    let leaf = crate::exec::program(body).body_at(*target)?;
    let g = &leaf.mir;
    let [block] = g.blocks.as_slice() else { return None };
    let Terminator::Return { lo: Some(lo), hi: Some(hi), more } = block.term.as_ref()? else { return None };
    if leaf.native.is_some() || leaf.refused || leaf.is_drop || leaf.program != body.program || g.opaque_words
        || g.home_base.is_some() || !g.homes.is_empty() || leaf.exec().entry != 0
        || args.len() != g.params.len() || more.is_empty() || more.len() > MAX_CALL_RET_MORE
        || more.len() != dest_more.len() || more.len() != g.ret_more_tys.len()
        || !block.insts.iter().all(|i| matches!(i, MirInst::Const { .. } | MirInst::LaneIndex { .. }
            | MirInst::RcInc { .. } | MirInst::KeepAlive { .. }))
    {
        return None;
    }
    let f = &body.mir;
    for (&a, &p) in args.iter().zip(&g.params) {
        if f.types.get(crate::reg(a))? != g.types.get(crate::reg(p))? { return None }
    }
    let src = [*lo, *hi].into_iter().chain(more.iter().copied());
    let dst = [*dest, *high].into_iter().chain(dest_more.iter().copied());
    let types = [g.ret_ty?, g.ret_hi_ty?].into_iter().chain(g.ret_more_tys.iter().copied());
    for (i, ((s, d), ty)) in src.zip(dst.clone()).zip(types).enumerate() {
        if g.types.get(crate::reg(s))? != &ty || f.types.get(crate::reg(d))? != &ty
            || dst.clone().take(i).any(|v| v == d)
        {
            return None;
        }
    }
    Some(())
}

// Follow only forward edges, stopping each path at the first explicit
// site. No outstanding operands, nested native frames, pads or back-edge
// polls. A failing bounds check unwinds and revokes the offer.
fn empty_prefix(body: &Body) -> Option<(u32, usize)> {
    use compiler::native_mir::{MirAllocKind, MirBinOp, MirCastKind, MirInst, MirTy, Terminator};
    let f = &body.mir;
    let exec = body.exec();
    let collect = common::host_native_id(common::GC_COLLECT_NATIVE)?;
    let mut pending = vec![exec.entry];
    let mut seen = vec![false; f.blocks.len()];
    let mut site = None;
    'path: while let Some(index) = pending.pop() {
        if std::mem::replace(seen.get_mut(index as usize)?, true) { continue }
        let b = f.blocks.get(index as usize)?;
        let e = exec.blocks.get(index as usize)?;
        // A bounds failure may jump backwards to a shared trap block
        // after releasing homes. No such edge can reach a publication.
        if e.tail || (e.header && !matches!(b.term, Some(Terminator::Unreachable))) { return None }
        for (ip, inst) in b.insts.iter().enumerate() {
            match inst {
                MirInst::HostInvoke { native_id, args, dest_hi: None, .. }
                    if usize::from(*native_id) == collect && args.is_empty() => {
                        if e.header || site.replace((index, ip)).is_some() { return None }
                        continue 'path;
                    }
                MirInst::HostInvoke { native_id: common::VEC_ROTATE_IN_ID | common::VEC_DRAIN_ID, dest_hi: None, .. } => {}
                MirInst::HostInvoke { native_id, dest_hi: None, .. }
                    if matches!(b.term, Some(Terminator::Unreachable))
                        && usize::from(*native_id) == common::host_native_id("vec_insert")? => {}
                MirInst::Call { .. } => wide_return(body, inst)?,
                // Unoptimized removal computes the end index and
                // materializes the removed product. Keep its registers
                // in the spill even after the temporary owners release.
                MirInst::Bin { op: MirBinOp::Add, ty: MirTy::I64, .. }
                | MirInst::Alloc { kind: MirAllocKind::TUPLE, .. }
                | MirInst::Const { .. } | MirInst::Alloc { kind: MirAllocKind::Object { .. } | MirAllocKind::Lanes { .. }, .. }
                | MirInst::Cast { kind: MirCastKind::Word, .. } | MirInst::HomeStore { .. }
                | MirInst::HeapFieldStore { scalar: true, owned: None, .. }
                | MirInst::KeepAlive { .. } | MirInst::ClearWord { .. } | MirInst::GcBarrier { .. }
                | MirInst::RcInc { .. } | MirInst::RcDec { .. } | MirInst::Cow { field: None, .. }
                | MirInst::LanesToWords { .. } | MirInst::LanePush { .. } | MirInst::LaneStore { .. }
                | MirInst::LaneIndex { .. } | MirInst::ArrayLen { .. } | MirInst::Cmp { .. } => {}
                _ => return None,
            }
        }
        if !matches!(b.term, Some(Terminator::Jump { .. } | Terminator::Br { .. } | Terminator::Unreachable)) {
            return None;
        }
        for edge in e.edges.iter().flatten() {
            if edge.back && !matches!(f.blocks.get(edge.to as usize)?.term, Some(Terminator::Unreachable)) { return None }
            pending.push(edge.to);
        }
    }
    site
}

fn collect_prefix(child: &Body) -> Option<usize> {
    use compiler::native_mir::{MirAllocKind, MirCastKind, MirInst};
    let f = &child.mir;
    // No intervening call, control transfer, cleanup, capture
    // or suspension can carry this permission to a later site.
    // The ordinary cleanup homes are contiguous with the
    // registers. External homes and cleanup execution cannot
    // cross the handoff. Both engines revoke before running pads.
    let block = f.blocks.get(child.exec().entry as usize)?;
    let collect = common::host_native_id(common::GC_COLLECT_NATIVE)?;
    let weak = common::host_native_id("gc_weak")?;
    let mut ops = block.insts.iter().enumerate();
    let ip = loop {
        let (i, inst) = ops.next()?;
        match inst {
            MirInst::HostInvoke { native_id, args, dest_hi: None, .. }
                if usize::from(*native_id) == collect && args.is_empty() => break i,
            MirInst::HostInvoke { native_id, .. } if usize::from(*native_id) == weak => {}
            MirInst::Const { .. } | MirInst::Alloc { kind: MirAllocKind::Object { .. }, .. }
            | MirInst::Cast { kind: MirCastKind::Word, .. } | MirInst::HomeStore { .. }
            | MirInst::HeapFieldStore { scalar: true, owned: None, .. }
            | MirInst::KeepAlive { .. } | MirInst::ClearWord { .. } | MirInst::GcBarrier { .. }
            | MirInst::RcInc { .. } => {}
            _ => return None,
        }
    };
    Some(ip)
}

// One direct MIR call. Only the newly entered compiled frame can
// exchange this offer for a token, held in a non-restored wasm local.
struct Loan {
    generation: u64,
    ctx: usize,
    main: usize,
    caller: u64,
    activation: *const crate::frame::Activation,
    site: [u64; 4],
    at: (u32, u32),
    child: usize,
    pc: u32,
    args: Arguments,
    record: usize,
    words: Vec<u64>,
}

thread_local! {
    static LOAN: std::cell::Cell<Option<Loan>> = const { std::cell::Cell::new(None) };
}

// Once a direct compiled call has returned, the package may still
// contain compiled bodies, but none can own a live argument or result
// outside this sole MIR entry. Never project this proof onto a scheduler,
// pressure poll, stack fallback or a suspended activation.
pub(crate) unsafe fn sole_mir_entry(a: &crate::frame::Activation, body: &Body, c: &NativeCtx) -> bool {
    if a.frames.len() != 1 || a.regs.len() > WORDS || !a.scratch.is_empty() || a.mixed.is_some()
        || body.native.is_some() || body.is_drop || body.mir.home_base.is_some()
        || !crate::exec::native_ok() || c.has_finalizers != 0 || c.gc_due != 0
        || !std::ptr::eq(a.ctx, c) || a.site_record[1] != rt::SITES_SCAN
        || a.site_record[3] != std::ptr::from_ref(a) as u64
    {
        return false;
    }
    // SAFETY: the interpreter is at its zero-argument host invocation.
    if !unsafe { a.active_frames(c, body) } { return false }
    if !CALLERS.with_borrow(|s| s.ancestor.is_none() && s.links.is_empty() && s.words.is_empty()) { return false }
    // A nested attempt must never borrow or discard a live loan.
    let held = LOAN.take();
    let idle = held.is_none();
    LOAN.set(held);
    idle
}

struct Revoke;
impl Drop for Revoke {
    fn drop(&mut self) { LOAN.set(None); }
}

// SAFETY: the synchronous direct call keeps the activation linked
// and immobile through the lifetime of the returned guard.
pub(crate) unsafe fn lend(
    a: &crate::frame::Activation, main: &Body, child: &Body, args: &[u64],
) -> Option<impl Drop + use<>> {
    use compiler::native_mir::{MirInst, MirTy};
    let [frame] = a.frames.as_slice() else { return None };
    let f = &main.mir;
    let g = &child.mir;
    if g.ret_ty != Some(MirTy::I64) || g.params.len() != args.len()
        || g.opaque_words || g.home_base.is_some() || child.is_drop || child.refused || child.native.is_none()
        || child.program != main.program || main.native.is_some() || main.is_drop || !f.params.is_empty()
        || f.opaque_words || f.home_base.is_some() || !std::ptr::eq(frame.body, main)
        || frame.base != 0 || !frame.homes.is_null() || a.regs.len() != f.types.len() + f.homes.len()
        || a.regs.len() + a.scratch.len() + g.types.len() + g.homes.len() > WORDS
        || !a.locals.is_empty() || a.parked || a.rerun || a.rerun_op || a.send.is_some()
        || a.callee.is_some() || a.mixed.is_some() || crate::debug::active()
    {
        return None;
    }
    let op = f.blocks.get(frame.block as usize)?.insts.get(frame.ip as usize)?;
    let MirInst::Call { target, args: sources, dest_hi: None, dest_more, .. } = op else { return None };
    if !dest_more.is_empty()
        || !std::ptr::eq(crate::exec::program(main).body_at(*target)?, child)
    {
        return None;
    }
    collect_prefix(child)?;
    let checked = Arguments::check(main, &a.regs, sources.iter().copied().map(crate::reg), child, args)?;
    // SAFETY: the running activation owns the live context and entries.
    unsafe {
        let c = &*a.ctx;
        let e = rt::entry_of(a.ctx, u64::from(child.pc))?;
        if c.entry_data != std::ptr::from_ref(main) as u64 || c.calls != a.site_record.as_ptr() as u64
            || a.site_record[0] != 0 || a.site_record[1] != rt::SITES_SCAN || a.site_record[3] != std::ptr::from_ref(a) as u64
            || c.has_finalizers != 0 || c.gc_due != 0 || c.bail != 0 || c.park != 0
            || !c.parked.is_null() || !c.resume.is_null() || c.gen_homes != 0
            || !c.pads.as_ref().is_some_and(Vec::is_empty)
            || e.data != std::ptr::from_ref(child) as usize || e.generator || e.arity as usize != args.len() || e.ret_words != 1
        {
            return None;
        }
        if LOAN.take().is_some() { return None }
        let generation = CALLERS.with_borrow_mut(|s| {
            if !s.links.is_empty() || !s.words.is_empty() { return None }
            s.generation = s.generation.checked_add(1)?;
            Some(s.generation)
        })?;
        // held and the wrapper argument are copies of the verified
        // register. Include even scratch left by earlier MIR operations.
        let mut words = a.regs.clone();
        words.extend_from_slice(&a.scratch);
        LOAN.set(Some(Loan {
            generation, ctx: a.ctx as usize, main: c.entry_data as usize, caller: c.calls,
            activation: a, site: a.site_record,
            at: (frame.block, frame.ip), child: e.data, pc: child.pc, args: checked, record: 0, words,
        }));
        Some(Revoke)
    }
}

impl Loan {
    fn current(&self, ctx: *mut NativeCtx, pc: u32) -> bool {
        self.ctx == ctx as usize && self.pc == pc && self.generation != 0
            && CALLERS.with_borrow(|s| s.generation == self.generation && s.links.is_empty() && s.words.is_empty())
    }
}

/// # Safety
/// The fresh compiled frame owns record until it returns. The caller
/// remains linked and the first parameter is already materialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_mir_enter_v1(ctx: *mut NativeCtx, pc: u32, record: *const u64, arg: u64) -> u64 {
    // SAFETY: the original entry has exactly one argument.
    unsafe { mir_enter(ctx, pc, record, &[arg]) }
}

/// # Safety
/// As for v1. The fresh compiled entry supplies all parameter locals
/// in order in the reserved scratch, before executing its first op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_mir_enter_v2(
    ctx: *mut NativeCtx, pc: u32, record: *const u64, args: *const u64, count: usize,
) -> u64 {
    if args.is_null() || !(2..=WORDS).contains(&count) {
        LOAN.set(None);
        return 0;
    }
    // SAFETY: the emitter owns this bounded scratch for the call.
    unsafe { mir_enter(ctx, pc, record, std::slice::from_raw_parts(args, count)) }
}

unsafe fn mir_enter(ctx: *mut NativeCtx, pc: u32, record: *const u64, args: &[u64]) -> u64 {
    let Some(mut loan) = LOAN.take() else { return 0 };
    // SAFETY: this is the context passed to this compiled entry.
    let c = unsafe { &*ctx };
    if !loan.current(ctx, pc) || record.is_null() || loan.record != 0 || loan.args.values != args
        || c.calls != loan.caller || c.entry_data != 0 || !c.resume.is_null()
    {
        return 0;
    }
    loan.record = record as usize;
    let generation = loan.generation;
    LOAN.set(Some(loan));
    generation
}

#[unsafe(no_mangle)]
pub extern "C" fn coil_wasi_mir_cancel_v1(_ctx: *mut NativeCtx, _generation: u64) {
    // Even a mismatch invalidates the sole synchronous loan.
    LOAN.set(None);
}

/// # Safety
/// The compiled explicit collect supplies its current linked record
/// and the complete spill of registers and homes, as for collect_chain.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasi_mir_collect_v1(
    ctx: *mut NativeCtx, pc: u32, layout: u64, record: *const u64, spill: *const u64, n: usize, generation: u64,
) -> u64 {
    let id = common::host_native_id(common::GC_COLLECT_NATIVE).expect("gc_collect is a standard native");
    // SAFETY: take before validation or any host work. Only follow
    // physically linked sites of the current synchronous call.
    unsafe {
        let invoke = || rt::coil_native_host(ctx, id as u64, layout, std::ptr::NonNull::<u64>::dangling().as_ptr(), 0);
        let Some(mut loan) = LOAN.take() else { return invoke() };
        let c = &*ctx;
        if !loan.current(ctx, pc) || generation != loan.generation || spill.is_null()
            || record.is_null() || record as usize != loan.record || c.entry_data != 0
            || c.gc_due != 0 || c.has_finalizers != 0 || n > WORDS || frame(ctx, pc, record, n, false).is_none()
            || *record != loan.caller || *record.add(1) == rt::NO_SITE
            || !rt::entry_of(ctx, u64::from(pc)).is_some_and(|e| e.data == loan.child)
            || loan.words.len() + n > WORDS
        {
            return invoke();
        }
        // The guard keeps the original activation live. Never derive a
        // pointer from the contents of an unknown linked site.
        let a = &*loan.activation;
        if a.site_record.as_ptr() as u64 != *record || a.site_record != loan.site
            || loan.words.len() != a.regs.len() + a.scratch.len()
            || !loan.words.starts_with(&a.regs) || !loan.words.ends_with(&a.scratch)
        {
            return invoke();
        }
        let [parent] = a.frames.as_slice() else { return invoke() };
        let child = &*(loan.child as *const Body);
        let words = std::slice::from_raw_parts(spill, n);
        if a.ctx != ctx || parent.body as usize != loan.main || (parent.block, parent.ip) != loan.at
            || loan.args.append(c, &mut loan.words, child, words).is_none()
        {
            return invoke();
        }
        if std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
            loan.args.report("reverse", generation, child, loan.words.len());
        }
        machine::conservative::wasi::publish_mixed(ctx, loan.main, &loan.words, invoke)
    }
}

//! An activation's frames.

use std::ffi::c_void;

use compiler::native_mir::MirFunc;
use machine::native::{NativeCtx, SITES_SCAN};

use crate::Body;

/// `Frame::ip` at a safepoint: the frame is at the start of its block, past
/// its φs, with no op running.
pub(crate) const AT_BLOCK_START: u32 = u32::MAX;

/// Registers past which a call is a stack overflow: 128 MiB of words.
pub(crate) const MAX_WORDS: usize = 1 << 24;

/// One call of a body.
pub(crate) struct Frame {
    pub(crate) body: *const Body,
    /// Its first register in [`Activation::regs`].
    pub(crate) base: usize,
    /// The block it runs (a position in `MirFunc::blocks`).
    pub(crate) block: u32,
    /// The op it runs, or [`AT_BLOCK_START`]. Below the top frame, the call.
    pub(crate) ip: u32,
    /// A cleanup pad's homes (its body's frame's copy); null: this frame's
    /// own, past its registers.
    pub(crate) homes: *mut u64,
    /// Resolved apply PC and suspended caller position. Only a fully
    /// materialized, ordinary indirect call can carry this witness.
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    pub(crate) applied: Option<(usize, u32, u32)>,
    // The caller stays stopped at this same apply until its child
    // pops. Never restore this witness to the active collection path.
    pub(crate) parked_apply: Option<(usize, u32, u32)>,
}

/// The calls of one entry into the interpreter, innermost last.
pub(crate) struct Activation {
    pub(crate) ctx: *mut NativeCtx,
    pub(crate) frames: Vec<Frame>,
    pub(crate) regs: Vec<u64>,
    /// Argument words of the op running.
    pub(crate) scratch: Vec<u64>,
    /// Under a debugger: each frame's locals.
    pub(crate) locals: Vec<crate::debug::FrameLocals>,
    /// It stopped at a yield or a wait: its frames stay ([`crate::exec::entry`]).
    pub(crate) parked: bool,
    /// The top frame runs its op again, not the one after it.
    pub(crate) rerun: bool,
    /// The op parked at takes the resume's word as its `send` and runs again
    /// (`yield from`).
    pub(crate) rerun_op: bool,
    /// What the resumer sent to an op that runs again.
    pub(crate) send: Option<u64>,
    /// Parked in compiled code the top frame called: that code's state.
    pub(crate) callee: Option<Callee>,
    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    pub(crate) mixed: Option<Box<crate::wasi_chain::Handoff>>,
    pub(crate) site_record: [u64; 4],
    /// Where [`Self::link`] named `regs` and `scratch` for the collector.
    words_at: [*const Vec<u64>; 2],
}

/// A parked call's state another engine left (compiled code's park record),
/// freed with its own function unless a resume takes it.
pub(crate) struct Callee {
    state: *mut c_void,
    free: unsafe fn(*mut c_void),
}

impl Callee {
    pub(crate) fn new(state: *mut c_void, free: unsafe fn(*mut c_void)) -> Self {
        Self { state, free }
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    pub(crate) fn identity(&self) -> usize {
        self.state as usize
    }

    /// The state, for a resume, which frees it.
    pub(crate) fn into_raw(self) -> *mut c_void {
        let state = self.state;
        std::mem::forget(self);
        state
    }
}

impl Drop for Callee {
    fn drop(&mut self) {
        // SAFETY: it never runs again.
        unsafe { (self.free)(self.state) };
    }
}

impl Activation {
    pub(crate) fn new(ctx: *mut NativeCtx) -> Self {
        let (frames, regs, scratch) = POOL.with(|p| p.borrow_mut().pop()).unwrap_or_default();
        Self {
            #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
            mixed: None,
            ctx, frames, regs, scratch, locals: Vec::new(), parked: false,
            rerun: false, rerun_op: false, send: None, callee: None,
            site_record: [0; 4], words_at: [std::ptr::null(); 2],
        }
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    /// Both explicit and pressure safepoints need the same complete
    /// activation. The caller additionally certifies its instruction
    /// boundary, including any parallel-move scratch.
    ///
    /// # Safety
    /// The live interpreter activation owns the context and program.
    pub(crate) unsafe fn complete_frames(&self, ctx: &NativeCtx, body: &Body) -> bool {
        // SAFETY: the active body belongs to this live program.
        unsafe { self.active_frames(ctx, body) && (&*body.program).bodies.iter().all(|b| b.native.is_none()) }
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    /// The current activation alone. No authority over parked owners or
    /// other engines follows from validating its physical frames.
    ///
    /// # Safety
    /// The live interpreter activation owns the context and program.
    pub(crate) unsafe fn active_frames(&self, ctx: &NativeCtx, body: &Body) -> bool {
        unsafe { self.validate_frames(ctx, body, false) }
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    /// A resolved, all-interpreted active chain. Its depth never proves
    /// coverage of a separate task or suspended generator.
    pub(crate) unsafe fn applied_frames(&self, ctx: &NativeCtx, body: &Body) -> bool {
        self.frames.iter().any(|frame| frame.applied.is_some())
            && unsafe { self.validate_frames(ctx, body, true) && (&*body.program).bodies.iter().all(|b| b.native.is_none()) }
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    /// # Safety
    /// Call only after applied_frames checked this live activation.
    pub(crate) unsafe fn transparent_apply(&self) -> bool {
        self.frames.iter().all(|f| {
            // SAFETY: the validated frame belongs to the current program.
            let b = unsafe { &*f.body };
            !b.refused && !b.is_drop && !b.mir.opaque_words && b.mir.home_base.is_none()
        })
    }

    #[cfg(all(target_arch = "wasm32", target_family = "wasm"))]
    unsafe fn validate_frames(&self, ctx: &NativeCtx, body: &Body, allow_apply: bool) -> bool {
        let Some(first) = self.frames.first() else { return false };
        // This is the activation's own contiguous storage. Walk every
        // frame, independent of the compiled spill and park table sizes.
        if first.body as u64 != ctx.entry_data || first.base != 0 {
            return false;
        }
        for (i, frame) in self.frames.iter().enumerate() {
            // SAFETY: the running activation and its program outlive this
            // check. The context's entry_data is only compared, never read.
            let current = unsafe { &*frame.body };
            let f = &current.mir;
            if !frame.homes.is_null() || current.program != body.program
                || (i == 0 && !f.params.is_empty()) || (i != 0 && frame.body == first.body)
            {
                return false;
            }
            let Some(end) = frame.base.checked_add(f.types.len()).and_then(|n| n.checked_add(f.homes.len()))
                else { return false };
            if end > self.regs.len() { return false }
            if let Some(next) = self.frames.get(i + 1) {
                let op = f.blocks.get(frame.block as usize).and_then(|b| b.insts.get(frame.ip as usize));
                use compiler::native_mir::MirInst;
                let program = crate::exec::program(body);
                let child = match (op, next.applied) {
                    (Some(MirInst::Call { target, .. }), None) => program.body_at(*target),
                    (Some(MirInst::CallIndirect { dicts: 0, pair: None, .. }), Some((pc, block, ip)))
                        if allow_apply && (block, ip) == (frame.block, frame.ip) => program.body_at_pc(pc),
                    _ => return false,
                };
                if end != next.base || !child.is_some_and(|b| std::ptr::eq(b, next.body)) {
                    return false;
                }
            } else if end != self.regs.len() || !std::ptr::eq(frame.body, body) {
                return false;
            }
        }
        // SAFETY: the activation and its context are live for this check.
        let standalone = unsafe { ctx.pads.as_ref().is_some_and(Vec::is_empty) };
        standalone && !crate::debug::active() && self.site_record[0] == 0 && ctx.calls == self.site_record.as_ptr() as u64
            && self.locals.is_empty() && !self.parked
            && !self.rerun && !self.rerun_op && self.send.is_none() && self.callee.is_none()
            && ctx.bail == 0 && ctx.park == 0 && ctx.parked.is_null() && ctx.resume.is_null() && ctx.gen_homes == 0
    }

    /// Link this activation's call-site record into the context, for as
    /// long as it runs. It must not move from here on.
    ///
    /// # Safety
    /// `self.ctx` is live; [`Self::unlink`] runs before `self` goes.
    pub(crate) unsafe fn link(&mut self) {
        let data = std::ptr::from_mut(self) as u64;
        let ctx = unsafe { &mut *self.ctx };
        self.site_record = [ctx.calls, SITES_SCAN, scan_sites as *const () as u64, data];
        ctx.calls = self.site_record.as_ptr() as u64;
        // A tracing strategy's collection reads its registers as roots. The
        // activation may be moved before it unlinks (into [`crate::exec`]'s
        // `finish`), so the addresses named are kept to take back.
        self.words_at = [&raw const self.regs, &raw const self.scratch];
        for w in self.words_at {
            machine::conservative::register_words(w);
        }
    }

    /// # Safety
    /// As [`Self::link`].
    pub(crate) unsafe fn unlink(&mut self) {
        let ctx = unsafe { &mut *self.ctx };
        ctx.calls = self.site_record[0];
        for w in self.words_at {
            machine::conservative::unregister_words(w);
        }
    }

    #[inline]
    pub(crate) fn resize_regs(&mut self, end: usize) {
        // Keep Vec's normal growth for small stacks. Doubling a large
        // buffer can reserve more than the entire register limit even
        // when the next frame fits. At most 64 chunks span MAX_WORDS.
        const LARGE: usize = 1 << 20; // 8 MiB
        const CHUNK: usize = 1 << 18; // 2 MiB
        debug_assert!(end <= MAX_WORDS);
        if end > LARGE && end > self.regs.capacity() {
            self.regs.reserve_exact(end.next_multiple_of(CHUNK) - self.regs.len());
        }
        self.regs.resize(end, 0);
    }

    pub(crate) fn release(mut self) {
        // An exceptional recursion depth must not set the idle footprint
        // of a worker. Bound the eight cached activations to 8 MiB total.
        const MAX_CACHED_BYTES: usize = 1 << 20;
        let bytes = (self.frames.capacity() * size_of::<Frame>())
            .saturating_add(self.regs.capacity() * size_of::<u64>())
            .saturating_add(self.scratch.capacity() * size_of::<u64>());
        if bytes > MAX_CACHED_BYTES {
            return;
        }
        self.frames.clear();
        self.regs.clear();
        self.scratch.clear();
        self.locals.clear();
        let parts = (std::mem::take(&mut self.frames), std::mem::take(&mut self.regs), std::mem::take(&mut self.scratch));
        POOL.with(|p| {
            let mut pool = p.borrow_mut();
            if pool.len() < 8 {
                pool.push(parts);
            }
        });
    }
}

type Parts = (Vec<Frame>, Vec<u64>, Vec<u64>);

thread_local! {
    /// Storage of finished activations: a callback run per element should
    /// not allocate its frames each time.
    static POOL: std::cell::RefCell<Vec<Parts>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// [`machine::native::SiteScanFn`] of an [`Activation`].
unsafe fn scan_sites(data: *mut c_void, out: &mut Vec<u32>) {
    let act = data.cast::<Activation>();
    // SAFETY: the record is linked while the activation runs, and it keeps
    // its frames as they are while anything can reach here. Raw accesses:
    // the interpreter's loop holds its own pointers into them.
    unsafe {
        let n = (&(*act).frames).len();
        for i in (0..n).rev() {
            let frame = &*(&(*act).frames).as_ptr().add(i);
            let body = &*frame.body;
            if frame.ip != AT_BLOCK_START {
                out.push(body.site_at(frame.block, frame.ip));
            }
        }
    }
}

/// Where `frame`'s homes are: `regs` are its registers.
pub(crate) fn frame_homes(frame: &Frame, regs: *mut u64, f: &MirFunc) -> *mut u64 {
    if frame.homes.is_null() {
        // SAFETY: a frame's homes follow its registers.
        unsafe { regs.add(f.types.len()) }
    } else {
        frame.homes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_register_growth_bounds_spare_capacity_and_zeroes_new_words() {
        let mut act = Activation::new(std::ptr::null_mut());
        // A non-power-of-two starting capacity can double past MAX_WORDS
        // while the requested frame still fits comfortably.
        let old = 17 << 19;
        act.regs = Vec::with_capacity(old);
        act.regs.push(123);
        act.resize_regs(old + 1);
        assert!(act.regs.capacity() <= old + (1 << 20));
        assert_eq!(act.regs[0], 123);
        assert_eq!(act.regs[old], 0);
    }

    #[test]
    fn finished_activation_reuses_small_buffers_without_pinning_deep_stacks() {
        // Only exercise the storage pool. No context is linked or executed.
        let mut act = Activation::new(std::ptr::null_mut());
        act.regs.reserve(64);
        act.release();
        let mut reused = Activation::new(std::ptr::null_mut());
        assert!(reused.regs.capacity() >= 64);
        reused.regs.reserve(1 << 20);
        reused.release();
        let next = Activation::new(std::ptr::null_mut());
        assert!(next.regs.capacity() < 1 << 20);
    }
}

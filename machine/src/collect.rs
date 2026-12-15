//! The collector's root walk. A host (the native driver, or the MIR
//! interpreter) reports the roots it holds itself; the [`Runtime`] adds its own (statics, the
//! scheduler's tasks, FFI handles and arguments). The cycle collector
//! reads them ([`crate::memory::counting::collector`]); counts free everything else.
//!
//! Frames are no roots: every word a frame uses is owned by a count, its
//! own or a holder's that outlives the use, so trial deletion sees it as
//! an outside owner already.

use std::sync::Arc;

use common::Value;

use crate::memory::RootKind;
use crate::runtime::Runtime;

thread_local! {
    /// Per static slot word kind of the program installed on this thread
    /// (archive minor 29). Only GC root walks read it; kept out of the
    /// `Heap` so its hot-loop layout is unchanged.
    pub(crate) static STATIC_KINDS: std::cell::RefCell<Arc<Vec<u8>>> = std::cell::RefCell::new(Arc::default());
}

/// Install `kinds` as the static word kinds of the program this thread
/// runs (what a GC root walk reads static slots by) and return the ones
/// it replaces. A runtime that runs on a thread already serving another program
/// (the compile-time runtime) installs its own and puts the old ones back.
pub fn swap_static_word_kinds(kinds: Arc<Vec<u8>>) -> Arc<Vec<u8>> {
    STATIC_KINDS.with_borrow_mut(|k| std::mem::replace(k, kinds))
}

/// A root the host holds itself: a heap address it cannot rewrite.
#[derive(Clone, Copy)]
pub(crate) struct HostRoot(pub(crate) u64, pub(crate) RootKind);

/// What the collector needs from the host that runs the program.
pub(crate) trait GcHost {
    fn rt(&self) -> &Runtime;
    fn rt_mut(&mut self) -> &mut Runtime;
    /// Every root the host holds besides the Runtime's.
    fn host_roots(&self, visit: &mut dyn FnMut(HostRoot));
    /// Run what an unreachable object owes: its `drop` at `pc`, or the
    /// close of a generator (`None`).
    fn run_pending(&mut self, val: Value, pc: Option<u32>);
    /// Run the `drop`s of the objects counts released at zero
    /// ([`crate::memory::Heap::take_rc_due`]), then free them.
    fn run_due_drops(&mut self) {}
}

impl Runtime {
    fn root_slots(&self, words: &[Value], kinds: &[u8], mut visit: impl FnMut(usize)) {
        if words.is_empty() {
            return;
        }
        let Some(select) = self.heap.slab_code().and_then(|code| code.strategy().root_slots) else {
            for (i, v) in words.iter().enumerate() {
                if kinds.get(i) != Some(&common::WORD_SCALAR) && v.heap_addr() != 0 {
                    visit(i);
                }
            }
            return;
        };
        let mut indices = vec![0u64; words.len()];
        let span = [words.as_ptr() as u64, kinds.as_ptr() as u64, kinds.len() as u64, indices.as_mut_ptr() as u64];
        // SAFETY: Value is a transparent word. The hook checks the kind
        // array's separate bound and writes at most one index per word.
        let n = unsafe { select.call(std::ptr::null(), span.as_ptr() as u64, words.len() as u64) };
        for &i in &indices[..n as usize] {
            visit(i as usize);
        }
    }

    /// Static slots by their compile-time word kind (archive minor 29): a
    /// scalar static is no root, a pointer static is a precise root (a
    /// moving collector rewrites it), anything else stays ambiguous.
    pub(crate) fn for_each_static_root(&self, visit: &mut dyn FnMut(usize, u64, RootKind)) {
        let heap = &self.heap;
        let kinds = STATIC_KINDS.with_borrow(Arc::clone);
        self.root_slots(&self.statics, &kinds, |i| {
            let kind = match kinds.get(i).copied().unwrap_or(common::WORD_UNKNOWN) {
                common::WORD_POINTER => RootKind::Precise,
                _ => RootKind::Ambiguous,
            };
            let addr = self.statics[i].heap_addr();
            let live = addr != 0 && heap.find_object_by_addr(addr).is_some();
            #[cfg(feature = "rc-check")]
            assert!(addr == 0 || live || kind != RootKind::Precise, "rc-check: pointer static {i} holds a non-object");
            if live {
                visit(i, addr, kind);
            }
        });
    }

    /// The Runtime's roots outside the statics and native frames. None can
    /// be rewritten by a moving collector.
    pub(crate) fn for_each_handle_root(&self, visit: &mut dyn FnMut(u64, RootKind)) {
        if let Some(sched) = &self.sched {
            for rec in sched.tasks.values() {
                let inner = rec.inner.iter().map(|(c, _, _)| *c);
                for coro in rec.coro.into_iter().chain(inner) {
                    visit(coro.as_ptr() as u64, RootKind::Precise);
                }
            }
        }
        // `FfiLoad` keeps `ObjLibrary` in `userland_libraries` for the
        // program's lifetime; the Coil handle is only an addr. Root those
        // keys so a collection cannot sweep a live dload. Keyed by address,
        // so they must not move.
        for &addr in self.ffi.userland_libraries.keys() {
            visit(addr, RootKind::Pinned);
        }
        // In-flight FFI arguments: C may hold pointers into them.
        self.root_slots(&self.ffi_arg_roots, &[], |i| {
            let addr = self.ffi_arg_roots[i].heap_addr();
            if addr != 0 && self.heap.find_object_by_addr(addr).is_some() {
                visit(addr, RootKind::Pinned);
            }
        });
    }

    /// Every Runtime root that resolves to a live object.
    pub(crate) fn for_each_root(&self, visit: &mut dyn FnMut(u64, RootKind)) {
        self.for_each_static_root(&mut |_, addr, kind| visit(addr, kind));
        self.for_each_handle_root(visit);
        // Released at count zero, their `drop` still to run.
        for &addr in &self.heap.counting.due {
            visit(addr, RootKind::Ambiguous);
        }
    }
}

impl Runtime {
    /// Drop PC for a tagged instance or enum whose finalizer has not run.
    pub(crate) fn pending_finalizer(&self, obj: crate::memory::Object) -> Option<u32> {
        use crate::memory::Object;
        let type_id = match obj {
            Object::Instance(gc) => gc.as_ref().type_id,
            Object::Enum(gc) => gc.as_ref().type_id,
            _ => return None,
        };
        if type_id == 0 || obj.is_finalized() {
            return None;
        }
        self.finalizer_by_type.get(&type_id).copied()
    }

    /// What `obj` still owes: its `drop` pc, or a close for a generator.
    pub(crate) fn pending_cleanup(&self, obj: crate::memory::Object) -> Option<Option<u32>> {
        match obj {
            crate::memory::Object::Coroutine(gc) => {
                let c = gc.as_ref();
                (c.closeable && c.state == crate::memory::CoroState::Suspended).then_some(None)
            }
            _ => self.pending_finalizer(obj).map(Some),
        }
    }

    /// Mark the finalizer of `v` as run; `false` when it ran already.
    pub(crate) fn claim_finalizer(&self, v: Value) -> bool {
        use crate::memory::Object;
        match self.heap.find_object_by_addr(v.bits()) {
            Some(obj @ Object::Instance(_)) => obj.claim_finalizer(),
            // Untagged enums (unit variants: shared immortals) are never
            // finalized, so an explicit `drop()` on one just runs the body.
            Some(obj @ Object::Enum(gc)) => gc.as_ref().type_id == 0 || obj.claim_finalizer(),
            _ => false,
        }
    }

}

/// Every root of `h` that resolves to a live heap object (the host's, then
/// the Runtime's), tagged with how a moving collector could treat it.
/// Heap-owned roots are seeded by [`crate::memory::Heap::take_gc_roots`].
pub(crate) fn for_each_root<H: GcHost + ?Sized>(h: &H, visit: &mut dyn FnMut(u64, RootKind)) {
    let heap = &h.rt().heap;
    h.host_roots(&mut |HostRoot(addr, kind)| {
        if addr != 0 && heap.find_object_by_addr(addr).is_some() {
            visit(addr, kind);
        }
    });
    h.rt().for_each_root(visit);
}

/// The program's strategy's collector (memory strategies step 3e): the
/// counting strategy's cycle collector ([`crate::memory::counting::collector`]),
/// the tracing one's mark and sweep ([`trace`]); a strategy that collects
/// nothing has none.
fn strategy_collect<H: GcHost + ?Sized>(h: &mut H) {
    match h.rt().heap.memory() {
        common::MemoryStrategy::Counting => crate::memory::counting::collector::collect(h),
        common::MemoryStrategy::MarkSweep => trace(h),
        common::MemoryStrategy::NoFree | common::MemoryStrategy::Arena => {}
    }
}

/// The `MarkSweep` collection (step 5): mark from the runtime's roots and
/// every word the program's code may hold ([`crate::conservative`]), sweep
/// the traced objects left unmarked, then run the `drop`s of the counted
/// (resource) objects they were the last owners of. Where the stacks can't
/// all be scanned ([`crate::conservative::complete`]) nothing is freed.
fn trace<H: GcHost + ?Sized>(h: &mut H) {
    if !crate::conservative::complete() {
        return;
    }
    let mut roots = Vec::new();
    for_each_root(h, &mut |addr, _| roots.push(addr));
    let mut words = Vec::new();
    // The runtime itself (on the stack of an embedding or the driver) holds
    // its roots precisely, and stale words of its own (a chunk's bounds).
    let rt = std::ptr::from_ref(h.rt()) as usize;
    let hook = h.rt().heap.slab_code().and_then(|code| code.strategy().stack_words);
    crate::conservative::collect_words(rt..rt + std::mem::size_of::<Runtime>(), hook, &mut words);
    h.rt_mut().heap.trace_and_sweep(&roots, &words);
    // No object the sweep left names one it freed.
    #[cfg(feature = "rc-check")]
    h.rt().heap.rc_check();
    h.rt_mut().heap.cycles_ran();
    if !h.rt().heap.counting.due.is_empty() {
        h.run_due_drops();
    }
}

/// Complete a cycle (explicit `gc::collect`, a heap over its cap, tests):
/// the `drop`s counts left due, then the cycle collector. One asked for
/// while a `drop` runs is run after.
pub(crate) fn collect<H: GcHost + ?Sized>(h: &mut H) {
    if h.rt().gc_in_progress {
        h.rt_mut().gc_deferred = true;
        return;
    }
    if !h.rt().heap.counting.due.is_empty() || h.rt().task_coros_released() {
        h.run_due_drops();
    }
    strategy_collect(h);
    h.rt_mut().heap.release_chunks_if_due();
}

/// At an allocation safepoint: the `drop`s counts left due, and the cycle
/// collector on allocation pressure.
pub(crate) fn safepoint<H: GcHost + ?Sized>(h: &mut H) {
    if h.rt().gc_in_progress {
        return;
    }
    // What other threads took the last owner of (B2.2): freed here, where
    // a `drop` it owes can run below.
    if h.rt().heap.get().slab_remote_frees_due() {
        h.rt_mut().heap.get_mut().drain_remote_frees();
    }
    // And what they handed the heaps whose threads are done.
    crate::memory::reap_orphans();
    if !h.rt().heap.counting.due.is_empty() || h.rt().task_coros_released() {
        h.run_due_drops();
    }
    if h.rt().heap.cycles_due() {
        strategy_collect(h);
        h.rt_mut().heap.release_chunks_if_due();
    }
    if h.rt().heap.get().over_byte_cap() {
        over_cap(h);
    }
}

/// At a safepoint with the heap over its cap: collect fully, and if it
/// still is, stop at the next step charge (the one place a run looks, so
/// the hot path pays nothing).
#[cold]
#[inline(never)]
fn over_cap<H: GcHost + ?Sized>(h: &mut H) {
    if !h.rt().heap_cap_hit {
        collect(h);
        if !h.rt().heap.get().over_byte_cap() {
            return;
        }
        h.rt_mut().heap_cap_hit = true;
    }
    h.rt_mut().fuel = 1;
}

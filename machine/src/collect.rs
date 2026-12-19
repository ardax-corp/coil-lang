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
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn wasi_words(&self, _pressure: bool) -> Option<Vec<u64>> { None }
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn accepts_sync(&self, _ty: u32, _fields: usize) -> bool {
        false
    }
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    fn finish_sync(&mut self, _due: &[u64]) {
        unreachable!()
    }

    /// Opaque hosts cannot certify suspended execution.
    fn parked_words(&self, _: &mut Vec<u64>) -> Result<usize, &'static str> {
        Err("parked-frames")
    }
    /// False invalidates the entire snapshot, including earlier frames.
    #[cfg(coil_linked_lifetime)]
    fn published_roots(&self, _: bool, _: &mut dyn FnMut(HostRoot)) -> bool { true }
    /// Every root the host holds besides the Runtime's.
    fn host_roots(&self, visit: &mut dyn FnMut(HostRoot));
    /// Run what an unreachable object owes: its `drop` at `pc`, or the
    /// close of a generator (`None`).
    fn run_pending(&mut self, val: Value, pc: Option<u32>);
    /// Run the `drop`s of the objects counts released at zero
    /// ([`crate::memory::Heap::take_rc_due`]), then free them.
    fn run_due_drops(&mut self) {}
    fn cleanup_aborted(&self) -> bool { false }
}

impl Runtime {
    fn root_slots(&self, words: &[Value], kinds: &[u8], mut visit: impl FnMut(usize)) {
        if words.is_empty() {
            return;
        }
        let select = self.heap.slab_code().and_then(|code| code.strategy().root_slots)
            .unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::root_slots));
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

#[derive(Clone, Copy)]
pub(crate) enum CleanupTurn {
    Scope = 0,
    ZeroCount = 1,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PendingCleanup {
    Skip,
    Close,
    Drop(u32),
}

impl Runtime {
    /// A retained scope owner or a freshly resolved due slot. Cycles and
    /// shutdown use their own precomputed schedules.
    pub(crate) fn pending_cleanup(&self, obj: crate::memory::Object, turn: CleanupTurn) -> PendingCleanup {
        #[cfg(coil_linked_lifetime)]
        if crate::native::linked_lifetime() {
            return crate::lifetime::pending_cleanup(self, obj, turn);
        }
        if matches!(turn, CleanupTurn::ZeroCount) && matches!(obj, crate::memory::Object::Coroutine(_)) {
            return PendingCleanup::Close;
        }
        self.pending_finalizer(obj).map_or(PendingCleanup::Skip, PendingCleanup::Drop)
    }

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

    /// Mark the finalizer of `v` as run; `false` when it ran already.
    pub(crate) fn claim_finalizer(&self, v: Value) -> bool {
        use crate::memory::Object;
        let claim = |obj: Object| {
            #[cfg(coil_linked_lifetime)]
            if crate::native::linked_lifetime() {
                return crate::lifetime::claim(obj);
            }
            obj.claim_finalizer()
        };
        match self.heap.find_object_by_addr(v.bits()) {
            Some(obj @ Object::Instance(_)) => claim(obj),
            // Untagged enums (unit variants: shared immortals) are never
            // finalized, so an explicit `drop()` on one just runs the body.
            Some(obj @ Object::Enum(gc)) => gc.as_ref().type_id == 0 || claim(obj),
            _ => false,
        }
    }

}

pub(crate) enum CleanupStep {
    Retain(usize),
    Enter,
    Invoke(usize),
    Leave,
    Release(usize),
}

/// Keep the program alive across callbacks. A nested collection gets
/// its own cursor, independent of the caller's progress.
pub(crate) fn cleanup_steps(rt: &Runtime, owners: usize, callbacks: usize) -> impl Iterator<Item = CleanupStep> + use<> {
    assert_ne!(owners, 0);
    let code = rt.heap.slab_code().cloned();
    let mut state = [1u64, 0, owners as u64];
    std::iter::from_fn(move || {
        let step = code.as_ref().and_then(|code| code.strategy().cleanup_step)
            .unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::cleanup_step));
        // SAFETY: the three-word cursor stays private to this iterator.
        let op = unsafe { step.call(std::ptr::null(), state.as_mut_ptr() as u64, callbacks as u64) };
        let index = || state[1] as usize - 1;
        Some(match op {
            0 => return None,
            1 => CleanupStep::Retain(index()),
            2 => CleanupStep::Enter,
            3 => CleanupStep::Invoke(index()),
            4 => CleanupStep::Leave,
            5 => CleanupStep::Release(index()),
            _ => unreachable!("invalid cleanup operation"),
        })
    })
}

#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
fn exact_cursor(rt: &Runtime, n: usize) -> bool {
    use CleanupStep::*;
    let mut cursor = cleanup_steps(rt, n, n);
    (0..n).all(|j| matches!(cursor.next(),Some(Retain(i)) if i==j))
        && matches!(cursor.next(), Some(Enter))
        && (0..n).all(|j| matches!(cursor.next(),Some(Invoke(i)) if i==j))
        && matches!(cursor.next(), Some(Leave))
        && (0..n).all(|j| matches!(cursor.next(),Some(Release(i)) if i==j))
        && cursor.next().is_none()
}

/// Detach the plan from the runtime before any callback can reenter.
pub(crate) fn cleanup_driver(rt: &Runtime, owners: usize, callbacks: usize)
    -> impl FnOnce(&mut dyn FnMut(CleanupStep) -> bool) + use<>
{
    let legacy = (!crate::native::linked_lifetime()).then(|| cleanup_steps(rt, owners, callbacks));
    move |execute| {
        if let Some(steps) = legacy {
            for step in steps { execute(step); }
        } else {
            #[cfg(coil_linked_lifetime)]
            crate::lifetime::drive(owners, callbacks, execute);
        }
    }
}

/// Execute one Coil cleanup batch. Cycles have a precomputed list of
/// callbacks and cannot re-enter collection. At zero count, look up each
/// callback just before invoking it since an earlier drop can claim it.
pub(crate) fn run_cleanup<H: GcHost + ?Sized>(h: &mut H, owners: &[u64], cycle: Option<&[[u64; 2]]>) {
    if owners.is_empty() {
        return;
    }
    use CleanupStep::*;
    let callbacks = cycle.map_or(owners.len(), <[_]>::len);
    let was = h.rt().gc_in_progress;
    let base = h.rt().ffi_arg_roots.len();
    cleanup_driver(h.rt(), owners.len(), callbacks)(&mut |op| {
        match op {
            Retain(i) => h.rt().heap.rc_retain(Value::from(owners[i])),
            Enter if cycle.is_some() => h.rt_mut().gc_in_progress = true,
            Enter => h.rt_mut().ffi_arg_roots.extend(owners.iter().copied().map(Value::from)),
            Invoke(i) => {
                if let Some(drops) = cycle {
                    let [addr, action] = drops[i];
                    h.run_pending(Value::from(addr), action.checked_sub(2).map(|pc| pc as u32));
                } else {
                    let addr = owners[i];
                    let Some(obj) = h.rt().heap.find_object_by_addr(addr) else { return true };
                    match h.rt().pending_cleanup(obj, CleanupTurn::ZeroCount) {
                        PendingCleanup::Skip => {}
                        PendingCleanup::Close => h.run_pending(Value::from(addr), None),
                        PendingCleanup::Drop(pc) => h.run_pending(Value::from(addr), Some(pc)),
                    }
                }
            }
            Leave if cycle.is_some() => h.rt_mut().gc_in_progress = was,
            Leave => h.rt_mut().ffi_arg_roots.truncate(base),
            Release(i) => { h.rt_mut().heap.rc_drop(Value::from(owners[i])); }
        }
        !h.cleanup_aborted()
    });
}

/// Every root of `h` that resolves to a live heap object (the host's, then
/// the Runtime's), tagged with how a moving collector could treat it.
/// Heap-owned roots are seeded by [`crate::memory::Heap::take_gc_roots`].
pub(crate) fn for_each_root<H: GcHost + ?Sized>(h: &H, visit: &mut dyn FnMut(u64, RootKind)) {
    let heap = &h.rt().heap;
    let mut add = |HostRoot(addr, kind)| {
        if addr != 0 && heap.find_object_by_addr(addr).is_some() {
            visit(addr, kind);
        }
    };
    h.host_roots(&mut add);
    #[cfg(coil_linked_lifetime)]
    assert!(h.published_roots(true, &mut add));
    h.rt().for_each_root(visit);
}

/// The program's strategy's collector (memory strategies step 3e): the
/// counting strategy's cycle collector ([`crate::memory::counting::collector`]),
/// the tracing one's mark and sweep ([`trace`]); a strategy that collects
/// nothing has none.
fn strategy_collect<H: GcHost + ?Sized>(h: &mut H, pressure: bool) {
    let policy = crate::memory::capabilities(h.rt().heap.memory());
    if !policy.collects {
        return;
    }
    if policy.traces {
        trace(h, pressure);
    } else {
        crate::memory::counting::collector::collect(h);
    }
}

/// The `MarkSweep` collection (step 5): mark from the runtime's roots and
/// every word the program's code may hold ([`crate::conservative`]), sweep
/// the traced objects left unmarked, then run the `drop`s of the counted
/// (resource) objects they were the last owners of. Without a complete
/// native scan or a certified WASI frame snapshot nothing is freed.
fn trace<H: GcHost + ?Sized>(h: &mut H, _pressure: bool) {
    // Native stack evidence and one-shot WASI evidence are disjoint.
    // A native coverage failure cannot borrow a WASI publication.
    let (scan_native, mut words) = match crate::conservative::coverage() {
        Ok(()) => (true, Vec::new()),
        #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
        Err("wasm") => match h.wasi_words(_pressure) {
            Some(words) => (false, words),
            None => {
                crate::roots::report_unavailable("wasm");
                return;
            }
        },
        Err(source) => {
            crate::roots::report_unavailable(source);
            return;
        }
    };
    if scan_native && crate::native::parks() {
        match h.parked_words(&mut words) {
            Ok(count) => crate::roots::report_parked(count, words.len()),
            Err(source) => {
                crate::roots::report_unavailable(source);
                return;
            }
        }
    }
    let Some(roots) = crate::roots::trace_roots(h) else {
        // Retain everything and rearm the threshold as for an incomplete
        // Counting pass. Do not retry at every allocation safepoint.
        h.rt_mut().heap.cycles_ran();
        return;
    };
    if scan_native {
        // The runtime itself (on the stack of an embedding or the driver) holds
        // its roots precisely, and stale words of its own (a chunk's bounds).
        let rt = std::ptr::from_ref(h.rt()) as usize;
        let hook = h.rt().heap.slab_code().and_then(|code| code.strategy().stack_words);
        crate::conservative::collect_words(rt..rt + std::mem::size_of::<Runtime>(), hook, &mut words);
        if (crate::roots::comparing() || crate::stack_maps::precise_only()) && crate::stack_maps::any() {
            compare_stack_maps(h.rt(), &roots, &mut words);
        }
    }
    #[cfg(not(all(target_arch = "wasm32", target_os = "wasi")))]
    h.rt_mut().heap.trace_and_sweep(&roots, &words);
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    let _reclaimed = if h.rt().finalizer_by_type.is_empty() {
        h.rt_mut().heap.trace_and_sweep(&roots, &words)
    } else {
        let (dead, counted) = h.rt().heap.trace_garbage(&roots, &words);
        if !_pressure
            && counted
            && let Some((ordered, due)) = h.rt().heap.synchronous_plan(&dead, |ty, fields| h.accepts_sync(ty, fields))
            && exact_cursor(h.rt(), due.len())
        {
            h.rt_mut().ffi_arg_roots.reserve(due.len() + 1);
            // SAFETY: the only intervening work checked the private cursor
            // and reserved host scratch. No other heap mutator can run.
            unsafe { h.rt_mut().heap.synchronous_commit(dead, ordered, &due) };
            h.rt_mut().heap.cycles_ran();
            #[cfg(feature = "rc-check")]
            h.rt().heap.rc_check();
            h.finish_sync(&due);
            return;
        }
        // SAFETY: a failed preflight cannot mutate the heap or invoke callbacks.
        let Some(n) = (unsafe { h.rt_mut().heap.trace_without_callbacks(dead, counted) }) else {
            // The census was complete. It is the release, not the
            // root selection, that the suspended caller cannot service.
            if crate::roots::reporting() {
                eprintln!("coil roots: wasi callback-risk retain-all");
            }
            h.rt_mut().heap.cycles_ran();
            return;
        };
        if crate::roots::reporting() {
            eprintln!("coil roots: wasi callback-free reclaimed={n}");
        }
        n
    };
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    if _pressure && std::env::var("COIL_ROOT_PARITY").as_deref() == Ok("report") {
        eprintln!("coil roots: wasi pressure header words={} reclaimed={}", words.len(), _reclaimed);
    }
    // No object the sweep left names one it freed.
    #[cfg(feature = "rc-check")]
    h.rt().heap.rc_check();
    h.rt_mut().heap.cycles_ran();
    if !h.rt().heap.counting.due.is_empty() {
        h.run_due_drops();
    }
}

/// The prototype's check of Cranelift's stack maps against the
/// conservative scan at this collection ([`crate::stack_maps`]): no slot a
/// map names may hold a word that points into an object but not at it, and
/// the report says how many objects only the frames' unmapped words keep.
/// The collection itself still marks from every conservative word, unless
/// `COIL_STACK_MAPS=precise` asks it to read the mapped frames precisely
/// (an experiment: a word a map misses is then freed while in use).
fn compare_stack_maps(rt: &Runtime, roots: &[u64], words: &mut Vec<u64>) {
    let walk = crate::stack_maps::walk(&crate::conservative::stack_spans());
    let misnamed = rt.heap.misnamed_words(&walk.precise);
    let precise = crate::stack_maps::precise_words(words, &walk);
    if crate::stack_maps::precise_only() {
        assert_eq!(misnamed, 0, "a stack map names a slot that holds no reference");
        *words = precise;
        return;
    }
    let freed = rt.heap.trace_garbage(roots, words).0.len();
    let freed_precise = rt.heap.trace_garbage(roots, &precise).0.len();
    if crate::roots::reporting() {
        eprintln!(
            "coil roots: gc stack-maps frames={} slots={} framed={} freed={freed} freed-precise={freed_precise} misnamed={misnamed}",
            walk.frames,
            walk.slots,
            walk.framed.len(),
        );
    }
    assert_eq!(misnamed, 0, "a stack map names a slot that holds no reference");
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
    strategy_collect(h, false);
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
        strategy_collect(h, true);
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A host with no roots of its own and nothing to run: the runtime's
    /// collectors alone.
    struct Bare(Box<Runtime>);

    impl GcHost for Bare {
        fn rt(&self) -> &Runtime {
            &self.0
        }

        fn rt_mut(&mut self) -> &mut Runtime {
            &mut self.0
        }

        fn host_roots(&self, _: &mut dyn FnMut(HostRoot)) {}

        fn run_pending(&mut self, _: Value, _: Option<u32>) {}
    }

    /// Each collecting strategy's collection leaves the threshold Coil
    /// computes (`mem::slab::next_threshold`), equal to the one Rust did,
    /// near overflow and with a cap below the floor too.
    // The `rc-check` build traces again after a fixed step instead.
    #[cfg(not(feature = "rc-check"))]
    #[test]
    fn both_collectors_leave_the_rust_threshold() {
        let options = |growth_factor, gc_threshold| common::MemoryOptions { growth_factor, gc_threshold, ..Default::default() };
        let cases = [
            (0, options(0, 0), usize::MAX),
            (usize::MAX / 3, options(3, 0), usize::MAX),
            (usize::MAX / 3 + 1, options(3, 0), usize::MAX),
            (usize::MAX / 2 + 1, options(0, 0), 1 << 50),
            (1 << 21, options(1, 4096), usize::MAX),
            (100, options(0, 1 << 30), 4096),
            (0, options(0, 0), 0),
        ];
        let strategies = [common::MemoryStrategy::Counting, common::MemoryStrategy::MarkSweep];
        for strategy in strategies {
            for (bytes, options, cap) in cases {
                let mut host = Bare(Box::new(Runtime::new()));
                host.0.heap.set_memory(strategy);
                let runs = host.0.heap.cycle_runs();
                // Live bytes the heap does not hold: a collection frees
                // none of them, so the threshold follows from what is left.
                let held = host.0.heap.size();
                host.0.heap.set_threshold_inputs_for_test(held.saturating_add(bytes), options, cap);
                strategy_collect(&mut host, false);
                assert_eq!(host.0.heap.cycle_runs(), runs + 1, "{strategy:?} ran");
                let left = host.0.heap.size();
                assert_eq!(
                    host.0.heap.gc_threshold_for_test(),
                    crate::memory::Heap::rust_threshold_for_test(left, options, cap),
                    "{strategy:?}: {left} bytes, {options:?}, cap {cap}",
                );
                // The heap's own count again, which its drop checks.
                host.0.heap.set_threshold_inputs_for_test(left - bytes, options, usize::MAX);
            }
        }
    }
}

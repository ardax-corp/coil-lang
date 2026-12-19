//! Synchronous ABI for the private Linux AOT lifetime driver.
use crate::collect::{CleanupStep, CleanupTurn, PendingCleanup};
use crate::driver::WaitAccess;

unsafe extern "C" {
    fn coil_bootstrap_generator_view(ctx: u64, facts: *const u64, empty: u64) -> u64;
    fn coil_bootstrap_pending_cleanup(ctx: u64, facts: *const u64, turn: u64) -> u64;
    fn coil_bootstrap_wait_access(ctx: u64, facts: *const u64, phase: u64) -> u64;
    fn coil_bootstrap_publish_stop(ctx: u64, state: u64, publish: u64) -> u64;
    fn coil_bootstrap_drive_cleanup(context: u64, owners: u64, callbacks: u64) -> u64;
    fn coil_bootstrap_claim_drop(ctx: u64, flags: u64, bit: u64) -> u64;
    fn coil_bootstrap_capture_span(ctx: u64, span: u64, count: u64) -> u64;
    fn coil_bootstrap_capture_homes(ctx: u64, span: u64, expected: u64) -> u64;
}

pub(crate) fn pending_cleanup(rt: &crate::runtime::Runtime, obj: crate::memory::Object, turn: CleanupTurn) -> PendingCleanup {
    use crate::memory::{CoroState, Object};
    let typed = |ty: u32| {
        let pc = rt.finalizer_by_type.get(&ty).copied();
        ([1, u64::from(ty), u64::from(obj.is_finalized()), u64::from(pc.is_some()), 0, 0], pc)
    };
    let (facts, pc): ([u64; 6], _) = match obj {
        Object::Instance(gc) => typed(gc.as_ref().type_id),
        Object::Enum(gc) => typed(gc.as_ref().type_id),
        Object::Coroutine(gc) => {
            let c = gc.as_ref();
            ([2, 0, 0, 0, u64::from(c.started), u64::from(c.state == CoroState::Suspended)], None)
        }
        _ => return PendingCleanup::Skip,
    };
    // SAFETY: only six scalar observations are borrowed. The registered
    // PC stays with the host and no borrow survives a callback.
    match (unsafe { coil_bootstrap_pending_cleanup(0, facts.as_ptr(), turn as u64) }, pc) {
        (1, _) => PendingCleanup::Close,
        (2, Some(pc)) => PendingCleanup::Drop(pc),
        _ => PendingCleanup::Skip,
    }
}

#[derive(Clone, Copy)]
pub(crate) enum WaitPhase {
    Publish = 0,
    Capture = 1,
    Retire = 2,
}

pub(crate) fn wait_access(rec: &crate::task::TaskRec, phase: WaitPhase, homes: bool, queued: usize) -> WaitAccess {
    use crate::task::{Block, Cancel, TaskState, Wake, STATUS_OK};
    let facts = [
        u64::from(rec.started),
        u64::from(rec.cancel != Cancel::None),
        u64::from(rec.shield),
        match rec.state { TaskState::Blocked => 1, TaskState::Ready => 2, _ => 0 },
        match rec.block { None => 0, Some(Block::Cond(_)) => 1, _ => 2 },
        match rec.wake { None => 0, Some(Wake::Status(STATUS_OK)) => 1, _ => 2 },
        u64::from(rec.wait_published),
        u64::from(rec.notified_wait.is_some()),
        u64::from(homes),
        queued as u64,
    ];
    // SAFETY: the ten scalar facts are borrowed only for this call.
    match unsafe { coil_bootstrap_wait_access(0, facts.as_ptr(), phase as u64) } {
        1 => WaitAccess::Homes,
        2 => WaitAccess::Recheck,
        _ => WaitAccess::Defer,
    }
}

/// Bound to the task or generator, never to a reusable stack address.
#[derive(Default, Debug)]
pub(crate) struct Stop([u64; 2]);

impl Stop {
    pub(crate) fn update(&mut self, publish: bool) -> u64 {
        // SAFETY: this exclusive two-word borrow ends before a switch.
        unsafe { coil_bootstrap_publish_stop(0, self.0.as_mut_ptr() as u64, u64::from(publish)) }
    }

    /// Shared admission for counted edge enumeration and cycle close.
    pub(crate) fn generator_view(&self, started: bool, suspended: bool, frame: (u64, u64)) -> Option<(u64, u64)> {
        let [last, live] = self.0;
        let facts = [u64::from(started), u64::from(suspended), last, live, frame.0, frame.1];
        // SAFETY: only the six local facts are read, never the frame.
        let admit = unsafe { coil_bootstrap_generator_view(0, facts.as_ptr(), crate::native::GEN_FRAME_EMPTY) };
        (admit == 1).then_some(frame)
    }

    /// # Safety
    /// The caller holds the stopped generator and its selected homes
    /// live. No frame or token is retained by the collector.
    pub(crate) unsafe fn capture(&self, base: u64, mask: u64, out: &mut [u64; 64]) -> Option<usize> {
        let [last, live] = self.0;
        // SAFETY: the live generation is checked before dereferencing.
        unsafe { read_homes(base as *const u64, mask, last, live, out, false) }
    }

    pub(crate) fn current(&self) -> Option<u64> {
        let [last, live] = self.0;
        (live != 0 && live == last).then_some(live)
    }
}

struct Execution<'a>(&'a mut dyn FnMut(CleanupStep) -> bool);

/// SAFETY: private direct import. The driver borrows this invocation's
/// execution context exclusively, once per synchronous operation.
#[unsafe(no_mangle)]
unsafe extern "C" fn coil_cleanup_host(context: u64, op: u64, index: usize) -> u64 {
    let Execution(execute) = unsafe { &mut *(context as *mut Execution<'_>) };
    use CleanupStep::*;
    u64::from(execute(match op {
        1 => Retain(index),
        2 => Enter,
        3 => Invoke(index),
        4 => Leave,
        5 => Release(index),
        _ => unreachable!("invalid cleanup operation"),
    }))
}

pub(super) fn drive(owners: usize, callbacks: usize, execute: &mut dyn FnMut(CleanupStep) -> bool) {
    let mut context = Execution(execute);
    // SAFETY: no address escapes. A nested batch gets a separate context.
    unsafe { coil_bootstrap_drive_cleanup(&raw mut context as u64, owners as u64, callbacks as u64) };
}

pub(super) fn claim(obj: crate::memory::Object) -> bool {
    let flags = obj.addr() + crate::memory::HEADER_FLAGS_OFFSET as u64;
    // SAFETY: the live slot's flags are an interior-mutable byte, owned
    // by this mutator, as in Object::claim_finalizer.
    unsafe { coil_bootstrap_claim_drop(0, flags, u64::from(crate::memory::FINALIZED_BIT)) != 0 }
}

pub(super) fn capture(words: &[common::Value], kinds: &[u8], mut visit: impl FnMut(u64, u8)) {
    const _: () = assert!(common::WORD_UNKNOWN == 0);
    let mut out = [[0u64; 2]; 64];
    for (i, chunk) in words.chunks(64).enumerate() {
        let kinds = kinds.get(i * 64..).unwrap_or_default();
        let span = [chunk.as_ptr() as u64, kinds.as_ptr() as u64, kinds.len() as u64, out.as_mut_ptr() as u64];
        // SAFETY: Value is a transparent word. At most one row per input.
        let n = unsafe { coil_bootstrap_capture_span(0, span.as_ptr() as u64, chunk.len() as u64) };
        for &[addr, kind] in &out[..n as usize] {
            visit(addr, kind as u8);
        }
    }
}

/// # Safety
/// The native call chain and the homes it names stay live until return.
pub(super) unsafe fn active(mut record: u64, out: &mut [u64; 64], oracle: bool, mut visit: impl FnMut(u64)) -> bool {
    use crate::native::ACTIVE_HOMES_TAG;
    while record != 0 {
        let n = if oracle {
            let p = record as *const u64;
            // SAFETY: all records contain next and site. Only the compiler
            // tag authorizes the extra two words.
            unsafe {
                record = *p;
                if *p.add(1) >> 32 != ACTIVE_HOMES_TAG >> 32 { continue }
                reference_homes(*p.add(2) as *const u64, *p.add(3), out)
            }
        } else {
            let mut span = [record, ACTIVE_HOMES_TAG, out.as_mut_ptr() as u64, 0];
            // SAFETY: the live cursor is private to this call. One frame
            // has at most 64 selected homes and no callback can intervene.
            let n = unsafe { coil_bootstrap_capture_homes(0, span.as_mut_ptr() as u64, 0) };
            if n > 64 || span[0] == record { return false }
            record = span[0];
            n as usize
        };
        for &word in &out[..n] {
            if word & !1 != 0 { visit(word & !1); }
        }
    }
    true
}

unsafe fn reference_homes(base: *const u64, mask: u64, out: &mut [u64; 64]) -> usize {
    let mut n = 0;
    for i in 0..64 {
        if mask & (1 << i) != 0 {
            // SAFETY: the caller provided a live mask and generation.
            out[n] = unsafe { *base.add(i) };
            n += 1;
        }
    }
    n
}

/// # Safety
/// All selected words must be live and initialized for this call.
pub(super) unsafe fn read_homes(base: *const u64, mask: u64, generation: u64, expected: u64, out: &mut [u64; 64], oracle: bool) -> Option<usize> {
    if expected == 0 { return None }
    if oracle {
        if generation != expected { return None }
        // SAFETY: the selected words are still lent by the same stop.
        return Some(unsafe { reference_homes(base, mask, out) });
    }
    // SAFETY: same mask and lifetime as the oracle.
    unsafe { homes(base, mask, generation, expected, out) }
}

unsafe fn homes(base: *const u64, mask: u64, generation: u64, expected: u64, out: &mut [u64; 64]) -> Option<usize> {
    assert_ne!(expected, 0);
    let span = [base as u64, mask, out.as_mut_ptr() as u64, generation];
    // SAFETY: one output per selected word, at most 64.
    let n = unsafe { coil_bootstrap_capture_homes(0, span.as_ptr() as u64, expected) };
    (n == u64::from(mask.count_ones())).then_some(n as usize)
}

#[cfg(test)]
mod tests {
    use super::*;
    use CleanupStep::*;

    #[test]
    fn generator_cycle_admission_requires_a_current_stop_and_complete_map() {
        use crate::native::GEN_FRAME_EMPTY;
        let mut stop = Stop::default();
        let words = [17u64, 23];
        let frame = (words.as_ptr() as u64, 2);
        assert_eq!(stop.generator_view(true, true, frame), None);
        stop.update(true);
        assert_eq!(stop.generator_view(false, true, frame), None);
        assert_eq!(stop.generator_view(true, false, frame), None);
        assert_eq!(stop.generator_view(true, true, (0, 0)), None);
        assert_eq!(stop.generator_view(true, true, (GEN_FRAME_EMPTY, 1)), None);
        let empty = (GEN_FRAME_EMPTY, 0);
        assert_eq!(stop.generator_view(true, true, empty), Some(empty));
        assert_eq!(stop.generator_view(true, true, frame), Some(frame));
        assert_eq!(Stop([2, 1]).generator_view(true, true, frame), None);
        stop.update(false);
        assert_eq!(stop.generator_view(true, true, frame), None);
    }

    #[test]
    fn pending_drop_rechecks_registration_and_claim_at_each_turn() {
        use crate::memory::{ObjInstance, Object};
        use crate::runtime::Runtime;
        use CleanupTurn::*;
        use PendingCleanup::*;
        for turn in [Scope, ZeroCount] {
            let mut rt = Runtime::new();
            let (obj, _) = rt.heap.alloc(ObjInstance::with_type_id_and_fields(7, 1), Object::Instance);
            let v = common::Value::from(obj.addr());
            rt.heap.rc_retain(v);
            assert_eq!(pending_cleanup(&rt, obj, turn), Skip);
            rt.register_finalizer(7, 42);
            assert_eq!(pending_cleanup(&rt, obj, turn), Drop(42));
            assert!(!obj.is_finalized());
            // An earlier parent callback claimed this retained child.
            assert!(claim(obj));
            assert_eq!(pending_cleanup(&rt, obj, turn), Skip);
            rt.heap.rc_drop(v);
        }
    }

    #[test]
    fn only_the_due_queue_can_close_a_started_suspended_generator() {
        use CleanupTurn::*;
        let select = |facts: [u64; 6], turn: CleanupTurn| {
            // SAFETY: all six words remain live for the call.
            unsafe { coil_bootstrap_pending_cleanup(0, facts.as_ptr(), turn as u64) }
        };
        for turn in [Scope, ZeroCount] {
            assert_eq!(select([0; 6], turn), 0);
            assert_eq!(select([1, 0, 0, 1, 0, 0], turn), 0);
            assert_eq!(select([2, 0, 0, 0, 0, 1], turn), 0);
            assert_eq!(select([2, 0, 0, 0, 1, 0], turn), 0);
        }
        assert_eq!(select([2, 0, 0, 0, 1, 1], Scope), 0);
        assert_eq!(select([2, 0, 0, 0, 1, 1], ZeroCount), 1);
    }

    #[test]
    fn stopped_wait_requires_a_complete_exclusive_loan() {
        use crate::task::{Block, Cancel, TaskRec, TaskState, Wake};
        use WaitAccess::*;
        use WaitPhase::*;
        let mut rec = TaskRec::new(None, 1);
        rec.block = Some(Block::Cond(1));
        rec.state = TaskState::Blocked;
        assert_eq!(wait_access(&rec, Publish, true, 0), Defer);
        rec.started = true;
        assert_eq!(wait_access(&rec, Publish, false, 0), Defer);
        assert_eq!(wait_access(&rec, Publish, true, 0), Homes);
        assert_eq!(wait_access(&rec, Capture, true, 0), Defer);
        rec.wait_published = true;
        assert_eq!(wait_access(&rec, Publish, true, 0), Defer);
        for phase in [Capture, Retire] {
            assert_eq!(wait_access(&rec, phase, true, 0), Homes);
            assert_eq!(wait_access(&rec, phase, false, 0), Defer);
            rec.shield = 1;
            assert_eq!(wait_access(&rec, phase, true, 0), Defer);
            rec.shield = 0;
            rec.cancel = Cancel::Requested;
            assert_eq!(wait_access(&rec, phase, true, 0), Defer);
            rec.cancel = Cancel::None;
            rec.wake = Some(Wake::Unit);
            assert_eq!(wait_access(&rec, phase, true, 0), Defer);
            rec.wake = None;
            rec.block = Some(Block::Join(1));
            assert_eq!(wait_access(&rec, phase, true, 0), Defer);
            rec.block = Some(Block::Cond(1));
        }
    }

    #[test]
    fn receipt_only_allows_terminal_revalidation_of_a_single_ready_child() {
        use crate::task::{Cancel, TaskRec, Wake, STATUS_OK, STATUS_CANCELLED};
        use WaitAccess::*;
        use WaitPhase::*;
        let mut rec = TaskRec::new(None, 1);
        rec.started = true;
        rec.wake = Some(Wake::Status(STATUS_OK));
        assert_eq!(wait_access(&rec, Retire, false, 1), Defer);
        rec.notified_wait = std::num::NonZeroUsize::new(64);
        assert_eq!(wait_access(&rec, Retire, false, 1), Recheck);
        assert_eq!(wait_access(&rec, Capture, false, 1), Defer);
        assert_eq!(wait_access(&rec, Publish, true, 1), Defer);
        assert_eq!(wait_access(&rec, Retire, true, 1), Defer);
        for queued in [0, 2] {
            assert_eq!(wait_access(&rec, Retire, false, queued), Defer);
        }
        rec.wait_published = true;
        assert_eq!(wait_access(&rec, Retire, false, 1), Defer);
        rec.wait_published = false;
        rec.cancel = Cancel::Unwinding;
        assert_eq!(wait_access(&rec, Retire, false, 1), Defer);
        rec.cancel = Cancel::None;
        rec.wake = Some(Wake::Status(STATUS_CANCELLED));
        assert_eq!(wait_access(&rec, Retire, false, 1), Defer);
    }

    #[test]
    fn active_cursor_skips_untagged_records_and_strips_niche_bits() {
        let homes = [9u64, 16, 24];
        let tail = [0, crate::native::ACTIVE_HOMES_TAG | 2, homes.as_ptr() as u64, 5];
        let head = [tail.as_ptr() as u64, 1];
        for oracle in [false, true] {
            let mut roots = vec![];
            // SAFETY: the chain and all its homes are live arrays.
            assert!(unsafe { active(head.as_ptr() as u64, &mut [0; 64], oracle, |word| roots.push(word)) });
            assert_eq!(roots, [8, 24]);
        }
    }

    #[test]
    fn stop_is_revoked_before_reuse_and_never_wraps() {
        let mut stop = Stop::default();
        assert_eq!(stop.update(true), 1);
        assert_eq!(stop.current(), Some(1));
        stop.update(false);
        assert_eq!(stop.current(), None);
        assert_eq!(stop.update(true), 2);
        let mut exhausted = Stop([u64::MAX, 0]);
        assert_eq!(exhausted.update(true), 0);
        assert_eq!(exhausted.current(), None);
    }

    #[test]
    fn capture_is_sparse_and_rejects_stale_stops_before_reading() {
        let mut words = [0; 64];
        words[0] = 11;
        words[1] = 22;
        words[63] = 33;
        let mut out = [0; 64];
        // SAFETY: the stale generation must reject even a revoked base.
        assert_eq!(unsafe { homes(std::ptr::null(), 1, 7, 8, &mut out) }, None);
        // SAFETY: both selected homes are initialized and in bounds.
        assert_eq!(unsafe { homes(words.as_ptr(), 1 | (1 << 63), 8, 8, &mut out) }, Some(2));
        assert_eq!(out[..2], [11, 33]);
    }

    #[test]
    fn capture_preserves_static_kinds_across_chunks() {
        let mut words = [common::Value::from(0u64); 66];
        words[63] = common::Value::from(11u64);
        words[64] = common::Value::from(12u64);
        words[65] = common::Value::from(14u64);
        let mut kinds = [common::WORD_SCALAR; 65];
        kinds[64] = common::WORD_POINTER;
        let mut rows = vec![];
        capture(&words, &kinds, |word, kind| rows.push((word, kind)));
        assert_eq!(rows, [(10, common::WORD_SCALAR), (12, common::WORD_POINTER), (14, common::WORD_UNKNOWN)]);
    }

    #[test]
    fn failed_callback_still_releases_every_owner() {
        let mut events = Vec::new();
        drive(2, 2, &mut |op| {
            events.push(match op {
                Retain(i) => 10 + i,
                Enter => 20,
                Invoke(i) => 30 + i,
                Leave => 40,
                Release(i) => 50 + i,
            });
            !matches!(op, Invoke(_))
        });
        assert_eq!(events, [10, 11, 20, 30, 40, 50, 51]);
    }

    #[test]
    fn claim_only_changes_the_once_bit() {
        let mut flags = 0x41u8;
        let at = &raw mut flags as u64;
        // SAFETY: this test owns the live byte across both claims.
        unsafe {
            assert_eq!(coil_bootstrap_claim_drop(0, at, 8), 1);
            assert_eq!(coil_bootstrap_claim_drop(0, at, 8), 0);
        }
        assert_eq!(flags, 0x49);
    }
}

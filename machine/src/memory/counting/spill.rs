//! A checked Coil destruction schedule for local enum buffers.
use super::super::*;

unsafe extern "C" {
    fn coil_bootstrap_rc_spill_plan(ctx: *const u64, width: u64, kinds: u64) -> u64;
}

fn schedule(width: usize, kinds: common::PackedKinds) -> u64 {
    // SAFETY: spill.coil is a scalar function and never uses the context.
    unsafe { coil_bootstrap_rc_spill_plan(std::ptr::null(), width as u64, kinds.into()) }
}

// Check every owner, including repeats, and both terminal actions before
// the first decrement. A rejected plan has no effect on normal release.
fn accepts(mut plan: u64, width: usize, kinds: common::PackedKinds) -> bool {
    if !(5..=8).contains(&width) || kinds >> (2 * width) != 0 {
        return false;
    }
    for i in 0..width {
        match common::packed_word_kind(kinds, i) {
            common::WORD_POINTER if plan & 15 == i as u64 + 1 => plan >>= 4,
            common::WORD_BYTE | common::WORD_SCALAR => {}
            _ => return false,
        }
    }
    plan == 0xef
}

impl Heap {
    /// Called only after release_action accepted the last owner. No
    /// safepoint or child disposal intervenes between validation and reuse.
    pub(super) fn release_owned_spill(&mut self, gc: RefEnum, stack: &mut Vec<Object>) -> bool {
        let obj = Object::Enum(gc);
        let payload = &gc.as_ref().payload;
        let cap = payload.spill_capacity();
        if cap == 0
            || gc.as_ref().type_id != 0
            || !self.counting.frees
            || self.counting.resources_only
            || !self.rc_counting()
            || obj.generation() & GEN_YOUNG == 0
            || obj.is_xheap()
            || obj.is_traced()
            || obj.is_shared()
            || obj.is_pinned()
            || obj.is_finalized()
            || obj.is_weak_target()
            || obj.rc_count() != 0
            || !self.slab.contains_slot(obj.addr())
        {
            return false;
        }
        let words = payload.as_slice();
        let kinds = payload.kinds();
        let plan = schedule(words.len(), kinds);
        if cap < words.len() || !accepts(plan, words.len(), kinds) {
            return false;
        }
        let mut owners = [None; 8];
        let mut n = 0;
        let mut pending = plan;
        while pending & 15 != 15 {
            let lane = (pending & 15) as usize - 1;
            let word = words[lane];
            pending >>= 4;
            let addr = word.heap_addr() & !1;
            if addr == 0 {
                continue;
            }
            if !self.slab.contains_slot(addr) {
                return false;
            }
            let Some(child) = self.rc_object(word) else {
                return false;
            };
            if child.is_xheap() || child.is_traced() || child.rc_count() == 0 {
                return false;
            }
            owners[lane] = Some(child);
            n += 1;
        }
        stack.reserve(n);
        // Replay only the validated schedule. No fallback after this point.
        let mut pending = plan;
        loop {
            let op = pending & 15;
            pending >>= 4;
            match op {
                1..=8 => {
                    if let Some(child) = owners[op as usize - 1]
                        && self.rc_dec_obj(child)
                    {
                        stack.push(child);
                    }
                }
                15 => {
                    // Take the unique buffer token. Its typed Drop uses the
                    // original allocator. Only the fixed slot charge remains.
                    let buffer =
                        std::mem::replace(&mut gc.payload_mut().payload, EnumPayload::empty());
                    self.counts.alloc_bytes -= cap * std::mem::size_of::<Value>();
                    drop(buffer);
                }
                14 => {
                    // SAFETY: zero owners, no pending cleanup, all children
                    // transferred, and the payload is now empty.
                    unsafe { self.rc_free(obj) };
                    return true;
                }
                _ => unreachable!("validated spill operation"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::{WORD_POINTER as P, WORD_SCALAR as S, pack_word_kinds};

    #[test]
    fn spill_schedules_cover_all_packed_rows() {
        for width in 5..=8 {
            for kinds in 0..1 << (width * 2) {
                let plan = schedule(width, kinds);
                let known =
                    (0..width).all(|i| common::packed_word_kind(kinds, i) != common::WORD_UNKNOWN);
                assert_eq!(plan != 0, known);
                assert_eq!(accepts(plan, width, kinds), known);
            }
        }
        let kinds = pack_word_kinds([P, S, S, S, P]);
        for invalid in [0xef1, 0xef11, 0xef15, 0xfe51, 0xf51, 0x1ef51] {
            assert!(!accepts(invalid, 5, kinds));
        }
        assert_eq!(schedule(4, kinds), 0);
        assert_eq!(schedule(9, kinds), 0);
        assert_eq!(schedule(5, kinds | 1024), 0);
    }

    #[test]
    fn spill_returns_owners_and_full_capacity_charge() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.set_nursery(true);
        let (child, _) = heap.alloc(
            ObjEnum::new(0, EnumPayload::one(Value::from(2i64))),
            Object::Enum,
        );
        child.rc_inc();
        let baseline = (heap.counts.live_count, heap.counts.alloc_bytes);
        let v = Value::from(child.addr());
        let mut stack = Vec::new();
        for _ in 0..64 {
            let mut words = Vec::with_capacity(12);
            words.extend([v, Value::default(), Value::default(), Value::default(), v]);
            let payload = EnumPayload::from_vec(words).with_kinds(pack_word_kinds([P, S, S, S, P]));
            let (obj, gc) = heap.alloc(ObjEnum::new(1, payload), Object::Enum);
            assert_eq!(child.rc_count(), 3);
            obj.rc_inc();
            assert!(!heap.release_owned_spill(gc, &mut stack));
            assert_eq!(child.rc_count(), 3);
            assert!(obj.rc_dec());
            assert!(heap.release_owned_spill(gc, &mut stack));
            assert!(stack.is_empty());
            assert_eq!(child.rc_count(), 1);
            assert_eq!((heap.counts.live_count, heap.counts.alloc_bytes), baseline);
        }
        assert_eq!(heap.rc_drop(v), 1);
    }
}

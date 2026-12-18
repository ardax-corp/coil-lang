//! A checked Coil destruction schedule for local enum and instance buffers.
use super::super::*;

unsafe extern "C" {
    fn coil_bootstrap_rc_spill_plan(ctx: *const u64, width: u64, kinds: u64) -> u64;
}

fn schedule(shape: usize, kinds: common::PackedKinds) -> u64 {
    // SAFETY: spill.coil is a scalar function and never uses the context.
    unsafe { coil_bootstrap_rc_spill_plan(std::ptr::null(), shape as u64, kinds.into()) }
}

// Check every owner, including repeats, and the terminal actions before
// the first decrement. A rejected plan has no effect on normal release.
fn accepts(plan: u64, width: usize, kinds: common::PackedKinds) -> bool {
    accepts_storage(plan, width, kinds, width <= INSTANCE_INLINE_FIELDS)
}

fn accepts_storage(mut plan: u64, width: usize, kinds: common::PackedKinds, in_slot: bool) -> bool {
    if !(1..=13).contains(&width) || kinds >> (2 * width) != 0 {
        return false;
    }
    for i in 0..width {
        match common::packed_word_kind(kinds, i) {
            common::WORD_POINTER if plan & 15 == i as u64 + 1 => plan >>= 4,
            common::WORD_BYTE | common::WORD_SCALAR => {}
            _ => return false,
        }
    }
    plan == if in_slot { 0xe } else { 0xef }
}

// A single flat field with its scalar tag immediately after the payload.
// Only the two checked Coil schedules are shared. Each retirement reads
// the current class trailer and tag, just as the slot visitor does.
fn tagged_pair_plan(row: &[u8], words: &[Value]) -> u64 {
    use common::{WORD_POINTER, WORD_SCALAR, WORD_TAGGED};
    if words.len() != 2
        || row.len() != 2 + common::TAGGED_ENTRY_BYTES
        || !row.starts_with(&[WORD_TAGGED, WORD_SCALAR, 1, 0])
        || words[1].bits() >= 64
    {
        return 0;
    }
    static PLANS: std::sync::OnceLock<[u64; 3]> = std::sync::OnceLock::new();
    let plans = PLANS.get_or_init(|| {
        let mut table = [0; 3];
        for kind in [WORD_SCALAR, WORD_POINTER] {
            let kinds = common::pack_word_kinds([kind, WORD_SCALAR]);
            let plan = schedule(2, kinds);
            assert!(accepts(plan, 2, kinds), "invalid tagged pair disposal plan");
            table[usize::from(kind)] = plan;
        }
        table
    });
    let kind = common::ClassSlotKinds::new(row, 2).next_kind(words);
    plans[usize::from(kind)]
}

// For a single generic field the class row says nothing about the
// payload. The instance records its actual kind, which a later stamp
// can refine. Never cache that kind by type id or infer it from bits.
fn generic_cell_plan(row: &[u8], own: common::PackedKinds) -> u64 {
    use common::{WORD_POINTER, WORD_SCALAR, WORD_UNKNOWN};
    if row != [WORD_UNKNOWN] || (own != u32::from(WORD_POINTER) && own != u32::from(WORD_SCALAR)) {
        return 0;
    }
    static PLANS: std::sync::OnceLock<[u64; 3]> = std::sync::OnceLock::new();
    let plans = PLANS.get_or_init(|| {
        let mut table = [0; 3];
        for kind in [WORD_SCALAR, WORD_POINTER] {
            let kinds = common::pack_word_kinds([kind]);
            let plan = schedule(1, kinds);
            assert!(
                accepts(plan, 1, kinds),
                "invalid generic cell disposal plan"
            );
            table[usize::from(kind)] = plan;
        }
        table
    });
    plans[own as usize]
}

impl Heap {
    // A complete nominal class row overrides construction hints in
    // ClassSlotKinds. Tagged and generic fields require live facts.
    // The cache fits thirteen edges plus F and E.
    pub(in crate::memory::heap) fn instance_disposal_plan(index: usize, row: &[u8]) -> u64 {
        if index == 0
            || !index.is_multiple_of(2)
            || index / 2 >= common::RECORD_TYPE_ID_BASE as usize
            || !(1..=13).contains(&row.len())
            || !row.contains(&common::WORD_POINTER)
            || !row.iter().all(|&k| {
                matches!(
                    k,
                    common::WORD_SCALAR | common::WORD_BYTE | common::WORD_POINTER
                )
            })
        {
            return 0;
        }
        let kinds = common::pack_word_kinds(row.iter().copied());
        // Shape bit 4 belongs only to the private Coil planner. Check
        // the resulting terminal against the actual storage before use.
        let trailing = row.len() > INSTANCE_INLINE_FIELDS && row.len() <= INSTANCE_WIDE_FIELDS;
        let shape = row.len() | (usize::from(trailing) << 4);
        let plan = schedule(shape, kinds);
        if accepts_storage(plan, row.len(), kinds, row.len() <= INSTANCE_WIDE_FIELDS) {
            plan
        } else {
            0
        }
    }

    // Only the field sequence is static. The worklist has just checked
    // release_action for this parent. Resolve every occurrence afresh
    // before decrementing any child and keep the normal LIFO worklist.
    // The caller executes E with rc_free, including weak and allocator hooks.
    #[inline]
    pub(super) fn retire_slot_children(&self, obj: Object, stack: &mut Vec<Object>) -> bool {
        let Object::Instance(gc) = obj else {
            return false;
        };
        let i = gc.as_ref();
        if self.memory != common::MemoryStrategy::Counting {
            return false;
        }
        let width = i.slot_len();
        if width <= INSTANCE_INLINE_FIELDS {
            if !i.slots_are_inline() {
                return false;
            }
        } else if width > INSTANCE_WIDE_FIELDS || !i.slots_trail() {
            return false;
        }
        let Some(layout) = self.class_layout.get(common::type_kinds_index(i.type_id)) else {
            return false;
        };
        let words = i.slots();
        let mut plan = layout.disposal_plan(words.len());
        if plan == 0
            && width == 1
            && (1..common::RECORD_TYPE_ID_BASE).contains(&i.type_id)
            && !self.never_copied(i.type_id)
            && !obj.is_xheap()
            && !obj.is_pinned()
        {
            plan = generic_cell_plan(self.class_field_kinds(i.type_id), i.own_kinds());
        }
        if plan == 0 && width == 2 && (1..common::RECORD_TYPE_ID_BASE).contains(&i.type_id) {
            plan = tagged_pair_plan(self.class_field_kinds(i.type_id), words);
        }
        if plan == 0 {
            return false;
        }
        let base = stack.len();
        while plan != 0xe {
            let field = (plan & 15) as usize - 1;
            if let Some(child) = self.rc_object_of_kind(words[field], common::WORD_POINTER) {
                stack.push(child);
            }
            plan >>= 4;
        }
        #[cfg(debug_assertions)]
        {
            let mut expected = Vec::new();
            self.reference_children(obj, &mut expected);
            assert!(
                stack[base..]
                    .iter()
                    .map(Object::addr)
                    .eq(expected.iter().map(Object::addr))
            );
        }
        self.retire_resolved_children(stack, base);
        true
    }

    /// Called only after release_action accepted the last owner. No
    /// safepoint or child disposal intervenes between validation and reuse.
    #[inline(never)]
    pub(super) fn release_owned_spill(&mut self, obj: Object, stack: &mut Vec<Object>) -> bool {
        let mut copies = 1;
        let mut second = 0;
        let mut second_slots = 0u16;
        let (payload, plan) = match &obj {
            Object::Enum(gc) => {
                let e = gc.as_ref();
                let width = e.payload.len();
                if e.type_id != 0 || !(5..=8).contains(&width) {
                    return false;
                }
                let kinds = e.payload.kinds();
                let plan = schedule(width, kinds);
                if !accepts(plan, width, kinds) {
                    return false;
                }
                (&e.payload, plan)
            }
            Object::Instance(gc) => {
                let i = gc.as_ref();
                if !(1..common::RECORD_TYPE_ID_BASE).contains(&i.type_id) {
                    return false;
                }
                let index = common::type_kinds_index(i.type_id);
                let Some(layout) = self.class_layout.get(index) else {
                    return false;
                };
                if i.slot_len() <= INSTANCE_WIDE_FIELDS {
                    return false;
                }
                let plan = layout.disposal_plan(i.slot_len());
                if plan == 0 {
                    return false;
                }
                // Record positions in schedule order, not storage order. Two
                // identities need at most two local proofs, even across niches.
                if plan > u64::from(u32::MAX) {
                    let words = i.storage.as_slice();
                    let addr = words[(plan & 15) as usize - 1].heap_addr() & !1;
                    if addr == 0 {
                        return false;
                    }
                    let mut rest = plan >> 4;
                    while rest & 15 != 15 {
                        let next = words[(rest & 15) as usize - 1].heap_addr() & !1;
                        if next != addr {
                            if next == 0 || (second != 0 && second != next) {
                                return false;
                            }
                            second = next;
                            second_slots |= 1 << copies;
                        }
                        rest >>= 4;
                        copies += 1;
                    }
                }
                // Recheck identity and finalizer registration at use time.
                if self.never_copied(i.type_id) || self.memory != common::MemoryStrategy::Counting {
                    return false;
                }
                (&i.storage, plan)
            }
            _ => return false,
        };
        let cap = payload.spill_capacity();
        if cap < payload.len()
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
        // A complete instance schedule has at most thirteen owners.
        let mut owners: [Option<Object>; 13] = [None; 13];
        let mut slots = 0;
        let mut n = 0;
        let mut replay = plan;
        let mut pending = plan;
        while pending & 15 != 15 {
            let lane = (pending & 15) as usize - 1;
            let word = words[lane];
            pending >>= 4;
            let addr = word.heap_addr() & !1;
            if addr == 0 {
                slots += 1;
                continue;
            }
            if !self.slab.contains_slot(addr) {
                return false;
            }
            let Some(child) = self.rc_object_of_kind(word, common::WORD_POINTER) else {
                return false;
            };
            let count = child.rc_count();
            if child.is_xheap() || child.is_traced() || count == 0 {
                return false;
            }
            // The instance may repeat an owner. Certify its multiplicity
            // before any count changes, even for different niche bits.
            if matches!(obj, Object::Instance(_))
                && (count >= COUNT_IMMORTAL - 1
                    || (count as usize <= n
                        && owners[..slots]
                            .iter()
                            .flatten()
                            .filter(|o| o.addr() == addr)
                            .count()
                            >= count as usize))
            {
                return false;
            }
            if copies > 1 {
                let repeats = second_slots.count_ones() as usize;
                if (count as usize) < copies - repeats {
                    return false;
                }
                let other = if repeats != 0 {
                    if !self.slab.contains_slot(second) {
                        return false;
                    }
                    let Some(other) =
                        self.rc_object_of_kind(Value::from(second), common::WORD_POINTER)
                    else {
                        return false;
                    };
                    let count = other.rc_count();
                    if other.is_xheap()
                        || other.is_traced()
                        || count >= COUNT_IMMORTAL - 1
                        || (count as usize) < repeats
                    {
                        return false;
                    }
                    other
                } else {
                    child
                };
                // The position mask is the validated Coil edge sequence.
                // Only two children can reach zero. Leave the buffer and
                // slot opcodes for the common interpreter below.
                stack.reserve(2);
                for _ in 0..copies {
                    let current = if second_slots & 1 == 0 { child } else { other };
                    if self.rc_dec_obj(current) {
                        stack.push(current);
                    }
                    second_slots >>= 1;
                    replay >>= 4;
                }
                break;
            }
            owners[slots] = Some(child);
            slots += 1;
            n += 1;
        }
        stack.reserve(n);
        // Replay only the validated schedule. No fallback after this point.
        let mut pending = replay;
        let mut cursor = 0;
        loop {
            let op = pending & 15;
            pending >>= 4;
            match op {
                1..=13 => {
                    let current = owners[cursor];
                    cursor += 1;
                    if let Some(child) = current
                        && self.rc_dec_obj(child)
                    {
                        stack.push(child);
                    }
                }
                15 => {
                    // Take the unique buffer token. Its typed Drop uses the
                    // original allocator. Only the fixed slot charge remains.
                    let payload = match &obj {
                        Object::Enum(gc) => &mut gc.payload_mut().payload,
                        Object::Instance(gc) => &mut gc.payload_mut().storage,
                        _ => unreachable!("validated buffer owner"),
                    };
                    let buffer = std::mem::replace(payload, EnumPayload::empty());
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
        for width in 1..=8 {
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

    fn instance_heap(row: &[u8]) -> Heap {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        heap.set_nursery(true);
        heap.set_class_word_kinds(vec![Box::default(), Box::default(), row.into()].into());
        heap
    }

    #[test]
    fn inline_schedule_preserves_aliases_and_terminal_order() {
        let mut heap = instance_heap(&[P, P, P, P]);
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        let (held, _) = heap.alloc(ObjString::from("held"), Object::String);
        held.rc_inc();
        let fields = [a.addr(), b.addr(), held.addr(), a.addr() | 1];
        let (obj, _) = heap.alloc(
            ObjInstance::with_slots(1, fields.map(Value::from).to_vec()),
            Object::Instance,
        );
        let mut stack = vec![held];
        assert_eq!((a.rc_count(), b.rc_count(), held.rc_count()), (2, 1, 2));
        assert!(heap.retire_slot_children(obj, &mut stack));
        assert_eq!((a.rc_count(), b.rc_count(), held.rc_count()), (0, 0, 1));
        assert!(
            stack
                .iter()
                .map(Object::addr)
                .eq([held.addr(), b.addr(), a.addr()])
        );
        // SAFETY: the unowned parent has retired every child and has no finalizer.
        unsafe { heap.rc_free(obj) };
        assert_eq!(heap.rc_release(a), 1);
        assert_eq!(heap.rc_release(b), 1);
        assert!(heap.rc_dec_obj(held));
        assert_eq!(heap.rc_release(held), 1);
    }

    #[test]
    fn inline_schedule_requires_complete_nominal_rows() {
        for (index, row) in [
            (0, [P, S]),
            (3, [S, P]),
            (2, [P, common::WORD_UNKNOWN]),
            (2, [common::WORD_TAGGED, P]),
            (2, [S, S]),
        ] {
            assert_eq!(ClassLayout::new(index, &row).disposal_plan(2), 0);
        }
        let layout = ClassLayout::new(2, &[S, P]);
        assert_eq!(layout.disposal_plan(1), 0);
        assert_eq!(layout.disposal_plan(2), 0xe2);
        assert_eq!(layout.scalar_prefix(), 1);
        assert!(!accepts(0xef2, 2, pack_word_kinds([S, P])));
    }

    #[test]
    fn generic_cell_requires_a_single_current_construction_kind() {
        use common::WORD_UNKNOWN as U;
        assert_eq!(generic_cell_plan(&[U], pack_word_kinds([S])), 0xe);
        assert_eq!(generic_cell_plan(&[U], pack_word_kinds([P])), 0xe1);
        for kinds in [
            0,
            pack_word_kinds([common::WORD_BYTE]),
            pack_word_kinds([P, S]),
        ] {
            assert_eq!(generic_cell_plan(&[U], kinds), 0);
        }
        for row in [&[][..], &[P], &[common::WORD_TAGGED], &[U, S]] {
            assert_eq!(generic_cell_plan(row, pack_word_kinds([P])), 0);
        }
    }

    #[test]
    fn generic_cell_declines_identity_and_rechecks_a_late_stamp() {
        let mut heap = instance_heap(&[common::WORD_UNKNOWN]);
        let (held, _) = heap.alloc(ObjString::from("kept"), Object::String);
        held.rc_inc();
        let before = heap.size();
        let mut pending = Vec::new();
        let (cell, mut gc) = heap.alloc(
            ObjInstance::with_slots(1, vec![Value::from(held.addr())]),
            Object::Instance,
        );
        assert_eq!(held.rc_count(), 2);
        assert!(!heap.retire_slot_children(cell, &mut pending));
        assert_eq!(held.rc_count(), 2);
        heap.rc_add_instance_kinds(&mut gc, pack_word_kinds([P]));
        assert_eq!(held.rc_count(), 2);
        assert!(heap.retire_slot_children(cell, &mut pending));
        assert_eq!(held.rc_count(), 1);
        assert!(pending.is_empty());
        // SAFETY: this unowned cell has retired its child and has no finalizer.
        unsafe { heap.rc_free(cell) };
        assert_eq!(heap.size(), before);
        let (other, _) = heap.alloc(
            ObjInstance::with_slots(1, vec![Value::from(held.addr())])
                .with_own_kinds(pack_word_kinds([P])),
            Object::Instance,
        );
        heap.register_identity_type(1);
        assert!(!heap.retire_slot_children(other, &mut pending));
        assert_eq!(held.rc_count(), 2);
        assert_eq!(heap.rc_release(other), 1);
        assert_eq!(held.rc_count(), 1);
        assert_eq!(heap.size(), before);
        assert!(heap.rc_dec_obj(held));
        assert_eq!(heap.rc_release(held), 1);
    }

    #[test]
    fn tagged_pair_plans_follow_current_tag_and_class_mask() {
        let mut row = vec![common::WORD_TAGGED, S];
        common::push_tagged_entry(&mut row, 1, 1 << 1);
        let mut words = [Value::from(7u64), Value::from(0u64)];
        assert_eq!(tagged_pair_plan(&row, &words), 0xe);
        words[1] = Value::from(1u64);
        assert_eq!(tagged_pair_plan(&row, &words), 0xe1);
        let mut other = vec![common::WORD_TAGGED, S];
        common::push_tagged_entry(&mut other, 1, 1 << 63);
        assert_eq!(tagged_pair_plan(&other, &words), 0xe);
        words[1] = Value::from(63u64);
        assert_eq!(tagged_pair_plan(&other, &words), 0xe1);
        assert_eq!(tagged_pair_plan(&row, &words), 0xe);
        assert_eq!(tagged_pair_plan(&row, &words[..1]), 0);
        assert_eq!(tagged_pair_plan(&[common::WORD_UNKNOWN, S], &words), 0);
    }

    #[test]
    fn tagged_pair_retires_only_the_active_owner() {
        let mut row = vec![common::WORD_TAGGED, S];
        common::push_tagged_entry(&mut row, 1, 1);
        let mut heap = instance_heap(&row);
        let (held, _) = heap.alloc(ObjString::from("held"), Object::String);
        held.rc_inc();
        let before = heap.size();
        for (payload, tag, count) in [(held.addr(), 0u64, 2), (9u64, 1, 1), (held.addr(), 0, 2)] {
            let words = vec![Value::from(payload), Value::from(tag)];
            let (obj, _) = heap.alloc(ObjInstance::with_slots(1, words), Object::Instance);
            assert_eq!(held.rc_count(), count);
            let mut stack = Vec::new();
            assert!(heap.retire_slot_children(obj, &mut stack));
            assert!(stack.is_empty());
            assert_eq!(held.rc_count(), 1);
            // SAFETY: this unowned test parent has retired all children and has no finalizer.
            unsafe { heap.rc_free(obj) };
            assert_eq!(heap.size(), before);
        }
        assert!(heap.rc_dec_obj(held));
        assert_eq!(heap.rc_release(held), 1);
    }

    #[test]
    fn trailing_rows_and_enum_buffers_have_distinct_terminals() {
        for width in 5..=8 {
            for mask in 1..1usize << width {
                let row: Vec<_> = (0..width)
                    .map(|i| if mask & (1 << i) == 0 { S } else { P })
                    .collect();
                let layout = ClassLayout::new(2, &row);
                let plan = layout.disposal_plan(width);
                let kinds = pack_word_kinds(row);
                assert!(accepts_storage(plan, width, kinds, true));
                assert!(!accepts(plan, width, kinds));
                assert!(accepts(schedule(width, kinds), width, kinds));
                assert!(!accepts_storage(schedule(width, kinds), width, kinds, true));
                assert_eq!(layout.disposal_plan(width - 1), 0);
            }
        }
        assert_eq!(schedule(16 | 4, pack_word_kinds([P; 4])), 0);
        assert_eq!(schedule(16 | 9, pack_word_kinds([P; 9])), 0);
        assert_eq!(
            Heap::instance_disposal_plan(2, &[P, S, common::WORD_UNKNOWN, P, P]),
            0
        );
        assert_eq!(
            Heap::instance_disposal_plan(2, &[P, S, common::WORD_TAGGED, P, P]),
            0
        );
    }

    #[test]
    fn trailing_release_keeps_a_retained_child_and_reclaims_the_slot() {
        for width in 5..=8 {
            let mut heap = instance_heap(&vec![P; width]);
            let (held, _) = heap.alloc(ObjString::from("held"), Object::String);
            held.rc_inc();
            let before = heap.size();
            let (other, _) = heap.alloc(ObjString::from("other"), Object::String);
            let mut words = vec![Value::from(held.addr()); width];
            words[0] = Value::from(other.addr());
            words[width - 1] = Value::from(other.addr() | 1);
            let (obj, gc) = heap.alloc(ObjInstance::with_slots(1, words), Object::Instance);
            assert!(gc.as_ref().slots_trail());
            assert_eq!(other.rc_count(), 2);
            assert_eq!(held.rc_count() as usize, width - 1);
            assert_eq!(heap.rc_release(obj), 2);
            assert_eq!(held.rc_count(), 1);
            assert_eq!(heap.size(), before);
        }
    }

    #[test]
    fn dense_spill_cache_preserves_every_field_and_scalar_prefix() {
        assert_eq!(std::mem::size_of::<ClassLayout>(), 8);
        for width in 9..=13 {
            for mask in 0..1usize << width {
                let row: Vec<_> = (0..width)
                    .map(|i| if mask & (1 << i) == 0 { S } else { P })
                    .collect();
                let layout = ClassLayout::new(2, &row);
                let plan = layout.disposal_plan(width);
                assert_eq!(layout.disposal_plan(width - 1), 0);
                assert_eq!(
                    layout.scalar_prefix(),
                    row.iter().position(|&k| k == P).unwrap_or(width)
                );
                if mask == 0 {
                    assert_eq!(plan, 0);
                } else {
                    assert!(accepts(plan, width, pack_word_kinds(row)));
                }
            }
        }
        let wide = ClassLayout::new(2, &[S; 512]);
        assert_eq!((wide.scalar_prefix(), wide.disposal_plan(512)), (512, 0));
        assert_eq!(ClassLayout::new(2, &[P; 14]).disposal_plan(14), 0);
    }

    #[test]
    fn dense_spill_declines_third_owner_or_null_fields_before_any_decrement() {
        let mut heap = instance_heap(&[P; 13]);
        let (held, _) = heap.alloc(ObjString::from("held"), Object::String);
        held.rc_inc();
        let before = heap.size();
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        let (c, _) = heap.alloc(ObjString::from("c"), Object::String);
        let fields = [
            a.addr(),
            a.addr() | 1,
            b.addr(),
            a.addr(),
            c.addr(),
            held.addr(),
            b.addr(),
            a.addr(),
            held.addr(),
            c.addr(),
            b.addr(),
            a.addr(),
            a.addr() | 1,
        ];
        let (obj, _) = heap.alloc(
            ObjInstance::with_slots(1, fields.map(Value::from).to_vec()),
            Object::Instance,
        );
        let mut stack = Vec::new();
        assert_eq!(
            (a.rc_count(), b.rc_count(), c.rc_count(), held.rc_count()),
            (6, 3, 2, 3)
        );
        let charge = heap.size();
        assert!(!heap.release_owned_spill(obj, &mut stack));
        assert!(stack.is_empty());
        assert_eq!(heap.size(), charge);
        assert_eq!(
            (a.rc_count(), b.rc_count(), c.rc_count(), held.rc_count()),
            (6, 3, 2, 3)
        );
        assert_eq!(heap.rc_release(obj), 4);
        assert_eq!(held.rc_count(), 1);
        assert_eq!(heap.size(), before);
        for null in [0, 12] {
            let mut fields = vec![Value::from(held.addr()); 13];
            fields[null] = Value::default();
            let (obj, _) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
            assert!(!heap.release_owned_spill(obj, &mut stack));
            assert_eq!(held.rc_count(), 13);
            assert!(stack.is_empty());
            assert_eq!(heap.rc_release(obj), 1);
            assert_eq!(held.rc_count(), 1);
            assert_eq!(heap.size(), before);
        }
        assert_eq!(heap.rc_drop(Value::from(held.addr())), 1);
    }

    #[test]
    fn dense_spill_queues_two_identities_on_their_last_scheduled_edges() {
        for edges in 7..=13 {
            for held in [false, true] {
                let mut row = [S; 13];
                row[13 - edges..].fill(P);
                let mut heap = instance_heap(&row);
                let (a, _) = heap.alloc(ObjString::from("first"), Object::String);
                let (b, _) = heap.alloc(ObjString::from("second"), Object::String);
                if held {
                    a.rc_inc();
                }
                let before = heap.size();
                let mut fields = Vec::with_capacity(20);
                fields.resize(13 - edges, Value::default());
                fields.extend(
                    (0..edges)
                        .map(|i| Value::from([a.addr(), b.addr()][i & 1] | ((i >> 1) & 1) as u64)),
                );
                let (obj, _) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
                let mut stack = Vec::new();
                assert!(heap.release_owned_spill(obj, &mut stack));
                assert_eq!(heap.size(), before);
                assert_eq!((a.rc_count(), b.rc_count()), (held.into(), 0));
                let mut expected = vec![a.addr(), b.addr()];
                if edges % 2 == 1 {
                    expected.reverse();
                }
                if held {
                    expected.retain(|&addr| addr != a.addr());
                }
                assert_eq!(stack.iter().map(|o| o.addr()).collect::<Vec<_>>(), expected);
                for child in stack {
                    assert_eq!(heap.rc_release(child), 1);
                }
                if held {
                    assert_eq!(heap.rc_drop(Value::from(a.addr())), 1);
                }
                assert_eq!(heap.live_object_count(), 0);
            }
        }
    }

    #[test]
    fn dense_spill_replays_all_owners_before_recycling() {
        for edges in 7..=13 {
            let mut row = [S; 13];
            row[13 - edges..].fill(P);
            let mut heap = instance_heap(&row);
            let (child, _) = heap.alloc(ObjString::from("dense"), Object::String);
            child.rc_inc();
            let before = heap.size();
            for retained in [true, false] {
                let mut fields = Vec::with_capacity(20);
                fields.resize(13 - edges, Value::default());
                fields.extend((0..edges).map(|i| Value::from(child.addr() | (i as u64 & 1))));
                let (obj, _) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
                if !retained {
                    assert!(!child.rc_dec());
                }
                assert_eq!(child.rc_count() as usize, edges + usize::from(retained));
                let mut stack = Vec::new();
                assert!(heap.release_owned_spill(obj, &mut stack));
                assert_eq!(heap.size(), before);
                assert_eq!(child.rc_count() as usize, usize::from(retained));
                if retained {
                    assert!(stack.is_empty());
                } else {
                    assert_eq!(stack.len(), 1);
                    assert_eq!(stack[0].addr(), child.addr());
                    assert_eq!(heap.rc_release(stack[0]), 1);
                    assert_eq!(heap.live_object_count(), 0);
                }
            }
        }
    }
    #[test]
    fn instance_spill_returns_high_lanes_and_the_exact_backing_charge() {
        for width in 9..=13 {
            let mut kinds = vec![S; width];
            for i in [0, 2, 4, 6, 7, width - 1] {
                kinds[i] = P;
            }
            let mut heap = instance_heap(&kinds);
            let (held, _) = heap.alloc(ObjString::from("retained"), Object::String);
            held.rc_inc();
            let baseline = heap.size();
            let (first, _) = heap.alloc(ObjString::from("first"), Object::String);
            let (last, _) = heap.alloc(ObjString::from("last"), Object::String);
            let mut fields = Vec::with_capacity(24);
            fields.resize(width, Value::default());
            fields[0] = Value::from(last.addr());
            fields[2] = Value::from(first.addr());
            fields[4] = Value::from(held.addr());
            fields[6] = Value::from(held.addr() | 1);
            fields[width - 1] = Value::from(last.addr() | 1);
            let (obj, gc) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
            assert!(!gc.as_ref().slots_trail());
            assert!(gc.as_ref().storage.spill_capacity() >= width);
            assert_eq!(
                (first.rc_count(), last.rc_count(), held.rc_count()),
                (1, 2, 3)
            );
            let mut stack = Vec::new();
            assert!(heap.release_owned_spill(obj, &mut stack));
            assert_eq!(
                stack.iter().map(Object::addr).collect::<Vec<_>>(),
                [first.addr(), last.addr()]
            );
            assert_eq!(
                (first.rc_count(), last.rc_count(), held.rc_count()),
                (0, 0, 1)
            );
            while let Some(child) = stack.pop() {
                assert_eq!(heap.rc_release(child), 1);
            }
            assert_eq!(heap.size(), baseline);
            assert_eq!(heap.rc_drop(Value::from(held.addr())), 1);
            assert_eq!(heap.live_object_count(), 0);
        }
    }

    #[test]
    fn instance_spill_declines_a_partial_layout_before_decrementing() {
        let mut heap = instance_heap(&[P, S, S, S, S, S, S, S, S, P]);
        let (child, _) = heap.alloc(ObjString::from("held"), Object::String);
        child.rc_inc();
        let mut fields = vec![Value::default(); 9];
        fields[0] = Value::from(child.addr());
        let (obj, gc) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
        let before = heap.size();
        let mut stack = Vec::new();
        assert!(!heap.release_owned_spill(obj, &mut stack));
        assert!(stack.is_empty());
        assert_eq!(
            (gc.as_ref().slot_len(), child.rc_count(), heap.size()),
            (9, 2, before)
        );
        assert_eq!(heap.rc_release(obj), 1);
        assert_eq!(child.rc_count(), 1);
        assert_eq!(heap.rc_drop(Value::from(child.addr())), 1);
    }

    #[test]
    fn instance_spill_requires_complete_rows_and_current_destructor_state() {
        let row = [P, S, S, S, S, S, S, S, P];
        assert_eq!(Heap::instance_disposal_plan(2, &row), 0xef91);
        assert_eq!(Heap::instance_disposal_plan(3, &row), 0);
        assert_eq!(
            Heap::instance_disposal_plan(2, &[P; 13]),
            0x0efd_cba9_8765_4321
        );
        for unknown in [common::WORD_UNKNOWN, common::WORD_TAGGED] {
            let mut partial = row;
            partial[4] = unknown;
            assert_eq!(Heap::instance_disposal_plan(2, &partial), 0);
        }
        let mut heap = instance_heap(&row);
        let (child, _) = heap.alloc(ObjString::from("kept"), Object::String);
        child.rc_inc();
        let mut fields = vec![Value::default(); 9];
        fields[0] = Value::from(child.addr());
        fields[8] = Value::from(child.addr());
        let (obj, gc) = heap.alloc(ObjInstance::with_slots(1, fields), Object::Instance);
        let before = heap.size();
        let mut stack = Vec::new();
        obj.rc_inc();
        assert!(!heap.release_owned_spill(obj, &mut stack));
        assert!(obj.rc_dec());
        heap.register_identity_type(1);
        assert!(!heap.release_owned_spill(obj, &mut stack));
        heap.clear_finalizer_types();
        heap.register_finalizer_type(1);
        assert!(!heap.release_owned_spill(obj, &mut stack));
        assert_eq!(
            (gc.as_ref().slot_len(), child.rc_count(), heap.size()),
            (9, 3, before)
        );
        assert!(stack.is_empty());
        heap.clear_finalizer_types();
        assert!(heap.release_owned_spill(obj, &mut stack));
        assert_eq!(child.rc_count(), 1);
        heap.rc_drop(Value::from(child.addr()));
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
            assert!(!heap.release_owned_spill(Object::Enum(gc), &mut stack));
            assert_eq!(child.rc_count(), 3);
            assert!(obj.rc_dec());
            assert!(heap.release_owned_spill(Object::Enum(gc), &mut stack));
            assert!(stack.is_empty());
            assert_eq!(child.rc_count(), 1);
            assert_eq!((heap.counts.live_count, heap.counts.alloc_bytes), baseline);
        }
        assert_eq!(heap.rc_drop(v), 1);
    }
}

//! Reference counts: each object's header count is the number of places
//! that own it: heap words the runtime and native code store, and frames'
//! words, which the compiler's insertion pass counts (`RcInc` / `RcDec`,
//! [`Heap::rc_retain`] / [`Heap::rc_drop`]). An object is freed when its
//! count reaches zero; cycles go to the cycle collector (`cycles.rs`).

use super::super::*;

const STRING_RELEASE: &[u8; 8] = include_bytes!(concat!(env!("OUT_DIR"), "/string_release.bin"));

const STRING_DIRECT: &[u8; 16] = include_bytes!(concat!(env!("OUT_DIR"), "/string_direct.bin"));

/// `COIL_RC_LEAKS=1`: a heap that goes away names on stderr the objects
/// still in it that are not immortal: what a static still held, or what
/// counts leaked (no collector frees it).
pub(crate) fn rc_leaks_shown() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("COIL_RC_LEAKS").is_some_and(|v| v == "1"))
}

/// Pre-write snapshot for one local managed tuple. The holder keeps the
/// old objects alive, the frame keeps the incoming ones alive. Never keep
/// this across a poll or pass addresses to a strategy.
struct TupleStore {
    incoming: [Option<Object>; 3],
    outgoing: [Option<Object>; 3],
}

impl TupleStore {
    fn prepare(
        heap: &Heap,
        array: Gc<ObjArray>,
        index: usize,
        words: &[Value],
        mask: u64,
    ) -> Option<Self> {
        let arr = array.as_ref();
        if !heap.rc_counting()
            || heap.counting.resources_only
            || !(1..=7).contains(&mask)
            || arr.tag_mask() != mask
            || arr.lanes() != 3
            || words.len() != 3
            || index >= arr.len()
        {
            return None;
        }
        // Require a live local slot before inspecting the count. Exclude
        // saturation so acquiring a duplicate cannot lose an increment.
        let local = |o: Object| {
            heap.slab.contains_slot(o.addr())
                && !o.is_xheap()
                && !o.is_traced()
                && (1..COUNT_IMMORTAL - 3).contains(&o.rc_count())
        };
        if !local(Object::Array(array)) {
            return None;
        }
        let edge = |v: Value| -> Option<Option<Object>> {
            if v.bits() == 0 {
                return Some(None);
            }
            heap.rc_object(v).filter(|&o| local(o)).map(Some)
        };
        let old = arr.get_lanes(index)?;
        let mut plan = Self {
            incoming: [None; 3],
            outgoing: [None; 3],
        };
        let mut reserve = 0;
        for j in 0..3 {
            if mask & (1 << j) == 0 {
                continue;
            }
            let before = edge(old[j])?;
            let same = old[j] == words[j];
            let after = if same { before } else { edge(words[j])? };
            let actions = TaggedTransfer::actions(before, after, same);
            plan.incoming[j] = after.filter(|_| actions & 1 != 0);
            plan.outgoing[j] = before.filter(|_| actions & 2 != 0);
            reserve += usize::from(plan.outgoing[j].is_some());
        }
        if heap.rc_frees() && reserve != 0 {
            heap.counting.pending.borrow_mut().reserve(reserve);
        }
        Some(plan)
    }
}

impl GcHeader {
    #[inline]
    fn inc(&self) {
        let c = self.count.load(Ordering::Relaxed);
        if c != COUNT_IMMORTAL {
            // A count that would reach the immortal one stays one below it:
            // the object then lives as long as the program.
            self.count.store(
                c.saturating_add(1).min(COUNT_IMMORTAL - 1),
                Ordering::Relaxed,
            );
        }
    }

    /// One owner fewer. Returns whether that was the last.
    #[inline]
    fn dec(&self) -> bool {
        let c = self.count.load(Ordering::Relaxed);
        if c == COUNT_IMMORTAL || c == 0 {
            return false;
        }
        self.count.store(c - 1, Ordering::Relaxed);
        c == 1
    }

    /// [`Self::inc`] by threads that share the object ([`FLAG_XHEAP`]).
    #[inline]
    fn inc_shared(&self) {
        let _ = self
            .count
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |c| {
                (c < COUNT_IMMORTAL - 1).then(|| c + 1)
            });
    }

    /// [`Self::dec`] by threads that share the object. Returns whether
    /// that was the last owner.
    #[inline]
    fn dec_shared(&self) -> bool {
        // An owner that goes had a count: one subtraction.
        let c = self.count.load(Ordering::Relaxed);
        if c == COUNT_IMMORTAL || c == 0 {
            return false;
        }
        self.count.fetch_sub(1, Ordering::Release) == 1
    }
}

impl Object {
    /// The object's reference count ([`COUNT_IMMORTAL`] for one that lives
    /// as long as the program).
    #[inline]
    pub fn rc_count(&self) -> u32 {
        self.header().count.load(Ordering::Relaxed)
    }

    /// Make the object immortal: its count never changes again.
    #[inline]
    pub fn rc_set_immortal(&self) {
        self.header().count.store(COUNT_IMMORTAL, Ordering::Relaxed);
        // A constant (a literal, a unit variant, a frozen value): no
        // collector frees it, the tracing one included.
        self.header().traced.set(0);
    }

    /// Mark the object as the tracing collector's to free
    /// ([`super::super::TRACED`]).
    #[inline]
    pub(crate) fn set_traced(&self) {
        self.header().traced.set(super::super::TRACED);
    }

    /// Whether the tracing collector frees the object.
    #[inline]
    pub(crate) fn is_traced(&self) -> bool {
        self.header().traced.get() == super::super::TRACED
    }

    /// No longer the tracing collector's (tests: a constant or a resource
    /// object made by hand).
    #[cfg(test)]
    pub(crate) fn clear_traced(&self) {
        self.header().traced.set(0);
    }

    #[inline]
    pub fn rc_inc(&self) {
        self.header().inc();
    }

    /// Set the count.
    #[inline]
    pub(crate) fn rc_set_count(&self, n: u32) {
        self.header().count.store(n, Ordering::Relaxed);
    }

    /// One more owner, counted atomically: for an object other threads'
    /// heaps may name ([`FLAG_XHEAP`]), off any heap.
    #[inline]
    pub fn rc_inc_atomic(&self) {
        self.header().inc_shared();
    }

    /// One owner fewer, counted atomically ([`Self::rc_inc_atomic`]).
    /// Whether that was the last; the caller then sees what the other
    /// owners wrote.
    #[inline]
    pub fn rc_dec_atomic(&self) -> bool {
        let last = self.header().dec_shared();
        if last {
            std::sync::atomic::fence(Ordering::Acquire);
        }
        last
    }

    /// One owner fewer; nothing is freed at zero yet (step 2). Returns
    /// whether that was the last.
    #[inline]
    pub fn rc_dec(&self) -> bool {
        self.header().dec()
    }
}

impl Heap {
    /// Counts are kept in this run.
    #[inline]
    pub fn rc_counting(&self) -> bool {
        self.counting.on
    }

    /// Counts are kept: a count of one tells a writer it is the only
    /// owner.
    #[inline]
    pub fn rc_counts_live(&self) -> bool {
        self.counting.on
    }

    /// `o` gains an owner: atomically when other threads' heaps may name it
    /// ([`FLAG_XHEAP`]).
    #[inline]
    pub(crate) fn rc_inc_obj(&self, o: Object) {
        if o.is_xheap() {
            o.header().inc_shared();
        } else {
            o.rc_inc();
        }
    }

    /// `o` loses an owner; whether that was the last.
    #[inline(always)]
    pub(crate) fn rc_dec_obj(&self, o: Object) -> bool {
        if o.is_xheap() {
            return self.rc_dec_xheap(o);
        }
        o.rc_dec()
    }

    /// [`Self::rc_dec_obj`] of an object other threads' heaps may name
    /// ([`FLAG_XHEAP`]): an atomic decrement. Whether this heap frees it
    /// now: the last owner of one of its own objects; another heap's goes
    /// to that heap's list ([`crate::memory::remote_free`]).
    #[inline(never)]
    fn rc_dec_xheap(&self, o: Object) -> bool {
        if !o.header().dec_shared() {
            return false;
        }
        // See what the other owners wrote before their decrements.
        std::sync::atomic::fence(Ordering::Acquire);
        self.rc_keep_foreign(o)
    }

    /// `o` lost its last owner on this thread: `true` when it is this
    /// heap's to free, else it goes to its owning heap's list.
    fn rc_keep_foreign(&self, o: Object) -> bool {
        if self.slab.contains_slot(o.addr()) {
            return true;
        }
        let handed = crate::memory::remote_free(o.addr());
        debug_assert!(handed, "an object of no live heap lost its last owner");
        false
    }

    /// Free what other threads left to this heap ([`crate::memory::remote_free`]):
    /// objects whose last owner went elsewhere. Returns how many objects it
    /// freed.
    pub fn drain_remote_frees(&mut self) -> usize {
        if !self.slab.remote_frees_due() {
            return 0;
        }
        let mut n = 0;
        for addr in self.slab.take_remote_frees() {
            // SAFETY: a slot of this heap whose last owner went, untouched
            // since: nothing else frees it.
            if let Some(o) = unsafe { Object::from_header(addr) }
                && o.rc_count() == 0
            {
                n += self.rc_release(o);
            }
        }
        n + self.rc_release_pending()
    }

    /// A `FreeEarly` has nothing to do: counts free what dies, and with no
    /// type that has a `drop` (and none owed) no scope end runs one
    /// ([`Self::rc_doomed_drops`]).
    #[inline]
    pub fn free_early_is_noop(&self) -> bool {
        self.counting.on && self.finalizer_types.is_empty() && self.counting.due.is_empty()
    }

    /// Run the program's code under `memory`: counts are kept when its
    /// code counts, and objects are freed when it frees. Every heap that
    /// runs the program's code takes the program's strategy, and a heap made
    /// from this one ([`Self::emptied`]) keeps it.
    pub fn set_memory(&mut self, memory: common::MemoryStrategy) {
        self.memory = memory;
        let policy = crate::memory::capabilities(memory);
        self.counting.on = policy.counts;
        // A last owner releases its object under every strategy that
        // counts: under the arena only resource objects have one.
        self.counting.frees = policy.counts;
        self.counting.resources_only = policy.counts && !policy.counts_all;
        if policy.traces {
            crate::conservative::turn_on();
        }
        self.counting.born_header = if policy.traces {
            // The tracing collector's: immortal to every count change, and
            // its sweep's to free.
            super::super::traced_header_word()
        } else {
            super::super::header_word(if self.counting.resources_only {
                crate::COUNT_IMMORTAL
            } else {
                0
            })
        };
        self.sync_inline_gate();
    }

    /// Whether `obj`, just made, is born with the immortal count: under a
    /// strategy that counts only resource objects, any but an instance of a
    /// class with a `drop`, a coroutine, a stream or a handle. No count
    /// change touches it and nothing frees it before its heap ends.
    #[inline]
    pub(crate) fn born_uncounted(&self, obj: Object) -> bool {
        if !self.counting.resources_only {
            return false;
        }
        let [string, array, variant, function, plain, registered, other] = RESOURCE_BIRTH;
        let action = match obj {
            Object::String(_) => string,
            Object::Array(_) => array,
            Object::Enum(_) => variant,
            Object::Fn(_) => function,
            Object::Instance(gc) => {
                if self.has_finalizer(gc.as_ref().type_id) {
                    registered
                } else {
                    plain
                }
            }
            _ => other,
        };
        action != 0
    }

    /// Makes a new object immortal when [`Self::born_uncounted`] says so,
    /// for a kind that may be a resource ([`GcSized::BORN`] `Decide`): out
    /// of line, behind one flag test.
    #[cold]
    #[inline(never)]
    pub(crate) fn born_in_arena(&self, obj: Object) {
        if self.born_uncounted(obj) {
            obj.rc_set_immortal();
            if crate::memory::capabilities(self.memory).traces {
                obj.set_traced();
            }
        }
    }

    /// The strategy [`Self::set_memory`] set (counting by default).
    #[inline]
    pub fn memory(&self) -> common::MemoryStrategy {
        self.memory
    }

    /// Keep counts in this heap, or not (tests that count by hand).
    pub fn set_rc_counting(&mut self, on: bool) {
        self.counting.on = on;
        self.sync_free_gate();
    }

    /// The objects `obj`'s words name, as the collector reads its words,
    /// sorted by address (one entry per word).
    pub fn rc_words(&self, obj: Object) -> Vec<u64> {
        struct Words<'a>(&'a Heap, Vec<u64>);
        impl SlotVisitor for Words<'_> {
            fn word(&mut self, v: &Value, kind: u8) {
                if (kind == common::WORD_POINTER || kind == common::WORD_UNKNOWN)
                    && let Some(o) = self.0.rc_object(*v)
                {
                    self.1.push(o.addr());
                }
            }

            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.1.push(o.addr());
                }
            }
        }
        let mut w = Words(self, Vec::new());
        obj.visit_slots(self, &mut w);
        w.1.sort_unstable();
        w.1
    }

    /// Before a mutation of object `v` the counting cannot follow store by
    /// store (a host native's): the objects it names now.
    pub fn rc_before(&self, v: Value) -> Option<(Object, Vec<u64>)> {
        if !self.rc_counting() {
            return None;
        }
        let o = self.rc_object(v)?;
        let refs = match o {
            // An array of scalars or bytes holds no reference, whatever a
            // native does to it.
            Object::Array(a) => {
                let a = a.as_ref();
                a.lanes() > 1 || !matches!(a.elem_kind(), common::WORD_SCALAR | common::WORD_BYTE)
            }
            // A coroutine's saved words are its suspended frame's: frames
            // own nothing in step 2. An enum's payload and a closure's
            // captures are never written once made: no native changes them.
            Object::Instance(_) | Object::Root(_) => true,
            _ => false,
        };
        refs.then(|| (o, self.rc_words(o)))
    }

    /// Store `value` into slot `slot` of instance `inst` (in range), counting
    /// just that slot: the old word loses an owner and the new one gains
    /// one. A class row with a tagged slot (whose kind another slot's tag
    /// decides) falls back to [`Self::rc_before`] / [`Self::rc_after`].
    pub fn rc_set_instance_slot(&self, inst: &mut RefInstance, slot: usize, value: Value) {
        if !self.rc_counting() {
            inst.as_mut().set_slot(slot, value);
            return;
        }
        let type_id = inst.as_ref().type_id;
        if self.class_has_tagged(type_id) {
            self.rc_set_tagged_slot(inst, slot, value);
            return;
        }
        let kind = match self.class_field_kinds(type_id).get(slot).copied() {
            Some(common::WORD_UNKNOWN) | None => {
                common::packed_word_kind(inst.as_ref().own_kinds(), slot)
            }
            Some(k) => k,
        };
        let old = inst.as_ref().storage.as_slice()[slot];
        // Map compaction publishes replacement vectors through ordinary
        // pointer fields. The instance and both words stay live through
        // this store. Only replace existing live local backing vectors.
        // Initialization and other shapes use the general word transfer.
        #[cfg(feature = "map-route-check")]
        let watch = inst.as_ref().slot_len() == 3 && slot > 0 && old.heap_addr() & !1 != 0;
        if kind == common::WORD_POINTER
            && old.heap_addr() & !1 != 0
            && self.rc_frees()
            && !self.counting.resources_only
            && let Some(plan) = TaggedTransfer::prepare_field(self, *inst, old, value)
        {
            #[cfg(feature = "map-route-check")]
            if watch {
                eprintln!(
                    "map-field coil {slot} {} {}",
                    plan.acquire.is_some(),
                    plan.retire.is_some()
                );
            }
            plan.publish(self, || {
                inst.as_mut().set_slot(slot, value);
                true
            });
            return;
        }
        #[cfg(feature = "map-route-check")]
        if watch {
            eprintln!("map-field generic {slot}");
        }
        inst.as_mut().set_slot(slot, value);
        self.rc_commit_word(Some(old), value, kind);
    }

    /// [`Self::rc_set_instance_slot`] for a class row with a tagged slot: a
    /// store into a tag changes the kind of the slot it decides, so each
    /// slot's word and kind before and after are compared (on the stack for
    /// a small object, by snapshot otherwise).
    fn rc_set_tagged_slot(&self, inst: &mut RefInstance, slot: usize, value: Value) {
        const SMALL: usize = 16;
        let type_id = inst.as_ref().type_id;
        let n = inst.as_ref().storage.as_slice().len();
        if n > SMALL {
            let before = self.rc_before(Value::from(Object::Instance(*inst).addr()));
            inst.as_mut().set_slot(slot, value);
            self.rc_after(before);
            return;
        }
        let row = self.class_field_kinds(type_id);
        let mut before = [(Value::from(0i64), 0u8); SMALL];
        {
            let i = inst.as_ref();
            let slots = i.storage.as_slice();
            let mut kinds = common::ClassSlotKinds::new(row, n).with_own(i.own_kinds());
            for (b, &w) in before.iter_mut().zip(slots) {
                *b = (w, kinds.next_kind(slots));
            }
        }
        inst.as_mut().set_slot(slot, value);
        let i = inst.as_ref();
        let slots = i.storage.as_slice();
        let mut kinds = common::ClassSlotKinds::new(row, n).with_own(i.own_kinds());
        for (&(old, a), &w) in before.iter().zip(slots) {
            let b = kinds.next_kind(slots);
            if old != w || a != b {
                self.rc_inc_word(w, b);
                self.rc_dec_word(old, a);
            }
        }
    }

    /// Add own slot kinds `k` to instance `inst`, counting only the slots
    /// whose kind that changes (a `vec_stamp`): a word stamped a number no
    /// longer counts as an owner. Walks the old and new kinds side by side,
    /// as [`Object::visit_slots`] reads them.
    pub fn rc_add_instance_kinds(&self, inst: &mut RefInstance, k: common::PackedKinds) {
        let old_kinds = inst.as_ref().own_kinds();
        inst.as_mut().add_own_kinds(k);
        let new_kinds = inst.as_ref().own_kinds();
        if old_kinds == new_kinds || !self.rc_counting() {
            return;
        }
        let i = inst.as_ref();
        let row = self.class_field_kinds(i.type_id);
        let slots = i.storage.as_slice();
        let mut old = common::ClassSlotKinds::new(row, slots.len()).with_own(old_kinds);
        let mut new = common::ClassSlotKinds::new(row, slots.len()).with_own(new_kinds);
        for &w in slots {
            let (a, b) = (old.next_kind(slots), new.next_kind(slots));
            if a != b {
                self.rc_inc_word(w, b);
                self.rc_dec_word(w, a);
            }
        }
    }

    /// One newly published slot in a fresh object or appended suffix.
    /// The source remains owned. Even repeated aliases have no displaced
    /// edge to carry here. Resolve each occurrence before asking Coil,
    /// keeping shared increments and immortal handling in the primitive.
    #[inline]
    fn rc_publish_fresh(&self, incoming: Option<Object>) {
        let actions = TaggedTransfer::actions(None, incoming, false);
        if actions & 1 != 0
            && let Some(o) = incoming
        {
            self.rc_inc_obj(o);
        }
    }

    /// The words appended to array `a` from element `from` on gain an
    /// owner each, as a [`Self::rc_before`] / [`Self::rc_after`] diff around
    /// the append would count them, without walking the elements that were
    /// there: a leaf native that appends copies ([`common::HostReach::Leaf`])
    /// counts them itself.
    pub fn rc_count_appended(&self, a: &ObjArray, from: usize) {
        if !self.rc_counting() || a.holds_no_refs() {
            return;
        }
        let (k, mask, kind) = (a.lanes(), a.tag_mask, a.gc_elem_kind());
        let Some(words) = a.gc_words() else { return };
        if k > 1 {
            for i in (from * k).min(words.len())..words.len() {
                if ObjArray::lane_pointer(words, k, mask, i) {
                    self.rc_publish_fresh(self.rc_object_of_kind(words[i], common::WORD_POINTER));
                }
            }
        } else {
            for &v in words.get(from..).unwrap_or(&[]) {
                self.rc_publish_fresh(self.rc_object_of_kind(v, kind));
            }
        }
    }

    /// Reduce a uniform range of live pointer words to one counted fill.
    /// Distinct arrays own separate buffers. No source borrow crosses growth.
    pub(crate) fn rc_copy_uniform_words(
        &self,
        dst: Gc<ObjArray>,
        src: Gc<ObjArray>,
        lo: usize,
        hi: usize,
    ) -> Option<()> {
        let source = src.as_ref();
        if source.elem_kind() != common::WORD_POINTER
            || dst.as_ref().elem_kind() != common::WORD_POINTER
            || !self.rc_frees()
            || self.counting.resources_only
            || src.as_ptr() == dst.as_ptr()
            || !TaggedTransfer::local(self, Object::Array(src))
        {
            return None;
        }
        let range = source.words()?.get(lo..hi)?;
        let (&value, rest) = range.split_first()?;
        // Compare full words, including niche bits. Sample the far end
        // before scanning a potentially long repeated prefix.
        if rest.last() != Some(&value)
            || (value.heap_addr() & !1) == Object::Array(src).addr()
            || !rest.iter().all(|&v| v == value)
        {
            return None;
        }
        self.rc_fill_words(dst, value, range.len())
    }

    /// Append copies of one live pointer into existing word storage.
    /// None leaves the counts, storage and length untouched for host_vec_fill.
    pub(crate) fn rc_fill_words(
        &self,
        mut array: Gc<ObjArray>,
        value: Value,
        n: usize,
    ) -> Option<()> {
        let arr = array.as_ref();
        if n == 0
            || arr.elem_kind() != common::WORD_POINTER
            || !self.rc_frees()
            || self.counting.resources_only
        {
            return None;
        }
        let end = arr.words()?.len().checked_add(n)?;
        let holder = Object::Array(array);
        if !TaggedTransfer::local(self, holder) {
            return None;
        }
        let owner = TaggedTransfer::word_owner(self, value)?;
        if owner.addr() == holder.addr() {
            return None;
        }
        // The suffix starts empty. Even a copy of the last element needs
        // a new edge in each slot. Consult Coil once for the whole run.
        let incoming = TaggedTransfer::plan(self, None, Some(owner)).acquire?;
        let count = incoming.rc_count().checked_add(u32::try_from(n).ok()?)?;
        if count >= COUNT_IMMORTAL - 1 {
            return None;
        }

        // The last fallible step uses the buffer's own allocator. Its byte
        // hooks cannot poll or change managed owners. Leave even the array's
        // reference flag alone until growth succeeds.
        let arr = array.as_mut();
        let ArrayData::Words(words) = &mut arr.data else {
            return None;
        };
        if end > words.capacity() {
            let grow = growth_extra(words, n, false)?;
            words.try_reserve_exact(grow).ok()?;
        }
        // The local count and initialized suffix commit without allocation
        // or a callback. Value is Copy and resize publishes the final length.
        arr.may_hold_refs = true;
        incoming.rc_set_count(count);
        words.resize(end, value);
        Some(())
    }

    /// Shared two-word LaneStore. A rejected snapshot has no side effects.
    /// The frame keeps the incoming word alive until publication finishes.
    pub(crate) fn rc_store_tagged_element(
        &self,
        mut array: Gc<ObjArray>,
        index: usize,
        words: [Value; 2],
        mask: u64,
    ) -> bool {
        let arr = array.as_ref();
        if arr.lanes() != 2 || index >= arr.len() {
            return false;
        }
        // The installed mask is authoritative even on a generic store.
        if !self.rc_counting() || arr.tag_mask() == 0 {
            return array.as_mut().set_lanes(index, &words);
        }
        let Some(plan) = TaggedTransfer::prepare(self, array, index, &words, mask) else {
            let before = self.rc_before_lane(Value::from(Object::Array(array).addr()), index);
            if !array.as_mut().set_lanes(index, &words) {
                return false;
            }
            self.rc_after_lane(before);
            return true;
        };
        #[cfg(feature = "push-route-check")]
        eprintln!(
            "tag-store coil {} {}",
            plan.acquire.is_some(),
            plan.retire.is_some()
        );
        plan.publish(self, || array.as_mut().set_lanes(index, &words))
    }

    /// Store an existing local pointer edge. None leaves the ordinary
    /// StoreIndex path untouched, including any representation changes.
    #[inline]
    pub(crate) fn rc_store_word_element(
        &self,
        mut array: Gc<ObjArray>,
        index: i64,
        next: Value,
    ) -> Option<bool> {
        let plan = TaggedTransfer::prepare_word(self, array, index, next)?;
        #[cfg(feature = "push-route-check")]
        let actions = u8::from(plan.acquire.is_some()) + 2 * u8::from(plan.retire.is_some());
        let stored = plan.publish(self, || array.as_mut().store_indexed(index, next, false));
        #[cfg(feature = "push-route-check")]
        if stored {
            eprintln!("index-owner coil local {actions}");
        }
        Some(stored)
    }

    /// [`Self::rc_before`] of element `index` of a lane array only (a
    /// `LaneStore`, which would otherwise diff the whole array).
    pub fn rc_before_lane(&self, v: Value, index: usize) -> Option<(Object, Vec<u64>, usize)> {
        if !self.rc_counting() {
            return None;
        }
        let o @ Object::Array(a) = self.rc_object(v)? else {
            return None;
        };
        (a.as_ref().lanes() > 1).then(|| (o, self.rc_lane_words(o, index), index))
    }

    /// [`Self::rc_after`] of [`Self::rc_before_lane`]'s element.
    pub fn rc_after_lane(&self, before: Option<(Object, Vec<u64>, usize)>) {
        let Some((o, old, index)) = before else {
            return;
        };
        // These are ordered batches, not an address-sorted census. No
        // local carry was certified before the store. Preserve the order
        // of pending zero crossings even for shared and dynamic owners.
        let new = self.rc_lane_words(o, index);
        let actions = TaggedTransfer::steps(!old.is_empty(), !new.is_empty(), false);
        #[cfg(feature = "map-route-check")]
        eprintln!("map-lane coil {actions}");
        if actions & 2 != 0 {
            for a in old {
                // SAFETY: the snapshot holds each edge until its retirement.
                if let Some(o) = unsafe { Object::from_header(a) } {
                    self.rc_dec_pending(o);
                }
            }
        }
        if actions & 1 != 0 {
            for a in new {
                // SAFETY: the published lane is live through this operation.
                if let Some(o) = unsafe { Object::from_header(a) } {
                    self.rc_inc_obj(o);
                }
            }
        }
    }

    /// Shared LaneStore boundary. An unsupported shape or owner takes the
    /// original path before any count changes. The old and new tuples
    /// coexist until every changed incoming lane owns its word.
    pub(crate) fn rc_store_wide_element(
        &self,
        mut array: Gc<ObjArray>,
        index: usize,
        words: &[Value],
        mask: u64,
    ) -> bool {
        let arr = array.as_ref();
        if index >= arr.len() || words.len() != arr.lanes() {
            return false;
        }
        let Some(plan) = TupleStore::prepare(self, array, index, words, mask) else {
            if self.counting.resources_only
                && let Some(stored) = self.rc_store_resource_tuple(array, index, words, mask)
            {
                return stored;
            }
            #[cfg(feature = "push-route-check")]
            if words.len() == 3 && mask == 3 {
                eprintln!("three-store fallback");
            }
            return self.rc_set_wide_lanes(array.as_mut(), index, words);
        };
        for obj in plan.incoming.into_iter().flatten() {
            self.rc_inc_obj(obj);
        }
        // The checked slot cannot disappear: this operation never polls.
        // set_lanes publishes all three words and marks the array for rescan.
        if !array.as_mut().set_lanes(index, words) {
            for obj in plan.incoming.into_iter().flatten() {
                self.rc_dec_obj(obj);
            }
            return false;
        }
        for obj in plan.outgoing.into_iter().flatten() {
            self.rc_dec_pending(obj);
        }
        #[cfg(feature = "push-route-check")]
        if mask == 3 {
            let acquired = plan.incoming.iter().flatten().count();
            let retired = plan.outgoing.iter().flatten().count();
            eprintln!("three-store coil {acquired} {retired}");
        }
        true
    }

    /// Arena and tracing arrays need not be counted even when their
    /// elements are. Certify the holder by location and layout, and the
    /// instance edges by their own live counts. Decline before publication.
    fn rc_store_resource_tuple(
        &self,
        mut array: Gc<ObjArray>,
        index: usize,
        words: &[Value],
        mask: u64,
    ) -> Option<bool> {
        let arr = array.as_ref();
        let holder = Object::Array(array);
        if !self.rc_counting()
            || words.len() != 3
            || arr.lanes() != 3
            || !(1..=7).contains(&mask)
            || arr.tag_mask() != mask
            || !self.slab.contains_slot(holder.addr())
            || holder.is_xheap()
        {
            return None;
        }
        let old = arr.get_lanes(index)?;
        let instance = |word| {
            let obj @ Object::Instance(_) = self.rc_object(word)? else {
                return None;
            };
            // Leave headroom for all three occurrences, including duplicates.
            (TaggedTransfer::local(self, obj) && obj.rc_count() < COUNT_IMMORTAL - 3).then_some(obj)
        };
        let mut edges = [None; 3];
        for lane in 0..3 {
            if mask & (1 << lane) != 0 {
                edges[lane] = Some((instance(old[lane])?, instance(words[lane])?));
            }
        }
        // As in the general store, publish once, then account in lane order.
        // The slot and frame own these words and there is no intervening poll.
        if !array.as_mut().set_lanes(index, words) {
            return Some(false);
        }
        for (before, after) in edges.into_iter().flatten() {
            let _actions = self.rc_commit_owners(Some(before), Some(after));
            #[cfg(feature = "push-route-check")]
            eprintln!("three-resource coil {_actions}");
        }
        Some(true)
    }

    /// Store `lanes` as element `index` of wide lane array `arr` (`k` > 2
    /// words per element, its heap lanes the bits of its tag mask): each
    /// heap word stored gains an owner and each one it replaces loses one,
    /// as [`Self::rc_before_lane`] and [`Self::rc_after_lane`] count it,
    /// with nothing allocated. `false` out of range.
    pub fn rc_set_wide_lanes(&self, arr: &mut ObjArray, index: usize, lanes: &[Value]) -> bool {
        let (k, mask) = (arr.lanes(), arr.tag_mask);
        let old: [Value; common::PACKED_KIND_WORDS] = match arr.get_lanes(index) {
            Some(w) if self.rc_counting() && mask != 0 => {
                std::array::from_fn(|j| w.get(j).copied().unwrap_or_default())
            }
            Some(_) => return arr.set_lanes(index, lanes),
            None => return false,
        };
        arr.set_lanes(index, lanes);
        for j in (0..k.min(common::PACKED_KIND_WORDS)).filter(|j| mask >> j & 1 == 1) {
            if old[j] == lanes[j] {
                continue;
            }
            // Preserve the full slot lookup for a dynamically shaped lane.
            self.rc_replace_element(old[j], lanes[j], common::WORD_UNKNOWN);
        }
        true
    }

    /// The objects element `index` of the lane array `o` names.
    fn rc_lane_words(&self, o: Object, index: usize) -> Vec<u64> {
        let Object::Array(a) = o else {
            return Vec::new();
        };
        let a = a.as_ref();
        let (k, mask) = (a.lanes(), a.tag_mask);
        let Some(words) = a.gc_words() else {
            return Vec::new();
        };
        (index * k..(index * k + k).min(words.len()))
            .filter(|&i| ObjArray::lane_pointer(words, k, mask, i))
            .filter_map(|i| self.rc_object(words[i]))
            .map(|o| o.addr())
            .collect()
    }

    /// After that mutation: each object it now names that it did not gains
    /// an owner, each it no longer names loses one.
    pub fn rc_after(&self, before: Option<(Object, Vec<u64>)>) {
        let Some((obj, old)) = before else { return };
        let new = self.rc_words(obj);
        let (mut i, mut j) = (0, 0);
        // Each step considers the least address still present in either
        // sorted census. Coil decides whether that occurrence transfers,
        // leaves or enters. Repeated edges consume one occurrence at a time.
        while i < old.len() || j < new.len() {
            let a = old.get(i).copied().unwrap_or(u64::MAX);
            let b = new.get(j).copied().unwrap_or(u64::MAX);
            let addr = a.min(b);
            let actions = TaggedTransfer::steps(a == addr, b == addr, a == b);
            i += usize::from(a == addr);
            j += usize::from(b == addr);
            if actions & 3 == 0 {
                continue;
            }
            // SAFETY: both snapshots contain only validated live object
            // addresses. No pending retirements run during this diff.
            if let Some(o) = unsafe { Object::from_header(addr) } {
                if actions & 1 != 0 {
                    self.rc_inc_obj(o);
                }
                if actions & 2 != 0 {
                    self.rc_dec_pending(o);
                }
            }
        }
    }

    /// [`Self::rc_before`] of each distinct object among `words` (a host
    /// native's arguments, a vector loop's frame).
    pub fn rc_before_all(&self, words: &[Value]) -> Vec<(Object, Vec<u64>)> {
        if !self.rc_counting() {
            return Vec::new();
        }
        let mut seen: Vec<(Object, Vec<u64>)> = Vec::new();
        // Null words (a frame's unused slots, unit) name nothing: no call.
        for &w in words.iter().filter(|w| w.heap_addr() & !1 != 0) {
            if let Some((o, refs)) = self.rc_before(w)
                && !seen.iter().any(|(s, _)| s.addr() == o.addr())
            {
                seen.push((o, refs));
            }
        }
        seen
    }

    /// [`Self::rc_after`] of each of [`Self::rc_before_all`]'s objects.
    #[inline]
    pub fn rc_after_all(&self, before: Vec<(Object, Vec<u64>)>) {
        if before.is_empty() {
            return;
        }
        for b in before {
            self.rc_after(Some(b));
        }
    }

    /// The object a pointer-kind heap word names (a `Result` niche word's
    /// `Err` bit cleared), if any.
    #[inline]
    pub(crate) fn rc_object(&self, v: Value) -> Option<Object> {
        let addr = v.heap_addr() & !1;
        if addr == 0 {
            return None;
        }
        self.find_object_by_addr(addr)
    }

    /// The object a heap word of kind `kind` names, if any. A pointer word
    /// names a live object or nothing (`0`, or an object outside the slab,
    /// which is immortal): a range test and its header say which, as native
    /// code's inline counts do, without [`Self::find_object_by_addr`]'s slot
    /// search. A word of unknown kind takes that search; a number none.
    #[inline(always)]
    pub(crate) fn rc_object_of_kind(&self, v: Value, kind: u8) -> Option<Object> {
        if kind == common::WORD_POINTER {
            let addr = v.heap_addr() & !1;
            if addr == 0
                || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN)
                || !self.typed_may_contain(addr)
            {
                return None;
            }
            // SAFETY: a pointer word in the slab's range is a live object's
            // slot start (the count invariant: its owner keeps it alive).
            return unsafe { Object::from_header(addr) };
        }
        if kind == common::WORD_UNKNOWN {
            return self.rc_object(v);
        }
        None
    }

    /// A heap word `v` of kind `kind` was stored: its object gains an owner.
    /// A word of unknown kind names an object only when the address is one
    /// (the census keeps those to the few the kinds cannot say).
    #[inline]
    pub fn rc_inc_word(&self, v: Value, kind: u8) {
        if let Some(o) = self.rc_object_of_kind(v, kind) {
            self.rc_inc_obj(o);
        }
    }

    /// A borrowed append has no outgoing edge and cannot move a frame
    /// owner. Packed bytes cannot own children. For a widened array or
    /// untyped words, resolve the actual live slot (including niche bits)
    /// before consulting the same folded Coil table as boxed appends.
    #[inline]
    pub(crate) fn rc_append_unknown(&self, array: &ObjArray, word: Value) {
        let packed = array.is_packed();
        let incoming = if packed { None } else { self.rc_object(word) };
        let actions = TaggedTransfer::actions(None, incoming, false);
        if actions & 1 != 0
            && let Some(o) = incoming
        {
            self.rc_inc_obj(o);
        }
        #[cfg(feature = "push-route-check")]
        if packed {
            eprintln!("generic-push coil byte {actions} {}", word.bits());
        } else {
            eprintln!("generic-push coil word {actions}");
        }
    }

    /// Account for an already committed single-word container store.
    /// Generic words need the normal host lookup, including foreign and
    /// immortal cases. Only a live local edge may carry without touching
    /// either count. All other replacements retain before retiring.
    #[inline]
    pub(crate) fn rc_replace_element(&self, old: Value, new: Value, kind: u8) {
        self.rc_commit_element(Some(old), new, kind);
    }

    /// An appended box has no previous edge and no transferable frame
    /// owner. Count only the outer word here. Heap::alloc already counted
    /// its payload, which can alias the payload of another box.
    #[inline]
    pub(crate) fn rc_commit_element(&self, old: Option<Value>, new: Value, kind: u8) {
        let _actions = self.rc_commit_word(old, new, kind);
        #[cfg(feature = "push-route-check")]
        eprintln!("index-owner coil committed {_actions}");
    }

    /// A committed field or element borrows its incoming word. No callback
    /// or safepoint intervenes between publication and this accounting.
    /// The host resolves kinds and certifies identity. Coil selects the
    /// edge changes, including no change for a live local alias.
    #[inline]
    fn rc_commit_word(&self, old: Option<Value>, new: Value, kind: u8) -> u8 {
        let incoming = self.rc_object_of_kind(new, kind);
        let outgoing = old.and_then(|v| self.rc_object_of_kind(v, kind));
        self.rc_commit_owners(outgoing, incoming)
    }

    #[inline]
    fn rc_commit_owners(&self, outgoing: Option<Object>, incoming: Option<Object>) -> u8 {
        let carry = matches!((outgoing, incoming), (Some(a), Some(b))
            if a.addr() == b.addr() && TaggedTransfer::local(self, a));
        let actions = TaggedTransfer::actions(outgoing, incoming, carry);
        if actions & 1 != 0
            && let Some(o) = incoming
        {
            self.rc_inc_obj(o);
        }
        if actions & 2 != 0
            && let Some(o) = outgoing
        {
            self.rc_dec_pending(o);
        }
        actions
    }

    /// A heap word `v` of kind `kind` was overwritten or its holder died:
    /// its object loses an owner.
    #[inline]
    pub fn rc_dec_word(&self, v: Value, kind: u8) {
        if let Some(o) = self.rc_object_of_kind(v, kind) {
            self.rc_dec_pending(o);
        }
    }

    /// `o` loses an owner on the host side; at zero, with frees on, it waits
    /// in [`Heap::rc_pending`] for the next `RcDec`.
    #[inline]
    fn rc_dec_pending(&self, o: Object) {
        if self.rc_dec_obj(o) && self.counting.frees {
            self.counting.pending.borrow_mut().push(o.addr());
            // The next `RcDec` goes through the runtime, which releases it.
            self.free_gate.set(0);
        }
    }

    /// `v`, a word another thread handed over with an owner of its own
    /// (a shared value off a channel, a lock, a join or a spawn, B2.3),
    /// gives that owner up at the next runtime `RcDec`, by when the code
    /// it was handed to has counted it: until then the word keeps it
    /// alive. As [`Self::rc_dec_pending`] does for a fresh copy, which
    /// starts with no owner.
    pub fn rc_owe(&self, v: Value) {
        let addr = v.heap_addr() & !1;
        if addr == 0 {
            return;
        }
        // Tagged: an owner to give up, not a zero to look at again.
        self.counting.pending.borrow_mut().push(addr | 1);
        self.free_gate.set(0);
    }

    /// Release what [`Self::rc_dec_pending`] left at zero and still is.
    #[inline]
    pub(crate) fn rc_release_pending(&mut self) -> usize {
        if self.counting.pending.get_mut().is_empty() {
            return 0;
        }
        self.rc_release_pending_slow()
    }

    #[inline(never)]
    fn rc_release_pending_slow(&mut self) -> usize {
        let mut n = 0;
        let mut pending = std::mem::take(self.counting.pending.get_mut());
        // The owners handed over first ([`Self::rc_owe`]), each once.
        pending.retain(|&w| {
            if w & 1 == 0 {
                return true;
            }
            if let Some(o) = self.find_object_by_addr(w & !1)
                && self.rc_dec_obj(o)
                && self.counting.frees
            {
                n += self.rc_release(o);
            }
            false
        });
        pending.sort_unstable();
        pending.dedup();
        for addr in pending {
            if let Some(o) = self.find_object_by_addr(addr)
                && o.rc_count() == 0
            {
                n += self.rc_release(o);
            }
        }
        self.sync_free_gate();
        n
    }

    /// Every pointer word of `obj` (as the collector reads them) gains an
    /// owner: a new object's initial words, or a copy's. A new coroutine's
    /// words are its generator's arguments, which its frame owns once it
    /// starts (a generator body's parameters are owned, plan step 4).
    pub fn rc_inc_slots(&self, obj: Object) {
        struct Inc<'a>(&'a Heap);
        impl SlotVisitor for Inc<'_> {
            fn word(&mut self, v: &Value, kind: u8) {
                self.0.rc_publish_fresh(self.0.rc_object_of_kind(*v, kind));
            }

            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.0.rc_publish_fresh(Some(*o));
                }
            }
        }
        obj.visit_slots(self, &mut Inc(self));
    }

    /// Whether a count that reaches zero frees its object
    /// ([`Self::set_rc_frees`]). Off until frames own their words (plan
    /// step 4): a frame may still name an object no heap word does.
    #[inline]
    pub fn rc_frees(&self) -> bool {
        self.counting.frees && self.rc_counting()
    }

    /// Free objects whose count reaches zero ([`Self::rc_drop`]).
    pub fn set_rc_frees(&mut self, on: bool) {
        self.counting.frees = on;
        self.sync_free_gate();
    }

    /// `RcInc` (plan step 3): `v`'s object gains an owner, when counts are
    /// kept and `v` names an object.
    #[inline]
    pub fn rc_retain(&self, v: Value) {
        if self.rc_counting()
            && let Some(o) = self.rc_object(v)
        {
            self.rc_inc_obj(o);
        }
    }

    /// `RcDec`: `v`'s object loses an owner, and is released when that was
    /// its last and [`Self::rc_frees`]. Returns how many objects it freed.
    #[inline]
    pub fn rc_drop(&mut self, v: Value) -> usize {
        if !self.rc_counting() {
            return 0;
        }
        self.rc_release_word(v) + self.rc_release_pending()
    }

    /// [`Self::rc_drop`] of a typed object word, a slot start when it is in
    /// the slab's span (native code's inline count read its header and
    /// found its last owner): no slot search.
    #[inline]
    pub fn rc_drop_typed(&mut self, v: Value) -> usize {
        if !self.rc_counting() {
            return 0;
        }
        let n = match self.rc_typed(v) {
            Some(o) if self.rc_dec_obj(o) && self.counting.frees => self.rc_release(o),
            _ => 0,
        };
        n + self.rc_release_pending()
    }

    /// [`Self::rc_drop`] in a heap that keeps counts.
    fn rc_release_word(&mut self, v: Value) -> usize {
        match self.rc_object(v) {
            Some(o) if self.rc_dec_obj(o) && self.counting.frees => self.rc_release(o),
            _ => 0,
        }
    }

    /// Free `obj`, whose count reached zero: each object its words name
    /// loses an owner, and those that reach zero are released in turn (a
    /// worklist, not recursion). An object the runtime cannot free here
    /// stays, at count zero, for the collector: a root handle (one that owes
    /// a `drop` or a close waits for it in [`Self::rc_due`]). The last
    /// collection's root buffer is no test: it is stale once that ends, and
    /// frames count their words. Returns how many objects it freed.
    pub(crate) fn rc_release(&mut self, obj: Object) -> usize {
        if let Object::String(s) = obj {
            return usize::from(self.release_counted_string(s));
        }
        if self.release_immediately(obj, "entry") {
            // SAFETY: as below.
            unsafe { self.rc_free(obj) };
            return 1;
        }
        let mut stack = std::mem::take(&mut self.counting.stack);
        stack.push(obj);
        self.rc_release_worklist(stack)
    }

    /// [`Self::rc_release`]'s worklist: free each object on `stack` whose
    /// count is zero, pushing what its words name that reaches zero in
    /// turn. Keeps `stack` (emptied) as [`Self::rc_stack`].
    fn rc_release_worklist(&mut self, mut stack: Vec<Object>) -> usize {
        let mut n = 0;
        while let Some(obj) = stack.pop() {
            match self.release_action(obj) {
                0 => continue,
                2 => {
                    if self.cleanup_due(&self.counting.due, obj.addr()) {
                        self.counting.due.push(obj.addr());
                    }
                    continue;
                }
                1 => {}
                _ => unreachable!("invalid release action"),
            }
            let spilled = match obj {
                Object::Enum(gc) => gc.as_ref().payload.spill_capacity() > 0,
                Object::Instance(gc) => (9..=13).contains(&gc.as_ref().slot_len()),
                _ => false,
            };
            // Identify the test shape independently of the plan and before recycling.
            #[cfg(feature = "spill-route-check")]
            let alternating = match obj {
                Object::Instance(gc) if gc.as_ref().slot_len() == 13 => {
                    let row = gc.as_ref().slots();
                    row[0] != row[1] && row.iter().enumerate().all(|(i, &v)| v == row[i & 1])
                }
                _ => false,
            };
            let scheduled = spilled && self.release_owned_spill(obj, &mut stack);
            #[cfg(feature = "spill-route-check")]
            if alternating {
                eprintln!(
                    "dense-pair-route {}",
                    if scheduled { "coil" } else { "dynamic" }
                );
            }
            if scheduled {
                n += 1;
                continue;
            }
            if let Object::Array(a) = obj
                && a.as_ref().lanes() == 1
                && !a.as_ref().holds_no_refs()
            {
                n += self.rc_release_elements(obj, &mut stack);
            } else if !self.rc_leaf(obj) && !self.retire_slot_children(obj, &mut stack) {
                self.rc_dec_children(obj, &mut stack, "worklist");
            }
            n += 1;
            // SAFETY: its count is zero: no counted word names it, and
            // frames count theirs once [`Self::rc_frees`] is on.
            unsafe { self.rc_free(obj) };
        }
        self.counting.stack = stack;
        // A large release may leave whole chunks empty.
        if n >= RELEASE_CHECK_FREES {
            self.release_chunks_if_due();
        }
        n
    }

    /// The array has passed release_action. Only combine consecutive
    /// identical words. Never skip a zero crossing or inspect a later
    /// owner's count before processing the previous run's last edge.
    #[inline(never)]
    fn release_vector_runs(
        &mut self,
        array: Gc<ObjArray>,
        stack: &mut Vec<Object>,
    ) -> Option<usize> {
        let obj = Object::Array(array);
        let a = array.as_ref();
        if a.elem_kind() != common::WORD_POINTER
            || !self.rc_frees()
            || self.counting.resources_only
            || obj.rc_count() != 0
            || obj.is_xheap()
            || obj.is_traced()
            || obj.is_shared()
            || obj.is_pinned()
            || obj.is_weak_target()
            || !self.slab.contains_slot(obj.addr())
        {
            return None;
        }
        let mut words = a.words()?;
        let mut freed = 0;
        while let Some((&word, rest)) = words.split_first() {
            let len = 1 + rest.iter().position(|&v| v != word).unwrap_or(rest.len());
            // One singleton can separate runs. For a longer gap, stop
            // looking for runs and release the remaining suffix once.
            if len == 1 && !Self::following_run(rest) {
                return Some(
                    freed + self.release_element_words(words, common::WORD_POINTER, stack),
                );
            }
            let take = if len > 1 {
                self.retire_vector_run(word, len)
            } else {
                0
            };
            if take < len {
                freed += self.release_element_words(&words[take..len], common::WORD_POINTER, stack);
            }
            words = &words[len..];
        }
        Some(freed)
    }

    #[inline]
    fn following_run(rest: &[Value]) -> bool {
        const LOOKAHEAD: u8 = include_bytes!(concat!(env!("OUT_DIR"), "/container_limits.bin"))[1];
        LOOKAHEAD != 0 && rest.len() >= 2 && rest[0] == rest[1]
    }

    fn retire_vector_run(&self, word: Value, n: usize) -> usize {
        unsafe extern "C" {
            fn coil_bootstrap_rc_vector_release(ctx: *const u64, owners: u64, edges: u64) -> u64;
        }
        let Some(child) = TaggedTransfer::word_owner(self, word) else {
            return 0;
        };
        let owners = child.rc_count();
        if child.is_shared() || n > owners as usize {
            return 0;
        }
        // SAFETY: the private no-alloc plan receives only scalar counts.
        let take =
            unsafe { coil_bootstrap_rc_vector_release(std::ptr::null(), owners.into(), n as u64) };
        if take == 0 || take > n as u64 || take >= u64::from(owners) {
            return 0;
        }
        // No poll or callback between the snapshot and this local count
        // update. The ordinary loop handles the entire remaining suffix.
        child.rc_set_count(owners - take as u32);
        take as usize
    }

    /// Release the elements of array `obj`, which is being freed: an
    /// element that reaches zero and names nothing is freed on the spot,
    /// any other goes on `stack`. So a large array of leaves is released
    /// without a worklist entry per element. Returns how many it freed.
    fn rc_release_elements(&mut self, obj: Object, stack: &mut Vec<Object>) -> usize {
        let Object::Array(a) = obj else { return 0 };
        let kind = a.as_ref().gc_elem_kind();
        if kind != common::WORD_POINTER && kind != common::WORD_UNKNOWN {
            return 0;
        }
        let Some(words) = a.as_ref().gc_words() else {
            return 0;
        };
        // Look for a run at the front or just after a single leading
        // word. Vectors without repeats need no separate scan.
        if kind == common::WORD_POINTER
            && words.len() >= 2
            && (words[0] == words[1] || Self::following_run(&words[1..]))
            && let Some(freed) = self.release_vector_runs(a, stack)
        {
            return freed;
        }
        self.release_element_words(words, kind, stack)
    }

    fn release_element_words(
        &mut self,
        words: &[Value],
        kind: u8,
        stack: &mut Vec<Object>,
    ) -> usize {
        let (ptr, len) = (words.as_ptr(), words.len());
        // Pointer words: a young inline string at its last owner frees
        // without the general tests.
        let strings =
            (!cfg!(feature = "rc-check") && kind == common::WORD_POINTER).then(string_free);
        let mut n = 0;
        for i in 0..len {
            // SAFETY: the array is live until this release frees it, and
            // freeing its elements does not touch its storage.
            let v = unsafe { *ptr.add(i) };
            let o = if let Some(sf) = &strings {
                let addr = v.heap_addr() & !1;
                if addr == 0 || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN) {
                    continue;
                }
                if !self.slab.may_contain(addr) {
                    // Another heap's object: counted, never freed here.
                    if !crate::memory::published_may_contain(addr) {
                        continue;
                    }
                    // SAFETY: as below.
                    let Some(o) = (unsafe { Object::from_header(addr) }) else {
                        continue;
                    };
                    if self.rc_dec_obj(o) {
                        stack.push(o);
                    }
                    continue;
                }
                // SAFETY: a pointer word in the slab's range is a live
                // object's slot start (the count invariant).
                if unsafe { self.rc_free_young_string(addr, sf) } {
                    #[cfg(feature = "string-audit")]
                    eprintln!("str-policy direct-return {addr}");
                    n += 1;
                    continue;
                }
                // SAFETY: as above.
                let Some(o) = (unsafe { Object::from_header(addr) }) else {
                    continue;
                };
                o
            } else {
                let Some(o) = self.rc_object_of_kind(v, kind) else {
                    continue;
                };
                o
            };
            if !self.rc_dec_obj(o) {
                continue;
            }
            if let Object::String(s) = o {
                n += usize::from(self.release_counted_string(s));
                continue;
            }
            if self.release_immediately(o, "vector") {
                n += 1;
                // SAFETY: its count reached zero.
                unsafe { self.rc_free(o) };
            } else {
                stack.push(o);
            }
        }
        n
    }

    /// Take the last owner of the object at `addr` and free it when it
    /// is a young inline string at count one that no weak handle names, as
    /// native code's inline free does ([`StringFree`]): one test of its
    /// header word and one of its tag, then its slot goes on the string
    /// class's nursery free list. Whether it did; anything else is left
    /// as it was.
    ///
    /// # Safety
    /// `addr` is a live object's slot start.
    #[inline(always)]
    unsafe fn rc_free_young_string(&mut self, addr: u64, sf: &StringFree) -> bool {
        let one = 1u64 << (8 * HEADER_COUNT_OFFSET);
        let count_bits = u64::from(u32::MAX) << (8 * HEADER_COUNT_OFFSET);
        let p = addr as *mut u64;
        // SAFETY: the caller's: its header word first.
        let h = unsafe { p.read() };
        // A local nursery string with one owner and no weak observer
        // has LIVE=WEAK=INTERNED=0 after this edge (interning promotes).
        // Compare the count and header together so both compound masks
        // are loop invariants. A mismatch leaves the word untouched.
        if h & (sf.header_mask | count_bits) != sf.header_want | one {
            return false;
        }
        // SAFETY: the guard established string kind before the tag load.
        let tag = unsafe { *((addr + u64::from(sf.tag_at)) as *const u8) };
        let plan = if tag == sf.inline_tag {
            STRING_DIRECT[8]
        } else {
            STRING_DIRECT[0]
        };
        if plan == 0 {
            return false;
        }
        #[cfg(feature = "string-audit")]
        eprintln!("str-policy direct-plan {addr} {plan}");
        self.counts.alloc_bytes -= sf.size as usize;
        debug_assert!(self.counts.live_count > 0);
        self.counts.live_count -= 1;
        self.freed_early = true;
        // SAFETY: its last owner went and an inline string holds nothing:
        // the header is poisoned as `Gc::recycle` leaves it.
        unsafe { p.write(h & sf.header_keep) };
        // SAFETY: a young slot of the string class, poisoned.
        unsafe {
            self.slab
                .push_young_free(sf.class as usize, NonNull::new_unchecked(p.cast()))
        };
        #[cfg(feature = "string-audit")]
        eprintln!("str-policy direct-free {addr}");
        true
    }

    /// Strings have no outgoing edges or finalizer. Select the last-owner
    /// schedule once, before either the weak list or intern table changes.
    #[inline(always)]
    fn release_counted_string(&mut self, s: RefString) -> bool {
        let obj = Object::String(s);
        let live = obj.rc_count() != 0;
        let plan = Self::string_schedule(s, live);
        if plan == 0 {
            return false;
        }
        // SAFETY: the folded table rejects all live rows. Only the last
        // counted owner can reach disposal and no safepoint intervenes.
        debug_assert!(!live);
        unsafe { self.dispose_string(s, plan) };
        true
    }

    #[inline(always)]
    fn string_schedule(s: RefString, live: bool) -> u8 {
        let facts = usize::from(live)
            | (usize::from(Object::String(s).is_weak_target()) << 1)
            | (usize::from(s.as_ref().interned()) << 2);
        // Specialize the most frequent schedule without changing the
        // source of the decision. The nonzero rows handle all other states.
        let plan = if facts == 0 {
            STRING_RELEASE[0]
        } else {
            STRING_RELEASE[facts]
        };
        #[cfg(feature = "string-audit")]
        eprintln!("str-policy release {facts} {plan}");
        plan
    }

    /// SAFETY: the caller has authorized disposal. The build verifies
    /// weak clear before intern removal before slot reclamation.
    #[inline(always)]
    unsafe fn dispose_string(&mut self, s: RefString, plan: u8) {
        if plan != 3 {
            self.unlink_string(s, plan);
        }
        self.freed_early = true;
        // SAFETY: the caller's grant and the validated terminal action.
        unsafe { self.dealloc_gc(s) };
        #[cfg(feature = "string-audit")]
        eprintln!("str-policy counted-free {plan}");
    }

    #[cold]
    #[inline(never)]
    fn unlink_string(&mut self, s: RefString, mut plan: u8) {
        if plan & 3 == 1 {
            self.clear_weaks_to(Object::String(s).addr());
            plan >>= 2;
        }
        if plan & 3 == 2 {
            // An equal string may have replaced this entry.
            if self
                .strings
                .find(&s.as_ref().data, s.as_ref().hash_code())
                .is_some_and(|i| i.as_ptr() == s.as_ptr())
            {
                self.strings.remove(s);
            }
            plan >>= 2;
        }
        debug_assert_eq!(plan, 3);
    }

    /// Free `obj`, whose owners are gone and whose words were released:
    /// its weaks clear, an interned string leaves the table, a weak handle
    /// the weak list.
    ///
    /// # Safety
    /// Nothing that will be read again names `obj`.
    pub(crate) unsafe fn rc_free(&mut self, obj: Object) {
        if let Object::String(s) = obj {
            // The caller already established death, including for cycle
            // release. No second count-based eligibility test here.
            let plan = Self::string_schedule(s, false);
            // SAFETY: the caller's grant of disposal.
            unsafe { self.dispose_string(s, plan) };
            return;
        }
        if obj.is_weak_target() {
            self.clear_weaks_to(obj.addr());
        }
        // A weak handle leaves the weak list (its target is no owner).
        if let Object::Weak(_) = obj
            && let Some(i) = self.weaks.iter().position(|&w| w == obj.addr())
        {
            self.weaks.swap_remove(i);
        }
        self.freed_early = true;
        // SAFETY: the caller's.
        unsafe { self.dealloc(obj) };
    }

    /// True when `obj`'s words name no object for sure, so its release has
    /// no children to walk: a string, an instance of a class whose slots are
    /// all numbers, an enum whose payload kinds are.
    #[inline]
    fn rc_leaf(&self, obj: Object) -> bool {
        match obj {
            Object::String(_) => true,
            Object::Instance(i) => {
                let i = i.as_ref();
                self.class_leaf(i.type_id, i.storage.as_slice().len())
            }
            Object::Enum(e) => {
                let p = &e.as_ref().payload;
                let (n, kinds) = (p.as_slice().len(), p.kinds());
                n <= common::PACKED_KIND_WORDS
                    && (0..n).all(|i| {
                        matches!(
                            common::packed_word_kind(kinds, i),
                            common::WORD_SCALAR | common::WORD_BYTE
                        )
                    })
            }
            Object::Array(a) => a.as_ref().holds_no_refs(),
            _ => false,
        }
    }

    /// A generator that started and is suspended: its close runs first, at
    /// the next safepoint, and releases its frame's words.
    fn close_owed(obj: Object) -> bool {
        matches!(obj, Object::Coroutine(c) if c.as_ref().state == CoroState::Suspended && c.as_ref().started)
    }

    /// `RcReuse`: `v`'s object loses an owner, as [`Self::rc_drop`]. When
    /// that was its last and it is a plain young enum with a payload (no
    /// `drop`, no weak handle, no pin), its words are released but its slot
    /// is kept for the `AllocAt` that follows: returns the slot's address,
    /// else `0`. The slot is no object: nothing may read it as one until
    /// that allocation fills it.
    pub fn rc_take_slot(&mut self, v: Value, moved: u32) -> u64 {
        if !self.rc_counting() {
            return 0;
        }
        let Some(o) = self.rc_object(v) else { return 0 };
        self.rc_take_object(o, v, moved)
    }

    /// [`Self::rc_take_slot`] of a typed object word (a slot start when it
    /// is in the slab's span), as native code's inline count reads one: no
    /// slot search.
    pub fn rc_take_last(&mut self, v: Value, moved: u32) -> u64 {
        if !self.rc_counting() {
            return 0;
        }
        let Some(o) = self.rc_typed(v) else { return 0 };
        self.rc_take_object(o, v, moved)
    }

    /// A typed object word's object: one in the slab's span, read by its
    /// header (a typed word names a slot start), without the slot search
    /// of [`Self::rc_object`].
    #[inline(always)]
    fn rc_typed(&self, v: Value) -> Option<Object> {
        let addr = v.heap_addr() & !1;
        if addr == 0
            || !addr.is_multiple_of(crate::memory::OBJECT_ALIGN)
            || !self.typed_may_contain(addr)
        {
            return None;
        }
        // SAFETY: the slab's span stays mapped and the word names a slot start.
        unsafe { Object::from_header(addr) }
    }

    fn rc_take_object(&mut self, o: Object, v: Value, moved: u32) -> u64 {
        let (words, instance) = match &o {
            Object::Enum(e) => (&e.as_ref().payload, false),
            Object::Instance(i) => (&i.as_ref().storage, true),
            _ => {
                self.rc_drop(v);
                return 0;
            }
        };
        // An enum with no payload is a shared unit variant.
        // A wide instance's slot is a class of its own: freed, never kept.
        let keep = (instance || !words.is_empty())
            && !matches!(&o, Object::Instance(i) if i.as_ref().slots_trail())
            && o.generation() & GEN_YOUNG != 0
            && self.counting.frees
            && o.rc_count() == 1
            && !o.is_xheap()
            && !o.is_weak_target()
            && !o.is_pinned()
            && !self.finalizer_object(o);
        let slots = words.as_slice();
        if !keep {
            // The moved words gain the owners the body did not count.
            if moved != 0 {
                let mut kinds = WordKinds::of(self, o);
                for (i, w) in slots.iter().enumerate() {
                    let kind = kinds.next(slots);
                    if i < 32 && moved & (1 << i) != 0 {
                        self.rc_inc_word(*w, kind);
                    }
                }
            }
            self.rc_drop(v);
            return 0;
        }
        o.rc_dec();
        // The moved words keep the owner the object held; the rest lose it.
        let mut stack = std::mem::take(&mut self.counting.stack);
        if !instance {
            // An enum's kinds are packed in its payload.
            let packed = words.kinds();
            for (i, w) in slots.iter().enumerate() {
                if i < 32 && moved & (1 << i) != 0 {
                    continue;
                }
                let c = match common::packed_word_kind(packed, i) {
                    common::WORD_POINTER => self.rc_typed(*w),
                    common::WORD_UNKNOWN => self.rc_object(*w),
                    _ => None,
                };
                if let Some(c) = c
                    && self.rc_dec_obj(c)
                {
                    stack.push(c);
                }
            }
        } else if !(moved == 0 && self.rc_leaf(o)) {
            let mut kinds = WordKinds::of(self, o);
            for (i, w) in slots.iter().enumerate() {
                let kind = kinds.next(slots);
                if i < 32 && moved & (1 << i) != 0 {
                    continue;
                }
                let c = match kind {
                    common::WORD_POINTER => self.rc_typed(*w),
                    common::WORD_UNKNOWN => self.rc_object(*w),
                    _ => None,
                };
                if let Some(c) = c
                    && self.rc_dec_obj(c)
                {
                    stack.push(c);
                }
            }
        }
        self.freed_early = true;
        // SAFETY: its count is zero and its words are released or moved.
        unsafe { self.hold_slot(o) };
        if stack.is_empty() {
            self.counting.stack = stack;
        } else {
            self.rc_release_worklist(stack);
        }
        if !self.counting.pending.get_mut().is_empty() {
            self.rc_release_pending();
        }
        o.addr()
    }

    /// Each object `obj`'s words name loses an owner; those that reach zero
    /// go on `stack` ([`Self::rc_release`]'s worklist). A started
    /// coroutine's saved words are its frame's, which counted them itself;
    /// one that never started owns its arguments (its allocation counted
    /// them, and its body takes them over when it starts).
    fn rc_dec_children(&self, obj: Object, stack: &mut Vec<Object>, _destination: &str) {
        if matches!(obj, Object::Coroutine(c) if c.as_ref().started) {
            return;
        }
        let base = stack.len();
        self.rc_children(obj, stack);
        #[cfg(feature = "child-worklist-check")]
        if stack.len() != base {
            let (kind, width, stride) = match obj {
                Object::Instance(i) => ("instance", i.as_ref().slot_len(), 0),
                Object::Enum(e) => ("enum", e.as_ref().payload.as_slice().len(), 0),
                Object::Array(a) => (
                    "array",
                    a.as_ref().gc_words().map_or(0, |w| w.len()),
                    a.as_ref().lanes(),
                ),
                _ => ("other", 0, 0),
            };
            eprintln!(
                "child-source {_destination} {kind} {width} {stride} {}",
                stack.len() - base
            );
        }
        self.retire_resolved_children(stack, base);
    }

    #[inline]
    pub(super) fn retire_resolved_children(&self, stack: &mut Vec<Object>, base: usize) {
        const PLANS: &[u8; 32] = include_bytes!(concat!(env!("OUT_DIR"), "/child_worklist.bin"));
        let mut next = base;
        let mut start = base;
        while start < stack.len() {
            let width = (stack.len() - start).min(4);
            let mut mask = 0usize;
            for lane in 0..width {
                // Decrement each occurrence exactly once. A completed remote
                // handoff is false and its object must never be read again.
                mask |= usize::from(self.rc_dec_obj(stack[start + lane])) << lane;
            }
            let mut plan = u16::from_le_bytes([PLANS[2 * mask], PLANS[2 * mask + 1]]);
            #[cfg(feature = "child-worklist-check")]
            eprintln!(
                "child-worklist coil {} {} {width} {mask} {plan}",
                stack.len() - base,
                start - base
            );
            // The verified schedule visits only local last owners in order,
            // so a write can never overwrite a later source. Pop still
            // checks the live release hook. Unboxing clears its moved list.
            while plan != 0 {
                let lane = usize::from(plan & 15) - 1;
                stack[next] = stack[start + lane];
                next += 1;
                plan >>= 4;
            }
            start += width;
        }
        stack.truncate(next);
    }

    /// The `rc-check` build's heap check, under every strategy that counts:
    /// before each cycle collection, after each tracing sweep and at each
    /// region's exit. No pointer word names a freed slot (what a sweep or a
    /// region frees is named by nothing live), and no counted object's count
    /// is below the heap words that own one of it (the words
    /// [`Self::rc_dec_children`] releases; an immortal or traced object has
    /// no count to check). Frames and runtime roots own counts too, so a
    /// count may be above that, never below. Panics naming the first object
    /// wrong.
    #[cfg(any(test, feature = "rc-check"))]
    pub(crate) fn rc_check(&self) {
        if !self.rc_counts_live() {
            return;
        }
        struct Own<'a>(
            &'a Heap,
            &'a mut std::collections::HashMap<u64, Vec<u64>>,
            u64,
        );
        impl SlotVisitor for Own<'_> {
            fn word(&mut self, v: &Value, kind: u8) {
                if kind != common::WORD_POINTER && kind != common::WORD_UNKNOWN {
                    return;
                }
                let addr = v.heap_addr() & !1;
                if addr == 0 || !self.0.slab.contains_slot(addr) {
                    return;
                }
                // SAFETY: a slot origin in a mapped chunk.
                match unsafe { Object::from_header(addr) } {
                    Some(_) => self.1.entry(addr).or_default().push(self.2),
                    None => assert!(
                        kind != common::WORD_POINTER,
                        "rc-check: the object at {:#x} holds a freed object at {addr:#x}",
                        self.2
                    ),
                }
            }

            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.1.entry(o.addr()).or_default().push(self.2);
                }
            }
        }
        let mut owners = std::collections::HashMap::new();
        for obj in self.objects() {
            if matches!(obj, Object::Coroutine(c) if c.as_ref().started) {
                continue;
            }
            obj.visit_slots(self, &mut Own(self, &mut owners, obj.addr()));
        }
        for (addr, holders) in owners {
            // SAFETY: counted above as a live object's address.
            let Some(o) = (unsafe { Object::from_header(addr) }) else {
                continue;
            };
            let (c, n) = (o.rc_count(), holders.len() as u32);
            if c < COUNT_IMMORTAL - 1 && c < n {
                // SAFETY: each holder is a live object's address.
                let named: Vec<String> = holders
                    .iter()
                    .filter_map(|&h| unsafe { Object::from_header(h) })
                    .map(|h| format!("{} {:#x}", kind_name(h), h.addr()))
                    .collect();
                panic!(
                    "rc-check: the {} at {addr:#x} has count {c}, but {n} heap words own it (in {})",
                    kind_name(o),
                    named.join(", ")
                );
            }
        }
    }

    /// [`rc_leaks_shown`]: tally the live objects that are not immortal by
    /// kind and print them (one line, nothing when there are none).
    pub(crate) fn report_leaks(&self) {
        // What an immortal object holds (a static's value restored from the
        // compile-time snapshot, written since) lives as long as it does.
        let mut exempt = self.counting.leak_exempt.clone();
        let immortal: Vec<Object> = self
            .objects()
            .filter(|o| o.rc_count() == COUNT_IMMORTAL)
            .collect();
        self.reach_into(immortal, &mut exempt);
        let mut by_kind: std::collections::BTreeMap<&str, (usize, usize)> =
            std::collections::BTreeMap::new();
        for obj in self.objects() {
            if obj.rc_count() == COUNT_IMMORTAL || exempt.contains(&obj.addr()) {
                continue;
            }
            let kind = kind_name(obj);
            let e = by_kind.entry(kind).or_default();
            e.0 += 1;
            e.1 += obj.size();
        }
        if by_kind.is_empty() {
            return;
        }
        let (n, bytes) = by_kind.values().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        let kinds: Vec<String> = by_kind
            .iter()
            .map(|(k, (c, _))| format!("{k} {c}"))
            .collect();
        // Under another strategy than counting, the line names it: only its
        // counted (resource) objects can be left.
        let strategy = match self.memory() {
            common::MemoryStrategy::Counting => String::new(),
            m => format!(" ({})", m.name()),
        };
        eprintln!(
            "coil rc-leaks{strategy}: {n} objects, {bytes} bytes ({})",
            kinds.join(", ")
        );
    }

    /// [`Self::report_leaks`] leaves out `roots` (the statics' words as the
    /// program ends) and what they reach: they live as long as the program.
    pub(crate) fn rc_leaks_exempt(&mut self, roots: &[Value]) {
        let mut seen = std::mem::take(&mut self.counting.leak_exempt);
        let stack: Vec<Object> = roots.iter().filter_map(|v| self.rc_object(*v)).collect();
        self.reach_into(stack, &mut seen);
        self.counting.leak_exempt = seen;
    }

    /// Add to `seen` the objects `stack` holds and every object they reach.
    fn reach_into(&self, mut stack: Vec<Object>, seen: &mut std::collections::HashSet<u64>) {
        struct Reach<'a>(&'a Heap, &'a mut Vec<Object>);
        // Any word that names an object counts here, whatever its kind
        // says: the report is the only reader, and erring keeps it quiet.
        impl SlotVisitor for Reach<'_> {
            fn word(&mut self, v: &Value, _kind: u8) {
                if let Some(o) = self.0.rc_object(*v) {
                    self.1.push(o);
                }
            }

            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.1.push(*o);
                }
            }
        }
        while let Some(o) = stack.pop() {
            if seen.insert(o.addr()) {
                o.visit_slots(self, &mut Reach(self, &mut stack));
            }
        }
    }

    /// A fresh enum a host call boxed for a call site that takes it as two
    /// words (a pair layout): its payload's owner moves to the caller, whose
    /// count ops count the word, and the box goes. A box someone else owns
    /// (its count above zero) stays.
    pub(crate) fn rc_unbox(&mut self, obj: Object) {
        if !self.rc_frees()
            || !self.rc_counts_live()
            || obj.rc_count() != 0
            || !self.rc_releasable(obj)
        {
            return;
        }
        // A payload that reaches zero is the caller's to count, not freed.
        let mut moved = std::mem::take(&mut self.counting.stack);
        self.rc_dec_children(obj, &mut moved, "unbox");
        moved.clear();
        self.counting.stack = moved;
        // SAFETY: nothing names a fresh box but the call's result word.
        unsafe { self.rc_free(obj) };
    }

    /// Ask Coil whether this callback still needs a turn outside `scheduled`.
    pub(in crate::memory) fn cleanup_due(&self, scheduled: &[u64], candidate: u64) -> bool {
        let due = self
            .slab_code()
            .and_then(|code| code.strategy().cleanup_due)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::cleanup_due,
            ));
        let span = [scheduled.as_ptr() as u64, scheduled.len() as u64];
        // SAFETY: the trusted hook compares opaque identities in a borrowed
        // slice. It neither dereferences objects nor invokes callbacks.
        unsafe { due.call(std::ptr::null(), span.as_ptr() as u64, candidate) != 0 }
    }

    /// Scope callbacks get their turn in parent-first order. Before one can
    /// collect, exclude those turns from the deferred queue, preserving the
    /// relative order of all other callbacks.
    pub(crate) fn rc_scope_drops(&mut self, v: Value) -> Vec<Object> {
        let drops = self.rc_doomed_drops(v);
        if !drops.is_empty() && !self.counting.due.is_empty() {
            let scheduled: Vec<_> = drops.iter().map(Object::addr).collect();
            let mut due = self.take_rc_due();
            due.retain(|&addr| self.cleanup_due(&scheduled, addr));
            self.counting.due = due;
        }
        drops
    }

    /// The objects whose `drop` is owed once `v` loses the owner a scope's
    /// end takes from it (a `FreeEarly` in a counting run, reference-count
    /// plan step 7): `v` when that is its last, and, breadth first (a parent's
    /// `drop` runs before its children's), each object only a doomed one
    /// owns. An object two doomed parents share counts two and is left to
    /// its count: its `drop` runs when that reaches zero.
    pub fn rc_doomed_drops(&self, v: Value) -> Vec<Object> {
        let mut drops = Vec::new();
        if !self.rc_counts_live() || self.finalizer_types.is_empty() {
            return drops;
        }
        let Some(root) = self.rc_object(v) else {
            return drops;
        };
        if root.rc_count() > 1 {
            return drops;
        }
        let (mut doomed, mut kids) = (vec![root], Vec::new());
        let mut i = 0;
        while i < doomed.len() {
            let obj = doomed[i];
            i += 1;
            // Apply Coil's folded selector only to objects admitted by
            // the ownership walk. Never prune children of a skipped parent.
            let [registered, claimed] =
                *include_bytes!(concat!(env!("OUT_DIR"), "/scope_candidate.bin"));
            if u8::from(self.finalizer_object(obj)) == registered
                && u8::from(obj.is_finalized()) == claimed
            {
                drops.push(obj);
            }
            if !matches!(
                obj,
                Object::Array(_) | Object::Enum(_) | Object::Instance(_)
            ) {
                continue;
            }
            kids.clear();
            self.rc_children(obj, &mut kids);
            doomed.extend(kids.iter().copied().filter(|k| k.rc_count() == 1));
        }
        drops
    }

    /// The objects [`Self::rc_release`] left for their `drop`.
    pub fn take_rc_due(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.counting.due)
    }

    /// The hook maps header and payload facts to keep, free or defer.
    fn release_action(&self, obj: Object) -> u64 {
        self.projected_action(obj, obj.rc_count())
    }

    pub(in crate::memory) fn projected_action(&self, obj: Object, after: u32) -> u64 {
        let flags = u64::from(self.release_pending(obj))
            | (u64::from(Self::close_owed(obj)) << 1)
            | (u64::from(matches!(obj, Object::Enum(e) if e.as_ref().payload.is_empty())) << 2)
            | (u64::from(matches!(obj, Object::Root(r) if r.as_ref().payload.is_some())) << 3)
            | (u64::from(matches!(obj, Object::Library(_))) << 4);
        let decide = self
            .slab_code()
            .and_then(|code| code.strategy().release_action)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::release_action,
            ));
        // SAFETY: both inputs are scalars. No pointers enter the hook.
        unsafe { decide.call(std::ptr::null(), u64::from(after), flags) }
    }

    /// Nonleaves first consult the release hook on pop. Never carry a
    /// hook result into the worklist, even for a deferred leaf.
    fn release_immediately(&self, obj: Object, _site: &str) -> bool {
        let leaf = self.rc_leaf(obj);
        let action = if leaf { self.release_action(obj) } else { 3 };
        let immediate = Self::leaf_placement(leaf, action);
        #[cfg(feature = "leaf-route-check")]
        eprintln!(
            "leaf-placement {_site} coil {} {action} {}",
            u8::from(leaf),
            u8::from(immediate)
        );
        immediate
    }

    fn leaf_placement(leaf: bool, action: u64) -> bool {
        const TABLE: &[u8; 8] = include_bytes!(concat!(env!("OUT_DIR"), "/leaf_placement.bin"));
        // Out-of-domain replies must never truncate into a free on wasm32.
        TABLE[(usize::from(leaf) << 2) | action.min(3) as usize] == 1
    }

    fn rc_releasable(&self, obj: Object) -> bool {
        self.release_action(obj) == 1
    }
}

/// A kind's name, as the leak report and the count check print it.
pub(crate) fn kind_name(obj: Object) -> &'static str {
    match obj {
        Object::String(_) => "string",
        Object::Instance(_) => "instance",
        Object::Enum(_) => "enum",
        Object::Array(_) => "array",
        Object::Fn(_) => "fn",
        Object::Coroutine(_) => "coroutine",
        Object::Weak(_) => "weak",
        Object::Root(_) => "root",
        Object::Stream(_) => "stream",
        Object::Library(_) => "library",
        Object::Thread(_) => "thread",
        Object::Sender(_) => "sender",
        Object::Receiver(_) => "receiver",
        Object::Mutex(_) => "mutex",
        Object::RwLock(_) => "rwlock",
    }
}

/// The kinds of an enum's payload words or an instance's fields, in order,
/// as a release reads them.
enum WordKinds<'a> {
    Enum(common::PackedKinds, usize),
    Class(common::ClassSlotKinds<'a>),
}

impl<'a> WordKinds<'a> {
    #[inline(always)]
    fn of(heap: &'a Heap, o: Object) -> Self {
        match o {
            Object::Instance(i) => {
                let i = i.as_ref();
                Self::Class(
                    common::ClassSlotKinds::new(
                        heap.class_field_kinds(i.type_id),
                        i.storage.as_slice().len(),
                    )
                    .with_own(i.storage.kinds()),
                )
            }
            Object::Enum(e) => Self::Enum(e.as_ref().payload.kinds(), 0),
            _ => Self::Enum(0, 0),
        }
    }

    #[inline(always)]
    fn next(&mut self, slots: &[Value]) -> u8 {
        match self {
            Self::Enum(k, i) => {
                let kind = common::packed_word_kind(*k, *i);
                *i += 1;
                kind
            }
            Self::Class(c) => c.next_kind(slots),
        }
    }
}

// Folded by the machine build, never dispatched through user strategy code.
// The two low action bits acquire and retire. A carried owner needs neither.
const TAGGED_TRANSFERS: &[u8; 8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/tagged_transfers.bin"));

impl Heap {
    // The caller holds a SharedWord through installation. Check the
    // destination's own resolution before allowing the transport owner
    // to become the static or argument owner. Exclude handles and finalizers.
    pub(crate) fn carry_read_owner(&self, word: u64, fork_argument: bool) -> bool {
        if self.memory() != common::MemoryStrategy::Counting
            || !self.rc_frees()
            || !self.shares_objects()
        {
            return false;
        }
        let Some(o) = self.rc_object(Value::from(word)) else {
            return false;
        };
        if !o.is_xheap()
            || self.owns_slot(o.addr())
            || !(1..COUNT_IMMORTAL - 1).contains(&o.rc_count())
        {
            return false;
        }
        match o {
            Object::String(_) => {}
            // A compiler fork reads an immutable tuple. The transport
            // count pins the tuple and its owned spill together. Never
            // borrow trailing storage or infer kinds past the stamp.
            Object::Enum(e) if !fork_argument && o.is_shared() && !o.is_pinned() => {
                let tuple = e.as_ref();
                let payload = &tuple.payload;
                let len = payload.len();
                if !tuple.is_tuple()
                    || tuple.type_id != 0
                    || !(3..=common::PACKED_KIND_WORDS).contains(&len)
                    || (!payload.is_inline() && payload.spill_capacity() < len)
                {
                    return false;
                }
                // A tuple owns each stamped pointer occurrence just as a
                // read-only vector does. Do not inspect scalar bits as edges.
                let mut home = None;
                for (i, &value) in payload.as_slice().iter().enumerate() {
                    match common::packed_word_kind(payload.kinds(), i) {
                        common::WORD_SCALAR => continue,
                        common::WORD_POINTER => {
                            let owner = home
                                .get_or_insert_with(|| crate::memory::published_owner(o.addr()));
                            if !owner.is_some_and(|id| self.fork_read_edge(id, value)) {
                                return false;
                            }
                        }
                        _ => return false,
                    }
                }
            }
            // The transport count pins a read-only array and its buffer.
            // Both arguments and static slots carry only the root.
            // A speculative argument and a read-only static both hold
            // a SharedWord until installation. Validate the same current
            // edges before either destination takes that root count.
            Object::Array(a) if o.is_shared() && !o.is_pinned() => {
                let array = a.as_ref();
                let leaf = array.is_packed() || array.is_singles() || array.is_scalar_words();
                if !leaf {
                    let valid = crate::memory::published_owner(word)
                        .is_some_and(|home| self.fork_read_edge(home, Value::from(word)));
                    if !valid {
                        return false;
                    }
                }
            }
            _ => return false,
        }
        TaggedTransfer::steps(true, true, o.addr() == word) & 4 != 0
    }

    // Only the transport root count moves. The synchronous read-only fork
    // keeps each owned array and every buffer live until join. No
    // activation, callback or heap mutation may intervene in this walk.
    fn fork_read_edge(&self, home: crate::memory::HeapId, word: Value) -> bool {
        if self.fork_string_edge(home, word) {
            return true;
        }
        let Some(root) = self.fork_read_array(home, word) else {
            return false;
        };
        let Some(words) = Self::fork_pointer_words(root.as_ref()) else {
            return false;
        };
        // Keep the flat case allocation-free, including repeated strings.
        if self.fork_string_edge(home, words[0]) {
            return words[1..].iter().all(|&v| self.fork_string_edge(home, v));
        }
        self.fork_nested_arrays(home, word.bits(), root).is_some()
    }

    fn fork_read_array(&self, home: crate::memory::HeapId, word: Value) -> Option<Gc<ObjArray>> {
        if crate::memory::published_owner(word.bits()) != Some(home) {
            return None;
        }
        let child @ Object::Array(a) = self.rc_object(word)? else {
            return None;
        };
        (child.addr() == word.bits()
            && child.is_xheap()
            && child.is_shared()
            && !child.is_pinned()
            && !child.is_traced()
            && (1..COUNT_IMMORTAL - 1).contains(&child.rc_count()))
        .then_some(a)
    }

    // Acyclic arrays with a common leaf kind and depth. The stack borrows
    // live handles only for this call. None in the map means active (a
    // back edge), Some(depth) means we already checked this alias here.
    // Refuse before moving any owner if either scratch allocation fails.
    fn fork_nested_arrays(
        &self,
        home: crate::memory::HeapId,
        addr: u64,
        root: Gc<ObjArray>,
    ) -> Option<()> {
        #[derive(Clone, Copy, PartialEq)]
        enum Leaf {
            String,
            ScalarWords,
        }
        let mut seen = std::collections::HashMap::new();
        let mut stack = Vec::new();
        let mut leaves = None;
        seen.try_reserve(1).ok()?;
        stack.try_reserve(1).ok()?;
        seen.insert(addr, None);
        stack.push((addr, root, 0usize));
        while let Some((key, array, next)) = stack.last_mut() {
            let Some(&word) = Self::fork_pointer_words((*array).as_ref())?.get(*next) else {
                let done = seen.get_mut(key)?;
                *done = Some(stack.len());
                stack.pop();
                continue;
            };
            *next += 1;
            if self.fork_string_edge(home, word) {
                let shape = (stack.len(), Leaf::String);
                if *leaves.get_or_insert(shape) != shape {
                    return None;
                }
                continue;
            }
            let child = self.fork_read_array(home, word)?;
            // This child owns its buffer, but no further edges. Require
            // the current one-lane scalar stamp, never a no-refs hint.
            if child.as_ref().is_scalar_words() {
                if child.as_ref().words()?.is_empty() {
                    return None;
                }
                let shape = (stack.len(), Leaf::ScalarWords);
                if *leaves.get_or_insert(shape) != shape {
                    return None;
                }
                continue;
            }
            let depth = stack.len().checked_add(1)?;
            if let Some(done) = seen.get(&word.bits()) {
                if *done != Some(depth) {
                    return None;
                }
                continue;
            }
            seen.try_reserve(1).ok()?;
            stack.try_reserve(1).ok()?;
            seen.insert(word.bits(), None);
            stack.push((word.bits(), child, 0));
        }
        leaves.map(|_| ())
    }

    // An old sharing mark says nothing about today's slots. A joined
    // caller may have changed a unique local without a runtime Cow.
    fn fork_pointer_words(array: &ObjArray) -> Option<&[Value]> {
        if array.elem_kind() != common::WORD_POINTER
            || array.holds_no_refs()
            || array.lanes() != 1
            || array.tag_mask() != 0
        {
            return None;
        }
        array.words().filter(|words| !words.is_empty())
    }

    fn fork_string_edge(&self, home: crate::memory::HeapId, word: Value) -> bool {
        if crate::memory::published_owner(word.bits()) != Some(home) {
            // A literal interned after publication lives in the process
            // arena. Confirm provenance before reading its header. An
            // immortal object on a worker heap lacks that lifetime.
            return crate::frozen::contains(word.bits())
                && matches!(self.rc_object(word), Some(child @ Object::String(_))
                    if child.addr() == word.bits() && child.rc_count() == COUNT_IMMORTAL
                        && child.is_shared() && !child.is_pinned() && !child.is_traced());
        }
        matches!(self.rc_object(word), Some(child @ Object::String(_))
            if child.addr() == word.bits() && child.is_xheap() && child.is_shared()
                && !child.is_pinned() && (1..COUNT_IMMORTAL - 1).contains(&child.rc_count()))
    }
}

struct TaggedTransfer {
    acquire: Option<Object>,
    retire: Option<Object>,
}

impl TaggedTransfer {
    #[inline]
    fn local(heap: &Heap, o: Object) -> bool {
        heap.slab.contains_slot(o.addr()) && Self::live(o)
    }

    #[inline]
    fn live(o: Object) -> bool {
        !o.is_xheap() && !o.is_traced() && (1..COUNT_IMMORTAL - 1).contains(&o.rc_count())
    }

    #[inline]
    fn prepare_field(heap: &Heap, holder: RefInstance, old: Value, new: Value) -> Option<Self> {
        if !Self::local(heap, Object::Instance(holder)) {
            return None;
        }
        let outgoing @ Object::Array(_) = Self::word_owner(heap, old)? else {
            return None;
        };
        let incoming @ Object::Array(_) = (if old == new {
            outgoing
        } else {
            Self::word_owner(heap, new)?
        }) else {
            return None;
        };
        Some(Self::plan(heap, Some(outgoing), Some(incoming)))
    }

    // Both words are live through publication: the slot owns the old
    // edge and the caller holds the incoming one. Preserve niche bits in
    // the store even when the two words name the same object.
    #[inline]
    fn prepare_word(heap: &Heap, array: Gc<ObjArray>, index: i64, next: Value) -> Option<Self> {
        let arr = array.as_ref();
        if arr.elem_kind() != common::WORD_POINTER
            || !heap.rc_frees()
            || heap.counting.resources_only
        {
            return None;
        }
        let old = *arr.words()?.get(usize::try_from(index).ok()?)?;
        if !Self::local(heap, Object::Array(array)) {
            return None;
        }
        let outgoing = Self::word_owner(heap, old)?;
        let incoming = if old == next {
            outgoing
        } else {
            Self::word_owner(heap, next)?
        };
        Some(Self::plan(heap, Some(outgoing), Some(incoming)))
    }

    #[inline]
    fn word_owner(heap: &Heap, word: Value) -> Option<Object> {
        if !heap.slab.contains_slot(word.heap_addr() & !1) {
            return None;
        }
        heap.rc_object_of_kind(word, common::WORD_POINTER)
            .filter(|&o| Self::live(o))
    }

    #[inline]
    fn publish(self, heap: &Heap, publish: impl FnOnce() -> bool) -> bool {
        if let Some(incoming) = self.acquire {
            heap.rc_inc_obj(incoming);
        }
        // No poll, callback or allocation between acquisition and retire.
        if !publish() {
            if let Some(incoming) = self.acquire {
                heap.rc_dec_obj(incoming);
            }
            return false;
        }
        if let Some(outgoing) = self.retire {
            heap.rc_dec_pending(outgoing);
        }
        true
    }

    fn prepare(
        heap: &Heap,
        array: Gc<ObjArray>,
        index: usize,
        next: &[Value; 2],
        mask: u64,
    ) -> Option<Self> {
        let arr = array.as_ref();
        if !heap.rc_frees() || heap.counting.resources_only || mask == 0 || mask != arr.tag_mask() {
            return None;
        }
        if !Self::local(heap, Object::Array(array)) {
            return None;
        }
        let owner = |words: &[Value]| -> Option<Option<Object>> {
            if !ObjArray::lane_pointer(words, 2, mask, 0) || words[0].heap_addr() & !1 == 0 {
                return Some(None);
            }
            heap.rc_object(words[0])
                .filter(|&o| Self::local(heap, o))
                .map(Some)
        };
        let old = owner(arr.get_lanes(index)?)?;
        let new = owner(next)?;
        Some(Self::plan(heap, old, new))
    }

    #[inline]
    fn steps(old: bool, new: bool, same: bool) -> u8 {
        let key = usize::from(old) | (usize::from(new) << 1) | (usize::from(same) << 2);
        TAGGED_TRANSFERS[key]
    }

    #[inline]
    fn actions(old: Option<Object>, new: Option<Object>, same: bool) -> u8 {
        Self::steps(old.is_some(), new.is_some(), same)
    }

    #[inline]
    fn plan(heap: &Heap, old: Option<Object>, new: Option<Object>) -> Self {
        let same = old.as_ref().map(Object::addr) == new.as_ref().map(Object::addr);
        let actions = Self::actions(old, new, same);
        let acquire = new.filter(|_| actions & 1 != 0);
        let retire = old.filter(|_| actions & 2 != 0);
        if retire.is_some_and(|o| o.rc_count() == 1) {
            heap.counting.pending.borrow_mut().reserve(1);
        }
        Self { acquire, retire }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_tuple_carries_both_aliases_and_counts_only_masked_lanes() {
        for strategy in [
            common::MemoryStrategy::Arena,
            common::MemoryStrategy::MarkSweep,
        ] {
            let mut heap = Heap::default();
            heap.set_memory(strategy);
            heap.register_finalizer_type(7);
            let (a, _) = heap.alloc(ObjInstance::with_slots(7, vec![]), Object::Instance);
            let (b, _) = heap.alloc(ObjInstance::with_slots(7, vec![]), Object::Instance);
            a.rc_inc();
            b.rc_inc();
            let (x, y) = (Value::from(a.addr()), Value::from(b.addr()));
            let (holder, array) =
                heap.alloc(ObjArray::from_lanes(vec![x, x, y], 3, 3), Object::Array);
            assert_eq!(holder.rc_count(), COUNT_IMMORTAL);
            assert_eq!((a.rc_count(), b.rc_count()), (3, 1));
            // The scalar happens to have the bits of a live owner.
            for (words, counts) in [
                ([x, x, x], (3, 1)),
                ([y, x, x], (2, 2)),
                ([x, y, y], (2, 2)),
                ([y, y, x], (1, 3)),
            ] {
                assert_eq!(
                    heap.rc_store_resource_tuple(array, 0, &words, 3),
                    Some(true)
                );
                assert_eq!(array.as_ref().get_lanes(0).unwrap(), words);
                assert_eq!((a.rc_count(), b.rc_count()), counts);
                assert!(heap.counting.pending.borrow().is_empty());
            }
            let next = [x, x, y];
            assert_eq!(heap.rc_store_resource_tuple(array, 1, &next, 3), None);
            assert_eq!(heap.rc_store_resource_tuple(array, 0, &next, 5), None);
            let (plain, _) = heap.alloc(ObjInstance::with_slots(8, vec![]), Object::Instance);
            assert_eq!(
                heap.rc_store_resource_tuple(array, 0, &[x, Value::from(plain.addr()), y], 3),
                None
            );
            a.set_xheap();
            assert_eq!(heap.rc_store_resource_tuple(array, 0, &next, 3), None);
            assert_eq!(array.as_ref().get_lanes(0).unwrap(), [y, y, x]);
            assert_eq!((a.rc_count(), b.rc_count()), (1, 3));
            assert!(heap.counting.pending.borrow().is_empty());
        }
    }

    #[test]
    fn declined_tuple_store_preserves_the_backing_and_both_owner_counts() {
        use crate::native::{
            NativeCtx, TRAP_OUT_OF_BOUNDS, coil_native_lane_store_wide, wide_lane_k,
        };
        let mut heap = Heap::default();
        let (old, _) = heap.alloc(ObjString::from("old"), Object::String);
        let (new, _) = heap.alloc(ObjString::from("new"), Object::String);
        new.rc_inc();
        let words = [
            Value::from(old.addr()),
            Value::from(old.addr()),
            Value::from(7i64),
        ];
        let (holder, array) = heap.alloc(ObjArray::from_lanes(words.to_vec(), 3, 3), Object::Array);
        holder.rc_inc();
        let mut buf = [new.addr(), new.addr(), 8, 0, 0, 0];
        let k = wide_lane_k(3, 3, 0, 0, &mut buf, 3);
        for index in [-1, 1] {
            // SAFETY: holder and incoming owners are live in ctx's heap.
            // The buffer contains the three leaves followed by the masks.
            unsafe {
                let mut ctx = NativeCtx::with_heap(0, &mut heap);
                assert_eq!(
                    coil_native_lane_store_wide(&mut ctx, holder.addr(), index, buf.as_ptr(), k),
                    0
                );
                assert_eq!(ctx.trap, TRAP_OUT_OF_BOUNDS);
                assert_ne!(ctx.bail, 0);
            }
            assert_eq!(array.as_ref().get_lanes(0).unwrap(), words);
            assert_eq!((old.rc_count(), new.rc_count()), (2, 1));
            assert!(heap.counting.pending.borrow().is_empty());
        }
    }

    #[test]
    fn child_worklist_preserves_prefix_and_repeated_edges_across_batches() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let mut owner = || heap.alloc(ObjArray::new(vec![]), Object::Array).0;
        let [prefix, a, b, c, held] = std::array::from_fn(|_| owner());
        held.rc_inc();
        let mut stack = vec![prefix];
        for obj in [a, held, b, c, a, held, b, a, held, b, c, b, a] {
            obj.rc_inc();
            stack.push(obj);
        }
        heap.retire_resolved_children(&mut stack, 1);
        assert_eq!(
            stack.iter().map(Object::addr).collect::<Vec<_>>(),
            [prefix, c, b, a].map(|o| o.addr())
        );
        assert_eq!(held.rc_count(), 1);
        b.rc_inc();
        assert_eq!(heap.rc_release_worklist(stack), 3);
        assert_eq!(heap.live_object_count(), 2);
        heap.rc_drop(Value::from(b.addr()));
        heap.rc_drop(Value::from(held.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn child_worklist_excludes_a_foreign_last_owner() {
        let mut home = Heap::default();
        home.set_memory(common::MemoryStrategy::Counting);
        home.publish();
        let (foreign, _) = home.alloc(ObjArray::new(vec![]), Object::Array);
        foreign.rc_inc();
        foreign.set_shared();
        foreign.set_xheap();
        home.xlive_add(1);
        let mut local = Heap::default();
        local.set_memory(common::MemoryStrategy::Counting);
        let (child, _) = local.alloc(ObjArray::new(vec![]), Object::Array);
        child.rc_inc();
        let mut stack = vec![foreign, child];
        local.retire_resolved_children(&mut stack, 0);
        assert_eq!(stack.len(), 1);
        assert_eq!(stack[0].addr(), child.addr());
        assert!(home.slab_remote_frees_due());
        assert_eq!(local.rc_release_worklist(stack), 1);
        home.drain_remote_frees();
        assert_eq!(home.live_object_count(), 0);
    }

    #[test]
    fn only_a_leaf_with_a_current_free_can_bypass_the_worklist() {
        for reply in [0, 1, 2, 3, 4, (1u64 << 32) + 1, u64::MAX] {
            assert!(!Heap::leaf_placement(false, reply));
            assert_eq!(Heap::leaf_placement(true, reply), reply == 1);
        }
    }

    #[test]
    fn element_release_places_only_terminal_edges_and_rechecks_queued_owners() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let scalar = || ObjArray::new(vec![Value::from(9i64)]).of_kind(common::WORD_SCALAR);
        let (leaf, _) = heap.alloc(scalar(), Object::Array);
        let (held, _) = heap.alloc(scalar(), Object::Array);
        held.rc_inc();
        let parent = || ObjArray::new(vec![Value::from(held.addr())]).of_kind(common::WORD_POINTER);
        let (a, _) = heap.alloc(parent(), Object::Array);
        let (b, _) = heap.alloc(parent(), Object::Array);
        let words = [a, leaf, b, a, held, leaf].map(|obj| {
            obj.rc_inc();
            Value::from(obj.addr())
        });
        let mut stack = Vec::new();
        assert_eq!(
            heap.release_element_words(&words, common::WORD_POINTER, &mut stack),
            1
        );
        assert_eq!(
            stack.iter().map(|o| o.addr()).collect::<Vec<_>>(),
            [b.addr(), a.addr()]
        );
        assert_eq!(held.rc_count(), 3);
        // A new owner before the pop prevents reclamation of a.
        a.rc_inc();
        assert_eq!(heap.rc_release_worklist(stack), 1);
        assert_eq!((a.rc_count(), held.rc_count()), (1, 2));
        heap.rc_drop(Value::from(a.addr()));
        assert_eq!(held.rc_count(), 1);
        heap.rc_drop(Value::from(held.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn tuple_store_acquires_the_entire_element_before_displacing_owners() {
        use crate::native::{NativeCtx, coil_native_lane_store_wide, wide_lane_k};
        let mut heap = Heap::default();
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        let words = vec![
            Value::from(a.addr()),
            Value::from(7i64),
            Value::from(b.addr()),
        ];
        let (holder, array) = heap.alloc(ObjArray::from_lanes(words, 3, 5), Object::Array);
        holder.rc_inc();
        let store = |heap: &mut Heap, left: u64, scalar: u64, right: u64| {
            let mut buf = [left, scalar, right, 0, 0, 0];
            let k = wide_lane_k(3, 5, 0, 0, &mut buf, 3);
            // SAFETY: ctx is live for this helper. The buffer contains one
            // element followed by its shape, and holder is the local array.
            unsafe {
                let mut ctx = NativeCtx::with_heap(0, heap);
                assert_eq!(
                    coil_native_lane_store_wide(&mut ctx, holder.addr(), 0, buf.as_ptr(), k),
                    1
                );
                assert_eq!(ctx.bail, 0);
            }
        };
        // Both old owners are unique. Interleaving increments with
        // decrements would transiently enqueue a during this swap.
        store(&mut heap, b.addr(), 8, a.addr());
        assert_eq!((a.rc_count(), b.rc_count()), (1, 1));
        assert!(heap.counting.pending.borrow().is_empty());
        store(&mut heap, b.addr(), 9, b.addr());
        assert_eq!((a.rc_count(), b.rc_count()), (0, 2));
        assert_eq!(*heap.counting.pending.borrow(), [a.addr()]);
        store(&mut heap, b.addr(), 9, b.addr());
        store(&mut heap, b.addr(), 10, b.addr());
        assert_eq!(array.as_ref().get_lanes(0).unwrap()[1].bits(), 10);
        assert_eq!(b.rc_count(), 2);
        store(&mut heap, 0, 11, b.addr());
        assert_eq!(b.rc_count(), 1);
        store(&mut heap, 0, 12, 0);
        assert_eq!(b.rc_count(), 0);
        assert_eq!(*heap.counting.pending.borrow(), [a.addr(), b.addr()]);
        assert_eq!(heap.rc_release_pending(), 2);
        assert_eq!(heap.live_object_count(), 1);
    }

    #[test]
    fn tuple_store_declines_unverified_edges_before_mutation() {
        let mut heap = Heap::default();
        let (a, _) = heap.alloc(ObjString::from("owned"), Object::String);
        let words = [Value::from(a.addr()), Value::from(7i64), Value::default()];
        let (holder, array) = heap.alloc(ObjArray::from_lanes(words.to_vec(), 3, 5), Object::Array);
        holder.rc_inc();
        let next = [Value::default(), Value::from(8i64), Value::from(a.addr())];
        assert!(TupleStore::prepare(&heap, array, 0, &next, 5).is_some());
        assert!(TupleStore::prepare(&heap, array, 0, &next, 1).is_none());
        assert!(!heap.rc_store_wide_element(array, 1, &next, 5));
        assert!(!heap.rc_store_wide_element(array, 0, &next[..2], 5));
        a.set_xheap();
        assert!(TupleStore::prepare(&heap, array, 0, &next, 5).is_none());
        assert_eq!(array.as_ref().get_lanes(0), Some(words.as_slice()));
        assert_eq!(a.rc_count(), 1);
        assert!(heap.counting.pending.borrow().is_empty());
        assert!(heap.rc_store_wide_element(array, 0, &next, 5));
        assert_eq!(array.as_ref().get_lanes(0), Some(next.as_slice()));
        assert_eq!(a.rc_count(), 1);
    }

    #[test]
    fn release_admission_preserves_registered_hook_inputs() {
        use crate::native::NativeCode;
        use std::sync::Arc;

        // The test interpreter observes the exact legacy argument words.
        // Return keep even on a pending drop to distinguish the bootstrap.
        thread_local! {
            static CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        }
        unsafe fn run(body: usize, ctx: *const u64, count: u64, flags: u64) -> u64 {
            assert_eq!(body, 17);
            assert!(ctx.is_null());
            let expected = [(0, 0), (0, 1), (1, 1), (1, 0), (1, 0)];
            assert_eq!((count, flags), expected[CALLS.get()]);
            CALLS.set(CALLS.get() + 1);
            0
        }
        // SAFETY: the only resolved body is the test interpreter's static
        // release_action operation. It consumes only scalar words.
        let code = unsafe {
            NativeCode::new(vec![], vec![]).with_interpreted_strategy(run, |name| {
                (name == "mem_slab::release_action").then_some(17)
            })
        };
        let mut heap = Heap::default();
        heap.set_rc_counting(false);
        heap.set_strategy(&Arc::new(code));
        let (obj, _) = heap.alloc(ObjInstance::with_type_id_and_fields(7, 1), Object::Instance);
        assert_eq!(heap.release_action(obj), 0);
        heap.register_finalizer_type(7);
        assert_eq!(heap.release_action(obj), 0);
        obj.rc_inc();
        assert_eq!(heap.release_action(obj), 0);
        assert!(obj.claim_finalizer());
        assert!(!obj.claim_finalizer());
        assert_eq!(heap.release_action(obj), 0);
        heap.clear_finalizer_types();
        assert_eq!(heap.release_action(obj), 0);
        assert_eq!(CALLS.take(), 5);
    }

    #[test]
    fn scope_candidates_respect_shared_owners_and_prior_claims() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        heap.register_finalizer_type(7);
        let (child, _) = heap.alloc(ObjInstance::with_slots(7, vec![]), Object::Instance);
        let child_word = Value::from(child.addr());
        let (parent, _) = heap.alloc(
            ObjInstance::with_slots(7, vec![child_word]),
            Object::Instance,
        );
        let root = Value::from(parent.addr());
        heap.rc_retain(root);
        heap.rc_retain(root);
        assert!(heap.rc_doomed_drops(root).is_empty());
        heap.rc_drop(root);
        heap.rc_retain(child_word);
        let selected = |h: &Heap| {
            h.rc_doomed_drops(root)
                .iter()
                .map(Object::addr)
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&heap), [parent.addr()]);
        heap.rc_drop(child_word);
        assert_eq!(selected(&heap), [parent.addr(), child.addr()]);
        assert!(parent.claim_finalizer());
        assert_eq!(selected(&heap), [child.addr()]);
        assert!(child.claim_finalizer());
        assert!(selected(&heap).is_empty());
        assert_eq!((parent.rc_count(), child.rc_count()), (1, 1));
    }

    #[test]
    fn scope_finalizers_leave_other_deferred_turns_in_order() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.register_finalizer_type(7);
        let [first, middle, last] = std::array::from_fn(|_| {
            let (obj, _) = heap.alloc(ObjInstance::with_type_id_and_fields(7, 1), Object::Instance);
            let value = Value::from(obj.addr());
            heap.rc_retain(value);
            heap.rc_drop(value);
            obj.addr()
        });
        assert_eq!(heap.counting.due, [first, middle, last]);
        let batch = heap.rc_scope_drops(Value::from(middle));
        assert_eq!(batch.iter().map(Object::addr).collect::<Vec<_>>(), [middle]);
        assert_eq!(heap.take_rc_due(), [first, last]);
    }

    #[test]
    fn a_mutation_moves_the_owners_its_words_gained_and_lost() {
        let mut heap = Heap::default();
        // Allocation counts nothing: the test counts by hand.
        heap.set_rc_counting(false);
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        let (arr, mut gc) = heap.alloc(
            ObjArray::new(vec![Value::from(a.addr())]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        a.rc_inc();
        let before = (arr, heap.rc_words(arr));
        gc.as_mut().store_indexed(0, Value::from(b.addr()), false);
        gc.as_mut().push(Value::from(b.addr()));
        heap.rc_after(Some(before));
        assert_eq!(a.rc_count(), 0);
        assert_eq!(b.rc_count(), 2);
    }

    /// The `rc-check` heap check passes a heap whose counts cover their
    /// heap owners and names an object whose count fell below them.
    #[test]
    #[should_panic(expected = "but 1 heap words own it")]
    fn the_heap_check_finds_a_count_below_its_owners() {
        let mut heap = Heap::default();
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let _ = heap.alloc(
            ObjArray::new(vec![Value::from(a.addr())]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        assert_eq!(a.rc_count(), 1, "the array's word owns one");
        heap.rc_check();
        while a.rc_count() > 0 {
            a.rc_dec();
        }
        heap.rc_check();
    }

    /// `--early-free check` accepts a free whose objects only the frame and
    /// each other own, and names one that a second holder still owns.
    #[test]
    fn the_early_free_check_names_an_object_owned_from_outside() {
        let mut heap = Heap::default();
        let (s, _) = heap.alloc(ObjString::from("s"), Object::String);
        let (arr, _) = heap.alloc(
            ObjArray::new(vec![Value::from(s.addr())]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        arr.rc_inc();
        assert_eq!(heap.early_free_violation(&[arr, s]), None);
        let _ = heap.alloc(
            ObjArray::new(vec![Value::from(s.addr())]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let why = heap
            .early_free_violation(&[arr, s])
            .expect("a second holder owns the string");
        assert!(why.contains("count 2, 1 owners"), "{why}");
    }

    /// B2.2: eight threads, each on a heap of its own, count one graph of
    /// a published heap (marked [`FLAG_XHEAP`]) at once; whoever takes the
    /// last owner, the owning heap frees the graph whole.
    #[test]
    fn threads_count_one_shared_graph_and_its_heap_frees_it() {
        const THREADS: u32 = 8;
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.publish();
        let live = heap.live_object_count();
        let strings: Vec<Object> = (0..16)
            .map(|i| {
                heap.alloc(ObjString::from(format!("s{i}").as_str()), Object::String)
                    .0
            })
            .collect();
        let words = strings.iter().map(|o| Value::from(o.addr())).collect();
        let (arr, _) = heap.alloc(
            ObjArray::new(words).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        for &o in strings.iter().chain([&arr]) {
            o.rc_set_count(1);
            o.set_shared();
            o.set_xheap();
        }
        // One owner per thread, besides this one.
        arr.rc_set_count(1 + THREADS);
        let (arr_addr, first) = (arr.addr(), strings[0].addr());
        let threads: Vec<_> = (0..THREADS)
            .map(|_| {
                std::thread::spawn(move || {
                    let mut mine = Heap::default();
                    mine.set_rc_counting(true);
                    mine.set_rc_frees(true);
                    // SAFETY: this thread owns one count of the array.
                    let a = unsafe { Object::from_header(arr_addr) }.unwrap();
                    let s = mine
                        .find_object_by_addr(first)
                        .expect("another heap's object reads in place");
                    for _ in 0..20_000 {
                        mine.rc_inc_obj(a);
                        mine.rc_inc_obj(s);
                        assert!(!mine.rc_dec_obj(s));
                        assert!(!mine.rc_dec_obj(a), "the array keeps other owners");
                    }
                    // Never this heap's to free: its heap's, at its next drain.
                    assert!(!mine.rc_dec_obj(a));
                })
            })
            .collect();
        let last_here = heap.rc_dec_obj(arr);
        for t in threads {
            t.join().unwrap();
        }
        if last_here {
            heap.rc_release(arr);
        } else {
            assert!(
                heap.slab_remote_frees_due(),
                "the last thread left the array to its heap"
            );
            heap.drain_remote_frees();
        }
        assert!(!heap.slab_remote_frees_due());
        assert_eq!(
            heap.live_object_count(),
            live,
            "the array and every string it named are freed"
        );
    }

    #[test]
    fn resource_birth_preserves_counted_handles_and_current_registration() {
        for strategy in common::MemoryStrategy::ALL {
            let mut heap = Heap::default();
            heap.set_memory(strategy);
            let selective = matches!(
                strategy,
                common::MemoryStrategy::Arena | common::MemoryStrategy::MarkSweep
            );
            let (before, _) = heap.alloc(ObjInstance::with_slots(70, vec![]), Object::Instance);
            assert_eq!(before.rc_count() == COUNT_IMMORTAL, selective);
            assert_eq!(
                before.is_traced(),
                strategy == common::MemoryStrategy::MarkSweep
            );
            heap.register_finalizer_type(70);
            let (after, _) = heap.alloc(ObjInstance::with_slots(70, vec![]), Object::Instance);
            let (root, _) = heap.alloc(ObjRoot { payload: None }, Object::Root);
            for obj in [after, root] {
                assert!(!heap.born_uncounted(obj));
                assert_eq!(obj.rc_count(), 0);
                assert!(!obj.is_traced());
            }
            let (array, _) = heap.alloc(ObjArray::new(vec![]), Object::Array);
            assert_eq!(heap.born_uncounted(array), selective);
            assert_eq!(array.rc_count() == COUNT_IMMORTAL, selective);
        }
    }

    /// Under the tracing collector (memory strategies step 5a) every object
    /// but a resource one is born immortal and traced; a resource object is
    /// counted, and an immortal made so later is not the collector's.
    #[test]
    fn mark_sweep_objects_are_born_traced() {
        let traced = |o: Object| o.header().traced.get() == crate::memory::TRACED;
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::MarkSweep);
        heap.register_finalizer_type(7);
        let (s, _) = heap.alloc(ObjString::from("s"), Object::String);
        assert!(traced(s) && s.rc_count() == COUNT_IMMORTAL);
        let (plain, _) = heap.alloc(ObjInstance::with_slots(3, vec![]), Object::Instance);
        assert!(traced(plain) && plain.rc_count() == COUNT_IMMORTAL);
        let (resource, _) = heap.alloc(ObjInstance::with_slots(7, vec![]), Object::Instance);
        assert!(!traced(resource) && resource.rc_count() != COUNT_IMMORTAL);
        let mut arena = Heap::default();
        arena.set_memory(common::MemoryStrategy::Arena);
        let (a, _) = arena.alloc(ObjString::from("a"), Object::String);
        assert!(
            !traced(a) && a.rc_count() == COUNT_IMMORTAL,
            "the arena's are no collector's"
        );
        let mut counting = Heap::default();
        let (c, _) = counting.alloc(ObjString::from("c"), Object::String);
        c.rc_set_immortal();
        assert!(!traced(c), "a constant is immortal, not traced");
    }

    #[test]
    fn string_release_keeps_live_owners_then_clears_weak_and_intern_entries() {
        for intern in [false, true] {
            for weak in [false, true] {
                let mut heap = Heap::default();
                heap.set_rc_counting(true);
                heap.set_rc_frees(true);
                let text = "shared text across two ordinary string owners";
                let s = if intern {
                    heap.intern_str(text)
                } else {
                    heap.alloc_string(text.to_owned())
                };
                let obj = Object::String(s);
                obj.rc_set_count(2);
                let handle = weak.then(|| {
                    let w = crate::gc_handles::host_gc_weak(&mut heap, &[Value::from(obj.addr())]);
                    let Some(Object::Weak(w)) = heap.find_object_by_addr(w.bits()) else {
                        panic!("weak handle")
                    };
                    w
                });
                let live = heap.live_object_count();
                assert_eq!(Heap::string_schedule(s, true), 0);
                assert!(!heap.rc_dec_obj(obj));
                assert!(handle.is_none_or(|w| !w.as_ref().cleared.get()));
                if intern {
                    assert!(Gc::ptr_eq(s, heap.intern_str(text)));
                }
                assert!(heap.rc_dec_obj(obj));
                assert_eq!(heap.rc_release(obj), 1);
                assert_eq!(heap.live_object_count(), live - 1);
                assert!(handle.is_none_or(|w| w.as_ref().cleared.get()));
                assert!(heap.strings.find(text, ObjString::hash(text)).is_none());
            }
        }
    }

    #[test]
    fn an_immortal_count_never_moves() {
        let mut heap = Heap::default();
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        a.rc_set_immortal();
        a.rc_inc();
        assert!(!a.rc_dec());
        assert_eq!(a.rc_count(), COUNT_IMMORTAL);
        let unit = heap.immortal_unit_enum(4);
        assert_eq!(unit.rc_count(), COUNT_IMMORTAL);
    }

    /// A list `a -> b -> c` with `b` also named by `d`: dropping `a`'s last
    /// owner frees `a` only, `b` keeps `d`'s owner, `c` stays with `b`.
    #[test]
    fn a_release_frees_what_only_the_object_kept() {
        let mut heap = Heap::default();
        heap.set_rc_counting(false);
        let ptr = |o: Object| Value::from(o.addr());
        let (c, _) = heap.alloc(ObjString::from("c"), Object::String);
        let (b, _) = heap.alloc(
            ObjArray::new(vec![ptr(c)]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let (a, _) = heap.alloc(
            ObjArray::new(vec![ptr(b)]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        let (d, _) = heap.alloc(
            ObjArray::new(vec![ptr(b)]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        // As a check run's allocation would count them.
        for o in [c, b, b] {
            o.rc_inc();
        }
        a.rc_inc();
        d.rc_inc();
        heap.counting.frees = true;
        let live = heap.counts.live_count;
        assert_eq!(heap.rc_release_word(ptr(a)), 1);
        assert_eq!(heap.counts.live_count, live - 1);
        assert_eq!(b.rc_count(), 1);
        assert_eq!(heap.rc_release_word(ptr(d)), 3, "d, then b, then c");
        assert_eq!(heap.counts.live_count, live - 4);
    }

    #[test]
    fn the_last_owner_reports_zero() {
        let mut heap = Heap::default();
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        a.rc_inc();
        a.rc_inc();
        assert!(!a.rc_dec());
        assert!(a.rc_dec());
        // A count at zero stays there.
        assert!(!a.rc_dec());
        assert_eq!(a.rc_count(), 0);
    }

    #[test]
    fn uniform_range_acquires_only_the_copied_suffix() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        let tagged = Value::from(s.addr() | 1);
        let mut rows = vec![tagged; 34];
        rows[0] = word;
        rows[33] = word;
        let (src, input) = heap.alloc(
            ObjArray::new(rows).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        src.rc_inc();
        let mut rows = ObjArray::with_capacity(33).of_kind(common::WORD_POINTER);
        rows.push(word);
        let (dst, mut output) = heap.alloc(rows, Object::Array);
        dst.rc_inc();
        let initial = output.as_ref().capacity();
        assert_eq!(s.rc_count(), 36);
        assert_eq!(heap.rc_copy_uniform_words(output, input, 1, 33), Some(()));
        assert_eq!(output.as_ref().capacity(), initial);
        assert_eq!(s.rc_count(), 68);
        let (a, b) = (Value::from(dst.addr()), Value::from(src.addr()));
        let args = [a, b, Value::from(1i64), Value::from(33i64)];
        assert_eq!(
            crate::vec_ops::host_vec_extend_range(&mut heap, &args).as_int(),
            33
        );
        assert_eq!(output.as_mut().take_resize(), None);
        assert_eq!(s.rc_count(), 100);
        let words = output.as_ref().words().unwrap();
        assert_eq!(words[0], word);
        assert_eq!(words[1..], [tagged; 64]);
        assert_eq!(input.as_ref().len(), 34);
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_drop(b);
        assert_eq!(s.rc_count(), 66);
        heap.rc_drop(a);
        assert_eq!(s.rc_count(), 1);
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn uniform_range_refuses_aliases_mixed_words_and_shared_sources_before_growth() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        let tagged = Value::from(s.addr() | 1);
        let rows = ObjArray::new(vec![word, tagged, word, word]).of_kind(common::WORD_POINTER);
        let (src, input) = heap.alloc(rows, Object::Array);
        src.rc_inc();
        let (dst, output) = heap.alloc(
            ObjArray::with_capacity(0).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        dst.rc_inc();
        let b = Value::from(src.addr());
        for (lo, hi) in [(0, 3), (1, 1), (3, 5), (3, 2)] {
            assert_eq!(heap.rc_copy_uniform_words(output, input, lo, hi), None);
        }
        assert_eq!(heap.rc_copy_uniform_words(input, input, 2, 4), None);
        let args = [b, b, Value::from(2i64), Value::from(4i64)];
        assert_eq!(
            crate::vec_ops::host_vec_extend_range(&mut heap, &args).as_int(),
            2
        );
        s.rc_set_count(COUNT_IMMORTAL - 3);
        assert_eq!(heap.rc_copy_uniform_words(output, input, 2, 4), None);
        assert_eq!(s.rc_count(), COUNT_IMMORTAL - 3);
        s.rc_set_count(5);
        heap.publish_for_threads();
        src.set_xheap();
        heap.xlive_add(1);
        assert_eq!(heap.rc_copy_uniform_words(output, input, 2, 4), None);
        assert_eq!(input.as_ref().words().unwrap(), [word, tagged, word, word]);
        assert_eq!(output.as_ref().capacity(), 0);
        assert_eq!(s.rc_count(), 5);
        heap.rc_drop(b);
        heap.rc_drop(Value::from(dst.addr()));
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn reserved_fill_counts_each_copy_without_recounting_the_prefix() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        let tagged = Value::from(s.addr() | 1);
        let mut rows = ObjArray::with_capacity(65).of_kind(common::WORD_POINTER);
        rows.push(word);
        let (holder, array) = heap.alloc(rows, Object::Array);
        holder.rc_inc();
        let dst = Value::from(holder.addr());
        let ptr = array.as_ref().words().unwrap().as_ptr();
        assert_eq!(s.rc_count(), 2);
        assert_eq!(heap.rc_fill_words(array, tagged, 32), Some(()));
        assert_eq!(s.rc_count(), 34);
        crate::vec_ops::host_vec_fill(&mut heap, &[dst, tagged, Value::from(32i64)]);
        let words = array.as_ref().words().unwrap();
        assert_eq!(words.as_ptr(), ptr);
        assert_eq!(words[0], word);
        assert_eq!(words[1..], [tagged; 64]);
        assert_eq!(s.rc_count(), 66);
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_drop(dst);
        assert_eq!(s.rc_count(), 1);
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn vector_release_accounts_for_the_buffer_and_preserves_last_owner_cleanup() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        for held in [true, false] {
            let before = heap.size();
            let (child, _) = heap.alloc(ObjString::from("kept"), Object::String);
            if held {
                child.rc_inc();
            }
            let charge = heap.size();
            let word = Value::from(child.addr() | 1);
            let values = ObjArray::new(vec![word; 257]).of_kind(common::WORD_POINTER);
            let (parent, _) = heap.alloc(values, Object::Array);
            parent.rc_inc();
            assert_eq!(child.rc_count(), 257 + u32::from(held));
            assert_eq!(
                heap.rc_drop(Value::from(parent.addr())),
                if held { 1 } else { 2 }
            );
            if held {
                assert_eq!(child.rc_count(), 1);
                assert_eq!(heap.size(), charge);
                heap.rc_drop(Value::from(child.addr()));
            }
            assert_eq!(heap.size(), before);
            assert_eq!(heap.live_object_count(), 0);
            assert!(heap.counting.stack.is_empty() && heap.counting.pending.borrow().is_empty());
        }
    }

    #[test]
    fn vector_release_handles_mixed_and_shared_edges_in_order() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (left, _) = heap.alloc(ObjString::from("left"), Object::String);
        let (right, _) = heap.alloc(ObjString::from("right"), Object::String);
        left.rc_inc();
        right.rc_inc();
        for shared in [false, true] {
            let mut words = vec![Value::from(left.addr()); 17];
            if shared {
                heap.publish_for_threads();
                left.set_xheap();
                heap.xlive_add(1);
            } else {
                words[8] = Value::from(right.addr());
            }
            let (parent, array) = heap.alloc(
                ObjArray::new(words).of_kind(common::WORD_POINTER),
                Object::Array,
            );
            if shared {
                let before = left.rc_count();
                assert_eq!(
                    heap.retire_vector_run(array.as_ref().words().unwrap()[0], 17),
                    0
                );
                assert_eq!(left.rc_count(), before);
            }
            assert_eq!(heap.rc_release(parent), 1);
            assert_eq!((left.rc_count(), right.rc_count()), (1, 1));
        }
        heap.rc_drop(Value::from(left.addr()));
        heap.rc_drop(Value::from(right.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn vector_release_rechecks_separated_owners_and_preserves_the_scalar_suffix() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        for held in [false, true] {
            let (left, _) = heap.alloc(ObjString::from("left"), Object::String);
            let (right, _) = heap.alloc(ObjString::from("right"), Object::String);
            let (tail, _) = heap.alloc(ObjString::from("tail"), Object::String);
            if held {
                left.rc_inc();
            }
            let a = Value::from(left.addr());
            let b = Value::from(right.addr());
            let c = Value::from(tail.addr());
            let tagged = Value::from(left.addr() | 1);
            let words = vec![c, a, a, a, b, b, b, tagged, tagged, b, c, a, c];
            let rows = ObjArray::new(words).of_kind(common::WORD_POINTER);
            let (parent, _) = heap.alloc(rows, Object::Array);
            parent.rc_inc();
            assert_eq!(left.rc_count(), 6 + u32::from(held));
            assert_eq!((right.rc_count(), tail.rc_count()), (4, 3));
            assert_eq!(
                heap.rc_drop(Value::from(parent.addr())),
                if held { 3 } else { 4 }
            );
            if held {
                assert_eq!(left.rc_count(), 1);
                heap.rc_drop(a);
            }
            assert_eq!(heap.live_object_count(), 0);
            assert_eq!(heap.size(), 0);
        }
    }

    #[test]
    fn vector_release_refuses_saturated_and_shared_runs() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        let word = Value::from(s.addr());
        let rows = ObjArray::new(vec![word; 8]).of_kind(common::WORD_POINTER);
        let (parent, _) = heap.alloc(rows, Object::Array);
        s.rc_set_count(COUNT_IMMORTAL - 1);
        assert_eq!(heap.retire_vector_run(word, 8), 0);
        assert_eq!(s.rc_count(), COUNT_IMMORTAL - 1);
        s.rc_set_count(8);
        s.set_shared();
        assert_eq!(heap.retire_vector_run(word, 8), 0);
        assert_eq!(s.rc_count(), 8);
        assert_eq!(heap.rc_release(parent), 2);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn growing_fill_acquires_only_the_new_suffix_and_accounts_for_capacity() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        let tagged = Value::from(s.addr() | 1);
        let rows = ObjArray::with_capacity(0).of_kind(common::WORD_POINTER);
        let (holder, mut array) = heap.alloc(rows, Object::Array);
        holder.rc_inc();
        let dst = Value::from(holder.addr());
        assert_eq!(heap.rc_fill_words(array, word, 17), Some(()));
        heap.account_array(array.as_mut());
        assert_eq!(s.rc_count(), 18);
        let capacity = array.as_ref().capacity();
        crate::vec_ops::host_vec_fill(&mut heap, &[dst, tagged, Value::from(capacity as i64)]);
        assert!(array.as_ref().capacity() > capacity);
        assert_eq!(array.as_mut().take_resize(), None);
        let words = array.as_ref().words().unwrap();
        assert_eq!(words[..17], [word; 17]);
        assert_eq!(words.len(), 17 + capacity);
        assert!(words[17..].iter().all(|&w| w == tagged));
        assert_eq!(s.rc_count(), 18 + capacity as u32);
        heap.rc_drop(dst);
        assert_eq!(s.rc_count(), 1);
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn growing_fill_declines_without_touching_storage_or_owners() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("row"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        let mut rows = ObjArray::with_capacity(4).of_kind(common::WORD_POINTER);
        rows.push(word);
        let (holder, array) = heap.alloc(rows, Object::Array);
        holder.rc_inc();
        let dst = Value::from(holder.addr());
        let capacity = array.as_ref().capacity();
        let ptr = array.as_ref().words().unwrap().as_ptr();
        for n in [0, usize::MAX] {
            assert_eq!(heap.rc_fill_words(array, word, n), None);
        }
        assert_eq!(s.rc_count(), 2);
        s.rc_set_count(COUNT_IMMORTAL - 3);
        assert_eq!(heap.rc_fill_words(array, word, capacity), None);
        assert_eq!(s.rc_count(), COUNT_IMMORTAL - 3);
        s.rc_set_count(2);
        heap.set_rc_frees(false);
        assert_eq!(heap.rc_fill_words(array, word, 2), None);
        heap.set_rc_frees(true);
        heap.publish_for_threads();
        s.set_xheap();
        heap.xlive_add(1);
        assert_eq!(heap.rc_fill_words(array, word, 2), None);
        assert_eq!(array.as_ref().words().unwrap(), &[word]);
        assert_eq!(array.as_ref().capacity(), capacity);
        assert_eq!(array.as_ref().words().unwrap().as_ptr(), ptr);
        assert_eq!(s.rc_count(), 2);
        assert!(heap.counting.pending.borrow().is_empty());
        crate::vec_ops::host_vec_fill(&mut heap, &[dst, word, Value::from(2i64)]);
        assert_eq!(s.rc_count(), 4);
        assert_eq!(array.as_ref().words().unwrap(), &[word; 3]);
        heap.rc_drop(dst);
        assert_eq!(s.rc_count(), 1);
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn ordinary_fields_keep_aliases_and_retire_only_the_last_edge() {
        use common::{WORD_POINTER, WORD_SCALAR, WORD_UNKNOWN};
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let kinds = vec![WORD_POINTER, WORD_UNKNOWN, WORD_SCALAR];
        heap.set_class_word_kinds(vec![Box::default(), Box::default(), kinds.into()].into());
        let (holder, mut field) = heap.alloc(
            ObjInstance::with_slots(1, vec![Value::default(); 3]),
            Object::Instance,
        );
        holder.rc_inc();
        let (a, _) = heap.alloc(ObjString::from("first"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("next"), Object::String);
        let first = Value::from(a.addr());
        let alias = Value::from(a.addr() | 1);
        let next = Value::from(b.addr());
        heap.rc_set_instance_slot(&mut field, 2, first);
        assert_eq!(a.rc_count(), 0, "a scalar never acquires an edge");
        heap.rc_set_instance_slot(&mut field, 0, first);
        heap.rc_set_instance_slot(&mut field, 0, alias);
        assert_eq!(field.as_ref().slots()[0], alias);
        assert_eq!(a.rc_count(), 1);
        heap.rc_set_instance_slot(&mut field, 1, alias);
        assert_eq!(a.rc_count(), 2);
        heap.rc_set_instance_slot(&mut field, 0, next);
        assert_eq!((a.rc_count(), b.rc_count()), (1, 1));
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_set_instance_slot(&mut field, 1, Value::from(17u64));
        assert_eq!(*heap.counting.pending.borrow(), [a.addr()]);
        assert_eq!(heap.rc_release_pending(), 1);
        heap.rc_set_instance_slot(&mut field, 0, Value::default());
        assert_eq!(*heap.counting.pending.borrow(), [b.addr()]);
        assert_eq!(heap.rc_release_pending(), 1);
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn map_field_handoff_carries_or_replaces_one_backing_with_no_early_retirement() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        heap.set_class_word_kinds(
            vec![
                Box::default(),
                Box::default(),
                vec![common::WORD_POINTER].into(),
            ]
            .into(),
        );
        let (a, _) = heap.alloc(ObjArray::new(vec![]), Object::Array);
        let (b, _) = heap.alloc(ObjArray::new(vec![]), Object::Array);
        b.rc_inc();
        let old = Value::from(a.addr());
        let next = Value::from(b.addr());
        let (holder, mut field) =
            heap.alloc(ObjInstance::with_slots(1, vec![old]), Object::Instance);
        holder.rc_inc();
        let plan = TaggedTransfer::prepare_field(&heap, field, old, next).unwrap();
        assert!(!plan.publish(&heap, || {
            assert_eq!(field.as_ref().slots()[0], old);
            assert_eq!((a.rc_count(), b.rc_count()), (1, 2));
            false
        }));
        assert_eq!((a.rc_count(), b.rc_count()), (1, 1));
        assert!(heap.counting.pending.borrow().is_empty());
        let carry = TaggedTransfer::prepare_field(&heap, field, old, old).unwrap();
        assert!(carry.acquire.is_none() && carry.retire.is_none());
        assert!(TaggedTransfer::prepare_field(&heap, field, old, Value::default()).is_none());
        heap.rc_set_instance_slot(&mut field, 0, old);
        heap.rc_set_instance_slot(&mut field, 0, next);
        assert_eq!(field.as_ref().slots()[0], next);
        assert_eq!((a.rc_count(), b.rc_count()), (0, 2));
        assert_eq!(*heap.counting.pending.borrow(), [a.addr()]);
        assert_eq!(heap.rc_release_pending(), 1);
        heap.rc_drop(next);
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn generic_append_checks_storage_after_widening_and_counts_each_alias() {
        use crate::native::{NativeCtx, coil_native_array_push};
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (child, _) = heap.alloc(ObjString::from("live"), Object::String);
        child.rc_inc();
        let (holder, array) = heap.alloc(ObjArray::from_bytes(vec![]), Object::Array);
        holder.rc_inc();
        let push = |heap: &mut Heap, value: u64| {
            // SAFETY: the local array and the borrowed child stay live.
            unsafe {
                let mut ctx = NativeCtx::with_heap(0, heap);
                assert_eq!(
                    coil_native_array_push(&mut ctx, holder.addr(), value),
                    holder.addr()
                );
                assert_eq!(ctx.bail, 0);
            }
        };
        push(&mut heap, 255);
        assert_eq!(array.as_ref().bytes(), Some(&[255][..]));
        assert_eq!(child.rc_count(), 1);
        push(&mut heap, child.addr() | 1);
        assert_eq!(array.as_ref().words().unwrap()[1].bits(), child.addr() | 1);
        assert_eq!(child.rc_count(), 2);
        push(&mut heap, 0);
        push(&mut heap, 257);
        assert_eq!(child.rc_count(), 2);
        push(&mut heap, child.addr());
        assert_eq!(child.rc_count(), 3);
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(child.rc_count(), 1);
        heap.rc_drop(Value::from(child.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn indexed_word_acquires_before_publish_and_reverses_a_declined_store() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        b.rc_inc();
        let old = Value::from(a.addr());
        let next = Value::from(b.addr());
        let (holder, array) = heap.alloc(
            ObjArray::new(vec![old]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        holder.rc_inc();
        let plan = TaggedTransfer::prepare_word(&heap, array, 0, next).unwrap();
        assert!(heap.counting.pending.borrow().capacity() >= 1);
        assert!(!plan.publish(&heap, || {
            assert_eq!((a.rc_count(), b.rc_count()), (1, 2));
            assert_eq!(array.as_ref().words().unwrap()[0], old);
            false
        }));
        assert_eq!((a.rc_count(), b.rc_count()), (1, 1));
        assert!(heap.counting.pending.borrow().is_empty());

        // A niche change publishes the new bits but carries the same edge.
        let tagged = Value::from(a.addr() | 1);
        let carry = TaggedTransfer::prepare_word(&heap, array, 0, tagged).unwrap();
        assert!(carry.acquire.is_none() && carry.retire.is_none());
        assert_eq!(heap.rc_store_word_element(array, 0, tagged), Some(true));
        assert_eq!(array.as_ref().words().unwrap()[0], tagged);
        assert_eq!(a.rc_count(), 1);
        assert_eq!(heap.rc_store_word_element(array, 0, next), Some(true));
        assert_eq!(heap.rc_store_word_element(array, 0, next), Some(true));
        assert_eq!((a.rc_count(), b.rc_count()), (0, 2));
        assert_eq!(*heap.counting.pending.borrow(), [a.addr()]);
        assert_eq!(heap.rc_release_pending(), 1);
        heap.rc_drop(next);
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn indexed_word_declines_unsupported_stores_before_any_effect() {
        use crate::native::{NativeCtx, coil_native_store_index};
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        let old = Value::from(a.addr());
        let next = Value::from(b.addr());
        let (holder, array) = heap.alloc(
            ObjArray::new(vec![old, old]).of_kind(common::WORD_POINTER),
            Object::Array,
        );
        holder.rc_inc();
        assert_eq!(heap.rc_store_word_element(array, 0, next), None);
        b.rc_inc();
        for i in [-1, 2] {
            assert_eq!(heap.rc_store_word_element(array, i, next), None);
            // SAFETY: the array and incoming string remain live in this heap.
            unsafe {
                let mut ctx = NativeCtx::with_heap(0, &mut heap);
                coil_native_store_index(&mut ctx, holder.addr(), i, b.addr());
                assert_eq!(ctx.bail, 1);
            }
        }
        b.rc_set_count(COUNT_IMMORTAL - 1);
        assert_eq!(heap.rc_store_word_element(array, 0, next), None);
        assert_eq!(b.rc_count(), COUNT_IMMORTAL - 1);
        b.rc_set_count(1);
        heap.set_rc_frees(false);
        assert_eq!(heap.rc_store_word_element(array, 0, next), None);
        heap.set_rc_frees(true);
        heap.publish_for_threads();
        b.set_xheap();
        heap.xlive_add(1);
        assert_eq!(heap.rc_store_word_element(array, 0, next), None);
        assert_eq!(array.as_ref().words().unwrap(), &[old, old]);
        assert_eq!((a.rc_count(), b.rc_count()), (2, 1));
        // SAFETY: both incoming and holder have live owners. The shared
        // incoming edge must still be counted by the fallback.
        unsafe {
            let mut ctx = NativeCtx::with_heap(0, &mut heap);
            assert_eq!(
                coil_native_store_index(&mut ctx, holder.addr(), 1, b.addr()),
                b.addr()
            );
            assert_eq!(ctx.bail, 0);
        }
        assert_eq!(array.as_ref().words().unwrap(), &[old, next]);
        assert_eq!((a.rc_count(), b.rc_count()), (1, 2));
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_drop(next);
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn container_diff_counts_repeated_aliases_and_carries_matching_owners() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (a, _) = heap.alloc(ObjString::from("first"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("second"), Object::String);
        let (c, _) = heap.alloc(ObjString::from("last"), Object::String);
        c.rc_inc();
        let va = Value::from(a.addr());
        let vb = Value::from(b.addr());
        let vc = Value::from(c.addr());
        let (holder, mut array) = heap.alloc(ObjArray::new(vec![va, vb, va, vb]), Object::Array);
        holder.rc_inc();
        let word = Value::from(holder.addr());
        let before = heap.rc_before(word);
        array.as_mut().clear();
        for v in [vc, va, vc, va, va] {
            array.as_mut().push(v);
        }
        heap.rc_after(before);
        assert_eq!((a.rc_count(), b.rc_count(), c.rc_count()), (3, 0, 3));
        assert_eq!(*heap.counting.pending.borrow(), [b.addr()]);
        assert_eq!(heap.rc_release_pending(), 1);
        let tagged = Value::from(a.addr() | 1);
        array.as_mut().store_indexed(1, tagged, false);
        heap.rc_replace_element(va, tagged, common::WORD_UNKNOWN);
        assert_eq!(a.rc_count(), 3);
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_drop(word);
        assert_eq!(c.rc_count(), 1);
        heap.rc_drop(vc);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn tagged_transfer_carries_the_only_owner_and_queues_only_displaced_owners() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (a, _) = heap.alloc(ObjString::from("a"), Object::String);
        let (b, _) = heap.alloc(ObjString::from("b"), Object::String);
        b.rc_inc(); // incoming frame
        let element = |o: Object, tag: u64| [Value::from(o.addr()), Value::from(tag)];
        let (holder, array) = heap.alloc(
            ObjArray::from_lanes(element(a, 1).to_vec(), 2, 6),
            Object::Array,
        );
        holder.rc_inc();
        assert_eq!(a.rc_count(), 1);
        for tag in [1, 2] {
            assert!(heap.rc_store_tagged_element(array, 0, element(a, tag), 6));
            assert_eq!(a.rc_count(), 1);
            assert!(heap.counting.pending.borrow().is_empty());
        }
        assert!(heap.rc_store_tagged_element(array, 0, element(b, 1), 6));
        assert_eq!((a.rc_count(), b.rc_count()), (0, 2));
        assert_eq!(*heap.counting.pending.borrow(), [a.addr()]);
        // The same low word is scalar under tag zero.
        assert!(heap.rc_store_tagged_element(array, 0, element(b, 0), 6));
        assert_eq!(b.rc_count(), 1);
        assert!(heap.rc_store_tagged_element(array, 0, element(b, 2), 6));
        assert_eq!(b.rc_count(), 2);
        assert_eq!(heap.rc_release_pending(), 1);
        heap.rc_drop(Value::from(b.addr()));
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn tagged_transfer_defers_published_owners_to_shared_counts() {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (a, _) = heap.alloc(ObjString::from("shared"), Object::String);
        a.rc_inc();
        let owner = [Value::from(a.addr()), Value::from(1u64)];
        let scalar = [Value::from(42i64), Value::default()];
        let (holder, array) = heap.alloc(ObjArray::from_lanes(owner.to_vec(), 2, 2), Object::Array);
        holder.rc_inc();
        assert!(TaggedTransfer::prepare(&heap, array, 0, &scalar, 2).is_some());
        assert!(TaggedTransfer::prepare(&heap, array, 0, &scalar, 1).is_none());
        assert!(!heap.rc_store_tagged_element(array, 1, scalar, 2));
        heap.publish_for_threads();
        a.set_xheap();
        heap.xlive_add(1);
        assert!(TaggedTransfer::prepare(&heap, array, 0, &scalar, 2).is_none());
        assert_eq!(array.as_ref().get_lanes(0), Some(owner.as_slice()));
        assert_eq!(a.rc_count(), 2);
        assert!(heap.rc_store_tagged_element(array, 0, scalar, 2));
        assert_eq!(a.rc_count(), 1);
        assert!(TaggedTransfer::prepare(&heap, array, 0, &owner, 2).is_none());
        assert!(heap.rc_store_tagged_element(array, 0, owner, 2));
        assert_eq!(a.rc_count(), 2);
        assert!(heap.counting.pending.borrow().is_empty());
        heap.rc_drop(Value::from(a.addr()));
        heap.rc_drop(Value::from(holder.addr()));
        assert_eq!(heap.live_object_count(), 0);
    }
}

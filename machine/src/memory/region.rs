//! Regions in a counting program (`docs/internals/memory-strategy.md`,
//! step 4c): a `#[memory(Arena)] region { }` bumps its own objects into
//! chunks of its own, with the immortal count, so no count operation
//! touches them; at its `}` they all go at once.
//!
//! [`Heap::region_enter`] opens a region ([`super::Slab::region_open`]):
//! the region's code bumps the slab's region cursors, and asks
//! [`Heap::region_refill`] for a chunk when one is spent.
//! The compiler makes in a region only objects its escape facts show
//! nothing reaches once the region ends (`hir::region`): what the region
//! hands out is counted in the heap. [`Heap::region_exit`] releases what
//! the region's objects hold of the heap's counted objects, then drops
//! their payloads and poisons their slots, and gives the chunks back to
//! the nursery's spares.

use super::{GcHeader, GcSized, Heap, Object, COUNT_IMMORTAL};
#[cfg(test)]
use super::{ObjInstance, ObjString, Value};

impl Heap {
    /// Open a region: from here the region's code allocates in chunks of
    /// its own.
    pub fn region_enter(&mut self) {
        self.slab.region_open();
    }

    /// Whether a region is open.
    pub fn in_region(&self) -> bool {
        self.slab.in_region()
    }

    /// How many regions are open.
    pub fn region_depth(&self) -> usize {
        self.slab.region_depth()
    }

    /// A slot of nursery class `class` in a fresh chunk of the open region,
    /// counted as allocated (`size` bytes, one object), for the region's
    /// code to write its object in: `0` when no region is open, and the
    /// object is then allocated in the heap instead.
    pub fn region_refill(&mut self, class: usize, size: usize) -> u64 {
        match self.slab.region_refill(class) {
            Some(slot) => {
                self.counts.alloc_bytes += size;
                self.counts.live_count += 1;
                slot.as_ptr() as u64
            }
            None => 0,
        }
    }

    /// `data` as an object of the open region, as the region's code
    /// allocates one: in a region slot of its class, with the immortal
    /// count. `None` when no region is open.
    pub fn region_alloc<T: GcSized, F>(&mut self, data: T, map: F) -> Option<Object>
    where
        F: Fn(super::Gc<T>) -> Object,
    {
        let layout = data.slot_layout();
        let class = self.slab.young_class(layout);
        let step = super::super::slab::slot_dims(layout).0 as u64;
        let bump = &mut self.slab.region_bumps[class];
        let slot = if bump.next != 0 && bump.next + step <= bump.end {
            let at = bump.next;
            bump.next += step;
            at
        } else {
            // Counted below, once the object is written.
            self.slab.region_refill(class).map_or(0, |slot| slot.as_ptr() as u64)
        };
        if slot == 0 {
            return None;
        }
        // SAFETY: a fresh slot of `data`'s class.
        let slot = unsafe { std::ptr::NonNull::new_unchecked(slot as *mut super::GcData<T>) };
        let (object, _) = Self::init_slot(slot, data, map, super::header_word(COUNT_IMMORTAL));
        // SAFETY: the slot is of `layout` and written.
        unsafe { T::settle(slot) };
        // The object's size as `Heap::alloc` counts it, once settled: what
        // the region's exit takes off again.
        self.counts.alloc_bytes += object.size();
        self.counts.live_count += 1;
        // Its first words gain their owner, as [`Self::alloc`]'s do.
        if T::HOLDS_REFS && self.rc_counting() {
            self.rc_inc_slots(object);
        }
        Some(object)
    }

    /// Whether `addr` names an object of an open region.
    pub fn in_region_object(&self, addr: u64) -> bool {
        self.slab.in_region_chunk(addr)
    }

    /// Close the open region: what its objects hold of the heap's counted
    /// objects is released first, while the region's objects are whole (a
    /// counted object freed then may hold one of them), then their payloads
    /// are dropped and their slots poisoned, and its chunks go back to the
    /// nursery.
    pub fn region_exit(&mut self) {
        if !self.in_region() {
            return;
        }
        if self.region_exit_closed() {
            return;
        }
        let mut objects = Vec::new();
        let mut outer = Vec::new();
        for (_, first, end, size) in self.slab.region_spans() {
            let mut addr = first;
            while addr < end {
                // SAFETY: a slot of a region chunk: a header, live or
                // poisoned.
                let header = unsafe { &*(addr as *const GcHeader) };
                if header.kind.get() != 0
                    && let Some(o) = unsafe { Object::from_header(addr) }
                    // A region object holds the immortal count. One that
                    // native code bumped there with any other count is no
                    // region object of the region's own: left alone.
                    && o.rc_count() == COUNT_IMMORTAL
                {
                    // A region object, or an immortal one of the heap's,
                    // which no release touches: no chunk lookup.
                    o.for_each_own_reference(self, &mut |c| {
                        if c.rc_count() != COUNT_IMMORTAL {
                            outer.push(c);
                        }
                    });
                    objects.push(o);
                }
                addr += size;
            }
        }
        if self.rc_counting() {
            for c in outer {
                if self.rc_dec_obj(c) && self.counting.frees {
                    self.rc_release(c);
                }
            }
            self.rc_release_pending();
        }
        let mut bytes = 0;
        for &o in &objects {
            bytes += o.size();
            // SAFETY: nothing outside the region names a region object (the
            // escape facts), and the region is over.
            unsafe { o.recycle_payload() };
        }
        self.counts.alloc_bytes = self.counts.alloc_bytes.saturating_sub(bytes);
        self.counts.live_count = self.counts.live_count.saturating_sub(objects.len());
        self.slab.region_close();
        // No object of the heap names one the region freed.
        #[cfg(feature = "rc-check")]
        self.rc_check();
    }
}

/// What [`Heap::region_exit_closed`]'s first walk looks for in a region
/// object's words: a counted object of the heap's, which the region would
/// have to release.
struct Outer<'h> {
    heap: &'h Heap,
    found: bool,
}

impl super::SlotVisitor for Outer<'_> {
    #[inline(always)]
    fn word(&mut self, v: &super::Value, kind: u8) {
        if !self.found && kind != common::WORD_SCALAR {
            self.at(v.heap_addr());
        }
    }

    #[inline(always)]
    fn member(&mut self, m: &super::Member) {
        match m {
            super::Member::Object(o) => self.at(o.addr()),
            super::Member::Value(v) => self.at(v.heap_addr()),
        }
    }
}

impl Outer<'_> {
    #[inline(always)]
    fn at(&mut self, addr: u64) {
        if addr != 0
            && self.heap.owns_slot(addr)
            // SAFETY: an object slot of this heap that a live object names.
            && unsafe { Object::from_header(addr) }.is_some_and(|o| o.rc_count() != COUNT_IMMORTAL)
        {
            self.found = true;
        }
    }
}

impl Heap {
    /// [`Self::region_exit`] for a *closed* region: one whose objects hold
    /// nothing but numbers and immortal objects (its own among them) and
    /// own no buffer, as a tree a region clone builds does. Its objects
    /// need no release, so its end only poisons their slots, takes them off
    /// the counters and gives the chunks back: no list, no second walk of
    /// what they hold. `false` (and nothing done) when the region is not
    /// closed: the full exit runs.
    fn region_exit_closed(&mut self) -> bool {
        let spans = self.slab.region_spans();
        // First walk: is every object closed?
        for &(_, first, end, size) in &spans {
            let mut addr = first;
            while addr < end {
                // SAFETY: a slot of a region chunk: a header, live or
                // poisoned.
                if let Some(o) = unsafe { region_object(addr) } {
                    let plain = match o {
                        Object::Enum(e) => e.as_ref().payload.is_inline(),
                        Object::Instance(i) => i.as_ref().is_inline(),
                        _ => false,
                    };
                    if !plain {
                        return false;
                    }
                    let mut v = Outer {
                        heap: self,
                        found: false,
                    };
                    o.visit_slots(self, &mut v);
                    if v.found {
                        return false;
                    }
                }
                addr += size;
            }
        }
        // Second walk: they go.
        let (mut bytes, mut n) = (0, 0);
        for (_, first, end, size) in spans {
            let mut addr = first;
            while addr < end {
                // SAFETY: as above.
                if let Some(o) = unsafe { region_object(addr) } {
                    bytes += o.size();
                    n += 1;
                    // SAFETY: nothing outside the region names a region
                    // object (the escape facts), and the region is over.
                    unsafe { o.recycle_payload() };
                }
                addr += size;
            }
        }
        self.counts.alloc_bytes = self.counts.alloc_bytes.saturating_sub(bytes);
        self.counts.live_count = self.counts.live_count.saturating_sub(n);
        self.slab.region_close();
        #[cfg(feature = "rc-check")]
        self.rc_check();
        true
    }
}

/// The region object at slot `addr` of a region chunk: one with the
/// immortal count (native code may bump an object of another count there,
/// which is not the region's).
///
/// # Safety
/// `addr` is a slot of a region chunk below its cursor.
unsafe fn region_object(addr: u64) -> Option<Object> {
    // SAFETY: the caller's slot holds a header, live or poisoned.
    let header = unsafe { &*(addr as *const GcHeader) };
    if header.kind.get() == 0 {
        return None;
    }
    // SAFETY: a live header.
    unsafe { Object::from_header(addr) }.filter(|o| o.rc_count() == COUNT_IMMORTAL)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn region_string(heap: &mut Heap, text: &str) -> Value {
        let o = heap.region_alloc(ObjString::new(text.to_string()), Object::String).expect("a region is open");
        Value::from(o.addr())
    }

    #[test]
    fn a_region_refills_only_while_open() {
        let mut heap = Heap::default();
        let class = heap.slab.young_class(std::alloc::Layout::new::<super::super::GcData<ObjString>>());
        assert_eq!(heap.region_refill(class, 32), 0, "no region");
        heap.region_enter();
        assert_ne!(heap.region_refill(class, 32), 0);
        // No object is written in the slot: the region's exit has nothing
        // to take off the counters.
        heap.counts.alloc_bytes -= 32;
        heap.counts.live_count -= 1;
        heap.region_exit();
        assert!(!heap.in_region());
    }

    #[test]
    fn nested_regions_restore_the_outer_cursors() {
        let mut heap = Heap::default();
        let class = heap.slab.young_class(std::alloc::Layout::new::<super::super::GcData<ObjString>>());
        heap.region_enter();
        let a = heap.slab.region_refill(class).unwrap().as_ptr() as u64;
        let outer_next = heap.slab.region_bumps[class].next;
        heap.region_enter();
        let b = heap.slab.region_refill(class).unwrap().as_ptr() as u64;
        assert_ne!(a, b);
        assert!(heap.in_region_object(a) && heap.in_region_object(b));
        heap.region_exit();
        assert_eq!(heap.slab.region_bumps[class].next, outer_next, "the outer cursor is back");
        assert!(heap.in_region_object(a));
        heap.region_exit();
        assert!(!heap.in_region_object(a));
    }

    /// A region object that holds a heap object owns it as any other
    /// owner does, until the region ends.
    #[test]
    fn a_region_gives_back_what_it_held_of_the_heap() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        let s = heap.alloc_string("outer".to_string());
        let sv = Value::from(s.as_ptr() as *mut u8 as u64);
        heap.rc_retain(sv);
        let so = heap.find_object_by_addr(sv.heap_addr()).unwrap();
        assert_eq!(so.rc_count(), 1);
        heap.region_enter();
        let holder = heap
            .region_alloc(ObjInstance::with_slots(0, vec![sv]), Object::Instance)
            .expect("a region is open");
        assert_eq!(so.rc_count(), 2, "the region object owns it too");
        assert!(heap.in_region_object(holder.addr()));
        heap.region_exit();
        assert_eq!(so.rc_count(), 1, "given back at the region's end");
        assert!(!heap.in_region_object(holder.addr()));
    }

    /// A heap object only a region object holds goes at the region's
    /// end, and what it holds of the region is still there while it goes.
    #[test]
    fn a_heap_object_held_by_the_region_goes_before_it() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        heap.region_enter();
        let r = region_string(&mut heap, "in the region");
        let inner = heap.alloc(ObjInstance::with_slots(0, vec![r]), Object::Instance).0;
        let inner = Value::from(inner.addr());
        let holder = heap
            .region_alloc(ObjInstance::with_slots(0, vec![inner]), Object::Instance)
            .expect("a region is open");
        let io = heap.find_object_by_addr(inner.heap_addr()).unwrap();
        assert_eq!(io.rc_count(), 1, "the region object is its one owner");
        let live = heap.counts.live_count;
        heap.region_exit();
        assert!(!heap.in_region_object(holder.addr()));
        assert_eq!(heap.counts.live_count, live - 3, "the heap object and both region objects went");
    }
    /// A region whose objects hold only numbers and each other ends
    /// without a list or a release: the closed exit.
    #[test]
    fn a_closed_region_ends_in_one_pass() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        let live = heap.counts.live_count;
        heap.region_enter();
        let leaf = heap
            .region_alloc(
                ObjInstance::with_slots(0, vec![Value::from(7i64)]),
                Object::Instance,
            )
            .expect("a region is open");
        let node = heap
            .region_alloc(
                ObjInstance::with_slots(0, vec![Value::from(leaf.addr())]),
                Object::Instance,
            )
            .expect("a region is open");
        assert!(heap.region_exit_closed(), "only numbers and region objects");
        assert!(!heap.in_region());
        assert!(!heap.in_region_object(node.addr()));
        assert_eq!(heap.counts.live_count, live);
    }

    /// A region object that holds a counted heap object is not closed:
    /// the closed exit refuses it and leaves the region open.
    #[test]
    fn a_region_holding_the_heap_is_not_closed() {
        let mut heap = Heap::default();
        heap.set_rc_counting(true);
        heap.set_rc_frees(true);
        let s = heap.alloc_string("outer".to_string());
        let sv = Value::from(s.as_ptr() as *mut u8 as u64);
        heap.rc_retain(sv);
        heap.region_enter();
        let _ = heap.region_alloc(ObjInstance::with_slots(0, vec![sv]), Object::Instance);
        assert!(!heap.region_exit_closed());
        assert!(heap.in_region());
        heap.region_exit();
        assert!(!heap.in_region());
    }
}

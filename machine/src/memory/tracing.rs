//! The tracing collector of the `MarkSweep` strategy
//! (`docs/internals/memory-strategy.md`, step 5): mark what the roots
//! reach, then sweep the traced objects left unmarked.
//!
//! Under `MarkSweep` every object but a resource one is born with the
//! immortal count and the traced mark of its header ([`super::TRACED`]):
//! no count change touches it, and only this collector frees it. Resource
//! objects keep their counts (decision 4), so a traced object that dies
//! holding one gives its count back, as the cycle collector's garbage does
//! ([`Heap::free_cycles`]): the resource's `drop` then runs when its last
//! owner goes. Every object without the mark (a counted one, a constant,
//! an interned string, a frozen object) is a root: this collector never
//! frees it, and what it holds stays with it. A resource and the garbage
//! that holds it in a cycle stay too, as a cycle of counts would.

use super::{Heap, Object, counting::cycles::ReclaimMode};

#[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
type SynchronousPlan = (Vec<(Object, bool)>, Vec<u64>);

impl Heap {
    // Borrow the complete selected set without changing
    // the heap. Preserve the order of last edges, even across dead arrays.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    pub(crate) fn synchronous_plan(
        &self,
        garbage: &[Object],
        accepts: impl Fn(u32, usize) -> bool,
    ) -> Option<SynchronousPlan> {
        // Returning a batch hold calls rc_drop, which also drains pending
        // zero counts and handoffs. Their descendants are outside this
        // projection. Leave the queue intact for the ordinary release path.
        if !self.counting.due.is_empty() || !self.counting.pending.borrow().is_empty() {
            return None;
        }
        let hooks = self.slab_code()?.strategy();
        let select = hooks.release_edges?;
        hooks.release_action?;
        hooks.cleanup_due?;
        hooks.cleanup_step?;
        let mut children = Vec::new();
        let mut remaining = std::collections::BTreeMap::new();
        let mut ordered = Vec::new();
        let mut due = Vec::new();
        for &dead in garbage {
            if !dead.is_traced() || self.pending_drop(dead) || dead.is_pinned() || dead.is_xheap() {
                return None;
            }
            children.clear();
            self.rc_children(dead, &mut children);
            if children.is_empty() {
                continue;
            }
            let mut edges: Vec<_> = children
                .iter()
                .map(|k| k.addr() | u64::from(k.is_traced()))
                .collect();
            let span = [
                std::ptr::NonNull::<u64>::dangling().as_ptr() as u64,
                0,
                edges.as_mut_ptr() as u64,
            ];
            // SAFETY: no excluded addresses, exclusive scratch per selected object.
            let n =
                unsafe { select.call(std::ptr::null(), span.as_ptr() as u64, edges.len() as u64) };
            let indices = edges.get(..usize::try_from(n).ok()?)?;
            if !indices.iter().copied().eq(children
                .iter()
                .enumerate()
                .filter_map(|(i, k)| (!k.is_traced()).then_some(i as u64)))
            {
                return None;
            }
            for &j in indices {
                let k = children[j as usize];
                let Object::Instance(g) = k else { return None };
                let addr = k.addr();
                if !self.owns_slot(addr)
                    || k.is_pinned()
                    || k.is_xheap()
                    || k.rc_count() == crate::memory::COUNT_IMMORTAL
                {
                    return None;
                }
                let i = g.as_ref();
                let fields = i.slot_len();
                if !self.class_leaf(i.type_id, fields)
                    || !self.has_finalizer(i.type_id)
                    || !accepts(i.type_id, fields)
                {
                    return None;
                }
                let count = remaining.entry(addr).or_insert_with(|| k.rc_count());
                *count = count.checked_sub(1)?;
                match self.projected_action(k, *count) {
                    0 if *count != 0 => (),
                    1 if *count == 0 && k.is_finalized() => (),
                    2 if *count == 0 && !k.is_finalized() && self.cleanup_due(&due, addr) => {
                        due.push(addr)
                    }
                    _ => return None,
                }
                ordered.push((k, *count == 0));
            }
        }
        if due.is_empty() {
            return None;
        }
        Some((ordered, due))
    }

    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    /// SAFETY: arguments must be the complete successful synchronous_plan
    /// on this heap, under the same uninterrupted exclusive collector turn.
    /// No managed mutation or callback is allowed between plan and commit.
    pub(crate) unsafe fn synchronous_commit(
        &mut self,
        garbage: Vec<Object>,
        ordered: Vec<(Object, bool)>,
        due: &[u64],
    ) {
        let mut zero = Vec::with_capacity(ordered.len());
        self.counting.due.reserve(due.len());
        for (child, last) in ordered {
            assert_eq!(self.rc_dec_obj(child), last);
            if last {
                zero.push(child);
            }
        }
        for obj in garbage {
            obj.rc_set_count(0);
            // SAFETY: same exclusive trace and ordered edge releases as reclaim_batch.
            unsafe { self.rc_free(obj) };
        }
        for child in zero {
            self.rc_release(child);
        }
        assert_eq!(self.counting.due, due);
    }

    /// Mark what is live: each root word that names an object of this heap
    /// marks it, and what a marked object's words name is marked in turn
    /// ([`Heap::rc_children`]: an instance's slots by their kinds, a
    /// suspended generator's frame, a collection's items). `words` are
    /// conservative roots (stack words and spilled registers, which may be
    /// numbers): one that lies in a live slot, at its start or inside it,
    /// marks that object. Returns the marked objects, whose marks the
    /// caller clears, and whether any object is counted (a resource).
    #[cfg(debug_assertions)]
    fn mark_live(&self, roots: &[u64], words: &[u64]) -> (Vec<Object>, bool) {
        let (mut marked, mut work, mut kids) = (Vec::new(), Vec::new(), Vec::new());
        for &addr in roots {
            if let Some(o) = self.find_object_by_addr(addr & !1)
                && self.slab.owns(o.addr())
            {
                o.mark(&mut work);
            }
        }
        for &w in words {
            if let Some(o) = self.conservative_object(w) {
                o.mark(&mut work);
            }
        }
        // What this collector never frees is live, and so is all it holds:
        // a counted (resource) object, which its count keeps, an untraced
        // immortal one, and one other threads' heaps or C code may name
        // (shared or pinned), which this heap cannot see them hold.
        let mut counted = false;
        for o in self
            .objects()
            .filter(|o| !o.is_traced() || o.is_xheap() || o.is_pinned())
        {
            counted |= !o.is_traced() && o.rc_count() != super::COUNT_IMMORTAL;
            o.mark(&mut work);
        }
        while let Some(o) = work.pop() {
            marked.push(o);
            kids.clear();
            self.rc_children(o, &mut kids);
            for &k in &kids {
                // Another heap's object is its own collector's to mark.
                if self.slab.owns(k.addr()) {
                    k.mark(&mut work);
                }
            }
        }
        (marked, counted)
    }

    /// The live object of this heap a conservative word points at or
    /// into, if any.
    #[cfg(debug_assertions)]
    fn conservative_object(&self, word: u64) -> Option<Object> {
        let (lo, hi) = self.slab.bounds();
        if word < lo || word >= hi {
            return None;
        }
        self.find_object_by_addr(self.slab.slot_containing(word)?)
    }

    // The host resolves typed edges, including generator frame ownership,
    // before lending plain indices to Coil. Foreign objects are outside
    // this snapshot. No header or payload pointer escapes to the hook.
    pub(crate) fn trace_garbage(&self, roots: &[u64], words: &[u64]) -> (Vec<Object>, bool) {
        let objects: Vec<_> = self.objects().collect();
        if objects.is_empty() {
            return (Vec::new(), false);
        }
        let index: super::HashMap<_, _, super::AddrHashBuilder> = objects
            .iter()
            .enumerate()
            .map(|(i, o)| (o.addr(), i))
            .collect();
        let mut rows = Vec::with_capacity(objects.len());
        let mut edges = Vec::new();
        let mut kids = Vec::new();
        let mut counted = false;
        for &o in &objects {
            counted |= !o.is_traced() && o.rc_count() != super::COUNT_IMMORTAL;
            let flags = u64::from(o.is_traced())
                | (u64::from(o.is_xheap()) << 1)
                | (u64::from(o.is_pinned()) << 2);
            let first = edges.len() as u64;
            kids.clear();
            self.rc_children(o, &mut kids);
            edges.extend(
                kids.iter()
                    .filter_map(|k| index.get(&k.addr()).map(|&i| i as u64)),
            );
            rows.push([flags, first, edges.len() as u64, 0]);
        }
        drop(index);
        let mut ranges: Vec<_> = objects
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let start = o.addr();
                [start, self.slab.slot_end(start), i as u64]
            })
            .collect();
        ranges.sort_unstable_by_key(|r| r[0]);
        let discover = self
            .slab_code()
            .and_then(|code| code.strategy().discover_roots)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::discover_roots,
            ));
        let span = [
            ranges.as_ptr() as u64,
            rows.as_mut_ptr() as u64,
            roots.as_ptr() as u64,
            roots.len() as u64,
            words.as_ptr() as u64,
            words.len() as u64,
        ];
        // SAFETY: ranges cover disjoint slots of this heap. Every index
        // is in rows. Inputs are borrowed until the hook returns.
        unsafe { discover.call(std::ptr::null(), span.as_ptr() as u64, ranges.len() as u64) };
        drop(ranges);
        let trace = self
            .slab_code()
            .and_then(|code| code.strategy().trace_pass)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::trace_pass,
            ));
        let mut queue = vec![0u64; objects.len()];
        let graph = [
            rows.as_mut_ptr() as u64,
            edges.as_ptr() as u64,
            queue.as_mut_ptr() as u64,
        ];
        // SAFETY: all edges come from index, each row covers a slice of
        // edges, and marking before enqueue bounds both uses of queue.
        let n = unsafe {
            trace.call(
                std::ptr::null(),
                graph.as_ptr() as u64,
                objects.len() as u64,
            )
        };
        let garbage = queue[..n as usize]
            .iter()
            .map(|&i| objects[i as usize])
            .collect();
        #[cfg(debug_assertions)]
        {
            let (marked, expected) = self.mark_live(roots, words);
            assert_eq!(counted, expected);
            for (row, obj) in rows.iter().zip(objects) {
                assert_eq!(row[3] != 0, obj.is_marked());
            }
            for o in marked {
                o.unmark();
            }
        }
        (garbage, counted)
    }

    /// WASI cannot invoke a callback while borrowing a caller publication.
    /// Check the entire Coil-selected batch before the first mutation.
    /// Even a marked resource can lose its last count to a dead container.
    /// release_edges skips traced children. The only counted child
    /// allowed here is a local scalar instance without a registered
    /// drop. Even the last decrement cannot schedule a callback or
    /// cascade through another edge. Leave all decrements, including
    /// repeated aliases, to the normal release machinery.
    #[cfg(all(target_arch = "wasm32", target_os = "wasi"))]
    /// # Safety
    /// Pass only the unchanged result of trace_garbage on this heap.
    pub(crate) unsafe fn trace_without_callbacks(
        &mut self,
        garbage: Vec<Object>,
        counted: bool,
    ) -> Option<usize> {
        let mut children = Vec::new();
        for &obj in &garbage {
            if !obj.is_traced() || self.pending_drop(obj) {
                return None;
            }
            children.clear();
            self.rc_children(obj, &mut children);
            for &child in &children {
                if child.is_traced() {
                    continue;
                }
                let Object::Instance(gc) = child else {
                    return None;
                };
                if child.is_xheap() || child.is_pinned() || !self.owns_slot(child.addr()) {
                    return None;
                }
                let instance = gc.as_ref();
                if self.has_finalizer(instance.type_id)
                    || !self.class_leaf(instance.type_id, instance.storage.as_slice().len())
                {
                    return None;
                }
            }
        }
        Some(self.reclaim_batch(
            &garbage,
            ReclaimMode::Tracing {
                has_counted_objects: counted,
            },
        ))
    }

    /// Mark from `roots` and the conservative `words`, then sweep: the
    /// traced objects they do not reach give back what they hold of
    /// counted objects, and go. Returns how many went.
    pub(crate) fn trace_and_sweep(&mut self, roots: &[u64], words: &[u64]) -> usize {
        let (garbage, counted) = self.trace_garbage(roots, words);
        self.reclaim_batch(
            &garbage,
            ReclaimMode::Tracing {
                has_counted_objects: counted,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::super::{ObjInstance, ObjString, Value};
    use super::*;

    fn traced_heap() -> Heap {
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::MarkSweep);
        heap
    }

    fn word(o: Object) -> Value {
        Value::from(o.addr())
    }

    #[test]
    fn what_no_root_reaches_goes() {
        let mut heap = traced_heap();
        let (kept, _) = heap.alloc(ObjString::from("kept"), Object::String);
        let (holder, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![word(kept)]),
            Object::Instance,
        );
        let (lost, _) = heap.alloc(ObjString::from("lost"), Object::String);
        let (lost_holder, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![word(lost)]),
            Object::Instance,
        );
        let live = heap.live_object_count();
        assert_eq!(heap.trace_and_sweep(&[holder.addr()], &[]), 2);
        assert_eq!(heap.live_object_count(), live - 2);
        assert!(
            heap.find_object_by_addr(kept.addr()).is_some()
                && heap.find_object_by_addr(holder.addr()).is_some()
        );
        assert!(
            heap.find_object_by_addr(lost.addr()).is_none()
                && heap.find_object_by_addr(lost_holder.addr()).is_none()
        );
        assert!(
            !kept.is_marked() && !holder.is_marked(),
            "the marks are clear again"
        );
    }

    #[test]
    fn a_cycle_no_root_reaches_goes() {
        let mut heap = traced_heap();
        let (a, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![Value::from(0u64)]),
            Object::Instance,
        );
        let (b, _) = heap.alloc(ObjInstance::with_slots(0, vec![word(a)]), Object::Instance);
        if let Object::Instance(gc) = a {
            gc.payload_mut().storage.as_mut_slice()[0] = word(b);
        }
        assert_eq!(heap.trace_and_sweep(&[], &[]), 2);
    }

    #[test]
    fn an_untraced_immortal_stays_and_keeps_what_it_holds() {
        let mut heap = traced_heap();
        let (inner, _) = heap.alloc(ObjString::from("inner"), Object::String);
        let (constant, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![word(inner)]),
            Object::Instance,
        );
        constant.clear_traced();
        assert_eq!(heap.trace_and_sweep(&[], &[]), 0, "a root of its own");
        assert!(
            heap.find_object_by_addr(constant.addr()).is_some()
                && heap.find_object_by_addr(inner.addr()).is_some()
        );
    }

    /// A counted (resource) object only garbage held loses that owner: its
    /// last owner gone, it is released.
    #[test]
    fn garbage_gives_back_a_counted_object() {
        let mut heap = traced_heap();
        let (resource, _) = heap.alloc(ObjString::from("resource"), Object::String);
        resource.clear_traced();
        resource.rc_set_count(0);
        let (holder, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![word(resource)]),
            Object::Instance,
        );
        assert_eq!(resource.rc_count(), 1, "the holder owns it");
        let live = heap.live_object_count();
        heap.trace_and_sweep(&[], &[]);
        assert!(heap.find_object_by_addr(holder.addr()).is_none());
        assert!(
            heap.find_object_by_addr(resource.addr()).is_none(),
            "its last owner went"
        );
        assert_eq!(heap.live_object_count(), live - 2);
    }

    /// A stack word that points into an object, or at its start, keeps it
    /// and what it holds; one past every slot keeps nothing.
    #[test]
    fn a_conservative_word_keeps_what_it_points_into() {
        let mut heap = traced_heap();
        let (kept, _) = heap.alloc(ObjString::from("kept"), Object::String);
        let (holder, _) = heap.alloc(
            ObjInstance::with_slots(0, vec![word(kept)]),
            Object::Instance,
        );
        let (lost, _) = heap.alloc(ObjString::from("lost"), Object::String);
        assert_eq!(
            heap.trace_and_sweep(&[], &[holder.addr() + 12, 7, u64::MAX]),
            1
        );
        assert!(
            heap.find_object_by_addr(kept.addr()).is_some()
                && heap.find_object_by_addr(holder.addr()).is_some()
        );
        assert!(heap.find_object_by_addr(lost.addr()).is_none());
    }

    /// A weak handle names its target without keeping it: the sweep frees
    /// the target and clears the handle, which stays.
    #[test]
    fn the_sweep_clears_a_weak_to_what_it_frees() {
        let mut heap = traced_heap();
        let (target, _) = heap.alloc(ObjString::from("target"), Object::String);
        let handle = crate::gc_handles::host_gc_weak(&mut heap, &[word(target)]);
        assert_eq!(heap.trace_and_sweep(&[], &[]), 1);
        let Some(Object::Weak(weak)) = heap.find_object_by_addr(handle.bits()) else {
            panic!("the handle stays")
        };
        assert!(weak.as_ref().cleared.get());
    }
}

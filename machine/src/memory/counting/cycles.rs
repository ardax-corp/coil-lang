//! Cycle collection under reference counts (reference-count plan step 9).
//!
//! Counts free every object whose owners go, except those that own each
//! other: a cycle, which only an object of a class the compiler marks can
//! close (an identity class reaching itself, or one holding a function or a
//! coroutine: `Heap::register_cyclic_type`), since a write to a shared
//! value copies it. Every cycle holds one, so the walks start there. Trial deletion finds
//! them (Bacon and Rajan, synchronous): each object's count less the owners
//! other heap objects account for is what owns it from outside the heap
//! (frames, statics, the runtime). An object with such an owner, a runtime
//! root or a kind the counts cannot free is live, and so is everything it
//! reaches; the rest owns only itself and is garbage.
//!
//! The trial counts live in a side table, so the headers are never touched
//! and an interrupted pass changes nothing.

use super::super::*;

/// Ownership of references in a collector's confirmed dead set.
/// Counting always returns counted owners outside the set; only a tracing
/// pass can prove that there are no counted owners worth visiting.
#[derive(Clone, Copy)]
pub(in crate::memory) enum ReclaimMode {
    Counting,
    Tracing { has_counted_objects: bool },
}

/// Scratch rows shared with mem_slab::cycle_pass. Every field is an
/// eight-byte word even on wasm32. No object address crosses this ABI.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
struct Row {
    trial: i64,
    first: u64,
    end: u64,
    live: u64,
}
const _: () = assert!(size_of::<Row>() == 32);

// cycle_pass outputs. A deferred seed (2) protects its descendants.
// A cleanup candidate (4) enters the dead batch but prevents direct free.
const CLEANUP: u64 = 4;

impl Row {
    fn retained(&self) -> bool {
        matches!(self.live, 1 | 2)
    }
}

pub(super) struct CycleBatch {
    pub(super) garbage: Vec<Object>,
    /// Ordered addresses selected by the validated stock disposition.
    /// Boolean classifiers do not supply a cleanup column.
    pub(super) cleanup: Option<Vec<u64>>,
}

// Only an exact initial Roots command opts into whole-set classification.
const ROOTS: u64 = 5;

#[derive(Default)]
struct Candidates {
    cleanup: Option<Vec<u64>>,
    index: HashMap<u64, usize>,
    objects: Vec<Object>,
    rows: Vec<Row>,
    edges: Vec<u64>,
}

impl Candidates {
    fn insert(&mut self, o: Object, trial: i64) -> usize {
        let i = self.rows.len();
        self.index.insert(o.addr(), i);
        self.objects.push(o);
        self.rows.push(Row {
            trial,
            first: 0,
            end: 0,
            live: 0,
        });
        i
    }

    /// Independent oracle for debug builds only.
    #[cfg(debug_assertions)]
    fn fallback(rows: &mut [Row], edges: &[u64]) {
        for &child in edges {
            rows[child as usize].trial -= 1;
        }
        let mut work = Vec::new();
        for (i, row) in rows.iter_mut().enumerate() {
            if row.trial > 0 || row.live != 0 {
                row.live = 1;
                work.push(i);
            }
        }
        while let Some(i) = work.pop() {
            let row = rows[i];
            for &child in &edges[row.first as usize..row.end as usize] {
                let child = child as usize;
                if rows[child].live == 0 {
                    rows[child].live = 1;
                    work.push(child);
                }
            }
        }
    }

    /// Finished vertices form the proposed live set. It must include every
    /// mandatory seed and be closed under all outgoing counted edges. Then
    /// no outside owner or live path can reach the complement. Commit only
    /// after checking the whole proposal against the stopped snapshot.
    fn accept_closed_set(&mut self, labels: &[u64]) -> bool {
        if labels.len() != self.rows.len() {
            return false;
        }
        for (row, &label) in self.rows.iter().zip(labels) {
            match label {
                0 if row.live == 0 => {}
                u64::MAX => {
                    let children = &self.edges[row.first as usize..row.end as usize];
                    if children.iter().any(|&i| labels[i as usize] != u64::MAX) {
                        return false;
                    }
                }
                // Omitted seed or unfinished DFS frame.
                _ => return false,
            }
        }
        for (row, &label) in self.rows.iter_mut().zip(labels) {
            row.live = u64::from(label != 0);
        }
        true
    }

    /// The installed policy sees only its previous command and a scalar
    /// reply. All cursor movement and scratch indexing belong to the
    /// trusted Coil entry. A failed walk conservatively keeps this batch.
    fn walk(
        &mut self,
        policy: crate::native::SlabFn,
        cursor: crate::native::SlabFn,
        mut command: u64,
        scratch: &mut Vec<u64>,
    ) -> bool {
        let classify = command == ROOTS;
        let n = self.rows.len();
        // The queue prefix changes from incoming counts to depth labels.
        // The trusted cursor writes both words of a frame before publishing
        // its depth. Never expose the uninitialized tail as live Rust data.
        scratch.clear();
        scratch.resize(n, 0);
        assert!(scratch.capacity() >= 3 * n);
        let labels = scratch.as_mut_ptr();
        let stack = labels.wrapping_add(n);
        let mut frame = [
            self.rows.as_mut_ptr() as u64,
            self.edges.as_ptr() as u64,
            stack as u64,
            labels as u64,
            n as u64,
            0,
            0,
            n as u64,
        ];
        // A complete walk needs at most one advance and one action per
        // root/edge, one exhausted advance and pop per vertex, and EOF.
        // Bound repeated exhausted advances independently of user state.
        let budget = 4 * n as u64 + 2 * self.edges.len() as u64 + 1;
        for _ in 0..budget {
            if command & 7 == ROOTS && !classify {
                return false;
            }
            // SAFETY: ranges and child indices come from graph discovery.
            // Each vertex enters the stack at most once. Only the trusted
            // cursor sees the frame, and it can only add liveness seeds.
            let reply =
                unsafe { cursor.call(std::ptr::null(), frame.as_mut_ptr() as u64, command & 7) };
            if reply == (-3i64) as u64 {
                return false;
            }
            // SAFETY: neither scalar is an address or runtime capability.
            command = unsafe { policy.call(std::ptr::null(), command, reply) };
            if command == 0 {
                return true;
            }
        }
        false
    }

    fn retain_batch(&mut self) {
        for row in &mut self.rows {
            row.live = 1;
        }
    }

    // The old pass reads the three span words, visits no rows and returns
    // zero. Do not send a new row format to an old archive or cached body.
    fn dispositions(pass: crate::native::SlabFn) -> bool {
        let empty = [0u64; 3];
        // SAFETY: count zero describes three empty spans.
        unsafe { pass.call(std::ptr::null(), empty.as_ptr() as u64, 0) == 0x4359 }
    }

    // Retain host root/frontier facts across the call. Reuse the queue for
    // an independent certificate check, including duplicate incoming edges.
    fn classify_stock(&mut self, heap: &Heap, pass: crate::native::SlabFn, mut queue: Vec<u64>) {
        let seeds: Vec<u8> = self.rows.iter().map(|r| r.live as u8).collect();
        for (row, &o) in self.rows.iter_mut().zip(&self.objects) {
            row.live |= (u64::from(o.kind()) << 8)
                | (u64::from(o.is_pinned()) << 2)
                | (u64::from(o.is_xheap()) << 3)
                | (u64::from(Heap::cycle_closes(o)) << 4)
                | (u64::from(heap.release_pending(o)) << 5);
        }
        let graph = [
            self.rows.as_mut_ptr() as u64,
            self.edges.as_ptr() as u64,
            queue.as_mut_ptr() as u64,
        ];
        // SAFETY: discovery assigned all ranges and indices. Mark before
        // enqueue bounds the queue by its reserved capacity. No callback
        // or mutation of object storage intervenes in this stopped epoch.
        let kept = unsafe {
            pass.call(
                std::ptr::null(),
                graph.as_ptr() as u64,
                self.rows.len() as u64,
            )
        };
        queue.resize(self.rows.len(), 0);
        if !self.valid_partition(heap, &seeds, kept, &mut queue) {
            self.retain_batch();
            return;
        }
        #[cfg(debug_assertions)]
        {
            let mut reference = self.rows.clone();
            for ((row, &o), &seed) in reference.iter_mut().zip(&self.objects).zip(&seeds) {
                row.trial = i64::from(o.rc_count());
                row.live = u64::from(seed != 0 || !Heap::cycle_freeable(o));
            }
            Self::fallback(&mut reference, &self.edges);
            for (expected, actual) in reference.iter().zip(&self.rows) {
                assert_eq!(expected.live != 0, actual.retained());
            }
        }
        // Preserve the exact subset through the independent address sort
        // below. No callback or heap mutation occurs between these sorts.
        let mut cleanup: Vec<u64> = self
            .rows
            .iter()
            .zip(&self.objects)
            .filter_map(|(row, obj)| (row.live == CLEANUP).then_some(obj.addr()))
            .collect();
        cleanup.sort_unstable();
        self.cleanup = Some(cleanup);
    }

    fn valid_partition(&self, heap: &Heap, seeds: &[u8], kept: u64, incoming: &mut [u64]) -> bool {
        let mut retained = 0;
        for row in &self.rows {
            if row.retained() {
                retained += 1;
            } else if !matches!(row.live, 0 | CLEANUP) {
                return false;
            }
            for &child in &self.edges[row.first as usize..row.end as usize] {
                let i = child as usize;
                if row.retained() && !self.rows[i].retained() {
                    return false;
                }
                incoming[i] += 1;
            }
        }
        retained == kept
            && self.rows.iter().enumerate().all(|(i, row)| {
                if row.retained() {
                    return true;
                }
                let o = self.objects[i];
                seeds[i] == 0
                    && Heap::cycle_freeable(o)
                    && heap.slab.contains_slot(o.addr())
                    && u64::from(o.rc_count()) == incoming[i]
                    && (row.live == CLEANUP) == (Heap::cycle_closes(o) || heap.pending_drop(o))
            })
    }

    fn classify(&mut self, heap: &Heap, work: Vec<[u64; 2]>) {
        let strategy = heap
            .slab_code()
            .map(|code| code.strategy())
            .unwrap_or_default();
        let pass = strategy.cycle_pass.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::cycle_pass,
        ));
        let walk = strategy.cycle_walk.and_then(|policy| {
            // SAFETY: the installed entry is bounded and scalar-only.
            // Its first command depends on no graph or prior decisions.
            let first = unsafe { policy.call(std::ptr::null(), 0, 0) };
            (first != 0).then_some((policy, first))
        });
        // Discovery is finished. Reserve once before lending any pointer.
        // One word per vertex for the queue, plus two only for an active walk.
        debug_assert!(work.is_empty());
        let mut queue = work.into_flattened();
        queue.reserve_exact(if walk.is_some() {
            3 * self.rows.len()
        } else {
            self.rows.len()
        });
        let classify = matches!(walk, Some((_, ROOTS)));
        let keep = strategy.cycle_keep.filter(|keep| {
            // SAFETY: cycle_keep is a pure scalar predicate. Only the
            // stock entry can return the reserved word -1.
            unsafe { keep.call(std::ptr::null(), 0, 0) != u64::MAX }
        });
        if walk.is_none() && keep.is_none() && Self::dispositions(pass) {
            self.classify_stock(heap, pass, queue);
            return;
        }
        // Legacy archives and external classifiers require Boolean seeds.
        for (row, &o) in self.rows.iter_mut().zip(&self.objects) {
            row.live = u64::from(row.live != 0 || !Heap::cycle_freeable(o));
        }
        if classify && strategy.cycle_incoming.is_none() {
            self.retain_batch();
            return;
        }
        if let Some(incoming) = strategy.cycle_incoming
            && (classify || keep.is_some())
        {
            let span = [
                self.edges.as_ptr() as u64,
                self.edges.len() as u64,
                queue.as_mut_ptr() as u64,
            ];
            // SAFETY: each child index was assigned by insert. The
            // trusted prepass writes one incoming count per row.
            unsafe {
                let n = incoming.call(
                    std::ptr::null(),
                    span.as_ptr() as u64,
                    self.rows.len() as u64,
                );
                assert_eq!(n as usize, self.rows.len());
                queue.set_len(self.rows.len());
            }
            for (row, &n) in self.rows.iter_mut().zip(&queue) {
                // SAFETY: no graph addresses or context reach user code.
                // Only an exact match accounts for every owner internally.
                if (classify && row.trial as u64 != n)
                    || keep.is_some_and(|k| unsafe {
                        k.call(std::ptr::null(), row.trial as u64, n) != 0
                    })
                {
                    row.live = 1;
                }
            }
        }
        if let Some((policy, first)) = walk {
            let cursor = strategy
                .cycle_cursor
                .unwrap_or(crate::native::SlabFn::Native(
                    crate::native::bootstrap::cycle_cursor,
                ));
            if !self.walk(policy, cursor, first, &mut queue) {
                self.retain_batch();
                return;
            }
            if classify {
                if !self.accept_closed_set(&queue) {
                    self.retain_batch();
                }
                return;
            }
        }
        #[cfg(debug_assertions)]
        let mut reference = self.rows.clone();
        let graph = [
            self.rows.as_mut_ptr() as u64,
            self.edges.as_ptr() as u64,
            queue.as_mut_ptr() as u64,
        ];
        // SAFETY: all indices were assigned by insert. Each range covers
        // a slice of edges. Only the hook accesses the rows and queue for
        // the duration of this call. Mark-before-enqueue bounds the queue.
        let live = unsafe {
            pass.call(
                std::ptr::null(),
                graph.as_ptr() as u64,
                self.rows.len() as u64,
            )
        };
        debug_assert_eq!(
            live as usize,
            self.rows.iter().filter(|r| r.live != 0).count()
        );
        #[cfg(debug_assertions)]
        {
            Self::fallback(&mut reference, &self.edges);
            for (expected, actual) in reference.iter().zip(&self.rows) {
                assert_eq!((expected.trial, expected.live), (actual.trial, actual.live));
            }
        }
    }
}

impl Heap {
    /// A collection ran, the counting strategy's cycle pass or the
    /// tracing collector's mark and sweep: the next one waits until the
    /// live bytes grow by the growth factor. Coil computes the threshold
    /// ([`Self::next_threshold`]); the check each safepoint makes against it
    /// ([`Self::cycles_due`]) stays here.
    pub(crate) fn cycles_ran(&mut self) {
        self.counting.cycle_runs += 1;
        self.gc_next_threshold = self.next_threshold();
        // The `rc-check` build traces again after a little more allocation.
        #[cfg(feature = "rc-check")]
        if crate::memory::capabilities(self.memory).traces {
            self.gc_next_threshold = self.counts.alloc_bytes + super::super::RC_CHECK_TRACE_BYTES;
        }
    }

    /// The threshold after a collection: the live bytes times the growth
    /// factor (at least two), saturating, at least the threshold option, at
    /// most the byte cap (`mem_slab::next_threshold`, run from the runtime's
    /// build-time object, never from a program's strategy). Its inputs are
    /// plain words, the options as the program gave them (0: the default).
    pub(crate) fn next_threshold(&self) -> usize {
        let limits = [
            self.options.growth_factor,
            self.options.gc_threshold,
            self.byte_cap as u64,
            GC_GROWTH_FACTOR as u64,
            GC_NEXT_THRESHOLD as u64,
        ];
        // SAFETY: the hook only reads the five words of `limits`, which
        // outlives the call.
        let next = unsafe {
            crate::native::bootstrap::next_threshold(
                std::ptr::null(),
                self.counts.alloc_bytes as u64,
                limits.as_ptr() as u64,
            )
        };
        // At most the byte cap, so it fits a `usize` on every target.
        usize::try_from(next).unwrap_or(self.byte_cap)
    }

    /// Objects of class `type_id` can close a reference cycle (the
    /// compiler's finalizer registry, `CYCLIC_TYPE_FLAG`).
    pub fn register_cyclic_type(&mut self, type_id: u32) {
        let word = type_id as usize / 64;
        if self.counting.cyclic_types.len() <= word {
            self.counting.cyclic_types.resize(word + 1, 0);
        }
        self.counting.cyclic_types[word] |= 1 << (type_id % 64);
    }

    // Snapshot typed headers in bounded batches. Rust must use the
    // object's count accessor, which handles shared atomic counters.
    fn cycle_seeds(&self) -> impl Iterator<Item = Object> + '_ {
        let select = self
            .slab_code()
            .and_then(|code| code.strategy().cycle_seeds)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::cycle_seeds,
            ));
        let mut objects = self.objects();
        let mut batch = Vec::new();
        let mut rows = Vec::new();
        let mut selected = 0;
        let mut next = 0;
        std::iter::from_fn(move || {
            while next == selected {
                batch.clear();
                rows.clear();
                for obj in objects.by_ref() {
                    if let Object::Instance(gc) = obj {
                        batch.push(obj);
                        rows.push([gc.as_ref().type_id as u64, u64::from(obj.rc_count())]);
                        if batch.len() == 256 {
                            break;
                        }
                    }
                }
                if batch.is_empty() {
                    return None;
                }
                let bits = &self.counting.cyclic_types;
                let span = [
                    bits.as_ptr() as u64,
                    bits.len() as u64,
                    rows.as_mut_ptr() as u64,
                ];
                // SAFETY: one index per pair fits the scratch rows. The
                // hook bounds bitmap reads by the supplied word count.
                selected = unsafe {
                    select.call(std::ptr::null(), span.as_ptr() as u64, batch.len() as u64)
                } as usize;
                next = 0;
            }
            let index = rows.as_flattened()[next] as usize;
            next += 1;
            Some(batch[index])
        })
    }

    /// The objects `obj`'s counted words name, as a release decrements them.
    /// A generator suspended at a yield owns the words its frame's counted
    /// homes hold ([`ObjCoroutine::frame`]), which its close releases.
    #[cfg(debug_assertions)]
    pub(super) fn reference_children(&self, obj: Object, out: &mut Vec<Object>) {
        if let Some((homes, mask)) = Self::suspended_frame(obj) {
            for i in (0..64).filter(|i| mask & (1 << i) != 0) {
                // SAFETY: a suspended generator's frame stays where it
                // yielded until it is resumed or closed, which clears it.
                let w = unsafe { *(homes as *const u64).add(i) };
                if let Some(o) = self.rc_object(Value::from(w)) {
                    out.push(o);
                }
            }
            return;
        }
        struct Kids<'a>(&'a Heap, &'a mut Vec<Object>);
        impl SlotVisitor for Kids<'_> {
            fn word(&mut self, v: &Value, kind: u8) {
                // A pointer word names a live object or nothing, which a
                // range test and its header tell without a slot search.
                if let Some(o) = self.0.rc_object_of_kind(*v, kind) {
                    self.1.push(o);
                }
            }

            fn member(&mut self, m: &Member) {
                if let Member::Object(o) = m {
                    self.1.push(*o);
                }
            }
        }
        obj.visit_slots(self, &mut Kids(self, out));
    }

    /// The frame of generator `obj` suspended at a yield, when it is
    /// known: its homes and the counted ones.
    pub(super) fn suspended_frame(obj: Object) -> Option<(u64, u64)> {
        let Object::Coroutine(c) = obj else {
            return None;
        };
        let c = c.as_ref();
        (c.started && c.state == CoroState::Suspended && c.frame.0 != 0).then_some(c.frame)
    }

    /// Whether `obj` in a garbage cycle goes by its close, not a free: a
    /// generator suspended at a yield whose frame the pass saw. Closing
    /// it releases its frame's words, and the counts free the rest.
    pub(crate) fn cycle_closes(obj: Object) -> bool {
        Self::suspended_frame(obj).is_some()
    }

    /// Whether a cycle pass may free `obj` once nothing outside its cycle
    /// owns it, or close it ([`Self::cycle_closes`]). Another coroutine, a
    /// thread, a stream or a library is kept (with all it reaches), as is
    /// a pinned object and one another thread's heap may name.
    fn cycle_freeable(obj: Object) -> bool {
        (matches!(obj, Object::Instance(_) | Object::Enum(_) | Object::Array(_) | Object::Fn(_) | Object::String(_) | Object::Root(_) | Object::Weak(_))
            || Self::cycle_closes(obj))
            && !obj.is_pinned()
            // Other threads change its count as the pass reads it, and
            // may own it from their heaps: live.
            && !obj.is_xheap()
    }

    /// The garbage cycles of this heap: the objects only other garbage owns.
    /// `roots` are the objects the runtime holds without a count; they and
    /// what they reach are live. Empty unless counts are kept and live
    /// and no collection is under way.
    #[cfg(test)]
    pub(crate) fn cycle_garbage(&self, roots: &[Object]) -> Vec<Object> {
        self.cycle_batch(roots).garbage
    }

    pub(super) fn cycle_batch(&self, roots: &[Object]) -> CycleBatch {
        if !self.rc_counts_live() || self.counting.cyclic_types.is_empty() {
            return CycleBatch {
                garbage: Vec::new(),
                cleanup: None,
            };
        }
        let mut graph = Candidates::default();
        let (mut work, mut kids) = (Vec::new(), Vec::new());
        let mut boundary = Vec::new();
        // Keep the depth-first discovery order. A word naming the same
        // child twice contributes two edges, even when the child is known.
        for h in self.cycle_seeds() {
            let c = h.rc_count();
            if c == 0 || c == COUNT_IMMORTAL || graph.index.contains_key(&h.addr()) {
                continue;
            }
            work.push([graph.insert(h, i64::from(c)) as u64, 0]);
            while let Some([index, depth]) = work.pop() {
                let i = index as usize;
                let o = graph.objects[i];
                let frontier = self.options.max_depth != 0 && depth >= self.options.max_depth;
                graph.rows[i].live = u64::from(frontier) << 1;
                if frontier {
                    // Its outgoing counts stay intact. Retain the targets
                    // explicitly too, including those discovered later.
                    boundary.push(o);
                    continue;
                }
                kids.clear();
                self.rc_children(o, &mut kids);
                graph.rows[i].first = graph.edges.len() as u64;
                for &k in &kids {
                    let c = k.rc_count();
                    if c == COUNT_IMMORTAL {
                        continue;
                    }
                    let child = match graph.index.get(&k.addr()) {
                        Some(&idx) => idx,
                        None => {
                            let idx = graph.insert(k, i64::from(c));
                            work.push([idx as u64, depth + 1]);
                            idx
                        }
                    };
                    graph.edges.push(child as u64);
                }
                graph.rows[i].end = graph.edges.len() as u64;
            }
        }
        if graph.rows.is_empty() {
            return CycleBatch {
                garbage: Vec::new(),
                cleanup: None,
            };
        }
        // Uncounted roots can sit outside the candidate set. Seed their
        // immediate candidate children, just as for a truncated walk.
        for &o in roots {
            if let Some(&i) = graph.index.get(&o.addr()) {
                graph.rows[i].live |= 1;
            } else {
                boundary.push(o);
            }
        }
        for o in boundary {
            kids.clear();
            self.rc_children(o, &mut kids);
            for k in &kids {
                if let Some(&j) = graph.index.get(&k.addr()) {
                    graph.rows[j].live |= 1;
                }
            }
        }
        // Classification needs only dense indices. Release discovery-only
        // storage before growing the scratch buffer or cloning debug rows.
        drop(kids);
        graph.index = HashMap::new();
        graph.classify(self, work);
        let mut garbage: Vec<Object> = graph
            .objects
            .into_iter()
            .zip(graph.rows)
            .filter_map(|(o, row)| (!row.retained()).then_some(o))
            .collect();
        garbage.sort_unstable_by_key(|o| o.addr());
        CycleBatch {
            garbage,
            cleanup: graph.cleanup,
        }
    }

    /// Free `garbage` ([`Self::cycle_batch`]): the words its objects hold
    /// on objects outside it are released, then they go. Returns how many
    /// objects that freed, cascades included.
    pub(crate) fn free_cycles(&mut self, garbage: &[Object]) -> usize {
        if garbage.is_empty() || !self.rc_frees() {
            return 0;
        }
        self.reclaim_batch(garbage, ReclaimMode::Counting)
    }

    /// Release edges before destroying any member of a dead set. Cycle
    /// lists are sorted by address. Under tracing an edge to a traced
    /// object never owns a count, irrespective of its reachability.
    pub(in crate::memory) fn reclaim_batch(
        &mut self,
        garbage: &[Object],
        mode: ReclaimMode,
    ) -> usize {
        let (tracing, counted) = match mode {
            ReclaimMode::Counting => (false, true),
            ReclaimMode::Tracing {
                has_counted_objects,
            } => (true, has_counted_objects),
        };
        debug_assert!(garbage.iter().all(|obj| obj.is_traced() == tracing));
        let dead: Vec<u64> = if tracing {
            Vec::new()
        } else {
            garbage.iter().map(Object::addr).collect()
        };
        debug_assert!(dead.windows(2).all(|p| p[0] < p[1]));
        let select = self
            .slab_code()
            .and_then(|code| code.strategy().release_edges)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::release_edges,
            ));
        let (mut kids, mut zero, mut edges) = (Vec::new(), Vec::new(), Vec::new());
        for &o in garbage.iter().filter(|_| counted) {
            kids.clear();
            self.rc_children(o, &mut kids);
            if kids.is_empty() {
                continue;
            }
            edges.clear();
            edges.extend(
                kids.iter()
                    .map(|k| k.addr() | u64::from(tracing && k.is_traced())),
            );
            let span = [
                dead.as_ptr() as u64,
                dead.len() as u64,
                edges.as_mut_ptr() as u64,
            ];
            // SAFETY: the hook compacts indices within the edge buffer.
            let n =
                unsafe { select.call(std::ptr::null(), span.as_ptr() as u64, edges.len() as u64) };
            #[cfg(debug_assertions)]
            assert!(
                edges[..n as usize]
                    .iter()
                    .copied()
                    .eq(kids.iter().enumerate().filter_map(|(i, k)| {
                        let outside = if tracing {
                            !k.is_traced()
                        } else {
                            dead.binary_search(&k.addr()).is_err()
                        };
                        outside.then_some(i as u64)
                    }))
            );
            for &i in &edges[..n as usize] {
                let k = kids[i as usize];
                if self.rc_dec_obj(k) {
                    zero.push(k);
                }
            }
        }
        for &o in garbage {
            o.rc_set_count(0);
            // SAFETY: only other garbage names these slots and no further
            // walk can dereference them.
            unsafe { self.rc_free(o) };
        }
        let mut n = garbage.len();
        for k in zero {
            n += self.rc_release(k);
        }
        n
    }
}

#[cfg(test)]
mod classification_tests {
    use super::{Candidates, Row};

    #[test]
    fn closed_set_requires_seeds_and_every_descendant() {
        // A live start reaches a second object twice. A disconnected
        // self-cycle is optional. No physical object access is needed.
        let mut graph = Candidates {
            rows: vec![
                Row {
                    trial: 1,
                    first: 0,
                    end: 2,
                    live: 1,
                },
                Row {
                    trial: 2,
                    first: 2,
                    end: 2,
                    live: 0,
                },
                Row {
                    trial: 1,
                    first: 2,
                    end: 3,
                    live: 0,
                },
            ],
            edges: vec![1, 1, 2],
            ..Candidates::default()
        };
        let done = u64::MAX;
        assert!(!graph.accept_closed_set(&[0, done, 0]));
        assert!(!graph.accept_closed_set(&[done, 0, 0]));
        assert!(!graph.accept_closed_set(&[done, done, 1]));
        assert_eq!(graph.rows[1].live, 0);
        assert!(graph.accept_closed_set(&[done, done, 0]));
        assert_eq!(graph.rows[1].live, 1);
        assert_eq!(graph.rows[2].live, 0);
        assert!(graph.accept_closed_set(&[done, done, done]));
        assert_eq!(graph.rows[2].live, 1);
    }

    #[test]
    fn stock_disposition_protects_published_pinned_and_rooted_graphs() {
        use super::*;
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        heap.publish_for_threads();
        heap.register_cyclic_type(5);
        let index = common::type_kinds_index(5);
        let mut kinds: Vec<Box<[u8]>> = vec![Box::new([]); index + 1];
        kinds[index] = Box::new([common::WORD_POINTER]);
        heap.set_class_word_kinds(std::sync::Arc::new(kinds));
        let (a, first) = heap.alloc(
            ObjInstance::with_slots(5, vec![Value::default()]),
            Object::Instance,
        );
        let (b, _) = heap.alloc(
            ObjInstance::with_slots(5, vec![Value::from(a.addr())]),
            Object::Instance,
        );
        first.payload_mut().set_slot(0, Value::from(b.addr()));
        b.rc_inc();
        let pass = crate::native::SlabFn::Native(crate::native::bootstrap::cycle_pass);
        assert!(Candidates::dispositions(pass));
        assert!(heap.cycle_batch(&[a]).garbage.is_empty());
        a.set_pinned(true);
        assert!(heap.cycle_batch(&[]).garbage.is_empty());
        a.set_pinned(false);
        a.set_xheap();
        heap.xlive_add(1);
        assert!(heap.cycle_batch(&[]).garbage.is_empty());
        a.clear_xheap();
        heap.slab.xlive_sub();
        let batch = heap.cycle_batch(&[]);
        assert_eq!(batch.cleanup.as_deref(), Some(&[][..]));
        assert_eq!(batch.garbage.len(), 2);
        heap.register_finalizer_type(5);
        let pending = heap.cycle_batch(&[]);
        let mut selected = [a.addr(), b.addr()];
        selected.sort_unstable();
        assert_eq!(pending.cleanup.as_deref(), Some(selected.as_slice()));
        assert_eq!(pending.garbage.len(), 2);
        assert!(a.claim_finalizer());
        let one = heap.cycle_batch(&[]);
        assert_eq!(one.garbage.len(), 2);
        assert_eq!(one.cleanup.as_deref(), Some(&[b.addr()][..]));
        assert!(b.claim_finalizer());
        let after = heap.cycle_batch(&[]);
        assert_eq!(after.cleanup.as_deref(), Some(&[][..]));
        assert_eq!(heap.free_cycles(&after.garbage), 2);
    }

    #[test]
    fn stock_partition_checks_all_owners_before_release() {
        use super::*;
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (obj, _) = heap.alloc(ObjInstance::with_slots(7, vec![]), Object::Instance);
        obj.rc_inc();
        let mut graph = Candidates::default();
        graph.insert(obj, 1);
        // This frame owns the only count, so the proposal cannot release it.
        assert!(!graph.valid_partition(&heap, &[0], 0, &mut [0]));
        graph.rows[0].live = 1;
        assert!(graph.valid_partition(&heap, &[1], 1, &mut [0]));
        graph.rows[0].live = 3;
        assert!(!graph.valid_partition(&heap, &[0], 0, &mut [0]));
        assert_eq!(obj.rc_count(), 1);
        assert_eq!(heap.rc_drop(Value::from(obj.addr())), 1);
    }
}

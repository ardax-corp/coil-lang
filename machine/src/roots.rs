//! Root snapshots (docs/internals/memory.md, "Root snapshots"): the
//! trusted side captures every precise root source into a bounded table
//! and validates each word to an opaque object id; Coil
//! (`mem::slab::root_set`) classifies, merges and deduplicates the records.
//! No address crosses that boundary, and an incomplete snapshot keeps
//! every object.
//!
//! Counting and MarkSweep both use the validated explicit roots. A
//! partial reply skips reclamation. MarkSweep scans stack words separately.
//! [`crate::collect::for_each_root`] is the oracle: when parity checking is
//! on (debug builds, `COIL_ROOT_PARITY=1`, or `=report` for a line on
//! stderr per check) the two root sets are compared and a difference
//! panics.

use std::cell::Cell;
use std::sync::OnceLock;

use crate::collect::{GcHost, HostRoot};
use crate::memory::{AddrHashBuilder, Heap, Object, RootKind};

type HashMap<K, V> = std::collections::HashMap<K, V, AddrHashBuilder>;

/// A root source: the low byte of a record's tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Source {
    /// What the engine holds itself (running generators, waiting tasks'
    /// arguments); the detail byte is its [`RootKind`].
    Host = 1,
    /// A static slot; the detail byte is its compile-time word kind.
    Static = 2,
    /// A scheduled task's coroutine, or one it waits inside.
    Task = 3,
    /// A library `dload` keeps, keyed by address.
    Library = 4,
    /// An in-flight FFI argument, or an object a cleanup batch holds while
    /// its callback runs.
    FfiArg = 5,
    /// Released at count zero, its `drop` still to run.
    Due = 6,
}

const SOURCES: [Source; 6] = [Source::Host, Source::Static, Source::Task, Source::Library, Source::FfiArg, Source::Due];

/// The id of a word that names no object of this heap.
const MISS: u64 = u64::MAX;

/// Kind bits in `mem::slab::root_set`'s output.
const PRECISE: u8 = 1;
const AMBIGUOUS: u8 = 2;
const PINNED: u8 = 4;

fn kind_bit(kind: RootKind) -> u8 {
    match kind {
        RootKind::Precise => PRECISE,
        RootKind::Ambiguous => AMBIGUOUS,
        RootKind::Pinned => PINNED,
    }
}

/// Records a snapshot holds by default before it is cut short
/// (`COIL_ROOT_SNAPSHOT_MAX` for tests).
const DEFAULT_LIMIT: usize = 1 << 20;

/// A contiguous runtime-owned span. Only statics have a parallel kind
/// table. Absent entries retain the archive's unknown-word semantics.
pub(crate) fn value_roots(words: &[common::Value], kinds: &[u8], mut visit: impl FnMut(u64, u8)) {
    #[cfg(coil_linked_lifetime)]
    if crate::native::linked_lifetime() {
        return crate::lifetime::capture(words, kinds, visit);
    }
    for (i, v) in words.iter().enumerate() {
        visit(v.heap_addr(), kinds.get(i).copied().unwrap_or(common::WORD_UNKNOWN));
    }
}

/// A snapshot's tables. A thread keeps the last ones between
/// collections ([`SPARE`]), so a pass does not allocate them again.
#[derive(Default)]
struct Buffers {
    records: Vec<[u64; 2]>,
    objects: Vec<Object>,
    index: HashMap<u64, u64>,
    /// `mem::slab::root_set`'s scratch and output, one word per object.
    masks: Vec<u64>,
    out: Vec<u64>,
}

/// Past this many records a snapshot's tables are freed, not kept.
const KEEP: usize = 4096;

thread_local! {
    static SPARE: Cell<Option<Buffers>> = const { Cell::new(None) };
}

/// The host's half: every root word of one stopped safepoint, each
/// resolved to an opaque id (an index into `objects`) or [`MISS`].
pub(crate) struct RootSnapshot {
    records: Vec<[u64; 2]>,
    objects: Vec<Object>,
    index: HashMap<u64, u64>,
    masks: Vec<u64>,
    out: Vec<u64>,
    limit: usize,
    complete: bool,
    per_source: [usize; SOURCES.len()],
}

impl RootSnapshot {
    fn new(limit: usize) -> Self {
        // A nested collection (or a thread's first) finds none and allocates.
        let Buffers { mut records, mut objects, mut index, mut masks, mut out } =
            SPARE.try_with(Cell::take).ok().flatten().unwrap_or_default();
        records.clear();
        objects.clear();
        index.clear();
        masks.clear();
        out.clear();
        Self { records, objects, index, masks, out, limit, complete: true, per_source: [0; SOURCES.len()] }
    }

    /// Validate `word` against `heap` and record it. A null word names
    /// nothing and is not recorded. Past the limit the snapshot is
    /// incomplete and records nothing more.
    fn push(&mut self, heap: &Heap, source: Source, detail: u8, word: u64) {
        if word & !1 == 0 {
            return;
        }
        if self.records.len() == self.limit {
            self.complete = false;
            return;
        }
        // Keep scalar records for Coil's accounting, but never assign
        // them an object id, even if the bits coincide with a live slot.
        // Every assigned id must then occur in the reply.
        let object = if source == Source::Static && detail == common::WORD_SCALAR {
            None
        } else {
            heap.find_object_by_addr(word)
        };
        let id = match object {
            Some(o) => *self.index.entry(o.addr()).or_insert_with(|| {
                self.objects.push(o);
                self.objects.len() as u64 - 1
            }),
            None => MISS,
        };
        self.per_source[source as usize - 1] += 1;
        self.records.push([source as u64 | u64::from(detail) << 8, id]);
    }

    /// Capture every root source of `h` (the same ones
    /// [`crate::collect::for_each_root`] walks), at most `limit` records.
    pub(crate) fn capture<H: GcHost + ?Sized>(h: &H, limit: usize) -> Self {
        let rt = h.rt();
        let heap = &rt.heap;
        let mut s = Self::new(limit);
        let mut add = |HostRoot(addr, kind)| s.push(heap, Source::Host, kind as u8, addr);
        h.host_roots(&mut add);
        #[cfg(coil_linked_lifetime)]
        if !h.published_roots(false, &mut add) {
            s.complete = false;
            return s;
        }
        let kinds = crate::collect::STATIC_KINDS.with_borrow(std::sync::Arc::clone);
        value_roots(&rt.statics, &kinds, |addr, kind| s.push(heap, Source::Static, kind, addr));
        if let Some(sched) = &rt.sched {
            for rec in sched.tasks.values() {
                let inner = rec.inner.iter().map(|(c, _, _)| *c);
                for coro in rec.coro.into_iter().chain(inner) {
                    s.push(heap, Source::Task, 0, coro.as_ptr() as u64);
                }
            }
        }
        for &addr in rt.ffi.userland_libraries.keys() {
            s.push(heap, Source::Library, 0, addr);
        }
        value_roots(&rt.ffi_arg_roots, &[], |addr, _| s.push(heap, Source::FfiArg, 0, addr));
        for &addr in &heap.counting.due {
            s.push(heap, Source::Due, 0, addr);
        }
        s
    }

    /// The object behind an id [`enumerate`] returned.
    pub(crate) fn object(&self, id: u64) -> Object {
        self.objects[id as usize]
    }
}

impl Drop for RootSnapshot {
    /// Hand the tables back for the thread's next snapshot, unless they
    /// grew past [`KEEP`]. They name no object once they are reused: each
    /// snapshot clears them first.
    fn drop(&mut self) {
        if self.records.capacity() > KEEP || self.objects.capacity() > KEEP {
            return;
        }
        use std::mem::take;
        let buffers = Buffers {
            records: take(&mut self.records),
            objects: take(&mut self.objects),
            index: take(&mut self.index),
            masks: take(&mut self.masks),
            out: take(&mut self.out),
        };
        let _ = SPARE.try_with(|spare| spare.set(Some(buffers)));
    }
}

/// Why a snapshot's enumeration keeps every object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetainAll {
    /// The snapshot passed its limit.
    Incomplete,
    /// The Coil entry rejected a record, or returned what the host could
    /// not validate.
    Protocol,
}

/// What `mem::slab::root_set` made of a snapshot.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RootSet {
    /// Each root once, first-seen order: its id and kind bits.
    pub(crate) roots: Vec<(u64, u8)>,
    pub(crate) accepted: u64,
    pub(crate) unresolved: u64,
    pub(crate) scalars: u64,
}

/// Enumerate `snap` with the build-time Coil entry (no program or archive
/// supplies it), and validate its answer: every id in range, once, with
/// known kind bits.
pub(crate) fn enumerate(snap: &mut RootSnapshot) -> Result<RootSet, RetainAll> {
    let select = crate::native::SlabFn::Native(crate::native::bootstrap::root_set);
    let v = snap.objects.len();
    snap.masks.clear();
    snap.masks.resize(v, 0);
    snap.out.clear();
    snap.out.resize(v, 0);
    let (masks, out) = (&mut snap.masks, &mut snap.out);
    let mut span = [
        snap.records.as_ptr() as u64, v as u64, masks.as_mut_ptr() as u64, out.as_mut_ptr() as u64,
        u64::from(snap.complete), 0, 0, 0,
    ];
    // SAFETY: the records are two words each, `count` of them; the mask
    // and output buffers hold one word per object id, and every distinct
    // id is written to the output once. The span is private to this call.
    let n = unsafe { select.call(std::ptr::null(), span.as_mut_ptr() as u64, snap.records.len() as u64) };
    validate(snap.complete, n, out, masks, [span[5], span[6], span[7]])
}

fn validate(complete: bool, n: u64, out: &[u64], masks: &[u64], [accepted, unresolved, scalars]: [u64; 3]) -> Result<RootSet, RetainAll> {
    if !complete {
        return Err(if n == (-2i64) as u64 { RetainAll::Incomplete } else { RetainAll::Protocol });
    }
    // Both sides use first-seen order. Equality at full word width
    // checks completeness and uniqueness even on 32-bit WASI.
    if n != masks.len() as u64 || out.len() != masks.len() {
        return Err(RetainAll::Protocol);
    }
    let mut roots = Vec::with_capacity(out.len());
    for (i, (&word, &mask)) in out.iter().zip(masks).enumerate() {
        let id = i as u64;
        if word >> 3 != id || mask == 0 || word & 7 != mask {
            return Err(RetainAll::Protocol);
        }
        roots.push((id, mask as u8));
    }
    Ok(RootSet { roots, accepted, unresolved, scalars })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Off,
    Check,
    Report,
}

pub(crate) fn reporting() -> bool {
    mode() == Mode::Report
}

/// Parity is checked or reported (`COIL_ROOT_PARITY`, not `0`).
pub(crate) fn comparing() -> bool {
    mode() != Mode::Off
}

fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("COIL_ROOT_PARITY").as_deref() {
        Ok("report") => Mode::Report,
        Ok("0") => Mode::Off,
        Ok(_) => Mode::Check,
        Err(_) if cfg!(debug_assertions) => Mode::Check,
        Err(_) => Mode::Off,
    })
}

pub(crate) fn report_parked(frames: usize, words: usize) {
    if mode() == Mode::Report {
        eprintln!("coil roots: gc parked-mir frames={frames} words={words}");
    }
}

/// A trace stopped before the dense snapshot, so parity was not checked.
pub(crate) fn report_unavailable(source: &str) {
    if mode() == Mode::Report {
        eprintln!("coil roots: gc incomplete source={source} retain-all");
    }
}

pub(crate) fn limit() -> usize {
    static LIMIT: OnceLock<usize> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        std::env::var("COIL_ROOT_SNAPSHOT_MAX").ok().and_then(|s| s.parse().ok()).unwrap_or(DEFAULT_LIMIT)
    })
}

/// Explicit trace roots use canonical addresses for discover_roots.
/// Conservative stack words still go through its interior lookup.
pub(crate) fn trace_roots<H: GcHost + ?Sized>(h: &H) -> Option<Vec<u64>> {
    snapshot_roots(h, |o| o.addr())
}

/// The roots of one pass of the counting cycle collector, from a snapshot
/// of this safepoint: each root object once. `None` keeps every object for
/// the pass: the snapshot passed its limit, or (in a release build without
/// parity checking; otherwise a panic) the entry broke its protocol.
pub(crate) fn cycle_roots<H: GcHost + ?Sized>(h: &H) -> Option<Vec<Object>> {
    snapshot_roots(h, |o| o)
}

// Project only after validating the entire dense reply. Never repair
// a partial selection with the parity oracle.
fn snapshot_roots<H: GcHost + ?Sized, T>(h: &H, project: impl Fn(Object) -> T) -> Option<Vec<T>> {
    let mut snap = RootSnapshot::capture(h, limit());
    let set = enumerate(&mut snap);
    let mode = mode();
    if mode != Mode::Off {
        verify(h, mode, &snap, &set);
    } else if matches!(set, Err(RetainAll::Protocol)) && cfg!(debug_assertions) {
        protocol_broken(&snap);
    }
    let set = set.ok()?;
    Some(set.roots.iter().map(|&(id, _)| project(snap.object(id))).collect())
}

/// The trusted entry refused or garbled a snapshot: a runtime bug.
fn protocol_broken(snap: &RootSnapshot) -> ! {
    panic!("coil roots: the root set entry broke its protocol on a {} snapshot", if snap.complete { "complete" } else { "incomplete" })
}

/// Check `set` against the oracle ([`crate::collect::for_each_root`]) and
/// print the report line.
fn verify<H: GcHost + ?Sized>(h: &H, mode: Mode, snap: &RootSnapshot, set: &Result<RootSet, RetainAll>) {
    let line = match set {
        Ok(set) => {
            check(h, snap, set);
            format!("roots={} accepted={} unresolved={} scalars={} parity=ok", set.roots.len(), set.accepted, set.unresolved, set.scalars)
        }
        Err(RetainAll::Incomplete) => "retain-all".to_string(),
        Err(RetainAll::Protocol) => protocol_broken(snap),
    };
    if mode == Mode::Report {
        let counts: Vec<String> = SOURCES.iter().zip(snap.per_source).map(|(s, n)| format!("{}={n}", format!("{s:?}").to_lowercase())).collect();
        eprintln!(
            "coil roots: {} {} source=snapshot {} {line}",
            h.rt().heap.memory().name(),
            if snap.complete { "complete" } else { "incomplete" },
            counts.join(" "),
        );
    }
}

/// The oracle's root set, as ids of `snap` with the kinds each was
/// reported under, must equal the snapshot's.
fn check<H: GcHost + ?Sized>(h: &H, snap: &RootSnapshot, set: &RootSet) {
    let heap = &h.rt().heap;
    let mut old: HashMap<u64, u8> = HashMap::default();
    let mut outside = Vec::new();
    crate::collect::for_each_root(h, &mut |addr, kind| {
        // The consumers resolve each root the same way and skip what names
        // no object.
        let Some(o) = heap.find_object_by_addr(addr) else { return };
        match snap.index.get(&o.addr()) {
            Some(&id) => *old.entry(id).or_default() |= kind_bit(kind),
            None => outside.push(o.addr()),
        }
    });
    let new: HashMap<u64, u8> = set.roots.iter().copied().collect();
    if outside.is_empty() && old == new {
        return;
    }
    let mut missing: Vec<_> = old.iter().filter(|(id, m)| new.get(id) != Some(m)).map(|(&id, &m)| (snap.object(id).addr(), m, new.get(&id).copied())).collect();
    let mut extra: Vec<_> = new.iter().filter(|(id, _)| !old.contains_key(id)).map(|(&id, &m)| (snap.object(id).addr(), m)).collect();
    missing.sort_unstable();
    extra.sort_unstable();
    panic!(
        "coil roots: parity broken: oracle roots outside the snapshot {outside:#x?}; oracle (addr, kinds, snapshot kinds) {missing:#x?}; snapshot only (addr, kinds) {extra:#x?}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(records: &[[u64; 2]], objects: usize, complete: bool) -> (i64, Vec<u64>, [u64; 3]) {
        let mut masks = vec![0u64; objects];
        let mut out = vec![0u64; objects];
        let mut span = [records.as_ptr() as u64, objects as u64, masks.as_mut_ptr() as u64, out.as_mut_ptr() as u64, u64::from(complete), 0, 0, 0];
        // SAFETY: as in `enumerate`.
        let n = unsafe { crate::native::bootstrap::root_set(std::ptr::null(), span.as_mut_ptr() as u64, records.len() as u64) } as i64;
        out.truncate(n.max(0) as usize);
        (n, out, [span[5], span[6], span[7]])
    }

    fn tag(source: Source, detail: u8) -> u64 {
        source as u64 | u64::from(detail) << 8
    }

    #[test]
    fn root_set_merges_kinds_and_skips_what_names_nothing() {
        let records = [
            [tag(Source::Static, common::WORD_POINTER), 0],
            [tag(Source::Static, common::WORD_SCALAR), 1],
            [tag(Source::Static, common::WORD_UNKNOWN), 1],
            [tag(Source::Host, RootKind::Ambiguous as u8), 0],
            [tag(Source::FfiArg, 0), MISS],
            [tag(Source::Library, 0), 2],
            [tag(Source::Task, 0), 3],
            [tag(Source::Due, 0), 3],
            [tag(Source::Static, common::WORD_F32), 4],
        ];
        let (n, out, stats) = run(&records, 6, true);
        assert_eq!(n, 5);
        let root = |id: u64, kinds: u64| id << 3 | kinds;
        assert_eq!(out, [root(0, 3), root(1, 2), root(2, 4), root(3, 3), root(4, 2)]);
        assert_eq!(stats, [7, 1, 1]);
    }

    #[test]
    fn root_set_keeps_everything_for_an_incomplete_snapshot() {
        let (n, out, _) = run(&[[tag(Source::Task, 0), 0]], 1, false);
        assert_eq!((n, out.len()), (-2, 0));
    }

    #[test]
    fn root_set_rejects_unknown_sources_and_kinds() {
        for bad in [0, 7, tag(Source::Host, 3), 1 << 16 | 1] {
            assert_eq!(run(&[[bad, 0]], 1, true).0, -1, "{bad:#x}");
        }
    }

    #[test]
    fn scalar_statics_do_not_reserve_ids_and_the_limit_is_inclusive() {
        let mut heap = Heap::default();
        let a = heap.alloc_string("first".into()).as_ptr() as u64;
        let b = heap.alloc_string("second".into()).as_ptr() as u64;
        let mut snap = RootSnapshot::new(4);
        snap.push(&heap, Source::Static, common::WORD_SCALAR, a);
        snap.push(&heap, Source::Library, 0, b);
        snap.push(&heap, Source::Due, 0, a);
        snap.push(&heap, Source::Task, 0, a);
        let set = enumerate(&mut snap).unwrap();
        assert_eq!(set.roots, [(0, PINNED), (1, AMBIGUOUS | PRECISE)]);
        assert_eq!(snap.object(0).addr(), b);
        assert_eq!(snap.object(1).addr(), a);
        assert_eq!(set.scalars, 1);
        snap.push(&heap, Source::Task, 0, b);
        assert_eq!(enumerate(&mut snap), Err(RetainAll::Incomplete));
    }

    #[test]
    fn only_a_complete_root_reply_can_drive_collection() {
        let masks = [PRECISE as u64, PINNED as u64];
        let out = [1, 1 << 3 | 4];
        let check = |n, words: &[u64]| validate(true, n, words, &masks, [2, 0, 0]);
        assert_eq!(check(2, &out).unwrap().roots, [(0, PRECISE), (1, PINNED)]);
        assert_eq!(check(1, &out), Err(RetainAll::Protocol));
        assert_eq!(check(2, &[1, 1]), Err(RetainAll::Protocol));
        assert_eq!(check(2, &[1, 1 << 3 | 2]), Err(RetainAll::Protocol));
    }

    #[test]
    fn an_empty_snapshot_has_no_roots() {
        assert_eq!(run(&[], 0, true).0, 0);
    }
}

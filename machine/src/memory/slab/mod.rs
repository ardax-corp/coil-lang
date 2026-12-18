//! Mapped size-class slab for `GcData` headers.
//!
//! Chunks stay mapped after sweep; freed slots are poisoned (`kind = 0`) and
//! returned to a free list. Lookup is chunk range + slot origin, not a live
//! HashSet. See `docs/internals/heap-identity.md`.

use std::alloc::Layout;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

const CHUNK: usize = 64 * 1024;
/// Entries of [`Slab::chunk_for`]'s recent-chunk cache.
const RECENT: usize = 4096;

/// A chunk's record in its slab's table, which a strategy written in Coil
/// reads (`common::memory_layout`'s `CHUNK_*`): a nursery class's used and
/// spare chunks are lists linked through their records
/// ([`Bump::used`], [`Bump::spare`]; `docs/internals/memory-in-coil.md`,
/// step 9a). Records never move.
#[repr(C)]
struct Chunk {
    ptr: *mut u8,
    #[cfg(target_pointer_width = "32")]
    ptr_high: u32,
    /// The record of the next chunk of the nursery list this one is on
    /// (its address), `0` at the end. Only the owning slab writes it.
    link: AtomicU64,
    /// Its index in the table ([`ChunkTable::push`] sets it).
    index: u64,
    meta: PageMeta,
}

impl Chunk {
    fn new(ptr: *mut u8, meta: PageMeta) -> Self {
        Self {
            ptr,
            #[cfg(target_pointer_width = "32")]
            ptr_high: 0,
            link: AtomicU64::new(0),
            index: 0,
            meta,
        }
    }
}

/// Byte offsets in a chunk record of the chunk's address, its list link,
/// its first slot and the end of its last slot (`u32`s, from the chunk's
/// start), for the layout entries (`machine::layout_value`).
pub(crate) const CHUNK_PTR_OFFSET: usize = std::mem::offset_of!(Chunk, ptr);
pub(crate) const CHUNK_LINK_OFFSET: usize = std::mem::offset_of!(Chunk, link);
pub(crate) const CHUNK_FIRST_OFFSET: usize =
    std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, first_off);
pub(crate) const CHUNK_END_OFFSET: usize =
    std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, slots_end);

#[repr(C)]
struct PageMeta {
    slot_size: u32,
    slot_align: u32,
    first_off: u32,
    /// Offset from the chunk's start of the end of its last whole slot.
    slots_end: u32,
    /// `ceil(2^64 / slot_size)`: an offset `n` is a multiple of the slot
    /// size iff `n * slot_magic <= slot_magic - 1` (wrapping), a multiply
    /// where `%` divides on every heap-pointer probe.
    slot_magic: u64,
}

impl PageMeta {
    fn new(slot_size: u32, slot_align: u32, first_off: u32) -> Self {
        let slots = (CHUNK as u32).saturating_sub(first_off) / slot_size;
        Self {
            slot_size,
            slot_align,
            first_off,
            slots_end: first_off + slots * slot_size,
            slot_magic: (u64::MAX / u64::from(slot_size)).wrapping_add(1),
        }
    }

    /// Whether `rel` (an offset from the first slot) starts a slot.
    fn is_slot_offset(&self, rel: u32) -> bool {
        u64::from(rel).wrapping_mul(self.slot_magic) <= self.slot_magic.wrapping_sub(1)
    }
}

/// Small 8-aligned slot sizes with a direct class index
/// ([`OldSpace::small`]): up to `8 * SMALL_CLASSES` bytes.
const SMALL_CLASSES: usize = 64;

const SEGS: usize = 32;
const SEG0: usize = 64;

// The slab ABI uses eight-byte cells even when a wasm pointer fits
// in four bytes. The interpreter and native code use the same offsets.
#[repr(transparent)]
struct TablePtr<T>(AtomicU64, std::marker::PhantomData<*mut T>);

impl<T> TablePtr<T> {
    const fn empty() -> Self {
        Self(AtomicU64::new(0), std::marker::PhantomData)
    }

    fn load(&self, order: Ordering) -> *mut T {
        self.0.load(order) as *mut T
    }

    fn store(&self, ptr: *mut T, order: Ordering) {
        self.0.store(ptr as u64, order);
    }
}

/// Bits of a 64 KiB bucket key (`addr >> 16`) resolved by each directory level.
const DIR_BITS: u32 = 16;
const DIR_LEN: usize = 1 << DIR_BITS;
type DirLeaf = [AtomicU64; DIR_LEN];

/// `addr >> 16` → up to two chunk indices (+1; 0 = empty), in two lazily
/// allocated levels. A 64 KiB chunk straddles at most two buckets, so one
/// `u64` per bucket holds every candidate. Zeroed allocations keep untouched
/// pages non-resident. Lookups are two loads instead of a scan of every
/// chunk. Published after the chunk table entry, so concurrent readers
/// (shared-heap workers) only see indices that `ChunkTable::get` resolves.
struct ChunkDir {
    root: TablePtr<[TablePtr<DirLeaf>; DIR_LEN]>,
    /// Allocated leaves and their root slots, for `Drop` (writer-only;
    /// readers never touch it).
    leaves: std::cell::UnsafeCell<Vec<(usize, *mut DirLeaf)>>,
}

impl ChunkDir {
    const fn new() -> Self {
        Self {
            root: TablePtr::empty(),
            leaves: std::cell::UnsafeCell::new(Vec::new()),
        }
    }

    /// A zeroed level: one a dropped heap gave back ([`reuse`]), else
    /// mapped as a chunk is (fresh pages, resident once touched). Through
    /// the allocator, a heap made after another was dropped (a job's, B2.4)
    /// would get the freed block back and pay to zero all of it.
    fn zeroed<T>(stock: Option<SlabFn>) -> *mut T {
        const { assert!(std::mem::size_of::<T>() <= reuse::LEVEL) };
        reuse::take(reuse::Kind::Level, stock)
            .unwrap_or_else(|| map_chunk(reuse::LEVEL))
            .cast()
    }

    // Teardown can outlive the program. Use the embedded Coil operation
    // when the owning program no longer has a table of entries.
    fn unlink(&self, start: u64, tag: u64, hook: Option<SlabFn>) {
        let root = self.root.load(Ordering::Acquire);
        if root.is_null() {
            return;
        }
        let args = [start, tag];
        let unlink = hook.unwrap_or(SlabFn::Native(crate::native::bootstrap::unlink_chunk));
        // SAFETY: the single writer owns the directory. All published
        // leaves stay mapped until recycle and bucket updates are atomic.
        unsafe { unlink.call(std::ptr::null(), root as u64, args.as_ptr() as u64) };
    }

    fn recycle(&mut self, stock: Option<SlabFn>) {
        let root = self.root.load(Ordering::Relaxed);
        if root.is_null() {
            return;
        }
        // The table cleared every entry ([`ChunkTable::drop`]): with their
        // root slots cleared too, the levels go back zeroed.
        unsafe {
            for &(hi, leaf) in (*self.leaves.get()).iter() {
                (*root)[hi].store(std::ptr::null_mut(), Ordering::Relaxed);
                reuse::give(reuse::Kind::Level, leaf.cast(), stock);
            }
            reuse::give(reuse::Kind::Level, root.cast(), stock);
            self.root.store(std::ptr::null_mut(), Ordering::Relaxed);
        }
    }
}

impl Drop for ChunkDir {
    fn drop(&mut self) {
        self.recycle(None);
    }
}

/// Append-only chunk list that never moves published entries: segment `k`
/// holds `SEG0 << k` chunks. Shared-heap workers look up addresses while the
/// lock-holding allocator appends, so a reallocating `Vec` would race.
struct ChunkTable {
    // Shared workers may probe the table after its driver returned.
    // Keep the program owning its compiled table operations alive.
    code: Option<std::sync::Arc<crate::native::NativeCode>>,
    segs: [TablePtr<Chunk>; SEGS],
    len: AtomicU64,
    dir: ChunkDir,
    /// `[lo, hi)` spans every chunk: immediates probed as addresses miss fast.
    lo: AtomicU64,
    hi: AtomicU64,
    /// This slab's heap id once published ([`Slab::publish`]); 0 before.
    /// New chunks then go into the process-wide directory too.
    published: HeapId,
}

/// Offsets in a [`Slab`] of its chunk span's `[lo, hi)` words, which native
/// code reads to reject a word that names no object before a runtime call.
pub(crate) const SLAB_LO_OFFSET: usize =
    std::mem::offset_of!(Slab, chunks) + std::mem::offset_of!(ChunkTable, lo);
pub(crate) const SLAB_HI_OFFSET: usize =
    std::mem::offset_of!(Slab, chunks) + std::mem::offset_of!(ChunkTable, hi);
/// Offset in a [`Slab`] of the pointer to its open region's cursors.
pub(crate) const SLAB_REGION_BUMPS_OFFSET: usize = std::mem::offset_of!(Slab, region_bumps);

pub(crate) const TABLE_SEGS: usize = std::mem::offset_of!(ChunkTable, segs);
pub(crate) const TABLE_LEN: usize = std::mem::offset_of!(ChunkTable, len);
pub(crate) const TABLE_LO: usize = std::mem::offset_of!(ChunkTable, lo);
pub(crate) const TABLE_HI: usize = std::mem::offset_of!(ChunkTable, hi);
pub(crate) const TABLE_ROOT: usize =
    std::mem::offset_of!(ChunkTable, dir) + std::mem::offset_of!(ChunkDir, root);
pub(crate) const CHUNK_BYTES: usize = std::mem::size_of::<Chunk>();
pub(crate) const CHUNK_INDEX: usize = std::mem::offset_of!(Chunk, index);
pub(crate) const CHUNK_SLOT_SIZE: usize =
    std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, slot_size);

/// The input record and up to two newly mapped leaf slots (one-based).
#[repr(C)]
struct Append {
    record: Chunk,
    leaves: [u64; 2],
}

use crate::native::SlabFn;

fn services(stock: Option<SlabFn>) -> [u64; 2] {
    [
        pages as *const () as u64,
        stock
            .and_then(|f| match f {
                SlabFn::Native(f) => Some(f),
                _ => None,
            })
            .map_or(0, |f| f as *const () as u64),
    ]
}

unsafe extern "C" fn pages(id: u64, a: u64, b: u64, entry: u64) -> u64 {
    // SAFETY: services supplies a native stock entry or zero.
    let stock = unsafe {
        std::mem::transmute::<usize, Option<crate::native::NativeSlabFn>>(entry as usize)
    }
    .map(SlabFn::Native);
    if id == u64::from(common::MEM_OS_UNMAP_ID) {
        unmap(a as *mut u8, b as usize);
        return 0;
    }
    if id == u64::from(common::MEM_OS_RELEASE_ID) {
        release_pages(a as *mut u8, b as usize);
        return 0;
    }
    debug_assert_eq!(id, u64::from(common::MEM_OS_MAP_ID));
    match a as usize {
        CHUNK => reuse::chunk(stock) as u64,
        reuse::LEVEL => ChunkDir::zeroed::<DirLeaf>(stock) as u64,
        n => map_chunk(n) as u64,
    }
}

impl ChunkTable {
    fn new() -> Self {
        Self {
            code: None,
            segs: std::array::from_fn(|_| TablePtr::empty()),
            len: AtomicU64::new(0),
            dir: ChunkDir::new(),
            lo: AtomicU64::new(u64::MAX),
            hi: AtomicU64::new(0),
            published: 0,
        }
    }

    fn may_contain(&self, addr: u64) -> bool {
        addr >= self.lo.load(Ordering::Acquire) && addr < self.hi.load(Ordering::Acquire)
    }

    fn seg_of(i: usize) -> (usize, usize) {
        let k = (usize::BITS - (i / SEG0 + 1).leading_zeros() - 1) as usize;
        (k, i - SEG0 * ((1 << k) - 1))
    }

    fn seg_layout(k: usize) -> Layout {
        Layout::array::<Chunk>(SEG0 << k).expect("chunk segment layout")
    }

    fn len(&self) -> usize {
        self.len.load(Ordering::Acquire) as usize
    }

    fn get(&self, i: usize) -> Option<&Chunk> {
        if i >= self.len() {
            return None;
        }
        let (k, off) = Self::seg_of(i);
        let seg = self.segs[k].load(Ordering::Acquire);
        // Entries below `len` were written before the release store.
        Some(unsafe { &*seg.add(off) })
    }

    /// Single writer (caller holds the heap alloc lock when shared).
    fn push(&mut self, c: Chunk) {
        let i = self.len.load(Ordering::Relaxed) as usize;
        let (k, _) = Self::seg_of(i);
        assert!(k < SEGS, "gc slab chunk table full");
        let add = self
            .code
            .as_ref()
            .and_then(|code| code.strategy().add_chunk)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::add_chunk,
            ));
        let mut request = Append {
            record: c,
            leaves: [0; 2],
        };
        // SAFETY: this is the table's only writer. The compiled hook
        // initializes one record and publishes it before any directory
        // entry. The request belongs to this call only.
        let record = unsafe {
            add.call(
                services(self.code.as_ref().and_then(|code| code.strategy().stock)).as_ptr(),
                std::ptr::from_mut(self) as u64,
                std::ptr::from_mut(&mut request) as u64,
            )
        };
        for slot in request.leaves.into_iter().filter(|&s| s != 0) {
            let hi = slot as usize - 1;
            let root = self.dir.root.load(Ordering::Acquire);
            // SAFETY: add_chunk just installed this leaf.
            let leaf = unsafe { &(*root)[hi] }.load(Ordering::Acquire);
            self.dir.leaves.get_mut().push((hi, leaf));
        }
        if self.published != 0 {
            // SAFETY: the published table record never moves.
            global::insert(
                self.published,
                unsafe { &*(record as *const Chunk) },
                self.code.as_ref().and_then(|code| code.strategy().publish),
            );
        }
    }

    /// Published entries as per-segment slices (one `len` load).
    fn segments(&self) -> impl Iterator<Item = &[Chunk]> {
        let mut left = self.len();
        (0..SEGS).map_while(move |k| {
            if left == 0 {
                return None;
            }
            let n = left.min(SEG0 << k);
            left -= n;
            let seg = self.segs[k].load(Ordering::Acquire);
            Some(unsafe { std::slice::from_raw_parts(seg, n) })
        })
    }

    /// Index of the chunk containing `addr` (the miss path of every
    /// heap-pointer probe): two directory loads, then a range check.
    fn position(&self, addr: u64) -> Option<usize> {
        let find = self
            .code
            .as_ref()
            .and_then(|code| code.strategy().chunk_of)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::chunk_of,
            ));
        // SAFETY: the entry reads this stable table with atomic loads.
        let tag = unsafe { find.call(std::ptr::null(), std::ptr::from_ref(self) as u64, addr) };
        (tag as usize).checked_sub(1)
    }
}

impl Drop for ChunkTable {
    fn drop(&mut self) {
        for c in self.segments().flatten() {
            self.dir.unlink(c.ptr as u64, 0, None);
        }
        self.dir
            .recycle(self.code.as_ref().and_then(|code| code.strategy().stock));
        for (k, seg) in self.segs.iter().enumerate() {
            let seg = seg.load(Ordering::Relaxed);
            if !seg.is_null() {
                unmap(seg.cast(), Self::seg_layout(k).size());
            }
        }
    }
}

/// A FIFO of addresses under its owner's lock. Native queues keep their
/// program alive through the last page unmap.
pub(super) struct WordQueue {
    code: Option<std::sync::Arc<crate::native::NativeCode>>,
    pages: [u64; 2],
    len: usize,
}

impl WordQueue {
    pub(super) const fn new() -> Self {
        Self {
            code: None,
            pages: [0; 2],
            len: 0,
        }
    }

    pub(super) fn set_code(&mut self, code: Option<&std::sync::Arc<crate::native::NativeCode>>) {
        if self.len == 0 {
            self.code = code
                .filter(|c| {
                    let t = c.strategy();
                    t.enqueue.is_some() && t.drain.is_some()
                })
                .cloned();
        }
    }

    pub(super) fn push(&mut self, addr: u64) {
        let enqueue = self
            .code
            .as_ref()
            .and_then(|code| code.strategy().enqueue)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::enqueue,
            ));
        // SAFETY: this queue owns both endpoints and all linked pages.
        unsafe {
            enqueue.call(
                services(None).as_ptr(),
                self.pages.as_mut_ptr() as u64,
                addr,
            )
        };
        self.len += 1;
    }

    pub(super) fn take(&mut self) -> Vec<u64> {
        let n = std::mem::take(&mut self.len);
        if n == 0 {
            return Vec::new();
        }
        let drain = self
            .code
            .as_ref()
            .and_then(|code| code.strategy().drain)
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::drain,
            ));
        let mut out = vec![0u64; n];
        let start = out.as_mut_ptr() as u64;
        // SAFETY: one output word per push. The queue is exclusive
        // until the hook has reset its endpoints and freed every page.
        let end = unsafe {
            drain.call(
                services(None).as_ptr(),
                self.pages.as_mut_ptr() as u64,
                start,
            )
        };
        assert_eq!(end - start, n as u64 * 8);
        out
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }
}

impl Drop for WordQueue {
    fn drop(&mut self) {
        if self.pages[0] != 0 {
            self.take();
        }
    }
}

/// A published heap's id ([`Slab::publish`]): `1..MAX_HEAPS`, 0 while
/// unpublished. A thread's heap stays published while values it made are
/// alive elsewhere, so ids must outnumber the threads whose results a
/// program keeps (#3122).
pub type HeapId = u16;

/// Heap ids, 0 (unpublished) included.
const MAX_HEAPS: usize = 4096;
const _: () = assert!(MAX_HEAPS == 4096); // mem_slab::heap_id

/// The process-wide chunk directory (B2.1): every chunk of a *published*
/// heap ([`Slab::publish`]), keyed like [`ChunkDir`] by `addr >> 16`, so a
/// lookup on any thread finds the slot and the id of the heap that owns
/// it. Each bucket holds two words, `(heap id << 48) | chunk entry`, where
/// the entry is the chunk's [`ChunkTable`] slot (segments never move, so
/// the pointer stays valid while the slab lives). Many writers: inserts and
/// removes are compare-and-swaps on the two words. Leaves are never freed.
///
/// A published heap must outlive every reader that may hold one of its
/// words: [`Slab`]'s drop takes its chunks out of the directory before it
/// unmaps them, but a lookup already past the directory would read freed
/// memory. Today only the frozen arena publishes, and it is never dropped.
mod global;

/// One process-wide directory bucket: two `(heap id, chunk)` words.
type DirLeafPair = [[AtomicU64; 2]; DIR_LEN];

/// The id of the published heap ([`Slab::publish`]) with an object slot at
/// `addr`, on any thread.
#[inline]
pub fn published_owner(addr: u64) -> Option<HeapId> {
    global::owner_of_slot(addr)
}

/// Another thread took the last owner of the object at `addr`, of a
/// published heap: it goes on that heap's list, which the heap frees at
/// its next safepoint ([`Slab::take_remote_frees`]). `false` when no
/// published heap owns `addr`.
pub fn remote_free(addr: u64) -> bool {
    let Some(id) = global::owner_of_slot(addr) else {
        return false;
    };
    global::remote_push(id, addr);
    true
}

/// Whether some orphan heap has objects to free ([`take_orphan_due`]
/// clears it).
#[inline]
pub fn orphans_due() -> bool {
    global::orphan_due()
}

/// Whether some orphan heap has objects to free, clearing the mark: the
/// caller reaps the orphans ([`super::reap_orphans`]).
pub fn take_orphan_due() -> bool {
    global::take_orphan_due()
}

/// The address of the published chunk span's `[lo, hi)` words, which a
/// heap hands native code ([`super::HEAP_PUBLISHED_SPAN_OFFSET`]).
pub fn published_span() -> *const u64 {
    std::ptr::from_ref(&global::SPAN).cast()
}

/// Whether `addr` lies in the span of the published heaps' chunks (a cheap
/// reject before [`published_owner`]).
#[inline]
pub fn published_may_contain(addr: u64) -> bool {
    global::may_contain(addr)
}

/// A size class in the old space. The first payload word of a poisoned
/// slot links to the next slot. A free never touches the header.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FreeClass {
    key: u64,
    head: u64,
}

impl FreeClass {
    fn unpack(&self) -> (u32, u32) {
        (self.key as u32, (self.key >> 32) as u32)
    }

    fn next(addr: u64) -> u64 {
        debug_assert_ne!(addr, 0);
        // SAFETY: only called on a slot in a class's free list,
        // before any of the pages holding that list are released.
        unsafe { ((addr + FREE_LINK) as *const u64).read_unaligned() }
    }

    fn link(addr: u64, next: u64) {
        debug_assert_ne!(addr, 0);
        // SAFETY: the owner has exclusive use of a poisoned slot. A
        // pointer fits after the header, including on 32-bit targets.
        unsafe { ((addr + FREE_LINK) as *mut u64).write_unaligned(next) };
    }

    // The host follows the original links and resolves membership before
    // Coil writes a batch of edits. No page is returned until all classes
    // have committed their edits, including the final tail cut.
    fn prune(
        &mut self,
        empty: &[bool],
        position: impl Fn(u64) -> Option<usize>,
        rows: &mut Vec<[u64; 2]>,
    ) {
        let mut at = self.head;
        let mut filter = SlotFilter::default();
        while at != 0 {
            rows.push(slot_row(at, position(at)));
            at = Self::next(at);
            if at == 0 || rows.len() == ROW_BATCH {
                filter.apply(rows, empty, at == 0);
                rows.clear();
            }
        }
        self.head = filter.first;
    }
}

fn slot_row(addr: u64, index: Option<usize>) -> [u64; 2] {
    [addr, index.map_or(u64::MAX, |i| i as u64)]
}

#[derive(Default)]
struct SlotFilter {
    first: u64,
    tail: u64,
    gap: u64,
}

impl SlotFilter {
    fn apply(&mut self, rows: &mut [[u64; 2]], empty: &[bool], last: bool) {
        if rows.is_empty() {
            return;
        }
        let mut request = [
            rows.len() as u64,
            empty.as_ptr() as u64,
            self.first,
            self.tail,
            self.gap,
            last as u64,
        ];
        // SAFETY: indices come from this slab's directory or are the
        // missing sentinel. Each edit replaces at least one consumed row.
        // The carried tail is still owned and mapped, even across batches.
        let edits = unsafe {
            crate::native::bootstrap::filter_free_slots(
                std::ptr::null(),
                rows.as_mut_ptr() as u64,
                request.as_mut_ptr() as u64,
            )
        };
        self.first = request[2];
        self.tail = request[3];
        self.gap = request[4];
        for &[slot, next] in &rows[..edits as usize] {
            FreeClass::link(slot, next);
        }
    }
}

/// The strategy reads this layout in mem_slab::old_class. Class indices
/// are one-based bytes (zero means missing), as in the nursery.
#[repr(C)]
struct OldSpace {
    small: [u8; SMALL_CLASSES],
    len: u64,
    classes: [FreeClass; 255],
    // A one-byte local index does not limit the number of layouts.
    overflow: Option<Box<OldSpace>>,
}

const _: () = {
    assert!(std::mem::offset_of!(OldSpace, len) == 64);
    assert!(std::mem::offset_of!(OldSpace, classes) == 72);
    assert!(std::mem::size_of::<FreeClass>() == 16);
};

impl OldSpace {
    fn new() -> Self {
        Self {
            small: [0; SMALL_CLASSES],
            len: 0,
            classes: [FreeClass::default(); 255],
            overflow: None,
        }
    }

    fn class(&mut self, key: (u32, u32), hook: Option<crate::native::SlabFn>) -> &mut FreeClass {
        let packed = u64::from(key.0) | (u64::from(key.1) << 32);
        let find = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::old_class,
        ));
        // SAFETY: exclusive table, and the compiled entry returns
        // the matching record inside it or zero if it is full.
        let ptr = unsafe { find.call(std::ptr::null(), std::ptr::from_mut(self) as u64, packed) };
        if ptr == 0 {
            return self
                .overflow
                .get_or_insert_with(|| Box::new(Self::new()))
                .class(key, hook);
        }
        unsafe { &mut *(ptr as *mut FreeClass) }
    }
}

/// A region around the open one: its cursors and its chunks
/// (`(nursery class, chunk index)`).
type SavedRegion = ([Bump; YOUNG_CLASSES], Vec<(usize, usize)>);

pub struct Slab {
    chunks: ChunkTable,
    /// Lazily allocated. Most nursery-only jobs never need an old table.
    old: Option<Box<OldSpace>>,
    /// Empty chunks whose pages went back to the OS, by `(slot_size, align)`.
    /// They stay mapped (zero pages read as poisoned headers) and are
    /// re-carved before a new chunk is mapped. Chunk indices.
    released: Vec<((u32, u32), Vec<usize>)>,
    /// Entries of the chunks that last contained a lookup, one per 64 KiB
    /// window of the address (`addr >> 16`, mod [`RECENT`]): a loop reading
    /// strings of a few size classes touches a few chunks, and one entry
    /// alone missed on every switch. Entries never move, so each word stays
    /// valid and a racing update cannot tear it.
    recent: [AtomicPtr<Chunk>; RECENT],
    /// Per chunk index: pages given back (the slot walk skips them so it
    /// does not fault zero pages back in).
    released_mask: Vec<bool>,
    /// Per chunk index: handed to the process-wide stock
    /// ([`Self::give_back_empty_chunks`]); the memory is not this slab's.
    retired: Vec<bool>,
    /// Nursery state per size class.
    young: Vec<YoungClass>,
    /// Index + 1 in [`Self::young`] of the small 8-aligned classes, as
    /// [`OldSpace::small`] is for the old space's (0: none yet).
    young_small: [u8; SMALL_CLASSES],
    /// Each nursery class's bump cursor, at [`YoungClass::cursor`]. Boxed so
    /// native code bumps it in place ([`super::heap::InlineLayout`]).
    bumps: Box<[Bump; YOUNG_CLASSES]>,
    /// The open region's cursors, one per nursery class (memory strategies
    /// step 4c): what the region's own code bumps. Boxed so native code
    /// bumps them in place; all zero outside a region, so its first
    /// allocation of a class asks for a chunk ([`Self::region_refill`]).
    pub(crate) region_bumps: Box<[Bump; YOUNG_CLASSES]>,
    /// The open region's chunks: `(nursery class, chunk index)`.
    region_used: Vec<(usize, usize)>,
    /// The regions around the open one: their cursors and chunks.
    region_saved: Vec<SavedRegion>,
    /// How many regions are open.
    region_depth: usize,
    /// Per chunk index: the chunk holds a region's objects.
    region_mask: Vec<bool>,
}

/// Nursery size classes a slab can have: one per nursery object type at
/// most.
pub const YOUNG_CLASSES: usize = 32;
const _: () = assert!(YOUNG_CLASSES == 32); // mem_slab::region_switch

/// A nursery class's bump cursor: the next slot of the current chunk and
/// the end of its last slot. `next == end` (both 0 at first and after a
/// promotion): the next allocation refills. `free` heads the class's
/// freed slots, linked
/// through each slot's first payload word ([`FREE_LINK`]); allocation,
/// native code's inline path too, takes those once the bump pointer
/// runs out, before a refill (#2881).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Bump {
    pub next: u64,
    pub end: u64,
    pub free: u64,
    /// The class's chunks allocated into since the last promotion, the
    /// current one first: a list of chunk records ([`Chunk`]'s `link`),
    /// `0` when empty. A region's cursors leave it and `spare` at zero.
    pub used: u64,
    /// The class's reset chunks (every slot poisoned), waiting for reuse:
    /// a list of chunk records as `used` is. The strategy's `refill`
    /// takes the next one (`mem_slab::refill`).
    pub spare: u64,
}

/// Byte offset in a freed young slot of the link to the next one: the
/// first word after the header (every nursery slot is at least 16 bytes).
pub const FREE_LINK: u64 = 8;

/// One size class's nursery. Its chunks in use and its spare ones are
/// lists in its cursor ([`Bump::used`], [`Bump::spare`]).
struct YoungClass {
    key: (u32, u32),
    /// Index of this class's cursor in [`Slab::bumps`].
    cursor: usize,
}

/// The chunk record at `addr`, an entry of a live [`ChunkTable`] (records
/// never move).
///
/// # Safety
/// `addr` is such a record's address, and its table outlives the result.
unsafe fn record<'a>(addr: u64) -> &'a Chunk {
    // SAFETY: the caller's.
    unsafe { &*(addr as *const Chunk) }
}

/// The chunk indices of the nursery list at `head`, in list order.
fn list_indices(head: u64) -> Vec<usize> {
    let mut out = Vec::new();
    let mut c = head;
    while c != 0 {
        // SAFETY: a list holds records of its slab's table.
        let r = unsafe { record(c) };
        out.push(r.index as usize);
        c = r.link.load(Ordering::Relaxed);
    }
    out
}

// Use fixed-width words even on wasm32. Bound scratch space independently
// of the number of slots in old space.
const ROW_BATCH: usize = 256;

struct Occupancy<'a> {
    free: &'a mut [u64],
    rows: Vec<[u64; 2]>,
}

impl Occupancy<'_> {
    fn push(&mut self, index: usize, count: u64) {
        assert!(index < self.free.len());
        self.rows.push([index as u64, count]);
        if self.rows.len() == ROW_BATCH {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        let request = [self.rows.len() as u64, self.free.as_mut_ptr() as u64];
        // SAFETY: push checked every index against this exclusive tally.
        unsafe {
            crate::native::bootstrap::count_free_slots(
                std::ptr::null(),
                self.rows.as_ptr() as u64,
                request.as_ptr() as u64,
            );
        }
        self.rows.clear();
    }
}

/// Keep the nursery chunks not selected for return, in list order.
fn prune_nursery_chunks(head: u64, empty: &[bool]) -> u64 {
    // SAFETY: the owner holds all linked records, and each record's
    // table index is covered by the byte-per-chunk selection.
    unsafe {
        crate::native::bootstrap::prune_nursery_chunks(
            std::ptr::null(),
            head,
            empty.as_ptr() as u64,
        )
    }
}

/// Position of a walk over every slot of the resident chunks (sweep, heap
/// iteration). A slot is live iff its header `kind != 0`: chunks are carved
/// whole and keep their size class, and a freed slot is poisoned.
///
/// The walk runs top-down (last chunk first, high slots first), so a sweep
/// pushes freed slots high-to-low and the LIFO free list hands out the
/// lowest ones first: survivors pack low and high chunks can go idle and be
/// released. Chunks mapped after the walk starts are not visited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotCursor {
    started: bool,
    /// Current chunk index; the next chunk entered is `chunk - 1`.
    chunk: usize,
    /// Inclusive lower bound and next address of the descending walk.
    first: u64,
    next: u64,
    slot_size: u64,
}

impl Slab {
    /// Put this slab's chunks, now and later, in the process-wide directory
    /// under a fresh heap id, so lookups on every thread find its objects
    /// ([`published_owner`]). Idempotent; returns the id.
    pub fn publish(&mut self) -> HeapId {
        if self.chunks.published == 0 {
            let id = global::alloc_id(self.hooks().heap_id);
            global::remote_list(id)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_code(self.code());
            self.chunks.published = id;
            for c in self.chunks.segments().flatten() {
                global::insert(id, c, self.hooks().publish);
            }
        }
        self.chunks.published
    }

    /// Whether other threads left objects of this slab to free
    /// ([`remote_free`]).
    #[inline]
    pub fn remote_frees_due(&self) -> bool {
        global::remote_due(self.chunks.published)
    }

    /// The objects other threads left to free, emptying the list.
    pub fn take_remote_frees(&self) -> Vec<u64> {
        if self.chunks.published == 0 {
            return Vec::new();
        }
        global::remote_take(self.chunks.published)
    }

    /// One more (`n` more) of this slab's objects that other heaps may name
    /// ([`super::FLAG_XHEAP`]).
    pub fn xlive_add(&self, n: u64) {
        if self.chunks.published != 0 {
            global::xlive_add(self.chunks.published, n);
        }
    }

    /// One of this slab's objects other heaps may name was freed.
    pub fn xlive_sub(&self) {
        if self.chunks.published != 0 {
            global::xlive_sub(self.chunks.published);
        }
    }

    /// How many of this slab's objects other heaps may name are alive.
    pub fn xlive(&self) -> u64 {
        if self.chunks.published == 0 {
            0
        } else {
            global::xlive(self.chunks.published)
        }
    }

    /// Mark this slab's heap an orphan (its thread ended, objects of it
    /// still named elsewhere) or not.
    pub fn set_orphaned(&self, on: bool) {
        if self.chunks.published != 0 {
            global::set_orphaned(self.chunks.published, on);
        }
    }

    /// This slab's heap id, 0 while unpublished.
    pub fn heap_id(&self) -> HeapId {
        self.chunks.published
    }

    /// Whether every nursery cursor is clear: no bump chunk, no freed
    /// young slot ([`Self::finish_young`] leaves them so).
    pub fn bumps_clear(&self) -> bool {
        self.bumps
            .iter()
            .all(|b| b.next == 0 && b.end == 0 && b.free == 0)
    }

    /// Take over `other`'s chunks, with the objects in them, its free
    /// slots and its released and spare chunks: they are this slab's from
    /// now on, under its heap id (#2927). `other` must have no nursery
    /// chunk in use ([`Self::has_young_chunks`], [`Self::bumps_clear`]),
    /// and no other heap may name an object of it: its id goes.
    pub fn absorb(&mut self, mut other: Slab) {
        debug_assert!(!other.has_young_chunks() && other.bumps_clear());
        let id = other.chunks.published;
        // Each of its chunks' index here; a chunk it retired comes along
        // no more than its memory does.
        let mut at = Vec::with_capacity(other.chunks.len());
        for (i, c) in other.chunks.segments().flatten().enumerate() {
            if other.retired.get(i).copied().unwrap_or(false) {
                at.push(usize::MAX);
                continue;
            }
            if id != 0 {
                global::remove(c, other.hooks().publish);
            }
            other.chunks.dir.unlink(c.ptr as u64, 0, None);
            at.push(self.chunks.len());
            self.chunks.push(Chunk::new(
                c.ptr,
                PageMeta::new(c.meta.slot_size, c.meta.slot_align, c.meta.first_off),
            ));
        }
        other.retired.clear();
        let own = |i: usize| at.get(i).copied().filter(|&j| j != usize::MAX);
        if id != 0 {
            global::free_id(id, other.hooks().heap_id);
            other.chunks.published = 0;
        }
        // Its table no longer holds the chunks: its drop gives none back.
        other.chunks.len.store(0, Ordering::Release);
        let mut group = other.old.as_deref();
        while let Some(old) = group {
            for class in &old.classes[..old.len as usize] {
                let hook = self.hooks().absorb;
                let dst = self.class_mut(class.unpack());
                let absorb = hook.unwrap_or(crate::native::SlabFn::Native(
                    crate::native::bootstrap::absorb,
                ));
                // SAFETY: the source has transferred all these slots to us.
                unsafe {
                    absorb.call(std::ptr::null(), std::ptr::from_mut(dst) as u64, class.head)
                };
            }
            group = old.overflow.as_deref();
        }
        for (i, &released) in std::mem::take(&mut other.released_mask).iter().enumerate() {
            if released && let Some(j) = own(i) {
                self.set_released(j, true);
            }
        }
        for (key, list) in std::mem::take(&mut other.released) {
            let list = list.into_iter().filter_map(own);
            match self.released.iter_mut().find(|(k, _)| *k == key) {
                Some((_, mine)) => mine.extend(list),
                None => self.released.push((key, list.collect())),
            }
        }
        for class in std::mem::take(&mut other.young) {
            // Its records are still mapped: `other` drops below.
            let spare = list_indices(other.bumps[class.cursor].spare);
            other.bumps[class.cursor].spare = 0;
            if spare.is_empty() {
                continue;
            }
            let at_class = self.young_class_at(class.key.0 as usize, class.key.1 as usize);
            for j in spare.into_iter().rev().filter_map(own) {
                self.push_spare(at_class, j);
            }
        }
    }

    pub(super) fn set_code(&mut self, code: &std::sync::Arc<crate::native::NativeCode>) {
        self.chunks.code = Some(code.clone());
        if self.chunks.published != 0 {
            global::remote_list(self.chunks.published)
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_code(Some(code));
        }
    }

    pub(super) fn code(&self) -> Option<&std::sync::Arc<crate::native::NativeCode>> {
        self.chunks.code.as_ref()
    }

    pub fn new() -> Self {
        Self {
            chunks: ChunkTable::new(),
            old: None,
            released: Vec::new(),
            recent: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
            released_mask: Vec::new(),
            retired: Vec::new(),
            young: Vec::new(),
            young_small: [0; SMALL_CLASSES],
            bumps: Box::new([Bump::default(); YOUNG_CLASSES]),
            region_bumps: Box::new([Bump::default(); YOUNG_CLASSES]),
            region_used: Vec::new(),
            region_saved: Vec::new(),
            region_depth: 0,
            region_mask: Vec::new(),
        }
    }

    /// Bump-allocate a slot of `layout` in a nursery chunk, or take one of
    /// the class's freed slots once the chunk is full. Nursery slots are
    /// never on the old space's free lists until a promotion
    /// ([`Self::finish_young`]).
    #[inline]
    pub fn alloc_young(&mut self, layout: Layout) -> NonNull<u8> {
        if let Some(p) = self.alloc_young_fast(layout) {
            return p;
        }
        let (slot_size, align) = slot_dims(layout);
        self.young_refill(slot_size, align)
    }

    /// [`Self::alloc_young`] from the class's current chunk or its freed
    /// slots only: `None` when both are spent (or the class has no
    /// cursor yet), for a refill to follow.
    #[inline]
    pub fn alloc_young_fast(&mut self, layout: Layout) -> Option<NonNull<u8>> {
        let (slot_size, _) = slot_dims(layout);
        let cursor = self.young_cursor(Self::class_of(layout))?;
        let take = self
            .hooks()
            .take_young
            .unwrap_or(SlabFn::Native(crate::native::bootstrap::take_young));
        let cursor = std::ptr::from_mut(&mut self.bumps[cursor]) as u64;
        // SAFETY: the cursor and all its freed slots belong to this class.
        NonNull::new(unsafe { take.call(std::ptr::null(), cursor, slot_size as u64) } as *mut u8)
    }

    /// The nursery class of `layout`, made if new: its index in
    /// [`Self::bumps`]. A new slab makes the classes of the objects native
    /// code allocates inline first, so their indexes are fixed.
    pub fn young_class(&mut self, layout: Layout) -> usize {
        let (slot_size, align) = slot_dims(layout);
        self.young_class_at(slot_size, align)
    }

    fn young_class_at(&mut self, slot_size: usize, align: usize) -> usize {
        let key = (slot_size as u32, align as u32);
        if let Some(at) = self.young_cursor(key) {
            return at;
        }
        let cursor = self.young.len();
        if let Some(i) = small_index(key) {
            self.young_small[i] = u8::try_from(cursor + 1).expect("few nursery classes");
        }
        assert!(
            cursor < YOUNG_CLASSES,
            "more than {YOUNG_CLASSES} nursery size classes"
        );
        self.young.push(YoungClass { key, cursor });
        cursor
    }

    /// The index of class `key`'s nursery cursor, if it has one
    /// ([`Self::young_class`]).
    #[inline]
    pub fn young_cursor(&self, key: (u32, u32)) -> Option<usize> {
        // A class's cursor is its index in `young` (classes are only ever
        // appended).
        match small_index(key) {
            Some(i) => (self.young_small[i] as usize).checked_sub(1),
            None => self.young.iter().position(|c| c.key == key),
        }
    }

    /// The nursery cursors, indexed by [`Self::young_class`].
    pub fn bumps_ptr(&mut self) -> *mut Bump {
        self.bumps.as_mut_ptr()
    }

    fn young_refill(&mut self, slot_size: usize, align: usize) -> NonNull<u8> {
        let class = self.young_class_at(slot_size, align);
        if self.bumps[class].spare == 0 {
            self.add_spare_chunk(class);
        }
        let mut ctx = [0; crate::native::STRATEGY_CTX_WORDS];
        ctx[crate::native::STRATEGY_BUMPS] = self.bumps_ptr() as u64;
        let refill = self
            .hooks()
            .refill
            .unwrap_or(SlabFn::Native(crate::native::bootstrap::refill));
        // SAFETY: the exclusive cursor owns a spare chunk of this class.
        let ptr = unsafe { refill.call(ctx.as_ptr(), class as u64, slot_size as u64) };
        NonNull::new(ptr as *mut u8).expect("a spare nursery chunk")
    }

    /// Put a chunk for nursery class `cursor` on its spare list: a released
    /// one of its size class, a chunk of the process-wide stock or a new
    /// mapping. The runtime calls it when the strategy's `refill` finds no
    /// spare chunk (steps 9b and 9d of `docs/internals/memory-in-coil.md`
    /// move the mapping and the stock to Coil).
    pub fn add_spare_chunk(&mut self, cursor: usize) {
        let (slot_size, align) = (
            self.young[cursor].key.0 as usize,
            self.young[cursor].key.1 as usize,
        );
        let i = self.map_young_chunk(slot_size, align);
        self.push_spare(cursor, i);
    }

    /// The address of chunk `i`'s record.
    fn record_addr(&self, i: usize) -> u64 {
        self.chunks
            .get(i)
            .map_or(0, |c| std::ptr::from_ref(c) as u64)
    }

    /// Push chunk `i` on class `cursor`'s spare list.
    fn push_spare(&mut self, cursor: usize, i: usize) {
        let at = self.record_addr(i);
        debug_assert!(at != 0, "spare chunk {i} is not in the table");
        let push = self.hooks().spare.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::spare,
        ));
        // SAFETY: the owner links a reset chunk of this class.
        unsafe {
            push.call(
                std::ptr::null(),
                std::ptr::from_mut(&mut self.bumps[cursor]) as u64,
                at,
            )
        };
    }

    /// Take the next chunk off class `cursor`'s spare list.
    fn pop_spare(&mut self, cursor: usize) -> Option<usize> {
        let pop = self.hooks().spare.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::spare,
        ));
        // SAFETY: the spare list contains stable chunk records.
        let tag = unsafe {
            pop.call(
                std::ptr::null(),
                std::ptr::from_mut(&mut self.bumps[cursor]) as u64,
                0,
            )
        };
        (tag as usize).checked_sub(1)
    }

    /// Shared slow path for old, nursery and region refills. Pass only
    /// scalar observations to Coil, never a Rust Vec or a page address.
    fn take_released(&mut self, key: (u32, u32)) -> Option<(usize, *mut u8)> {
        const BATCH: usize = 16;
        let pack = |(size, align): (u32, u32)| u64::from(size) | (u64::from(align) << 32);
        for batch in self.released.chunks_mut(BATCH) {
            let mut rows = [[0u64; 2]; BATCH];
            for (row, (class, list)) in rows.iter_mut().zip(batch.iter()) {
                *row = [pack(*class), list.len() as u64];
            }
            let request = [pack(key), batch.len() as u64];
            // SAFETY: both inputs live through the call. The helper reads
            // only the initialized prefix and returns a scalar tag.
            let tag = unsafe {
                crate::native::bootstrap::refill_candidate(
                    std::ptr::null(),
                    rows.as_ptr() as u64,
                    request.as_ptr() as u64,
                )
            };
            if tag == 0 {
                continue;
            }
            let (_, list) = batch.get_mut(usize::try_from(tag - 1).ok()?)?;
            let &i = list.last()?;
            let chunk = self.chunks.get(i)?;
            assert_eq!((chunk.meta.slot_size, chunk.meta.slot_align), key);
            assert!(self.released_mask[i] && !self.retired.get(i).copied().unwrap_or(false));
            let ptr = chunk.ptr;
            list.pop();
            self.set_released(i, false);
            return Some((i, ptr));
        }
        None
    }

    /// A chunk of the class for the nursery: a released one of that class,
    /// else a new mapping. Its slots stay off the free lists.
    fn map_young_chunk(&mut self, slot_size: usize, align: usize) -> usize {
        let key = (slot_size as u32, align as u32);
        if let Some((i, _)) = self.take_released(key) {
            i
        } else {
            // The page provider guarantees 4096-byte alignment. Let
            // add_chunk obtain the mapping unless stronger alignment
            // requires computing the offset from its actual base here.
            let ptr = if align <= 4096 {
                std::ptr::null_mut()
            } else {
                reuse::chunk(self.hooks().stock)
            };
            let first_off = align_up(ptr as usize, align) - ptr as usize;
            self.chunks.push(Chunk::new(
                ptr,
                PageMeta::new(slot_size as u32, align as u32, first_off as u32),
            ));
            self.chunks.len() - 1
        }
    }

    /// Give a young slot (already poisoned) back to its class's nursery.
    /// Only the Unix chunk tests use it.
    #[cfg(all(test, unix))]
    pub fn free_young(&mut self, ptr: NonNull<u8>) {
        let Some((_, meta)) = self.chunk_for(ptr.as_ptr() as u64) else {
            debug_assert!(false, "slab free of unmapped pointer");
            return;
        };
        let key = (meta.slot_size, meta.slot_align);
        self.free_young_in_class(key, ptr);
    }

    /// [`Self::free_young`] of a slot of class `key`, which the caller
    /// knows (its object's layout): no chunk lookup.
    #[inline]
    pub fn free_young_in_class(&mut self, key: (u32, u32), ptr: NonNull<u8>) {
        self.debug_check_class(key, ptr);
        if let Some(cursor) = self.young_cursor(key)
            && u64::from(key.0) >= FREE_LINK + 8
        {
            // SAFETY: this poisoned slot belongs to the cursor's class.
            unsafe { self.push_young_free(cursor, ptr) };
        }
    }

    /// Push a poisoned nursery slot onto its class's free list.
    ///
    /// # Safety
    /// The caller has freed a slot of this class with room for FREE_LINK.
    #[inline]
    pub unsafe fn push_young_free(&mut self, cursor: usize, ptr: NonNull<u8>) {
        self.debug_check_class(self.young[cursor].key, ptr);
        let hook = self.hooks().free_young;
        let head = &mut self.bumps[cursor].free;
        let addr = ptr.as_ptr() as u64;
        let push = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::free_young,
        ));
        // SAFETY: exclusive head and dead payload, as promised above.
        unsafe { push.call(std::ptr::null(), std::ptr::from_mut(head) as u64, addr) };
    }

    /// Whether any nursery chunk holds objects.
    #[inline]
    pub fn has_young_chunks(&self) -> bool {
        self.young.iter().any(|c| self.bumps[c.cursor].used != 0)
    }

    /// The nursery chunks in use: `(chunk index, first slot, end, slot
    /// size)`, where `end` is past the last slot written (the bump pointer
    /// in the current chunk). Slots past it were never written or were
    /// poisoned by the last reset.
    pub fn young_spans(&self) -> Vec<(usize, u64, u64, u64)> {
        let mut out = Vec::new();
        for class in &self.young {
            let span = self.hooks().span.unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::span,
            ));
            let start = out.len();
            let mut at = self.bumps[class.cursor].used;
            let mut end = self.bumps[class.cursor].next;
            while at != 0 {
                let mut words = [end, 0, 0, 0];
                // SAFETY: the used list contains stable records and
                // only its head has a partially filled range.
                at = unsafe { span.call(std::ptr::null(), at, words.as_mut_ptr() as u64) };
                out.push((words[0] as usize, words[1], words[2], words[3]));
                end = 0;
            }
            out[start..].reverse();
        }
        out
    }

    /// End of the last slot of chunk `i` (a promoted chunk's unused tail).
    pub fn chunk_slots_end(&self, i: usize) -> u64 {
        let c = self.chunks.get(i).expect("chunk");
        c.ptr as u64 + u64::from(c.meta.slots_end)
    }

    /// The caller promoted every used chunk. Only the pre-existing
    /// spares stay in the nursery. Dead and unused slots join old space.
    pub fn finish_young(&mut self, free: Vec<NonNull<u8>>) {
        for class in &self.young {
            let b = &mut self.bumps[class.cursor];
            *b = Bump {
                spare: b.spare,
                ..Bump::default()
            };
        }
        for p in free {
            self.free(p);
        }
    }

    /// Open a region (memory strategies step 4c): the open one's cursors
    /// and chunks are kept for [`Self::region_close`], and the new one
    /// starts with no chunk.
    pub fn region_open(&mut self) {
        if self.region_depth > 0 {
            let mut frame = [Bump::default(); YOUNG_CLASSES];
            self.switch_region(Some(&mut frame));
            self.region_saved
                .push((frame, std::mem::take(&mut self.region_used)));
        }
        self.region_depth += 1;
    }

    fn switch_region(&mut self, frame: Option<&mut [Bump; YOUNG_CLASSES]>) {
        let switch = self
            .hooks()
            .region_switch
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::region_switch,
            ));
        let saved = frame.map_or(0, |f| f.as_mut_ptr() as u64);
        // SAFETY: both arrays are exclusive and have 32 cursors.
        unsafe {
            switch.call(
                std::ptr::null(),
                self.region_bumps.as_mut_ptr() as u64,
                saved,
            )
        };
    }

    /// Whether a region is open.
    pub fn in_region(&self) -> bool {
        self.region_depth > 0
    }

    /// How many regions are open, innermost included.
    pub fn region_depth(&self) -> usize {
        self.region_depth
    }

    /// A slot of nursery class `class` in a fresh chunk of the open region,
    /// whose cursor now bumps past it: `None` when no region is open or no
    /// such class exists.
    pub fn region_refill(&mut self, class: usize) -> Option<NonNull<u8>> {
        if self.region_depth == 0 || class >= self.young.len() {
            return None;
        }
        let (slot_size, align) = (
            self.young[class].key.0 as usize,
            self.young[class].key.1 as usize,
        );
        let i = match self.pop_spare(class) {
            Some(i) => i,
            None => self.map_young_chunk(slot_size, align),
        };
        if self.region_mask.len() <= i {
            self.region_mask.resize(i + 1, false);
        }
        self.region_mask[i] = true;
        self.region_used.push((class, i));
        let refill = self
            .hooks()
            .region_refill
            .unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::region_refill,
            ));
        let rec = self.record_addr(i);
        let cursor = std::ptr::from_mut(&mut self.region_bumps[class]) as u64;
        // SAFETY: an empty chunk of this class and its exclusive cursor.
        NonNull::new(unsafe { refill.call(std::ptr::null(), cursor, rec) } as *mut u8)
    }

    /// The open region's chunks as [`Self::young_spans`] gives the
    /// nursery's: `(chunk index, first slot, end, slot size)`.
    pub fn region_spans(&self) -> Vec<(usize, u64, u64, u64)> {
        let mut out = Vec::with_capacity(self.region_used.len());
        for (n, &(class, i)) in self.region_used.iter().enumerate() {
            let Some(c) = self.chunks.get(i) else {
                continue;
            };
            // The class's current chunk is the last of its class here.
            let current = !self.region_used[n + 1..].iter().any(|&(k, _)| k == class);
            let span = self.hooks().span.unwrap_or(crate::native::SlabFn::Native(
                crate::native::bootstrap::span,
            ));
            let mut words = [
                if current {
                    self.region_bumps[class].next
                } else {
                    0
                },
                0,
                0,
                0,
            ];
            // SAFETY: one region record and four output words.
            unsafe {
                span.call(
                    std::ptr::null(),
                    std::ptr::from_ref(c) as u64,
                    words.as_mut_ptr() as u64,
                )
            };
            out.push((words[0] as usize, words[1], words[2], words[3]));
        }
        out
    }

    /// Close the open region, whose slots the caller poisoned: its chunks
    /// go back to their classes' nursery spares, and the region around it,
    /// if any, is open again.
    pub fn region_close(&mut self) {
        debug_assert!(self.region_depth > 0, "no region to close");
        for (class, i) in std::mem::take(&mut self.region_used) {
            self.region_mask[i] = false;
            self.push_spare(class, i);
        }
        self.region_depth = self.region_depth.saturating_sub(1);
        match self.region_saved.pop() {
            Some((mut bumps, used)) if self.region_depth > 0 => {
                self.switch_region(Some(&mut bumps));
                self.region_used = used;
            }
            _ => self.switch_region(None),
        }
    }

    /// Whether `addr` lies in a chunk of an open region (this one or one
    /// around it).
    pub fn in_region_chunk(&self, addr: u64) -> bool {
        self.region_depth > 0
            && self
                .chunks
                .position(addr)
                .is_some_and(|i| self.region_mask.get(i).copied().unwrap_or(false))
    }

    fn set_released(&mut self, chunk: usize, released: bool) {
        if self.released_mask.len() <= chunk {
            self.released_mask.resize(chunk + 1, false);
        }
        self.released_mask[chunk] = released;
    }

    /// Next slot address of the walk, or `None` past the last chunk. Chunks
    /// mapped after the walk started are visited too.
    #[inline]
    pub fn next_slot(&self, cur: &mut SlotCursor) -> Option<u64> {
        if cur.next != 0 && cur.next >= cur.first {
            let addr = cur.next;
            cur.next = cur.next.wrapping_sub(cur.slot_size);
            return Some(addr);
        }
        self.enter_next_chunk(cur)
    }

    #[inline(never)]
    fn enter_next_chunk(&self, cur: &mut SlotCursor) -> Option<u64> {
        if !cur.started {
            cur.started = true;
            cur.chunk = self.chunks.len();
        }
        loop {
            if cur.chunk == 0 {
                return None;
            }
            cur.chunk -= 1;
            let i = cur.chunk;
            let Some(c) = self.chunks.get(i) else {
                continue;
            };
            if self.released_mask.get(i).copied().unwrap_or(false) {
                continue;
            }
            let enter = self
                .hooks()
                .next_slot
                .unwrap_or(crate::native::SlabFn::Native(
                    crate::native::bootstrap::next_slot,
                ));
            let mut out = [0u64; 2];
            // SAFETY: an immutable record and two output words.
            let top = unsafe {
                enter.call(
                    std::ptr::null(),
                    std::ptr::from_ref(c) as u64,
                    out.as_mut_ptr() as u64,
                )
            };
            [cur.first, cur.slot_size] = out;
            if top == 0 {
                continue;
            }
            cur.next = top.saturating_sub(cur.slot_size);
            return Some(top);
        }
    }

    // Callers read one hook. Inline the lookup so the full table need not be copied.
    #[inline(always)]
    fn hooks(&self) -> crate::native::StrategyTable {
        self.chunks
            .code
            .as_ref()
            .map_or_else(Default::default, |c| c.strategy())
    }

    #[inline]
    fn class_mut(&mut self, key: (u32, u32)) -> &mut FreeClass {
        assert!(key.0 as usize >= FREE_LINK as usize + 8);
        let lookup = self.hooks().old_class;
        self.old
            .get_or_insert_with(|| Box::new(OldSpace::new()))
            .class(key, lookup)
    }

    // Consume the one-based tag installed by mem_slab::old_class in
    // this locked pool only. No pointer survives a provider operation.
    #[inline(always)]
    fn lookup_class<const BYTE_POOL: bool>(&mut self, key: (u32, u32)) -> &mut FreeClass {
        if BYTE_POOL
            && let Some(i) = small_index(key)
            && let Some(index) = self
                .old
                .as_ref()
                .and_then(|old| old.small[i].checked_sub(1))
        {
            let old = self.old.as_mut().expect("tag belongs to this table");
            assert!(key.0 as usize >= FREE_LINK as usize + 8 && u64::from(index) < old.len);
            let class = &mut old.classes[usize::from(index)];
            assert_eq!(class.unpack(), key);
            return class;
        }
        self.class_mut(key)
    }

    #[inline]
    pub fn alloc(&mut self, layout: Layout) -> NonNull<u8> {
        self.alloc_slot::<false>(layout)
    }

    #[inline]
    pub(super) fn alloc_buffer(&mut self, layout: Layout) -> NonNull<u8> {
        self.alloc_slot::<true>(layout)
    }

    #[inline]
    fn alloc_slot<const BYTE_POOL: bool>(&mut self, layout: Layout) -> NonNull<u8> {
        let (size, align) = slot_dims(layout);
        let hook = self.hooks().alloc_old;
        let class = self.lookup_class::<BYTE_POOL>((size as u32, align as u32));
        let pop = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::alloc_old,
        ));
        // SAFETY: the class owns the linked slots until the pop.
        let p = unsafe { pop.call(std::ptr::null(), std::ptr::from_mut(class) as u64, 0) };
        NonNull::new(p as *mut u8).unwrap_or_else(|| self.alloc_slow(size, align))
    }

    #[inline(never)]
    fn alloc_slow(&mut self, slot_size: usize, align: usize) -> NonNull<u8> {
        self.carve_page(slot_size, align)
    }

    /// Size class of `layout`: the key a batch of its slots is filed under.
    pub fn class_of(layout: Layout) -> (u32, u32) {
        let (slot_size, align) = slot_dims(layout);
        (slot_size as u32, align as u32)
    }

    pub fn free(&mut self, ptr: NonNull<u8>) {
        let Some((_, meta)) = self.chunk_for(ptr.as_ptr() as u64) else {
            debug_assert!(false, "slab free of unmapped pointer");
            return;
        };
        let key = (meta.slot_size, meta.slot_align);
        self.free_in_class(key, ptr);
    }

    /// Put a free slot of class `key` (the caller knows it: a batch's, or
    /// its object's layout's) on that class's list: no chunk lookup.
    #[inline]
    pub fn free_in_class(&mut self, key: (u32, u32), ptr: NonNull<u8>) {
        self.free_slot::<false>(key, ptr);
    }

    #[inline]
    pub(super) fn free_buffer(&mut self, layout: Layout, ptr: NonNull<u8>) {
        self.free_slot::<true>(Self::class_of(layout), ptr);
    }

    #[inline]
    fn free_slot<const BYTE_POOL: bool>(&mut self, key: (u32, u32), ptr: NonNull<u8>) {
        self.debug_check_class(key, ptr);
        let hook = self.hooks().free;
        let class = self.lookup_class::<BYTE_POOL>(key);
        let addr = ptr.as_ptr() as u64;
        let push = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::free,
        ));
        // SAFETY: a poisoned slot whose payload is no longer live.
        unsafe { push.call(std::ptr::null(), std::ptr::from_mut(class) as u64, addr) };
    }

    /// Debug builds: `ptr` is a slot of a chunk of class `key`.
    #[inline]
    fn debug_check_class(&self, key: (u32, u32), ptr: NonNull<u8>) {
        if cfg!(debug_assertions) {
            let meta = self
                .chunk_for(ptr.as_ptr() as u64)
                .map(|(_, m)| (m.slot_size, m.slot_align));
            debug_assert_eq!(
                meta,
                Some(key),
                "slot {ptr:p} freed into another size class"
            );
        }
    }

    /// Mapped anonymous bytes (chunks stay mapped after sweep).
    pub fn mapped_bytes(&self) -> usize {
        self.chunks.len() * CHUNK
    }

    /// Mapped bytes less the chunks whose pages went back to the OS.
    pub fn resident_bytes(&self) -> usize {
        let released: usize = self.released.iter().map(|(_, l)| l.len()).sum();
        let retired = self.retired.iter().filter(|&&r| r).count();
        (self.chunks.len() - released - retired) * CHUNK
    }

    /// Give back the pages of every chunk with no live slot: its free
    /// slots (the free lists, a nursery class's freed slots and the rest of
    /// its bump chunk) are all of its slots, or it is a spare nursery
    /// chunk. Its slots leave the free lists and it waits on
    /// [`Self::released`] to be carved again. Chunks stay mapped: a
    /// released page reads as zeros, so every header in it is poisoned
    /// and a lookup stays defined (`docs/internals/heap-identity.md`).
    /// Returns the bytes released.
    pub fn release_empty_chunks(&mut self) -> usize {
        if !cfg!(unix) {
            return 0;
        }
        self.drop_empty_chunks(usize::MAX, 0)
    }

    pub(super) fn return_interval() -> usize {
        reuse::return_interval()
    }

    /// Hand up to `max` chunks with no live slot to the process-wide stock
    /// ([`reuse`]), for the next heap a job makes to take: a heap that takes
    /// over job heaps ([`Self::absorb`]) would otherwise keep every chunk
    /// they mapped while new jobs map fresh ones (#2927). A chunk handed on
    /// leaves this slab for good ([`Self::retired`]). Returns how many went.
    pub fn give_back_empty_chunks(&mut self, max: usize) -> usize {
        let room = reuse::return_budget(max);
        if room == 0 {
            return 0;
        }
        self.drop_empty_chunks(0, room) / CHUNK
    }

    /// Release (pages back to the OS, chunk kept) up to `release` and
    /// retire (chunk handed to the stock) up to `retire` empty chunks:
    /// [`Self::release_empty_chunks`], [`Self::give_back_empty_chunks`].
    /// Returns the bytes released or retired.
    fn drop_empty_chunks(&mut self, mut release: usize, mut retire: usize) -> usize {
        let n = self.chunks.len();
        let mut free = vec![0u64; n];
        // A free list runs through a few chunks in order (a chunk is carved
        // into it in address order, a sweep pushes a chunk's slots one after
        // another): the last chunk found answers most lookups.
        let last = std::cell::Cell::new((u64::MAX, 0usize));
        let position = |chunks: &ChunkTable, addr: u64| {
            let (start, i) = last.get();
            if addr.wrapping_sub(start) < CHUNK as u64 {
                return Some(i);
            }
            let i = chunks.position(addr)?;
            last.set((chunks.get(i)?.ptr as u64, i));
            Some(i)
        };
        let chunks = &self.chunks;
        let mut occupancy = Occupancy {
            free: &mut free,
            rows: Vec::new(),
        };
        let mut tally = |addr: u64, k: usize| {
            let i = position(chunks, addr);
            if let Some(i) = i {
                occupancy.push(i, k as u64);
            }
            i
        };
        let mut group = self.old.as_deref();
        while let Some(old) = group {
            for class in &old.classes[..old.len as usize] {
                let mut at = class.head;
                while at != 0 {
                    tally(at, 1);
                    at = FreeClass::next(at);
                }
            }
            group = old.overflow.as_deref();
        }
        // Each nursery class's freed slots in list order, with their chunk:
        // a relink below then reads no link again. The list runs through
        // memory in the order the slots were freed, so a walk of it misses
        // the cache on most slots (#3291).
        let mut young_free: Vec<Vec<[u64; 2]>> = Vec::with_capacity(self.young.len());
        for class in &self.young {
            let b = self.bumps[class.cursor];
            let mut list = Vec::new();
            let mut p = b.free;
            while p != 0 {
                let i = tally(p, 1);
                list.push(slot_row(p, i));
                // SAFETY: a freed nursery slot links the next at `FREE_LINK`.
                p = unsafe { *((p + FREE_LINK) as *const u64) };
            }
            young_free.push(list);
            if b.next < b.end {
                tally(b.next, ((b.end - b.next) / u64::from(class.key.0)) as usize);
            }
        }
        let mut empty = vec![false; n];
        let mut retiring = vec![false; n];
        let mut bytes = 0;
        let scan = self.hooks().scan.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::scan,
        ));
        for class in &self.young {
            for i in list_indices(self.bumps[class.cursor].spare) {
                occupancy.push(i, u64::MAX);
            }
        }
        for (i, released) in self.released_mask.iter().take(n).enumerate() {
            if *released {
                occupancy.push(i, u64::MAX - 1);
            }
        }
        occupancy.flush();
        let mut start = 0;
        for seg in self.chunks.segments() {
            let mut request = [
                seg.len() as u64,
                free[start..].as_ptr() as u64,
                empty[start..].as_mut_ptr() as u64,
                retiring[start..].as_mut_ptr() as u64,
                retire as u64,
                release as u64,
            ];
            // SAFETY: each array covers this segment. The hook writes only
            // one to the bool arrays and updates the two budgets.
            bytes += unsafe {
                scan.call(
                    std::ptr::null(),
                    seg.as_ptr() as u64,
                    request.as_mut_ptr() as u64,
                )
            } as usize;
            retire = request[4] as usize;
            release = request[5] as usize;
            start += seg.len();
        }
        if bytes == 0 {
            return 0;
        }
        // Their slots leave the lists while the chunks are still this
        // slab's (a released page reads as zeros, a retired chunk is
        // another heap's once it is in the stock).
        let chunks = &self.chunks;
        let gone = |addr: u64| position(chunks, addr).is_some_and(|i| empty[i]);
        let mut rows = Vec::new();
        let mut group = self.old.as_deref_mut();
        while let Some(old) = group {
            for class in &mut old.classes[..old.len as usize] {
                class.prune(&empty, |p| position(chunks, p), &mut rows);
            }
            group = old.overflow.as_deref_mut();
        }
        for (k, class) in self.young.iter().enumerate() {
            let b = &mut self.bumps[class.cursor];
            b.used = prune_nursery_chunks(b.used, &empty);
            b.spare = prune_nursery_chunks(b.spare, &empty);
            if b.next < b.end && gone(b.next) {
                // Its bump chunk went: the next allocation refills.
                b.next = 0;
                b.end = 0;
            }
            let mut filter = SlotFilter::default();
            filter.apply(&mut young_free[k], &empty, true);
            b.free = filter.first;
        }
        for i in (0..n).filter(|&i| empty[i]) {
            if retiring[i] {
                self.retire(i);
                continue;
            }
            let Some(c) = self.chunks.get(i) else {
                continue;
            };
            let (ptr, key) = (c.ptr, (c.meta.slot_size, c.meta.slot_align));
            let release = self
                .hooks()
                .release_pages
                .unwrap_or(crate::native::SlabFn::Native(
                    crate::native::bootstrap::release_pages,
                ));
            // SAFETY: the scan removed all links to this empty chunk.
            unsafe { release.call(services(None).as_ptr(), ptr as u64, CHUNK as u64) };
            self.set_released(i, true);
            match self.released.iter_mut().find(|(k, _)| *k == key) {
                Some((_, list)) => list.push(i),
                None => self.released.push((key, vec![i])),
            }
        }
        bytes
    }

    /// Hand chunk `i`, empty, to the process-wide stock: it leaves the
    /// directories and the recent-chunk cache, the slot walk and the
    /// release scan skip it ([`Self::released_mask`]), and this slab's
    /// drop gives it back no more ([`Self::retired`]). Its table entry
    /// stays (entries never move), naming memory that is not this slab's.
    fn retire(&mut self, i: usize) {
        let Some(c) = self.chunks.get(i) else { return };
        let start = c.ptr as u64;
        if self.chunks.published != 0 {
            global::remove(c, self.hooks().publish);
        }
        self.chunks
            .dir
            .unlink(start, i as u64 + 1, self.hooks().unlink_chunk);
        let entry = std::ptr::from_ref(c).cast_mut();
        for addr in [start, start + CHUNK as u64 - 1] {
            let _ = self.recent[Self::recent_index(addr)].compare_exchange(
                entry,
                std::ptr::null_mut(),
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
        }
        let ptr = c.ptr;
        self.set_released(i, true);
        if self.retired.len() <= i {
            self.retired.resize(i + 1, false);
        }
        self.retired[i] = true;
        reuse::give(reuse::Kind::Chunk, ptr, self.hooks().stock);
    }

    /// Address lies in the span of mapped chunks (cheap reject for values).
    #[inline]
    pub fn may_contain(&self, addr: u64) -> bool {
        self.chunks.may_contain(addr)
    }

    /// `[lo, hi)` of every chunk address, for a scan that tests many
    /// words while no chunk is mapped ([`Self::may_contain`] per word
    /// reloads them).
    pub fn bounds(&self) -> (u64, u64) {
        (
            self.chunks.lo.load(Ordering::Acquire),
            self.chunks.hi.load(Ordering::Acquire),
        )
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// True when `addr` is a slot origin in a mapped chunk (not necessarily
    /// live — poison is the header kind).
    #[inline]
    pub fn contains_slot(&self, addr: u64) -> bool {
        self.chunk_for(addr)
            .is_some_and(|(start, meta)| global::slot_at(meta, addr - start))
    }

    /// Whether `addr` lies in one of this slab's chunks (not another
    /// heap's).
    #[inline]
    #[cfg(debug_assertions)]
    pub fn owns(&self, addr: u64) -> bool {
        self.chunk_for(addr).is_some()
    }

    pub(super) fn slot_end(&self, start: u64) -> u64 {
        start + u64::from(self.chunk_for(start).expect("live slot").1.slot_size)
    }

    /// The origin of the slot of this slab's chunks that `addr` lies in,
    /// at its start or inside it (a conservative root word, which may
    /// point into an object): `None` outside every chunk, before the
    /// first slot and in a chunk's tail.
    #[cfg(debug_assertions)]
    pub fn slot_containing(&self, addr: u64) -> Option<u64> {
        let (start, meta) = self.chunk_for(addr)?;
        let rel = (addr - start).checked_sub(u64::from(meta.first_off))?;
        let size = u64::from(meta.slot_size);
        let slot = u64::from(meta.first_off) + rel / size * size;
        (slot + size <= CHUNK as u64).then_some(start + slot)
    }

    fn carve_page(&mut self, slot_size: usize, align: usize) -> NonNull<u8> {
        let key = (slot_size as u32, align as u32);
        if let Some((_, ptr)) = self.take_released(key) {
            return self.carve_slots(ptr, slot_size, align, false);
        }
        let ptr = reuse::chunk(self.hooks().stock);
        self.carve_slots(ptr, slot_size, align, true)
    }

    fn carve_slots(
        &mut self,
        ptr: *mut u8,
        slot_size: usize,
        align: usize,
        new_chunk: bool,
    ) -> NonNull<u8> {
        let first = align_up(ptr as usize, align);
        let first_off = first - ptr as usize;
        let end = ptr as usize + CHUNK;
        let key = (slot_size as u32, align as u32);
        assert!(
            first + slot_size <= end,
            "gc slab chunk smaller than one slot"
        );
        let hook = self.hooks().carve;
        let class = self.class_mut(key);
        let last = first + ((end - first) / slot_size - 1) * slot_size;
        let carve = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::carve,
        ));
        // SAFETY: the whole range is available, and every slot is
        // poisoned. Carve retains all slots after the first.
        let mut range = [first as u64, last as u64];
        unsafe {
            carve.call(
                std::ptr::null(),
                std::ptr::from_mut(class) as u64,
                range.as_mut_ptr() as u64,
            )
        };
        if new_chunk {
            self.chunks.push(Chunk::new(
                ptr,
                PageMeta::new(slot_size as u32, align as u32, first_off as u32),
            ));
        }
        NonNull::new(first as *mut u8).expect("a mapped slot")
    }

    #[inline]
    fn chunk_for(&self, addr: u64) -> Option<(u64, &PageMeta)> {
        let last = self.recent[Self::recent_index(addr)].load(Ordering::Relaxed);
        if !last.is_null() {
            let c = unsafe { &*last };
            let start = c.ptr as u64;
            if addr >= start && addr < start + CHUNK as u64 {
                return Some((start, &c.meta));
            }
        }
        if !self.chunks.may_contain(addr) {
            return None;
        }
        self.chunk_for_slow(addr)
    }

    #[inline(never)]
    fn chunk_for_slow(&self, addr: u64) -> Option<(u64, &PageMeta)> {
        let c = self.chunks.get(self.chunks.position(addr)?)?;
        self.recent[Self::recent_index(addr)]
            .store(std::ptr::from_ref(c).cast_mut(), Ordering::Relaxed);
        Some((c.ptr as u64, &c.meta))
    }

    fn recent_index(addr: u64) -> usize {
        (addr >> 16) as usize % RECENT
    }
}

impl Drop for Slab {
    fn drop(&mut self) {
        let id = self.chunks.published;
        let retired = std::mem::take(&mut self.retired);
        let own = |i: usize| !retired.get(i).copied().unwrap_or(false);
        if id != 0 {
            for (i, c) in self.chunks.segments().flatten().enumerate() {
                if own(i) {
                    global::remove(c, self.hooks().publish);
                }
            }
            global::free_id(id, self.hooks().heap_id);
        }
        for (i, c) in self.chunks.segments().flatten().enumerate() {
            if own(i) {
                reuse::give(reuse::Kind::Chunk, c.ptr, self.hooks().stock);
            }
        }
    }
}

/// Memory a dropped heap gives back for the next heap to take: its 64 KiB
/// chunks, and its [`ChunkDir`] levels, which it zeroed. A job's heap lives
/// as long as the job (an auto-par chunk, B2.4), and mapping and unmapping
/// each chunk anew costs more than the job's own work on a small one; an
/// unmap stops every thread to flush its TLB as well. A bounded stock: what
/// does not fit is unmapped.
mod reuse;
pub(super) use reuse::SpareMapping;

/// The [`OldSpace::small`] entry of class `key`, if it is a small 8-aligned one.
#[inline]
fn small_index((size, align): (u32, u32)) -> Option<usize> {
    let i = size as usize / 8;
    (align == 8 && size.is_multiple_of(8) && i < SMALL_CLASSES).then_some(i)
}

pub(super) fn slot_dims(layout: Layout) -> (usize, usize) {
    let align = layout.align();
    // Even a zero-sized payload must leave space for the free link.
    let size = layout
        .size()
        .max(FREE_LINK as usize + 8)
        .next_multiple_of(align);
    debug_assert!(size > 0 && size <= CHUNK);
    (size, align)
}

fn align_up(addr: usize, align: usize) -> usize {
    debug_assert!(align.is_power_of_two());
    (addr + align - 1) & !(align - 1)
}

/// A heap chunk's (or a directory level's) memory: OS pages
/// ([`crate::os_pages`]), zeroed: an untouched slot must read as a poisoned
/// header (`kind == 0`), or the slot walk would take it for a live object.
fn map_chunk(len: usize) -> *mut u8 {
    crate::os_pages::map(len)
}

fn unmap(ptr: *mut u8, len: usize) {
    // SAFETY: the slab's chunks and levels go back with the length they
    // were mapped with.
    unsafe { crate::os_pages::unmap(ptr, len) };
}

/// Give `len` bytes at `ptr` back: they read as zeros after.
fn release_pages(ptr: *mut u8, len: usize) {
    // SAFETY: an empty chunk's pages.
    unsafe { crate::os_pages::release(ptr, len) };
}

#[cfg(test)]
mod tests;

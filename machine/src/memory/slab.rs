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
        Self { ptr, #[cfg(target_pointer_width = "32")] ptr_high: 0, link: AtomicU64::new(0), index: 0, meta }
    }
}

/// Byte offsets in a chunk record of the chunk's address, its list link,
/// its first slot and the end of its last slot (`u32`s, from the chunk's
/// start), for the layout entries (`machine::layout_value`).
pub(crate) const CHUNK_PTR_OFFSET: usize = std::mem::offset_of!(Chunk, ptr);
pub(crate) const CHUNK_LINK_OFFSET: usize = std::mem::offset_of!(Chunk, link);
pub(crate) const CHUNK_FIRST_OFFSET: usize = std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, first_off);
pub(crate) const CHUNK_END_OFFSET: usize = std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, slots_end);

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

    fn split(addr: u64) -> Option<(usize, usize)> {
        let key = addr >> 16;
        let hi = (key >> DIR_BITS) as usize;
        (hi < DIR_LEN).then_some((hi, (key as usize) & (DIR_LEN - 1)))
    }

    /// A zeroed level: one a dropped heap gave back ([`reuse`]), else
    /// mapped as a chunk is (fresh pages, resident once touched). Through
    /// the allocator, a heap made after another was dropped (a job's, B2.4)
    /// would get the freed block back and pay to zero all of it.
    fn zeroed<T>(stock: Option<SlabFn>) -> *mut T {
        const { assert!(std::mem::size_of::<T>() <= reuse::LEVEL) };
        reuse::take(reuse::Kind::Level, stock).unwrap_or_else(|| map_chunk(reuse::LEVEL)).cast()
    }

    /// Take the entries [`Self::insert`] made for the chunk at `start` out
    /// again, so the levels go back zeroed ([`Self::drop`]).
    fn clear(&self, start: u64) {
        let root = self.root.load(Ordering::Acquire);
        if root.is_null() {
            return;
        }
        let mut key_addr = start & !0xffff;
        while key_addr < start + CHUNK as u64 {
            let Some((hi, lo)) = Self::split(key_addr) else {
                return;
            };
            let leaf = unsafe { &(*root)[hi] }.load(Ordering::Acquire);
            if !leaf.is_null() {
                unsafe { &(*leaf)[lo] }.store(0, Ordering::Relaxed);
            }
            key_addr += 1 << 16;
        }
    }

    /// Take chunk `index`, at `start`, out again, leaving the other chunk
    /// a bucket may hold ([`Slab::retire`]). Single writer.
    fn remove(&self, start: u64, index: usize) {
        let root = self.root.load(Ordering::Acquire);
        if root.is_null() {
            return;
        }
        let tag = index as u64 + 1;
        let mut key_addr = start & !0xffff;
        while key_addr < start + CHUNK as u64 {
            let Some((hi, lo)) = Self::split(key_addr) else {
                return;
            };
            let leaf = unsafe { &(*root)[hi] }.load(Ordering::Acquire);
            if !leaf.is_null() {
                let entry = unsafe { &(*leaf)[lo] };
                let cur = entry.load(Ordering::Relaxed);
                let (low, high) = (cur & 0xffff_ffff, cur >> 32);
                // The other chunk stays, in the low half where an insert
                // looks first.
                let left = if low == tag {
                    high
                } else if high == tag {
                    low
                } else {
                    cur
                };
                entry.store(left, Ordering::Release);
            }
            key_addr += 1 << 16;
        }
    }

    /// Single writer, like [`ChunkTable::push`].
    fn insert(&self, start: u64, index: usize) {
        let mut root = self.root.load(Ordering::Acquire);
        if root.is_null() {
            root = Self::zeroed(None);
            self.root.store(root, Ordering::Release);
        }
        let tag = index as u64 + 1;
        let mut key_addr = start & !0xffff;
        while key_addr < start + CHUNK as u64 {
            let Some((hi, lo)) = Self::split(key_addr) else {
                return;
            };
            let slot = unsafe { &(*root)[hi] };
            let mut leaf = slot.load(Ordering::Acquire);
            if leaf.is_null() {
                leaf = Self::zeroed(None);
                // SAFETY: single writer; `leaves` is only read by `Drop`.
                unsafe { (*self.leaves.get()).push((hi, leaf)) };
                slot.store(leaf, Ordering::Release);
            }
            let entry = unsafe { &(*leaf)[lo] };
            let cur = entry.load(Ordering::Relaxed);
            let packed = if cur & 0xffff_ffff == 0 {
                cur | tag
            } else {
                debug_assert!(cur >> 32 == 0, "more than two chunks in one 64 KiB bucket");
                cur | (tag << 32)
            };
            entry.store(packed, Ordering::Release);
            key_addr += 1 << 16;
        }
    }

    /// Candidate chunk indices for `addr` (at most two).
    fn candidates(&self, addr: u64) -> [usize; 2] {
        let none = [usize::MAX; 2];
        let root = self.root.load(Ordering::Acquire);
        let Some((hi, lo)) = Self::split(addr) else {
            return none;
        };
        if root.is_null() {
            return none;
        }
        let leaf = unsafe { &(*root)[hi] }.load(Ordering::Acquire);
        if leaf.is_null() {
            return none;
        }
        let e = unsafe { &(*leaf)[lo] }.load(Ordering::Acquire);
        let at = |t: u64| if t == 0 { usize::MAX } else { t as usize - 1 };
        [at(e & 0xffff_ffff), at(e >> 32)]
    }
}

impl ChunkDir {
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
pub(crate) const SLAB_LO_OFFSET: usize = std::mem::offset_of!(Slab, chunks) + std::mem::offset_of!(ChunkTable, lo);
pub(crate) const SLAB_HI_OFFSET: usize = std::mem::offset_of!(Slab, chunks) + std::mem::offset_of!(ChunkTable, hi);
/// Offset in a [`Slab`] of the pointer to its open region's cursors.
pub(crate) const SLAB_REGION_BUMPS_OFFSET: usize = std::mem::offset_of!(Slab, region_bumps);

pub(crate) const TABLE_SEGS: usize = std::mem::offset_of!(ChunkTable, segs);
pub(crate) const TABLE_LEN: usize = std::mem::offset_of!(ChunkTable, len);
pub(crate) const TABLE_LO: usize = std::mem::offset_of!(ChunkTable, lo);
pub(crate) const TABLE_HI: usize = std::mem::offset_of!(ChunkTable, hi);
pub(crate) const TABLE_ROOT: usize = std::mem::offset_of!(ChunkTable, dir) + std::mem::offset_of!(ChunkDir, root);
pub(crate) const CHUNK_BYTES: usize = std::mem::size_of::<Chunk>();
pub(crate) const CHUNK_INDEX: usize = std::mem::offset_of!(Chunk, index);
pub(crate) const CHUNK_SLOT_SIZE: usize = std::mem::offset_of!(Chunk, meta) + std::mem::offset_of!(PageMeta, slot_size);

/// The input record and up to two newly mapped leaf slots (one-based).
#[repr(C)]
struct Append {
    record: Chunk,
    leaves: [u64; 2],
}

use crate::native::SlabFn;

fn services(stock: Option<SlabFn>) -> [u64; 2] {
    [pages as *const () as u64, stock.and_then(|f| match f { SlabFn::Native(f) => Some(f), _ => None }).map_or(0, |f| f as *const () as u64)]
}

/// Page operations used by the MIR interpreter's embedded slab hooks.
///
/// # Safety
/// For release and unmap the address and size must name a live mapping
/// owned exclusively by the caller, with no remaining live slots.
pub unsafe fn interpret_slab_pages(id: u16, a: u64, b: u64) -> u64 {
    // SAFETY: the same contract as the compiled callback.
    unsafe { pages(u64::from(id), a, b, None) }
}

unsafe extern "C" fn pages(id: u64, a: u64, b: u64, stock: Option<crate::native::NativeSlabFn>) -> u64 {
    let stock = stock.map(SlabFn::Native);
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
    fn push(&mut self, mut c: Chunk) {
        let i = self.len.load(Ordering::Relaxed) as usize;
        let (k, off) = Self::seg_of(i);
        assert!(k < SEGS, "gc slab chunk table full");
        if let Some(add) = self.code.as_ref().and_then(|code| code.strategy().add_chunk) {
            let mut request = Append { record: c, leaves: [0; 2] };
            // SAFETY: this is the table's only writer. The compiled hook
            // initializes one record and publishes it before any directory
            // entry. The request belongs to this call only.
            let record = unsafe { add.call(services(self.code.as_ref().and_then(|code| code.strategy().stock)).as_ptr(), std::ptr::from_mut(self) as u64, std::ptr::from_mut(&mut request) as u64) };
            for slot in request.leaves.into_iter().filter(|&s| s != 0) {
                let hi = slot as usize - 1;
                let root = self.dir.root.load(Ordering::Acquire);
                // SAFETY: add_chunk just installed this leaf.
                let leaf = unsafe { &(*root)[hi] }.load(Ordering::Acquire);
                self.dir.leaves.get_mut().push((hi, leaf));
            }
            if self.published != 0 {
                // SAFETY: the published table record never moves.
                global::insert(self.published, unsafe { &*(record as *const Chunk) }, self.code.as_ref().and_then(|code| code.strategy().publish));
            }
            return;
        }
        c.index = i as u64;
        let mut seg = self.segs[k].load(Ordering::Relaxed);
        if seg.is_null() {
            seg = map_chunk(Self::seg_layout(k).size()).cast::<Chunk>();
            self.segs[k].store(seg, Ordering::Release);
        }
        let start = c.ptr as u64;
        unsafe { seg.add(off).write(c) };
        self.lo.fetch_min(start, Ordering::Release);
        self.hi.fetch_max(start + CHUNK as u64, Ordering::Release);
        self.len.store((i + 1) as u64, Ordering::Release);
        self.dir.insert(start, i);
        if self.published != 0 {
            // SAFETY: written above, and segments never move.
            global::insert(self.published, unsafe { &*seg.add(off) }, None);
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
        if let Some(find) = self.code.as_ref().and_then(|code| code.strategy().chunk_of) {
            // SAFETY: the entry reads this stable table with atomic loads.
            let tag = unsafe { find.call(std::ptr::null(), std::ptr::from_ref(self) as u64, addr) };
            return (tag as usize).checked_sub(1);
        }
        self.dir.candidates(addr).into_iter().find(|&i| {
            self.get(i).is_some_and(|c| {
                let start = c.ptr as u64;
                addr >= start && addr < start + CHUNK as u64
            })
        })
    }
}

impl Drop for ChunkTable {
    fn drop(&mut self) {
        for c in self.segments().flatten() {
            self.dir.clear(c.ptr as u64);
        }
        self.dir.recycle(self.code.as_ref().and_then(|code| code.strategy().stock));
        for (k, seg) in self.segs.iter().enumerate() {
            let seg = seg.load(Ordering::Relaxed);
            if !seg.is_null() {
                unmap(seg.cast(), Self::seg_layout(k).size());
            }
        }
    }
}

/// A FIFO of addresses under its owner's lock. Native queues keep their
/// program alive through the last page unmap. The interpreter keeps the
/// same insertion order without exposing its storage to native code.
pub(super) struct WordQueue {
    code: Option<std::sync::Arc<crate::native::NativeCode>>,
    pages: [u64; 2],
    len: usize,
    fallback: Vec<u64>,
}

impl WordQueue {
    pub(super) const fn new() -> Self {
        Self { code: None, pages: [0; 2], len: 0, fallback: Vec::new() }
    }

    pub(super) fn set_code(&mut self, code: Option<&std::sync::Arc<crate::native::NativeCode>>) {
        if self.len == 0 {
            self.code = code.filter(|c| {
                let t = c.strategy();
                t.enqueue.is_some() && t.drain.is_some()
            }).cloned();
        }
    }

    pub(super) fn push(&mut self, addr: u64) {
        if let Some(enqueue) = self.code.as_ref().and_then(|code| code.strategy().enqueue) {
            // SAFETY: this queue owns both endpoints and all linked pages.
            unsafe { enqueue.call(services(None).as_ptr(), self.pages.as_mut_ptr() as u64, addr) };
        } else {
            self.fallback.push(addr);
        }
        self.len += 1;
    }

    pub(super) fn take(&mut self) -> Vec<u64> {
        let n = std::mem::take(&mut self.len);
        if n == 0 { return Vec::new(); }
        if let Some(drain) = self.code.as_ref().and_then(|code| code.strategy().drain) {
            let mut out = vec![0u64; n];
            let start = out.as_mut_ptr() as u64;
            // SAFETY: one output word per push. The queue is exclusive
            // until the hook has reset its endpoints and freed every page.
            let end = unsafe { drain.call(services(None).as_ptr(), self.pages.as_mut_ptr() as u64, start) };
            assert_eq!(end - start, n as u64 * 8);
            out
        } else {
            std::mem::take(&mut self.fallback)
        }
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }
}

impl Drop for WordQueue {
    fn drop(&mut self) {
        if self.pages[0] != 0 { self.take(); }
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
mod global {
    use super::{CHUNK, Chunk, DIR_LEN, DirLeafPair, HeapId, Layout, MAX_HEAPS, PageMeta};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};

    static ROOT: [AtomicPtr<DirLeafPair>; DIR_LEN] = [const { AtomicPtr::new(std::ptr::null_mut()) }; DIR_LEN];
    /// Set once any heap publishes, so a program that never shares pays one
    /// load on a lookup miss.
    static ANY: AtomicBool = AtomicBool::new(false);
    /// Heap ids in use, `1..MAX_HEAPS` (0: unpublished).
    static IDS: Mutex<[bool; MAX_HEAPS]> = Mutex::new([false; MAX_HEAPS]);
    /// Per heap id: the objects another thread took the last owner of,
    /// for the owning heap to free ([`super::remote_free`]). The lists
    /// allocate their first page on the first handover.
    static REMOTE_DUE: [AtomicBool; MAX_HEAPS] = [const { AtomicBool::new(false) }; MAX_HEAPS];
    static REMOTE_LIST: [Mutex<super::WordQueue>; MAX_HEAPS] = [const { Mutex::new(super::WordQueue::new()) }; MAX_HEAPS];

    pub(super) fn remote_list(id: HeapId) -> &'static Mutex<super::WordQueue> {
        &REMOTE_LIST[id as usize]
    }

    /// `[lo, hi)` of every published chunk ever: a cheap reject that only
    /// grows. Native code's object test reads it too
    /// ([`super::published_span`]).
    #[repr(C)]
    pub(super) struct Span {
        pub(super) lo: AtomicU64,
        pub(super) hi: AtomicU64,
    }
    pub(super) static SPAN: Span = Span { lo: AtomicU64::new(u64::MAX), hi: AtomicU64::new(0) };

    /// A chunk entry's address bits; the heap id sits above them.
    const PTR_BITS: u32 = 48;
    const PTR_MASK: u64 = (1 << PTR_BITS) - 1;

    pub(super) fn alloc_id(hook: Option<super::SlabFn>) -> HeapId {
        let mut ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reserve) = hook {
            // SAFETY: the id lock covers all 4096 bytes, and the hook
            // sets only a previously unused id to true.
            let id = unsafe { reserve.call(std::ptr::null(), ids.as_mut_ptr() as u64, 0) };
            assert_ne!(id, 0, "no free heap id");
            return id as HeapId;
        }
        let Some(id) = (1..MAX_HEAPS).find(|&i| !ids[i]) else {
            panic!("more than {} thread heaps hold values that are still alive", MAX_HEAPS - 1);
        };
        ids[id] = true;
        id as HeapId
    }

    pub(super) fn free_id(id: HeapId, hook: Option<super::SlabFn>) {
        XLIVE[id as usize].store(0, Ordering::Release);
        ORPHANED[id as usize].store(false, Ordering::Release);
        *remote_list(id).lock().unwrap_or_else(|e| e.into_inner()) = super::WordQueue::new();
        REMOTE_DUE[id as usize].store(false, Ordering::Release);
        let mut ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(release) = hook {
            // SAFETY: release a valid reserved id under the same lock.
            unsafe { release.call(std::ptr::null(), ids.as_mut_ptr() as u64, u64::from(id)) };
        } else {
            ids[id as usize] = false;
        }
    }

    pub(super) fn remote_push(id: HeapId, addr: u64) {
        remote_list(id).lock().unwrap_or_else(|e| e.into_inner()).push(addr);
        REMOTE_DUE[id as usize].store(true, Ordering::Release);
        if ORPHANED[id as usize].load(Ordering::Acquire) {
            ORPHAN_DUE.store(true, Ordering::Release);
        }
    }

    /// Per heap id: how many of its objects other heaps may name
    /// ([`super::super::FLAG_XHEAP`]) are alive. A heap whose thread ends
    /// with some still alive outlives it as an orphan.
    static XLIVE: [AtomicU64; MAX_HEAPS] = [const { AtomicU64::new(0) }; MAX_HEAPS];
    /// Per heap id: its thread ended and it lives on as an orphan.
    static ORPHANED: [AtomicBool; MAX_HEAPS] = [const { AtomicBool::new(false) }; MAX_HEAPS];
    /// Some orphan has objects to free ([`remote_push`]).
    static ORPHAN_DUE: AtomicBool = AtomicBool::new(false);

    pub(super) fn xlive_add(id: HeapId, n: u64) {
        XLIVE[id as usize].fetch_add(n, Ordering::AcqRel);
    }

    pub(super) fn xlive_sub(id: HeapId) {
        XLIVE[id as usize].fetch_sub(1, Ordering::AcqRel);
    }

    pub(super) fn xlive(id: HeapId) -> u64 {
        XLIVE[id as usize].load(Ordering::Acquire)
    }

    pub(super) fn set_orphaned(id: HeapId, on: bool) {
        ORPHANED[id as usize].store(on, Ordering::Release);
        if on && remote_due(id) {
            ORPHAN_DUE.store(true, Ordering::Release);
        }
    }

    pub(super) fn orphan_due() -> bool {
        ORPHAN_DUE.load(Ordering::Acquire)
    }

    pub(super) fn take_orphan_due() -> bool {
        ORPHAN_DUE.load(Ordering::Acquire) && ORPHAN_DUE.swap(false, Ordering::AcqRel)
    }

    pub(super) fn remote_due(id: HeapId) -> bool {
        id != 0 && REMOTE_DUE[id as usize].load(Ordering::Acquire)
    }

    pub(super) fn remote_take(id: HeapId) -> Vec<u64> {
        REMOTE_DUE[id as usize].store(false, Ordering::Release);
        remote_list(id).lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    fn split(addr: u64) -> Option<(usize, usize)> {
        let key = addr >> 16;
        let hi = (key >> super::DIR_BITS) as usize;
        (hi < DIR_LEN).then_some((hi, (key as usize) & (DIR_LEN - 1)))
    }

    fn leaf(hi: usize, create: bool) -> *mut DirLeafPair {
        let slot = &ROOT[hi];
        let leaf = slot.load(Ordering::Acquire);
        if !leaf.is_null() || !create {
            return leaf;
        }
        let layout = Layout::new::<DirLeafPair>();
        // SAFETY: a zeroed array of atomics is all empty buckets.
        let fresh = unsafe { std::alloc::alloc_zeroed(layout) }.cast::<DirLeafPair>();
        if fresh.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        match slot.compare_exchange(std::ptr::null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => fresh,
            Err(won) => {
                unsafe { std::alloc::dealloc(fresh.cast(), layout) };
                won
            }
        }
    }

    /// The buckets a chunk at `start` covers (one or two).
    fn buckets(start: u64) -> impl Iterator<Item = (usize, usize)> {
        let first = start & !0xffff;
        (0..2u64).map(move |k| first + (k << 16)).filter(move |&b| b < start + CHUNK as u64).filter_map(split)
    }

    pub(super) fn insert(id: HeapId, chunk: &Chunk, hook: Option<super::SlabFn>) {
        let start = chunk.ptr as u64;
        let entry = std::ptr::from_ref(chunk) as u64;
        assert!(entry <= PTR_MASK, "a chunk entry above the directory's address bits");
        let word = (u64::from(id) << PTR_BITS) | entry;
        for (hi, lo) in buckets(start) {
            let leaf = leaf(hi, true);
            // SAFETY: leaves are never freed.
            let pair = unsafe { &(*leaf)[lo] };
            let placed = if let Some(publish) = hook {
                // SAFETY: both entries are atomic and live permanently.
                unsafe { publish.call(std::ptr::null(), pair.as_ptr() as u64, word) != 0 }
            } else {
                pair.iter().any(|e| e.compare_exchange(0, word, Ordering::AcqRel, Ordering::Acquire).is_ok())
            };
            assert!(placed, "more than two published chunks in one 64 KiB bucket");
        }
        SPAN.lo.fetch_min(start, Ordering::AcqRel);
        SPAN.hi.fetch_max(start + CHUNK as u64, Ordering::AcqRel);
        ANY.store(true, Ordering::Release);
    }

    pub(super) fn remove(chunk: &Chunk, hook: Option<super::SlabFn>) {
        let entry = std::ptr::from_ref(chunk) as u64 & PTR_MASK;
        for (hi, lo) in buckets(chunk.ptr as u64) {
            let leaf = leaf(hi, false);
            if leaf.is_null() {
                continue;
            }
            let pair = unsafe { &(*leaf)[lo] };
            if let Some(remove) = hook {
                // SAFETY: the untagged pointer removes only the matching entry.
                unsafe { remove.call(std::ptr::null(), pair.as_ptr() as u64, entry) };
                continue;
            }
            for e in pair {
                let cur = e.load(Ordering::Acquire);
                if cur & PTR_MASK == entry {
                    let _ = e.compare_exchange(cur, 0, Ordering::AcqRel, Ordering::Acquire);
                }
            }
        }
    }

    #[inline]
    pub(super) fn may_contain(addr: u64) -> bool {
        ANY.load(Ordering::Acquire) && addr >= SPAN.lo.load(Ordering::Acquire) && addr < SPAN.hi.load(Ordering::Acquire)
    }

    /// The id of the published heap with an object slot at `addr`.
    pub(super) fn owner_of_slot(addr: u64) -> Option<HeapId> {
        if !may_contain(addr) {
            return None;
        }
        let (hi, lo) = split(addr)?;
        let leaf = leaf(hi, false);
        if leaf.is_null() {
            return None;
        }
        let pair = unsafe { &(*leaf)[lo] };
        pair.iter().find_map(|e| {
            let w = e.load(Ordering::Acquire);
            if w == 0 {
                return None;
            }
            // SAFETY: a published chunk's entry lives while its slab does
            // (see the module note).
            let c = unsafe { &*((w & PTR_MASK) as *const Chunk) };
            let start = c.ptr as u64;
            (addr >= start && addr < start + CHUNK as u64 && slot_at(&c.meta, addr - start)).then_some((w >> PTR_BITS) as HeapId)
        })
    }

    /// Whether offset `off` of a chunk with `meta` starts a whole slot.
    pub(super) fn slot_at(meta: &PageMeta, off: u64) -> bool {
        let off = off as u32;
        off >= meta.first_off
            && meta.is_slot_offset(off - meta.first_off)
            && (off as usize) + (meta.slot_size as usize) <= CHUNK
    }
}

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
    let Some(id) = global::owner_of_slot(addr) else { return false };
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
        // SAFETY: only called on a slot in an old class's free list,
        // before any of the pages holding that list are released.
        unsafe { ((addr + FREE_LINK) as *const u64).read_unaligned() }
    }

    fn link(addr: u64, next: u64) {
        debug_assert_ne!(addr, 0);
        // SAFETY: the owner has exclusive use of a poisoned slot. A
        // pointer fits after the header, including on 32-bit targets.
        unsafe { ((addr + FREE_LINK) as *mut u64).write_unaligned(next) };
    }

    fn prepend(&mut self, head: u64) {
        if head == 0 { return }
        let mut tail = head;
        while Self::next(tail) != 0 { tail = Self::next(tail); }
        Self::link(tail, self.head);
        self.head = head;
    }

    fn retain(&mut self, keep: impl Fn(u64) -> bool) {
        let mut at = self.head;
        let mut prev = 0;
        while at != 0 {
            let next = Self::next(at);
            if keep(at) {
                prev = at;
            } else if prev == 0 {
                self.head = next;
            } else {
                Self::link(prev, next);
            }
            at = next;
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
        Self { small: [0; SMALL_CLASSES], len: 0, classes: [FreeClass::default(); 255], overflow: None }
    }

    fn class(&mut self, key: (u32, u32), hook: Option<crate::native::SlabFn>) -> &mut FreeClass {
        let packed = u64::from(key.0) | (u64::from(key.1) << 32);
        if let Some(find) = hook {
            // SAFETY: exclusive table, and the compiled entry returns
            // the matching record inside it or zero if it is full.
            let ptr = unsafe { find.call(std::ptr::null(), std::ptr::from_mut(self) as u64, packed) };
            if ptr == 0 {
                return self.overflow.get_or_insert_with(|| Box::new(Self::new())).class(key, hook);
            }
            return unsafe { &mut *(ptr as *mut FreeClass) };
        }
        let n = self.len as usize;
        let small = small_index(key);
        let found = match small {
            Some(i) => (self.small[i] as usize).checked_sub(1),
            None => self.classes[..n].iter().position(|c| c.key == packed),
        };
        if let Some(i) = found {
            return &mut self.classes[i];
        }
        if n == self.classes.len() {
            return self.overflow.get_or_insert_with(|| Box::new(Self::new())).class(key, hook);
        }
        self.classes[n].key = packed;
        self.len += 1;
        if let Some(i) = small { self.small[i] = self.len as u8; }
        &mut self.classes[n]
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

/// Keep the chunks of the nursery list at `head` that `keep` takes (by
/// index), in order.
fn retain_list(head: &mut u64, mut keep: impl FnMut(usize) -> bool) {
    let mut kept: Vec<u64> = Vec::new();
    let mut c = *head;
    while c != 0 {
        // SAFETY: as in `list_indices`.
        let r = unsafe { record(c) };
        if keep(r.index as usize) {
            kept.push(c);
        }
        c = r.link.load(Ordering::Relaxed);
    }
    let mut next = 0;
    for &c in kept.iter().rev() {
        // SAFETY: as above.
        unsafe { record(c) }.link.store(next, Ordering::Relaxed);
        next = c;
    }
    *head = next;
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
            global::remote_list(id).lock().unwrap_or_else(|e| e.into_inner()).set_code(self.code());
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
        if self.chunks.published == 0 { 0 } else { global::xlive(self.chunks.published) }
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
        self.bumps.iter().all(|b| b.next == 0 && b.end == 0 && b.free == 0)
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
            other.chunks.dir.clear(c.ptr as u64);
            at.push(self.chunks.len());
            self.chunks.push(Chunk::new(c.ptr, PageMeta::new(c.meta.slot_size, c.meta.slot_align, c.meta.first_off)));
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
                if let Some(absorb) = hook {
                    // SAFETY: the source has transferred all these slots to us.
                    unsafe { absorb.call(std::ptr::null(), std::ptr::from_mut(dst) as u64, class.head) };
                } else {
                    dst.prepend(class.head);
                }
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
            global::remote_list(self.chunks.published).lock().unwrap_or_else(|e| e.into_inner()).set_code(Some(code));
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
        let bump = &mut self.bumps[cursor];
        if bump.next + slot_size as u64 <= bump.end {
            let p = bump.next;
            bump.next += slot_size as u64;
            return Some(unsafe { NonNull::new_unchecked(p as *mut u8) });
        }
        if bump.free != 0 {
            let p = bump.free;
            // SAFETY: a freed young slot holds the next one's address
            // at `FREE_LINK` (`free_young`).
            bump.free = unsafe { *((p + FREE_LINK) as *const u64) };
            return Some(unsafe { NonNull::new_unchecked(p as *mut u8) });
        }
        None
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
        assert!(cursor < YOUNG_CLASSES, "more than {YOUNG_CLASSES} nursery size classes");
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

    /// The refill of a class whose chunk and freed slots are spent, where
    /// no strategy code does it (`mem_slab::refill`, which this mirrors:
    /// the engines without native code until step 9f of
    /// `docs/internals/memory-in-coil.md`): the next spare chunk, after a
    /// fresh one is added when none waits.
    #[inline(never)]
    fn young_refill(&mut self, slot_size: usize, align: usize) -> NonNull<u8> {
        let at = self.young_class_at(slot_size, align);
        if self.bumps[at].spare == 0 {
            self.add_spare_chunk(at);
        }
        self.refill_from_spare(at).expect("a spare nursery chunk")
    }

    /// Move class `cursor`'s next spare chunk to its used list and point
    /// the cursor past its first slot, which it returns: `None` with no
    /// spare chunk. `mem_slab::refill` in Rust.
    fn refill_from_spare(&mut self, cursor: usize) -> Option<NonNull<u8>> {
        let b = &mut self.bumps[cursor];
        let at = b.spare;
        if at == 0 {
            return None;
        }
        // SAFETY: the spare list holds records of this slab's table.
        let c = unsafe { record(at) };
        b.spare = c.link.load(Ordering::Relaxed);
        c.link.store(b.used, Ordering::Relaxed);
        b.used = at;
        let base = c.ptr as u64;
        let first = base + u64::from(c.meta.first_off);
        b.next = first + u64::from(c.meta.slot_size);
        b.end = base + u64::from(c.meta.slots_end);
        NonNull::new(first as *mut u8)
    }

    /// Put a chunk for nursery class `cursor` on its spare list: a released
    /// one of its size class, a chunk of the process-wide stock or a new
    /// mapping. The runtime calls it when the strategy's `refill` finds no
    /// spare chunk (steps 9b and 9d of `docs/internals/memory-in-coil.md`
    /// move the mapping and the stock to Coil).
    pub fn add_spare_chunk(&mut self, cursor: usize) {
        let (slot_size, align) = (self.young[cursor].key.0 as usize, self.young[cursor].key.1 as usize);
        let i = self.map_young_chunk(slot_size, align);
        self.push_spare(cursor, i);
    }

    /// The address of chunk `i`'s record.
    fn record_addr(&self, i: usize) -> u64 {
        self.chunks.get(i).map_or(0, |c| std::ptr::from_ref(c) as u64)
    }

    /// Push chunk `i` on class `cursor`'s spare list.
    fn push_spare(&mut self, cursor: usize, i: usize) {
        let at = self.record_addr(i);
        debug_assert!(at != 0, "spare chunk {i} is not in the table");
        if let Some(push) = self.hooks().spare {
            // SAFETY: the owner links a reset chunk of this class.
            unsafe { push.call(std::ptr::null(), std::ptr::from_mut(&mut self.bumps[cursor]) as u64, at) };
            return;
        }
        let b = &mut self.bumps[cursor];
        // SAFETY: a record of this slab's table.
        unsafe { record(at) }.link.store(b.spare, Ordering::Relaxed);
        b.spare = at;
    }

    /// Take the next chunk off class `cursor`'s spare list.
    fn pop_spare(&mut self, cursor: usize) -> Option<usize> {
        if let Some(pop) = self.hooks().spare {
            // SAFETY: the spare list contains stable chunk records.
            let tag = unsafe { pop.call(std::ptr::null(), std::ptr::from_mut(&mut self.bumps[cursor]) as u64, 0) };
            return (tag as usize).checked_sub(1);
        }
        let b = &mut self.bumps[cursor];
        if b.spare == 0 {
            return None;
        }
        // SAFETY: the spare list holds records of this slab's table.
        let c = unsafe { record(b.spare) };
        b.spare = c.link.load(Ordering::Relaxed);
        Some(c.index as usize)
    }

    /// A chunk of the class for the nursery: a released one of that class,
    /// else a new mapping. Its slots stay off the free lists.
    fn map_young_chunk(&mut self, slot_size: usize, align: usize) -> usize {
        let key = (slot_size as u32, align as u32);
        if let Some((_, list)) = self.released.iter_mut().find(|(k, _)| *k == key)
            && let Some(i) = list.pop()
        {
            self.set_released(i, false);
            i
        } else {
            // The page provider guarantees 4096-byte alignment. Let
            // add_chunk obtain the mapping unless stronger alignment
            // requires computing the offset from its actual base here.
            let ptr = if align <= 4096 && self.chunks.code.as_ref().is_some_and(|c| c.strategy().add_chunk.is_some()) {
                std::ptr::null_mut()
            } else {
                reuse::chunk(self.hooks().stock)
            };
            let first_off = align_up(ptr as usize, align) - ptr as usize;
            self.chunks.push(Chunk::new(ptr, PageMeta::new(slot_size as u32, align as u32, first_off as u32)));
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
            let bump = &mut self.bumps[cursor];
            // SAFETY: the slot is this class's, freed and poisoned; its
            // first payload word is free to hold the link.
            unsafe { *((ptr.as_ptr() as u64 + FREE_LINK) as *mut u64) = bump.free };
            bump.free = ptr.as_ptr() as u64;
        }
    }

    /// Push `ptr`, a poisoned young slot of the class whose cursor is
    /// `cursor` (one [`FREE_LINK`] fits in), on that class's free list.
    ///
    /// # Safety
    /// `ptr` is a freed slot of that class.
    #[inline]
    pub unsafe fn push_young_free(&mut self, cursor: usize, ptr: NonNull<u8>) {
        self.debug_check_class(self.young[cursor].key, ptr);
        let bump = &mut self.bumps[cursor];
        // SAFETY: the caller's; its first payload word holds the link.
        unsafe { *((ptr.as_ptr() as u64 + FREE_LINK) as *mut u64) = bump.free };
        bump.free = ptr.as_ptr() as u64;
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
            if let Some(span) = self.hooks().span {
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
                continue;
            }
            // Oldest first, the current chunk last, as they were taken.
            let mut used = list_indices(self.bumps[class.cursor].used);
            used.reverse();
            let last = used.len();
            for (n, &i) in used.iter().enumerate() {
                let Some(c) = self.chunks.get(i) else {
                    continue;
                };
                let size = u64::from(c.meta.slot_size);
                let first = c.ptr as u64 + u64::from(c.meta.first_off);
                let end = if n + 1 == last {
                    self.bumps[class.cursor].next
                } else {
                    first + (CHUNK as u64 - u64::from(c.meta.first_off)) / size * size
                };
                out.push((i, first, end, size));
            }
        }
        out
    }

    /// End of the last slot of chunk `i` (a promoted chunk's unused tail).
    pub fn chunk_slots_end(&self, i: usize) -> u64 {
        let c = self.chunks.get(i).expect("chunk");
        c.ptr as u64 + u64::from(c.meta.slots_end)
    }

    /// End a promotion: `promoted` chunks join the old space with `free`
    /// (their dead and never-used slots) on the free lists, and every other
    /// chunk in use is reset for reuse (its slots must already be
    /// poisoned). The current chunks restart empty.
    pub fn finish_young(&mut self, promoted: &[usize], free: Vec<NonNull<u8>>) {
        for class in &self.young {
            let b = &mut self.bumps[class.cursor];
            // Oldest first, as the spare list took them before.
            let mut used = list_indices(b.used);
            used.reverse();
            b.used = 0;
            for i in used {
                if !promoted.contains(&i) {
                    let at = std::ptr::from_ref(self.chunks.get(i).expect("young chunk")) as u64;
                    // SAFETY: a record of this slab's table.
                    unsafe { record(at) }.link.store(b.spare, Ordering::Relaxed);
                    b.spare = at;
                }
            }
            *b = Bump { spare: b.spare, ..Bump::default() };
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
            self.region_saved.push((frame, std::mem::take(&mut self.region_used)));
        }
        self.region_depth += 1;
    }

    fn switch_region(&mut self, frame: Option<&mut [Bump; YOUNG_CLASSES]>) {
        if let Some(switch) = self.hooks().region_switch {
            let saved = frame.map_or(0, |f| f.as_mut_ptr() as u64);
            // SAFETY: both arrays are exclusive and have 32 cursors.
            unsafe { switch.call(std::ptr::null(), self.region_bumps.as_mut_ptr() as u64, saved) };
        } else if let Some(saved) = frame {
            std::mem::swap(&mut *self.region_bumps, saved);
        } else {
            *self.region_bumps = [Bump::default(); YOUNG_CLASSES];
        }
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
        let (slot_size, align) = (self.young[class].key.0 as usize, self.young[class].key.1 as usize);
        let i = match self.pop_spare(class) {
            Some(i) => i,
            None => self.map_young_chunk(slot_size, align),
        };
        if self.region_mask.len() <= i {
            self.region_mask.resize(i + 1, false);
        }
        self.region_mask[i] = true;
        self.region_used.push((class, i));
        if let Some(refill) = self.hooks().region_refill {
            let rec = self.record_addr(i);
            let cursor = std::ptr::from_mut(&mut self.region_bumps[class]) as u64;
            // SAFETY: an empty chunk of this class and its exclusive cursor.
            return NonNull::new(unsafe { refill.call(std::ptr::null(), cursor, rec) } as *mut u8);
        }
        let c = self.chunks.get(i).expect("region chunk");
        let first = c.ptr as u64 + u64::from(c.meta.first_off);
        let slots = (CHUNK as u64 - u64::from(c.meta.first_off)) / slot_size as u64;
        self.region_bumps[class] = Bump {
            next: first + slot_size as u64,
            end: first + slots * slot_size as u64,
            ..Bump::default()
        };
        // SAFETY: a slot of a mapped chunk.
        Some(unsafe { NonNull::new_unchecked(first as *mut u8) })
    }

    /// The open region's chunks as [`Self::young_spans`] gives the
    /// nursery's: `(chunk index, first slot, end, slot size)`.
    pub fn region_spans(&self) -> Vec<(usize, u64, u64, u64)> {
        let mut out = Vec::with_capacity(self.region_used.len());
        for (n, &(class, i)) in self.region_used.iter().enumerate() {
            let Some(c) = self.chunks.get(i) else { continue };
            let size = u64::from(c.meta.slot_size);
            let first = c.ptr as u64 + u64::from(c.meta.first_off);
            // The class's current chunk is the last of its class here.
            let current = !self.region_used[n + 1..].iter().any(|&(k, _)| k == class);
            if let Some(span) = self.hooks().span {
                let mut words = [if current { self.region_bumps[class].next } else { 0 }, 0, 0, 0];
                // SAFETY: one region record and four output words.
                unsafe { span.call(std::ptr::null(), std::ptr::from_ref(c) as u64, words.as_mut_ptr() as u64) };
                out.push((words[0] as usize, words[1], words[2], words[3]));
                continue;
            }
            let end = if current {
                self.region_bumps[class].next
            } else {
                first + (CHUNK as u64 - u64::from(c.meta.first_off)) / size * size
            };
            out.push((i, first, end, size));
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
            && self.chunks.position(addr).is_some_and(|i| self.region_mask.get(i).copied().unwrap_or(false))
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
            let top = if let Some(enter) = self.hooks().next_slot {
                let mut out = [0u64; 2];
                // SAFETY: an immutable record and two output words.
                let top = unsafe { enter.call(std::ptr::null(), std::ptr::from_ref(c) as u64, out.as_mut_ptr() as u64) };
                [cur.first, cur.slot_size] = out;
                top
            } else {
                cur.first = c.ptr as u64 + u64::from(c.meta.first_off);
                cur.slot_size = u64::from(c.meta.slot_size);
                let end = c.ptr as u64 + u64::from(c.meta.slots_end);
                if end == cur.first { 0 } else { end - cur.slot_size }
            };
            if top == 0 { continue; }
            cur.next = top.saturating_sub(cur.slot_size);
            return Some(top);
        }
    }

    fn hooks(&self) -> crate::native::StrategyTable {
        self.chunks.code.as_ref().map_or_else(Default::default, |c| c.strategy())
    }

    #[inline]
    fn class_mut(&mut self, key: (u32, u32)) -> &mut FreeClass {
        assert!(key.0 as usize >= FREE_LINK as usize + 8);
        let lookup = self.hooks().old_class;
        self.old.get_or_insert_with(|| Box::new(OldSpace::new())).class(key, lookup)
    }

    #[inline]
    pub fn alloc(&mut self, layout: Layout) -> NonNull<u8> {
        let (size, align) = slot_dims(layout);
        let hook = self.hooks().alloc_old;
        let class = self.class_mut((size as u32, align as u32));
        let p = if let Some(pop) = hook {
            // SAFETY: the class owns the linked slots until the pop.
            unsafe { pop.call(std::ptr::null(), std::ptr::from_mut(class) as u64, 0) }
        } else {
            let p = class.head;
            if p != 0 { class.head = FreeClass::next(p); }
            p
        };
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
        self.debug_check_class(key, ptr);
        let hook = self.hooks().free;
        let class = self.class_mut(key);
        let addr = ptr.as_ptr() as u64;
        if let Some(push) = hook {
            // SAFETY: a poisoned slot whose payload is no longer live.
            unsafe { push.call(std::ptr::null(), std::ptr::from_mut(class) as u64, addr) };
        } else {
            FreeClass::link(addr, class.head);
            class.head = addr;
        }
    }

    /// Debug builds: `ptr` is a slot of a chunk of class `key`.
    #[inline]
    fn debug_check_class(&self, key: (u32, u32), ptr: NonNull<u8>) {
        if cfg!(debug_assertions) {
            let meta = self.chunk_for(ptr.as_ptr() as u64).map(|(_, m)| (m.slot_size, m.slot_align));
            debug_assert_eq!(meta, Some(key), "slot {ptr:p} freed into another size class");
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

    /// Hand up to `max` chunks with no live slot to the process-wide stock
    /// ([`reuse`]), for the next heap a job makes to take: a heap that takes
    /// over job heaps ([`Self::absorb`]) would otherwise keep every chunk
    /// they mapped while new jobs map fresh ones (#2927). A chunk handed on
    /// leaves this slab for good ([`Self::retired`]). Returns how many went.
    pub fn give_back_empty_chunks(&mut self, max: usize) -> usize {
        let room = reuse::room(reuse::Kind::Chunk).min(max);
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
        let mut tally = |addr: u64, k: usize| {
            let i = position(chunks, addr);
            if let Some(i) = i {
                free[i] += k as u64;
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
        let mut young_free: Vec<Vec<(u64, usize)>> = Vec::with_capacity(self.young.len());
        for class in &self.young {
            let b = self.bumps[class.cursor];
            let mut list = Vec::new();
            let mut p = b.free;
            while p != 0 {
                let i = tally(p, 1);
                list.push((p, i.unwrap_or(usize::MAX)));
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
        if let Some(scan) = self.hooks().scan {
            for class in &self.young {
                for i in list_indices(self.bumps[class.cursor].spare) {
                    free[i] = u64::MAX;
                }
            }
            for (i, released) in self.released_mask.iter().take(n).enumerate() {
                if *released { free[i] = u64::MAX - 1; }
            }
            let mut start = 0;
            for seg in self.chunks.segments() {
                let mut request = [
                    seg.len() as u64, free[start..].as_ptr() as u64,
                    empty[start..].as_mut_ptr() as u64, retiring[start..].as_mut_ptr() as u64,
                    retire as u64, release as u64,
                ];
                // SAFETY: each array covers this segment. The hook writes only
                // one to the bool arrays and updates the two budgets.
                bytes += unsafe { scan.call(std::ptr::null(), seg.as_ptr() as u64, request.as_mut_ptr() as u64) } as usize;
                retire = request[4] as usize;
                release = request[5] as usize;
                start += seg.len();
            }
        } else {
            for (i, e) in empty.iter_mut().enumerate() {
                let Some(c) = self.chunks.get(i) else { continue };
                let slots = (CHUNK - c.meta.first_off as usize) / c.meta.slot_size as usize;
                *e = free[i] == slots as u64 && !self.released_mask.get(i).copied().unwrap_or(false);
            }
            for class in &self.young {
                for i in list_indices(self.bumps[class.cursor].spare) {
                    if !self.released_mask.get(i).copied().unwrap_or(false) {
                        empty[i] = true;
                    }
                }
            }
            // Which empty chunks go, and how: retired first, then released.
            for i in 0..n {
                if !empty[i] {
                    continue;
                }
                if retire > 0 {
                    retire -= 1;
                    retiring[i] = true;
                } else if release > 0 {
                    release -= 1;
                } else {
                    // Kept as it is: its slots stay on the lists.
                    empty[i] = false;
                    continue;
                }
                bytes += CHUNK;
            }
        }
        if bytes == 0 {
            return 0;
        }
        // Their slots leave the lists while the chunks are still this
        // slab's (a released page reads as zeros, a retired chunk is
        // another heap's once it is in the stock).
        let chunks = &self.chunks;
        let gone = |addr: u64| position(chunks, addr).is_some_and(|i| empty[i]);
        let mut group = self.old.as_deref_mut();
        while let Some(old) = group {
            for class in &mut old.classes[..old.len as usize] {
                class.retain(|p| !gone(p));
            }
            group = old.overflow.as_deref_mut();
        }
        for (k, class) in self.young.iter().enumerate() {
            let b = &mut self.bumps[class.cursor];
            retain_list(&mut b.used, |i| !empty[i]);
            retain_list(&mut b.spare, |i| !empty[i]);
            if b.next < b.end && gone(b.next) {
                // Its bump chunk went: the next allocation refills.
                b.next = 0;
                b.end = 0;
            }
            // Unlink the freed slots that go, keeping the others' order:
            // only a kept slot whose next one went is written.
            let list = &young_free[k];
            let going = |&(_, i): &(u64, usize)| i != usize::MAX && empty[i];
            if !list.iter().any(going) {
                continue;
            }
            let mut prev: Option<usize> = None;
            for j in 0..list.len() {
                if going(&list[j]) {
                    continue;
                }
                match prev {
                    None => b.free = list[j].0,
                    // SAFETY: a freed slot of this class, kept; no page
                    // has gone yet.
                    Some(q) if q + 1 != j => unsafe { *((list[q].0 + FREE_LINK) as *mut u64) = list[j].0 },
                    Some(_) => {}
                }
                prev = Some(j);
            }
            match prev {
                None => b.free = 0,
                Some(q) if q + 1 != list.len() => unsafe { *((list[q].0 + FREE_LINK) as *mut u64) = 0 },
                Some(_) => {}
            }
        }
        for i in (0..n).filter(|&i| empty[i]) {
            if retiring[i] {
                self.retire(i);
                continue;
            }
            let Some(c) = self.chunks.get(i) else { continue };
            let (ptr, key) = (c.ptr, (c.meta.slot_size, c.meta.slot_align));
            if let Some(release) = self.hooks().release_pages {
                // SAFETY: the scan removed all links to this empty chunk.
                unsafe { release.call(services(None).as_ptr(), ptr as u64, CHUNK as u64) };
            } else {
                release_pages(ptr, CHUNK);
            }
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
        self.chunks.dir.remove(start, i);
        let entry = std::ptr::from_ref(c).cast_mut();
        for addr in [start, start + CHUNK as u64 - 1] {
            let _ = self.recent[Self::recent_index(addr)].compare_exchange(entry, std::ptr::null_mut(), Ordering::Relaxed, Ordering::Relaxed);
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
        (self.chunks.lo.load(Ordering::Acquire), self.chunks.hi.load(Ordering::Acquire))
    }

    pub fn chunk_count(&self) -> usize {
        self.chunks.len()
    }

    /// True when `addr` is a slot origin in a mapped chunk (not necessarily
    /// live — poison is the header kind).
    #[inline]
    pub fn contains_slot(&self, addr: u64) -> bool {
        self.chunk_for(addr).is_some_and(|(start, meta)| global::slot_at(meta, addr - start))
    }

    /// Whether `addr` lies in one of this slab's chunks (not another
    /// heap's).
    #[inline]
    pub fn owns(&self, addr: u64) -> bool {
        self.chunk_for(addr).is_some()
    }

    /// The origin of the slot of this slab's chunks that `addr` lies in,
    /// at its start or inside it (a conservative root word, which may
    /// point into an object): `None` outside every chunk, before the
    /// first slot and in a chunk's tail.
    pub fn slot_containing(&self, addr: u64) -> Option<u64> {
        let (start, meta) = self.chunk_for(addr)?;
        let rel = (addr - start).checked_sub(u64::from(meta.first_off))?;
        let size = u64::from(meta.slot_size);
        let slot = u64::from(meta.first_off) + rel / size * size;
        (slot + size <= CHUNK as u64).then_some(start + slot)
    }

    fn carve_page(&mut self, slot_size: usize, align: usize) -> NonNull<u8> {
        let key = (slot_size as u32, align as u32);
        if let Some((_, list)) = self.released.iter_mut().find(|(k, _)| *k == key)
            && let Some(i) = list.pop()
            && let Some(c) = self.chunks.get(i)
        {
            // Same size class, so the table's meta still describes it.
            let ptr = c.ptr;
            self.set_released(i, false);
            return self.carve_slots(ptr, slot_size, align, false);
        }
        let ptr = reuse::chunk(self.hooks().stock);
        self.carve_slots(ptr, slot_size, align, true)
    }

    fn carve_slots(&mut self, ptr: *mut u8, slot_size: usize, align: usize, new_chunk: bool) -> NonNull<u8> {
        let first = align_up(ptr as usize, align);
        let first_off = first - ptr as usize;
        let end = ptr as usize + CHUNK;
        let key = (slot_size as u32, align as u32);
        assert!(first + slot_size <= end, "gc slab chunk smaller than one slot");
        let hook = self.hooks().carve;
        let class = self.class_mut(key);
        let last = first + ((end - first) / slot_size - 1) * slot_size;
        if let Some(carve) = hook {
            // SAFETY: the whole range is available, and every slot is
            // poisoned. Carve retains all slots after the first.
            let mut range = [first as u64, last as u64];
            unsafe { carve.call(std::ptr::null(), std::ptr::from_mut(class) as u64, range.as_mut_ptr() as u64) };
        } else {
            let mut at = last;
            while at > first {
                FreeClass::link(at as u64, class.head);
                class.head = at as u64;
                at -= slot_size;
            }
        }
        if new_chunk {
            self.chunks.push(Chunk::new(ptr, PageMeta::new(slot_size as u32, align as u32, first_off as u32)));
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
        self.recent[Self::recent_index(addr)].store(std::ptr::from_ref(c).cast_mut(), Ordering::Relaxed);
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
mod reuse {
    use std::sync::atomic::{AtomicU64, Ordering};
    use super::SlabFn;

    use super::{CHUNK, map_chunk, unmap};

    #[derive(Clone, Copy)]
    pub(super) enum Kind {
        Chunk,
        /// A [`super::ChunkDir`] root or leaf: both [`LEVEL`] bytes.
        Level,
    }

    pub(super) const LEVEL: usize = std::mem::size_of::<super::DirLeaf>();
    const _: () = assert!(std::mem::size_of::<[super::TablePtr<super::DirLeaf>; super::DIR_LEN]>() <= LEVEL);

    /// At most this many chunks (16 MiB) and levels wait.
    const CHUNKS: usize = 256;
    const LEVELS: usize = 32;

    // mem_slab::stock and the non-native path share this lock. All
    // accesses to the links and count are inside the critical section.
    #[repr(C)]
    struct Stock {
        lock: AtomicU64,
        head: AtomicU64,
        len: AtomicU64,
        cap: u64,
    }

    impl Stock {
        const fn new(cap: usize) -> Self {
            Self { lock: AtomicU64::new(0), head: AtomicU64::new(0), len: AtomicU64::new(0), cap: cap as u64 }
        }

        fn acquire(&self) {
            while self.lock.compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
                std::hint::spin_loop();
            }
        }

        fn exchange(&self, addr: u64, hook: Option<SlabFn>) -> u64 {
            if let Some(exchange) = hook {
                // SAFETY: only this operation owns the supplied block.
                // All access to the shared list is under the CAS lock.
                return unsafe { exchange.call(std::ptr::null(), std::ptr::from_ref(self) as u64, addr) };
            }
            self.acquire();
            let head = self.head.load(Ordering::Relaxed);
            let len = self.len.load(Ordering::Relaxed);
            let result = if addr == 0 && head != 0 {
                // SAFETY: the list owns this mapped block until we unlink it.
                let next = unsafe { (head as *mut u64).replace(0) };
                self.head.store(next, Ordering::Relaxed);
                self.len.store(len - 1, Ordering::Relaxed);
                head
            } else if addr != 0 && len < self.cap {
                // SAFETY: a whole block returned by its only owner.
                unsafe { (addr as *mut u64).write(head) };
                self.head.store(addr, Ordering::Relaxed);
                self.len.store(len + 1, Ordering::Relaxed);
                1
            } else {
                0
            };
            self.lock.store(0, Ordering::Release);
            result
        }
    }

    fn stock(kind: Kind) -> &'static Stock {
        static PAGES: Stock = Stock::new(CHUNKS);
        static DIRECTORY: Stock = Stock::new(LEVELS);
        match kind {
            Kind::Chunk => &PAGES,
            Kind::Level => &DIRECTORY,
        }
    }

    fn len_of(kind: Kind) -> usize {
        match kind {
            Kind::Chunk => CHUNK,
            Kind::Level => LEVEL,
        }
    }

    /// A zeroed block of `kind` from the stock, if one waits.
    pub(super) fn take(kind: Kind, hook: Option<SlabFn>) -> Option<*mut u8> {
        let ptr = stock(kind).exchange(0, hook) as *mut u8;
        if ptr.is_null() { return None; }
        if let Kind::Chunk = kind {
            // A chunk comes back with its objects in it: an untouched slot
            // must read as a poisoned header (`kind == 0`).
            // SAFETY: a whole chunk nothing else names.
            unsafe { std::ptr::write_bytes(ptr, 0, CHUNK) };
        }
        Some(ptr)
    }

    /// Give `ptr` (a block of `kind`, a level zeroed) back to the stock, or
    /// unmap it when the stock is full.
    pub(super) fn give(kind: Kind, ptr: *mut u8, hook: Option<SlabFn>) {
        if stock(kind).exchange(ptr as u64, hook) == 0 {
            unmap(ptr, len_of(kind));
        }
    }

    /// How many more blocks of `kind` the stock takes.
    pub(super) fn room(kind: Kind) -> usize {
        let list = stock(kind);
        list.acquire();
        let room = list.cap.saturating_sub(list.len.load(Ordering::Relaxed)) as usize;
        list.lock.store(0, Ordering::Release);
        room
    }

    /// A chunk: from the stock, else a new mapping.
    pub(super) fn chunk(hook: Option<SlabFn>) -> *mut u8 {
        take(Kind::Chunk, hook).unwrap_or_else(|| map_chunk(CHUNK))
    }
}

/// The [`OldSpace::small`] entry of class `key`, if it is a small 8-aligned one.
#[inline]
fn small_index((size, align): (u32, u32)) -> Option<usize> {
    let i = size as usize / 8;
    (align == 8 && size.is_multiple_of(8) && i < SMALL_CLASSES).then_some(i)
}

pub(super) fn slot_dims(layout: Layout) -> (usize, usize) {
    let align = layout.align();
    // Even a zero-sized payload must leave space for the free link.
    let size = layout.size().max(FREE_LINK as usize + 8).next_multiple_of(align);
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
mod tests {
    use super::*;

    /// A chunk taken out of the directory leaves the other chunk of a
    /// 64 KiB bucket they share findable (#2927).
    #[test]
    fn removing_a_chunk_keeps_its_bucket_neighbour() {
        let dir = ChunkDir::new();
        let a = 0x7000_0000_8000_u64;
        let b = a + CHUNK as u64;
        dir.insert(a, 0);
        dir.insert(b, 1);
        // `b` starts in the bucket `a` ends in.
        assert!(dir.candidates(b).contains(&1));
        dir.remove(a, 0);
        assert!(dir.candidates(b).contains(&1), "the neighbour is still found");
        assert!(!dir.candidates(a).contains(&0));
        dir.insert(a, 2);
        assert!(dir.candidates(b).contains(&1) && dir.candidates(b).contains(&2));
        dir.remove(a, 2);
        dir.remove(b, 1);
        assert_eq!(dir.candidates(b), [usize::MAX; 2]);
    }

    #[cfg(unix)]
    #[test]
    fn empty_nursery_chunks_go_back_and_are_carved_again() {
        let mut slab = Slab::new();
        let layout = Layout::from_size_align(32, 8).unwrap();
        let per_chunk = CHUNK / 32;
        let slots: Vec<NonNull<u8>> = (0..per_chunk * 10).map(|_| slab.alloc_young(layout)).collect();
        // Keep one slot, marked, in the first chunk; free the rest.
        let kept = slots[0];
        unsafe { *(kept.as_ptr().add(16) as *mut u64) = 0xC011 };
        for &p in &slots[1..] {
            slab.free_young(p);
        }
        let before = slab.resident_bytes();
        let released = slab.release_empty_chunks();
        assert!(released >= 8 * CHUNK, "released {released}");
        assert_eq!(slab.resident_bytes(), before - released);
        // Nothing left to release, and the kept slot is intact.
        assert_eq!(slab.release_empty_chunks(), 0);
        assert_eq!(unsafe { *(kept.as_ptr().add(16) as *const u64) }, 0xC011);
        // Allocation goes on: the freed slots left, then released chunks.
        let again: Vec<NonNull<u8>> = (0..per_chunk * 10).map(|_| slab.alloc_young(layout)).collect();
        assert!(!again.contains(&kept));
        let mut uniq: Vec<usize> = again.iter().map(|p| p.as_ptr() as usize).collect();
        uniq.sort_unstable();
        uniq.dedup();
        assert_eq!(uniq.len(), again.len());
        // The released chunks were carved again, not new ones mapped.
        assert!(slab.chunk_count() <= 11, "{} chunks", slab.chunk_count());
    }

    /// A release takes the slots of the chunks it gives back off the
    /// nursery free list and keeps every other freed slot on it, however
    /// the two are interleaved (#3291: the relink reads no link again).
    #[cfg(unix)]
    #[test]
    fn a_release_keeps_the_other_freed_nursery_slots() {
        let mut slab = Slab::new();
        let layout = Layout::from_size_align(32, 8).unwrap();
        let per_chunk = CHUNK / 32;
        let slots: Vec<NonNull<u8>> = (0..per_chunk * 3).map(|_| slab.alloc_young(layout)).collect();
        let (a, b) = (&slots[..per_chunk], &slots[per_chunk..per_chunk * 2]);
        // All of the first chunk and every other slot of the second,
        // freed alternately; the third chunk stays in use.
        let mut kept: Vec<usize> = Vec::new();
        for k in 0..per_chunk {
            slab.free_young(a[k]);
            if k % 2 == 1 {
                slab.free_young(b[k]);
                kept.push(b[k].as_ptr() as usize);
            }
        }
        assert_eq!(slab.release_empty_chunks(), CHUNK);
        // The next allocations take exactly the second chunk's freed slots.
        let mut again: Vec<usize> = (0..kept.len()).map(|_| slab.alloc_young(layout).as_ptr() as usize).collect();
        again.sort_unstable();
        kept.sort_unstable();
        assert_eq!(again, kept);
    }

    #[cfg(unix)]
    #[test]
    fn empty_old_chunks_go_back() {
        let mut slab = Slab::new();
        let layout = Layout::from_size_align(48, 8).unwrap();
        let slots: Vec<NonNull<u8>> = (0..(CHUNK / 48) * 6).map(|_| slab.alloc(layout)).collect();
        let mapped = slab.chunk_count();
        for &p in &slots {
            slab.free(p);
        }
        assert_eq!(slab.release_empty_chunks(), mapped * CHUNK);
        assert_eq!(slab.resident_bytes(), 0);
        // A new allocation re-carves a released chunk instead of mapping one.
        let p = slab.alloc(layout);
        assert_eq!(slab.chunk_count(), mapped);
        slab.free(p);
    }

    #[test]
    fn slot_offset_test_matches_remainder() {
        for size in [1u32, 8, 16, 24, 40, 48, 56, 72, 96, 120, 136, 4096, 65536] {
            let meta = PageMeta::new(size, 8, 0);
            for rel in (0..70_000u32).chain([u32::MAX - 7, u32::MAX]) {
                assert_eq!(meta.is_slot_offset(rel), rel % size == 0, "size {size} rel {rel}");
            }
        }
    }

    #[test]
    fn chunk_table_keeps_entries_across_segment_growth() {
        let mut t = ChunkTable::new();
        let n = SEG0 * 7 + 5;
        // Fake, non-overlapping chunk ranges (never dereferenced), offset so
        // they straddle 64 KiB buckets like real `mmap` results do.
        let first = |i: usize| ((i + 1) * CHUNK + 0x1234) as *mut u8;
        for i in 0..n {
            t.push(Chunk::new(first(i), PageMeta::new(8, 8, 0)));
            if i == 0 {
                let p0: *const Chunk = t.get(0).unwrap();
                assert_eq!(unsafe { (*p0).ptr }, first(0));
            }
        }
        assert_eq!(t.len(), n);
        for i in 0..n {
            assert_eq!(t.get(i).unwrap().ptr, first(i), "entry {i}");
        }
        assert!(t.get(n).is_none());
        // The directory resolves every address inside a chunk, and nothing
        // just past the last one.
        for i in [0, 1, SEG0, n - 1] {
            let start = first(i) as u64;
            for addr in [start, start + 1, start + CHUNK as u64 - 1] {
                assert_eq!(t.position(addr), Some(i), "chunk {i} addr {addr:#x}");
            }
        }
        assert_eq!(t.position(first(n - 1) as u64 + CHUNK as u64), None);
        assert_eq!(t.position(0x10), None);
    }
}

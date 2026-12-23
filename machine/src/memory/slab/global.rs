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
    let reserve = hook.unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::heap_id));
    // SAFETY: the id lock covers all 4096 bytes, and the hook
    // sets only a previously unused id to true.
    let id = unsafe { reserve.call(std::ptr::null(), ids.as_mut_ptr() as u64, 0) };
    assert_ne!(id, 0, "no free heap id");
    id as HeapId
}

pub(super) fn free_id(id: HeapId, hook: Option<super::SlabFn>) {
    XLIVE[id as usize].store(0, Ordering::Release);
    ORPHANED[id as usize].store(false, Ordering::Release);
    *remote_list(id).lock().unwrap_or_else(|e| e.into_inner()) = super::WordQueue::new();
    REMOTE_DUE[id as usize].store(false, Ordering::Release);
    let mut ids = IDS.lock().unwrap_or_else(|e| e.into_inner());
    let release = hook.unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::heap_id));
    // SAFETY: release a valid reserved id under the same lock.
    unsafe { release.call(std::ptr::null(), ids.as_mut_ptr() as u64, u64::from(id)) };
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
        let publish = hook.unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::publish));
        // SAFETY: both entries are atomic and live permanently.
        let placed = unsafe { publish.call(std::ptr::null(), pair.as_ptr() as u64, word) != 0 };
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
        let remove = hook.unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::publish));
        // SAFETY: the untagged pointer removes only the matching entry.
        unsafe { remove.call(std::ptr::null(), pair.as_ptr() as u64, entry) };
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
        // SAFETY: the entry is a chunk record.
        unsafe { names_slot((w & PTR_MASK) as *const Chunk, addr) }.then_some((w >> PTR_BITS) as HeapId)
    })
}

/// Whether `addr` starts a whole slot of the chunk of `record`.
///
/// # Safety
/// `record` was a directory entry.
pub(super) unsafe fn names_slot(record: *const Chunk, addr: u64) -> bool {
    // The record may be a gone chunk's that a new table is writing, hence
    // the atomic read; the rest is read only for the chunk that has `addr`.
    let ptr = unsafe { &*std::ptr::addr_of!((*record).ptr).cast::<AtomicPtr<u8>>() };
    let start = ptr.load(Ordering::Acquire) as u64;
    addr >= start && addr < start + CHUNK as u64 && slot_at(unsafe { &(*record).meta }, addr - start)
}

/// Whether offset `off` of a chunk with `meta` starts a whole slot.
pub(super) fn slot_at(meta: &PageMeta, off: u64) -> bool {
    let off = off as u32;
    off >= meta.first_off
        && meta.is_slot_offset(off - meta.first_off)
        && (off as usize) + (meta.slot_size as usize) <= CHUNK
}

/// Check the exact registration without dereferencing another heap's
/// record. A retired address may already have an unrelated new owner.
#[cfg(test)]
pub(super) fn registered(id: HeapId, chunk: &Chunk) -> bool {
    let word = (u64::from(id) << PTR_BITS) | std::ptr::from_ref(chunk) as u64;
    buckets(chunk.ptr as u64).any(|(hi, lo)| {
        let leaf = leaf(hi, false);
        // SAFETY: published leaves are permanent. Both words are atomic.
        !leaf.is_null() && unsafe { &(*leaf)[lo] }.iter().any(|e| e.load(Ordering::Acquire) == word)
    })
}

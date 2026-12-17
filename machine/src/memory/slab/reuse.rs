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
        let exchange = hook.unwrap_or(crate::native::SlabFn::Native(crate::native::bootstrap::stock));
        // SAFETY: only this operation owns the supplied block.
        // All access to the shared list is under the CAS lock.
        unsafe { exchange.call(std::ptr::null(), std::ptr::from_ref(self) as u64, addr) }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_limits_and_return_budget_preserve_boundaries() {
        assert_eq!(stock(Kind::Chunk).cap, 256);
        assert_eq!(stock(Kind::Level).cap, 32);
        assert_eq!(return_interval(), 64);

        let list = Stock::new(3);
        let mut words = [0u64; 4];
        let addresses = words.each_mut().map(|p| std::ptr::from_mut(p) as u64);
        assert_eq!(list.budget(0), 0);
        assert_eq!(list.budget(usize::MAX), 3);
        assert_eq!(list.exchange(addresses[0], None), 1);
        assert_eq!(list.budget(1), 1);
        assert_eq!(list.budget(20), 2);
        for &addr in &addresses[1..3] {
            assert_eq!(list.exchange(addr, None), 1);
        }
        assert_eq!(list.budget(20), 0);
        // A concurrent return may have used the last space since the snapshot.
        assert_eq!(list.exchange(addresses[3], None), 0);
        for &expected in addresses[..3].iter().rev() {
            assert_eq!(list.exchange(0, None), expected);
        }
        assert_eq!(list.exchange(0, None), 0);
        assert_eq!(list.budget(3), 3);
    }

    #[test]
    fn inconsistent_stock_snapshot_never_grants_room() {
        let list = Stock::new(3);
        let mut word = 0u64;
        let head = std::ptr::from_mut(&mut word) as u64;
        for (first, count) in [(0, 1), (head, 0), (head, 4), (head, u64::MAX)] {
            list.head.store(first, Ordering::Relaxed);
            list.len.store(count, Ordering::Relaxed);
            assert_eq!(list.budget(usize::MAX), 0);
            assert_eq!(list.lock.load(Ordering::Relaxed), 0);
            assert_eq!(list.head.load(Ordering::Relaxed), first);
            assert_eq!(list.len.load(Ordering::Relaxed), count);
        }
    }
}

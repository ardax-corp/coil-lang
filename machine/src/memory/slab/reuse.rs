use super::SlabFn;
use std::sync::atomic::{AtomicU64, Ordering};

use super::{CHUNK, map_chunk, unmap};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Chunk,
    /// A [`super::ChunkDir`] root or leaf: both [`LEVEL`] bytes.
    Level,
}

pub(super) const LEVEL: usize = std::mem::size_of::<super::DirLeaf>();
const _: () =
    assert!(std::mem::size_of::<[super::TablePtr<super::DirLeaf>; super::DIR_LEN]>() <= LEVEL);

struct Stocks {
    pages: Stock,
    directory: Stock,
    interval: usize,
}

static STOCKS: std::sync::LazyLock<Stocks> = std::sync::LazyLock::new(|| {
    let mut caps = [0u64; 2];
    // SAFETY: the linked helper only writes two words and needs no heap.
    let interval = unsafe {
        crate::native::bootstrap::stock_limits(std::ptr::null(), caps.as_mut_ptr() as u64, 0)
    };
    Stocks {
        pages: Stock::new(caps[0]),
        directory: Stock::new(caps[1]),
        interval: usize::try_from(interval).expect("stock return interval"),
    }
});

pub(super) fn return_interval() -> usize {
    STOCKS.interval
}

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
    fn new(cap: u64) -> Self {
        Self {
            lock: AtomicU64::new(0),
            head: AtomicU64::new(0),
            len: AtomicU64::new(0),
            cap,
        }
    }

    fn acquire(&self) {
        while self
            .lock
            .compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::hint::spin_loop();
        }
    }

    fn budget(&self, requested: usize) -> usize {
        self.acquire();
        let len = self.len.load(Ordering::Relaxed);
        let empty = self.head.load(Ordering::Relaxed) == 0;
        self.lock.store(0, Ordering::Release);
        if empty != (len == 0) {
            return 0;
        }
        let snapshot = [self.cap, len];
        // SAFETY: the linked helper reads only these two scalar words.
        // It neither dereferences a list link nor reserves any blocks.
        let count = unsafe {
            crate::native::bootstrap::stock_budget(
                std::ptr::null(),
                snapshot.as_ptr() as u64,
                requested as u64,
            )
        };
        usize::try_from(count).unwrap_or(0)
    }

    fn exchange(&self, addr: u64, hook: Option<SlabFn>) -> u64 {
        let exchange = hook.unwrap_or(crate::native::SlabFn::Native(
            crate::native::bootstrap::stock,
        ));
        // SAFETY: only this operation owns the supplied block.
        // All access to the shared list is under the CAS lock.
        unsafe { exchange.call(std::ptr::null(), std::ptr::from_ref(self) as u64, addr) }
    }
}

/// One mapping private to a byte pool. Reuse the linked stock exchange,
/// including its lock, but keep the original fallible page allocation.
/// A mapped buffer must never cross from one provider to another.
pub(in crate::memory) struct SpareMapping<const LEN: usize>(Stock);

impl<const LEN: usize> SpareMapping<LEN> {
    pub(in crate::memory) fn new() -> Self {
        const { assert!(LEN >= size_of::<u64>()) };
        Self(Stock::new(1))
    }

    #[cfg(test)]
    pub(in crate::memory) fn has_spare(&self) -> bool {
        self.0.len.load(Ordering::Relaxed) == 1
    }

    pub(in crate::memory) fn take_or_map(&self) -> *mut u8 {
        let ptr = self.0.exchange(0, None) as *mut u8;
        if ptr.is_null() {
            return crate::os_pages::try_map(LEN);
        }
        // SAFETY: the stock transferred exclusive ownership of LEN bytes.
        // A reused mapping must give the same zeroed bytes as a fresh one.
        unsafe { ptr.write_bytes(0, LEN) };
        ptr
    }

    /// SAFETY: ptr is a live mapping from this stock, no longer in use.
    pub(in crate::memory) unsafe fn give(&self, ptr: *mut u8) {
        if self.0.exchange(ptr as u64, None) == 0 {
            // SAFETY: this mapping did not enter the stock.
            unsafe { crate::os_pages::unmap(ptr, LEN) };
        }
    }
}

impl<const LEN: usize> Drop for SpareMapping<LEN> {
    fn drop(&mut self) {
        let ptr = self.0.exchange(0, None) as *mut u8;
        if !ptr.is_null() {
            // SAFETY: the only spare belongs to this pool until teardown.
            unsafe { crate::os_pages::unmap(ptr, LEN) };
        }
    }
}

fn stock(kind: Kind) -> &'static Stock {
    match kind {
        Kind::Chunk => &STOCKS.pages,
        Kind::Level => &STOCKS.directory,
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
    if ptr.is_null() {
        return None;
    }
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

/// Maximum number of empty chunks to offer from this scan.
pub(super) fn return_budget(requested: usize) -> usize {
    stock(Kind::Chunk).budget(requested)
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

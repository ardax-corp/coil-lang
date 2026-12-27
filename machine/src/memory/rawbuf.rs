//! Storage that can outlive the driver, including a buffer transferred
//! to another thread. A single word before the data owns the allocating
//! pool. The array itself stays three machine words for inline access.

use super::slab::{Slab, SpareMapping};
#[cfg(coil_linked_system_bytes)]
use crate::host_allocator::{coil_bootstrap_system_alloc, coil_bootstrap_system_free, coil_bootstrap_system_resize};
use crate::native::NativeCode;
use allocator_api2::alloc::{AllocError, Allocator};
use crate::locks::Mutex;
use std::alloc::{self, Layout};
use std::cell::OnceCell;
use std::ptr::NonNull;
use std::sync::Arc;

pub type RawBuf<T> = allocator_api2::vec::Vec<T, ByteAllocator>;

#[derive(Clone, Copy, Default, Debug)]
pub struct ByteAllocator;

pub(crate) fn with_capacity<T>(n: usize) -> RawBuf<T> {
    RawBuf::with_capacity_in(n, ByteAllocator)
}

pub(super) fn from_vec<T: Copy>(values: Vec<T>) -> RawBuf<T> {
    let mut out = with_capacity(values.capacity());
    extend_copy(&mut out, &values);
    out
}

/// Append `src` with one block copy. `allocator_api2`'s
/// `extend_from_slice` clones element by element, about ten instructions
/// a byte for the string backings that pass through here (#3599).
pub(crate) fn extend_copy<T: Copy>(out: &mut RawBuf<T>, src: &[T]) {
    out.reserve(src.len());
    let len = out.len();
    // SAFETY: `reserve` made room for `src.len()` more elements past
    // `len`, and `src` cannot alias the spare capacity of `out`.
    unsafe {
        std::ptr::copy_nonoverlapping(src.as_ptr(), out.as_mut_ptr().add(len), src.len());
        out.set_len(len + src.len());
    }
}

pub(crate) struct Binding {
    code: Arc<NativeCode>,
    pool: OnceCell<Arc<Pool>>,
}

impl Binding {
    pub(crate) fn new(code: &Arc<NativeCode>) -> Self {
        Self {
            code: code.clone(),
            pool: OnceCell::new(),
        }
    }

    pub(crate) fn pool(&self) -> Option<Arc<Pool>> {
        let t = self.code.strategy();
        t.alloc_bytes?;
        t.realloc_bytes?;
        t.free_bytes?;
        Some(
            self.pool
                .get_or_init(|| {
                    let mut slab = Slab::new();
                    slab.set_code(&self.code);
                    Arc::new(Pool {
                        code: self.code.clone(),
                        slab: Mutex::new(slab),
                        spare: SpareMapping::new(),
                    })
                })
                .clone(),
        )
    }
}

pub(crate) struct Pool {
    code: Arc<NativeCode>,
    slab: Mutex<Slab>,
    spare: SpareMapping<WITH_OWNER>,
}

// SAFETY: the slab is private, never published, and touched only while
// locked. The bookkeeping never dereferences a live buffer's bytes.
unsafe impl Send for Pool {}
unsafe impl Sync for Pool {}

impl Pool {
    fn services(&self) -> [u64; 2] {
        [provide as *const () as u64, std::ptr::from_ref(self) as u64]
    }
}

// Small mappings use the pool's size classes. A large one owns its OS
// pages. The compiled hook supplies the same length at unmap.
unsafe extern "C" fn provide(id: u64, a: u64, b: u64, arg: u64) -> u64 {
    if (common::MEM_HOST_AVAILABLE_ID..=common::MEM_HOST_FREE_ID).contains(&(id as u16)) {
        // SAFETY: only the byte hooks supply live buffers with their original size.
        return unsafe { crate::host_allocator::invoke(id as u16, a, b, arg) };
    }
    if id == u64::from(common::MEM_COPY_ID) {
        // SAFETY: two disjoint buffers, bounded by the smaller length.
        unsafe { std::ptr::copy_nonoverlapping(b as *const u8, a as *mut u8, arg as usize) };
        return 0;
    }
    // SAFETY: a strong reference covers the entire call.
    let pool = unsafe { &*(arg as *const Pool) };
    let map = id == u64::from(common::MEM_OS_MAP_ID);
    let len = if map { a } else { b } as usize;
    let class = buffer_class(len, crate::os_pages::use_host_pages());
    if class > 0 {
        let layout = Layout::from_size_align(class as usize, 8).expect("buffer class");
        let mut slab = pool.slab.lock();
        if map {
            return slab.alloc_buffer(layout).as_ptr() as u64;
        }
        slab.free_buffer(
            layout,
            NonNull::new(a as *mut u8).expect("live buffer"),
        );
    } else if class == -1 {
        // A payload still fits 32 KiB but its owner takes it past the
        // slab limit. Keep one full-size mapping, including that word.
        // Embeddings retain the exact map/unmap requests they supplied.
        if map {
            return pool.spare.take_or_map() as u64;
        }
        // SAFETY: the byte hook returns the same base and padded length
        // to the pool named by the allocation's owner.
        unsafe { pool.spare.give(a as *mut u8) };
    } else if map {
        return crate::os_pages::try_map(len) as u64;
    } else {
        // SAFETY: this mapping came from try_map with the same length.
        unsafe { crate::os_pages::unmap(a as *mut u8, len) };
    }
    0
}

pub(super) const PREFIX: usize = 8;
const SLAB_LIMIT: usize = 32 * 1024;
const WITH_OWNER: usize = SLAB_LIMIT + PREFIX;

// Positive sizes name slab classes. -1 uses the spare, 0 maps exactly.
#[cfg(coil_linked_system_pages)]
fn buffer_class(len: usize, hosted: bool) -> isize {
    unsafe extern "C" {
        fn coil_bootstrap_system_buffer_class(len: usize, hosted: usize) -> isize;
    }
    // SAFETY: pure scalar computation, including before driver startup.
    unsafe { coil_bootstrap_system_buffer_class(len, hosted as usize) }
}

#[cfg(not(coil_linked_system_pages))]
fn buffer_class(len: usize, hosted: bool) -> isize {
    if len <= SLAB_LIMIT {
        len.next_power_of_two() as isize
    } else if len <= WITH_OWNER && !hosted {
        -1
    } else {
        0
    }
}

fn padded(layout: Layout) -> Result<(Layout, usize), AllocError> {
    let offset = layout.align().max(PREFIX);
    let n = layout.size().checked_add(offset).ok_or(AllocError)?;
    Ok((
        Layout::from_size_align(n, offset).map_err(|_| AllocError)?,
        offset,
    ))
}

// None means no strategy was bound. In this case the layout and target
// uniquely determine the backing for the entire lifetime, even after a
// driver binds or an embedding installs its provider. Calling provider()
// here would freeze registration during pre-driver layout probes.
type Owner = Option<Arc<Pool>>;

const _: () = assert!(size_of::<Owner>() <= PREFIX && align_of::<Owner>() <= PREFIX);

/// Read-only provenance probe for live string backing in audit builds.
/// SAFETY: callers pass the start of a nonempty ByteAllocator allocation
/// with alignment at most PREFIX. Its owner stays live during this read.
#[cfg(feature = "string-audit")]
pub(super) unsafe fn audit_string(ptr: *const u8, event: &str) {
    let pooled = unsafe { (&*ptr.sub(PREFIX).cast::<Owner>()).is_some() };
    let route = if pooled { "strategy" } else { "global" };
    eprintln!("str-policy backing {event} {route}");
}

fn slice(p: NonNull<u8>, len: usize) -> NonNull<[u8]> {
    NonNull::slice_from_raw_parts(p, len)
}

// SAFETY: each allocation carries its own owner. No thread-local binding
// is needed to resize or release an existing buffer.
unsafe impl Allocator for ByteAllocator {
    fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
        Self::allocate_in(layout, crate::thread::buffer_pool)
    }

    unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
        let (full, offset) = padded(layout).expect("allocated layout");
        unsafe {
            let base = ptr.sub(offset);
            if let Some(pool) = base.cast::<Owner>().read() {
                let free = pool.code.strategy().free_bytes.expect("buffer release");
                free.call(
                    pool.services().as_ptr(),
                    base.as_ptr() as u64,
                    full.size() as u64,
                );
            } else {
                #[cfg(coil_linked_system_bytes)]
                if offset == PREFIX {
                    coil_bootstrap_system_free(base.as_ptr() as u64, full.size() as u64);
                    return;
                }
                alloc::dealloc(base.as_ptr(), full);
            }
        }
    }

    unsafe fn grow(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.resize(ptr, old, new) }
    }

    unsafe fn shrink(
        &self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        unsafe { self.resize(ptr, old, new) }
    }
}

impl ByteAllocator {
    fn allocate_in(
        layout: Layout,
        pool: impl FnOnce() -> Owner,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let (full, offset) = padded(layout)?;
        let owner = if offset == PREFIX { pool() } else { None };
        let raw = match &owner {
            Some(pool) => {
                let alloc = pool.code.strategy().alloc_bytes.expect("buffer allocator");
                unsafe {
                    alloc.call(
                        pool.services().as_ptr(),
                        full.size() as u64,
                        full.align() as u64,
                    ) as *mut u8
                }
            }
            #[cfg(coil_linked_system_bytes)]
            None if offset == PREFIX => unsafe { coil_bootstrap_system_alloc(full.size() as u64) as *mut u8 },
            None => unsafe { alloc::alloc(full) },
        };
        let base = NonNull::new(raw).ok_or(AllocError)?;
        unsafe {
            base.cast::<Owner>().write(owner);
            Ok(slice(base.add(offset), layout.size()))
        }
    }

    unsafe fn resize(
        self,
        ptr: NonNull<u8>,
        old: Layout,
        new: Layout,
    ) -> Result<NonNull<[u8]>, AllocError> {
        let (before, off) = padded(old)?;
        let (after, next) = padded(new)?;
        unsafe {
            if off != next {
                let fresh = self.allocate(new)?;
                std::ptr::copy_nonoverlapping(
                    ptr.as_ptr(),
                    fresh.cast::<u8>().as_ptr(),
                    old.size().min(new.size()),
                );
                self.deallocate(ptr, old);
                return Ok(fresh);
            }
            let base = ptr.sub(off);
            // The hook moves the owning word with the data. A failed
            // resize leaves both the word and the old allocation intact.
            let keep = base.cast::<Owner>().as_ref().clone();
            let raw = match keep {
                Some(pool) => {
                    let grow = pool.code.strategy().realloc_bytes.expect("buffer resize");
                    let sizes = [before.size() as u64, after.size() as u64];
                    grow.call(
                        pool.services().as_ptr(),
                        base.as_ptr() as u64,
                        sizes.as_ptr() as u64,
                    ) as *mut u8
                }
                #[cfg(coil_linked_system_bytes)]
                None if off == PREFIX => {
                    coil_bootstrap_system_resize(base.as_ptr() as u64, before.size() as u64, after.size() as u64) as *mut u8
                }
                None => alloc::realloc(base.as_ptr(), before, after.size()),
            };
            let base = NonNull::new(raw).ok_or(AllocError)?;
            Ok(slice(base.add(next), new.size()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbound_bytes_keep_their_owner_across_resize_and_alignment_changes() {
        let small = Layout::array::<u8>(37).unwrap();
        let big = Layout::array::<u8>(4097).unwrap();
        let wide = Layout::from_size_align(8192, 64).unwrap();
        let impossible = Layout::array::<u8>(isize::MAX as usize).unwrap();
        let p = ByteAllocator::allocate_in(small, || None).unwrap().cast::<u8>();
        // SAFETY: only the initialized common prefix is read. Failed
        // growth leaves p live, each success consumes the old block.
        unsafe {
            p.as_ptr().write_bytes(0xa5, small.size());
            assert!(ByteAllocator.grow(p, small, impossible).is_err());
            let q = ByteAllocator.grow(p, small, big).unwrap().cast::<u8>();
            let r = ByteAllocator.grow(q, big, wide).unwrap().cast::<u8>();
            assert_eq!(r.as_ptr().addr() % wide.align(), 0);
            let s = ByteAllocator.shrink(r, wide, big).unwrap().cast::<u8>();
            let t = ByteAllocator.shrink(s, big, small).unwrap().cast::<u8>();
            assert_eq!(std::slice::from_raw_parts(t.as_ptr(), small.size()), &[0xa5; 37]);
            ByteAllocator.deallocate(t, small);
        }
    }

    #[test]
    fn padded_buffers_keep_the_same_class_on_both_providers() {
        for len in PREFIX + 1..=SLAB_LIMIT {
            let expected = len.next_power_of_two() as isize;
            assert_eq!(buffer_class(len, false), expected);
            assert_eq!(buffer_class(len, true), expected);
        }
        for len in SLAB_LIMIT + 1..=WITH_OWNER {
            assert_eq!(buffer_class(len, false), -1);
            assert_eq!(buffer_class(len, true), 0);
        }
        for len in [WITH_OWNER + 1, isize::MAX as usize] {
            assert_eq!(buffer_class(len, false), 0);
            assert_eq!(buffer_class(len, true), 0);
        }
    }

    // Minimal interpreter stand-ins for the three byte hooks. Exercise the
    // real page provider and the owner word without a driver on the receiver.
    unsafe fn hook(op: usize, ctx: *const u64, a: u64, b: u64) -> u64 {
        unsafe {
            let pool = *ctx.add(1);
            let map = |n| provide(common::MEM_OS_MAP_ID.into(), n, 0, pool);
            let free = |p, n| provide(common::MEM_OS_UNMAP_ID.into(), p, n, pool);
            match op {
                1 => map(a),
                2 => {
                    let [old, new] = *(b as *const [u64; 2]);
                    let dst = map(new);
                    assert_ne!(dst, 0);
                    provide(common::MEM_COPY_ID.into(), dst, a, old.min(new));
                    free(a, old);
                    dst
                }
                3 => free(a, b),
                _ => unreachable!(),
            }
        }
    }

    #[test]
    fn byte_owner_survives_the_last_pool_class_and_the_first_large_buffer() {
        let code = Arc::new(unsafe {
            NativeCode::new(vec![], vec![]).with_interpreted_strategy(hook, |name| match name {
                "mem::slab::alloc_bytes" => Some(1),
                "mem::slab::realloc_bytes" => Some(2),
                "mem::slab::free_bytes" => Some(3),
                _ => None,
            })
        });
        let pool = Binding::new(&code).pool().unwrap();
        let weak = Arc::downgrade(&pool);
        let layout = |n| Layout::from_size_align(n, 8).unwrap();
        let alloc = |n| ByteAllocator::allocate_in(layout(n), || Some(pool.clone())).unwrap().cast::<u8>();
        // Two full buffers may coexist, but only one spare can wait.
        let a = alloc(32768);
        let b = alloc(32768);
        assert_ne!(a, b);
        assert_eq!(a.as_ptr().align_offset(8), 0);
        // SAFETY: each resize uses the current layout and only the returned
        // pointer remains live. Both sentinel bytes fit the smallest buffer.
        unsafe {
            a.as_ptr().write_bytes(0x55, 32768);
            ByteAllocator.deallocate(a, layout(32768));
            ByteAllocator.deallocate(b, layout(32768));
            assert!(pool.spare.has_spare());
            let first = alloc(32761);
            assert!(!pool.spare.has_spare());
            assert_eq!(first, a);
            first.as_ptr().write(3);
            first.as_ptr().add(32759).write(7);
            let grown = ByteAllocator.grow(first, layout(32761), layout(32769)).unwrap().cast::<u8>();
            assert_eq!(grown.as_ptr().add(32759).read(), 7);
            assert!(pool.spare.has_spare());
            let back = ByteAllocator.shrink(grown, layout(32769), layout(32768)).unwrap().cast::<u8>();
            assert_eq!(back, a);
            assert!(!pool.spare.has_spare());
            let small = ByteAllocator.shrink(back, layout(32768), layout(32760)).unwrap().cast::<u8>();
            assert_eq!(small.as_ptr().read(), 3);
            assert_eq!(small.as_ptr().add(32759).read(), 7);
            ByteAllocator.deallocate(small, layout(32760));
            assert!(pool.spare.has_spare());
        }
        let wide = Layout::from_size_align(32768, 16).unwrap();
        let p = ByteAllocator::allocate_in(wide, || panic!("over-aligned buffer must bypass pool")).unwrap();
        // SAFETY: allocated above with exactly this layout.
        unsafe { ByteAllocator.deallocate(p.cast(), wide) };
        drop(pool);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn growing_fill_preserves_the_buffer_when_the_pool_declines_growth() {
        use crate::memory::{Heap, ObjArray, ObjString, Object};
        use common::Value;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);
        unsafe fn decline(op: usize, ctx: *const u64, a: u64, b: u64) -> u64 {
            if op == 2 {
                ATTEMPTS.fetch_add(1, Ordering::Relaxed);
                return 0;
            }
            // SAFETY: use the ordinary test pool for allocation and release.
            unsafe { hook(op, ctx, a, b) }
        }

        let code = Arc::new(unsafe {
            NativeCode::new(vec![], vec![]).with_interpreted_strategy(decline, |name| match name {
                "mem::slab::alloc_bytes" => Some(1),
                "mem::slab::realloc_bytes" => Some(2),
                "mem::slab::free_bytes" => Some(3),
                _ => None,
            })
        });
        let pool = Binding::new(&code).pool().unwrap();
        let p = ByteAllocator::allocate_in(Layout::new::<Value>(), || Some(pool)).unwrap();
        // SAFETY: one uninitialized word allocated with the pool prefix.
        let mut words = unsafe { RawBuf::<Value>::from_raw_parts_in(p.cast().as_ptr(), 0, 1, ByteAllocator) };
        let mut heap = Heap::default();
        heap.set_memory(common::MemoryStrategy::Counting);
        let (s, _) = heap.alloc(ObjString::from("kept"), Object::String);
        s.rc_inc();
        let word = Value::from(s.addr());
        words.push(word);
        let rows = ObjArray::from_raw_words(words.into()).of_kind(common::WORD_POINTER);
        let (holder, mut array) = heap.alloc(rows, Object::Array);
        holder.rc_inc();
        assert_eq!(heap.rc_fill_words(array, word, 4), None);
        assert_eq!(ATTEMPTS.load(Ordering::Relaxed), 1);
        assert_eq!(array.as_ref().words().unwrap().as_ptr(), p.cast::<Value>().as_ptr());
        assert_eq!(array.as_ref().words().unwrap(), &[word]);
        assert_eq!(array.as_ref().capacity(), 1);
        assert_eq!(array.as_mut().take_resize(), None);
        assert_eq!(s.rc_count(), 2);
        heap.rc_drop(Value::from(holder.addr()));
        heap.rc_drop(word);
        assert_eq!(heap.live_object_count(), 0);
    }

    #[test]
    fn resize_after_driver_exit_on_another_thread() {
        let code = Arc::new(unsafe {
            NativeCode::new(vec![], vec![]).with_interpreted_strategy(hook, |name| match name {
                "mem::slab::alloc_bytes" => Some(1),
                "mem::slab::realloc_bytes" => Some(2),
                "mem::slab::free_bytes" => Some(3),
                _ => None,
            })
        });
        let weak = Arc::downgrade(&code);
        let owner = Binding::new(&code).pool();
        drop(code);
        let layout = Layout::array::<u64>(4).unwrap();
        let p = ByteAllocator::allocate_in(layout, || owner).unwrap();
        // SAFETY: exactly four uninitialized u64 slots with the allocator's prefix.
        let mut words =
            unsafe { RawBuf::<u64>::from_raw_parts_in(p.cast().as_ptr(), 0, 4, ByteAllocator) };
        words.push(42);
        std::thread::spawn(move || {
            words.reserve_exact(4095);
            assert_eq!(words[0], 42);
            words.reserve(65536);
            assert_eq!(words[0], 42);
            words.shrink_to_fit();
            assert_eq!(words[0], 42);
        })
        .join()
        .unwrap();
        assert!(weak.upgrade().is_none());
    }
}

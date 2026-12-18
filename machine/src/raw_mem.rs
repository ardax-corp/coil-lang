//! `mem::raw` (archive 8.61, `docs/internals/memory-strategy.md` step 1):
//! loads, stores and atomics through an address held as an `int`, what a
//! memory strategy written in Coil reads and writes object headers with.
//! Native code lowers each to its instruction; these are the MIR
//! interpreter's (and any host caller's) forms, with the same results.
//!
//! Nothing here checks the address: the compiler admits a module that names
//! `mem::raw` only under `--allow-memory`, and an address the program did
//! not get from memory it owns is undefined behaviour, as in C.

use std::sync::atomic::{AtomicU64, Ordering};

use common::Value;

use crate::memory::Heap;

fn addr(args: &[Value], i: usize) -> usize {
    args.get(i).map_or(0, Value::as_int) as usize
}

fn word(args: &[Value], i: usize) -> u64 {
    args.get(i).map_or(0, Value::as_int) as u64
}

fn unit() -> Value {
    Value::from(0i64)
}

/// `load8(addr) -> int`.
pub fn host_mem_load8(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: `--allow-memory` makes the address the program's promise.
    Value::from(i64::from(unsafe {
        std::ptr::read_volatile(addr(args, 0) as *const u8)
    }))
}

/// `load16(addr) -> int`.
pub fn host_mem_load16(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load8`; unaligned reads are allowed, as native code's.
    Value::from(i64::from(unsafe {
        std::ptr::read_unaligned(addr(args, 0) as *const u16)
    }))
}

/// `load32(addr) -> int`.
pub fn host_mem_load32(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load16`.
    Value::from(i64::from(unsafe {
        std::ptr::read_unaligned(addr(args, 0) as *const u32)
    }))
}

/// `load64(addr) -> int`.
pub fn host_mem_load64(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load16`.
    Value::from(unsafe { std::ptr::read_unaligned(addr(args, 0) as *const i64) })
}

/// `store8(addr, v)`.
pub fn host_mem_store8(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load8`.
    unsafe { std::ptr::write_volatile(addr(args, 0) as *mut u8, word(args, 1) as u8) };
    unit()
}

/// `store16(addr, v)`.
pub fn host_mem_store16(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load16`.
    unsafe { std::ptr::write_unaligned(addr(args, 0) as *mut u16, word(args, 1) as u16) };
    unit()
}

/// `store32(addr, v)`.
pub fn host_mem_store32(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load16`.
    unsafe { std::ptr::write_unaligned(addr(args, 0) as *mut u32, word(args, 1) as u32) };
    unit()
}

/// `store64(addr, v)`.
pub fn host_mem_store64(_heap: &mut Heap, args: &[Value]) -> Value {
    // SAFETY: as `load16`.
    unsafe { std::ptr::write_unaligned(addr(args, 0) as *mut u64, word(args, 1)) };
    unit()
}

/// The word at `args[0]` as an atomic. An atomic needs an aligned word:
/// a misaligned one panics here, and faults in native code on targets that
/// require alignment.
fn atomic(args: &[Value]) -> &AtomicU64 {
    let at = addr(args, 0);
    assert!(
        at.is_multiple_of(8),
        "mem::raw: atomic access to the unaligned address {at:#x}"
    );
    // SAFETY: as `load8`, and aligned (checked above).
    unsafe { AtomicU64::from_ptr(at as *mut u64) }
}

/// `cas64(addr, expected, new) -> int`: the word before.
pub fn host_mem_cas64(_heap: &mut Heap, args: &[Value]) -> Value {
    let seen = atomic(args)
        .compare_exchange(
            word(args, 1),
            word(args, 2),
            Ordering::SeqCst,
            Ordering::SeqCst,
        )
        .unwrap_or_else(|v| v);
    Value::from(seen as i64)
}

/// `fetch_add64(addr, delta) -> int`: the word before.
pub fn host_mem_fetch_add64(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(atomic(args).fetch_add(word(args, 1), Ordering::SeqCst) as i64)
}

/// `copy(dst, src, n)`: `n` bytes, the ranges may overlap. `n <= 0` copies
/// nothing.
pub fn host_mem_copy(_heap: &mut Heap, args: &[Value]) -> Value {
    let n = args.get(2).map_or(0, Value::as_int);
    if n > 0 {
        // SAFETY: as `load8`, for `n` bytes at each end.
        unsafe {
            std::ptr::copy(
                addr(args, 1) as *const u8,
                addr(args, 0) as *mut u8,
                n as usize,
            )
        };
    }
    unit()
}

/// `heap() -> int`: the address of the heap running the call.
pub fn host_mem_heap(heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(std::ptr::from_mut(heap) as i64)
}

/// `shares() -> bool`: native code makes it a constant of the program;
/// here, where nothing knows that ahead, the answer that is always safe.
pub fn host_mem_shares(_heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(true)
}

/// `count_shared(word, dec)`: the counting strategy's slow path for an
/// object another heap may name, as native code's `coil_native_rc`.
pub fn host_mem_count_shared(heap: &mut Heap, args: &[Value]) -> Value {
    let w = args.first().copied().unwrap_or_default();
    if word(args, 1) == 0 {
        heap.rc_retain(w);
    } else {
        heap.rc_drop(w);
    }
    unit()
}

/// `release_last(word)`: the counting strategy's slow path for a last
/// owner.
pub fn host_mem_release_last(heap: &mut Heap, args: &[Value]) -> Value {
    heap.rc_drop(args.first().copied().unwrap_or_default());
    unit()
}

/// `counters() -> int`: the address of the heap's allocation counters.
pub fn host_mem_counters(heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(heap.inline_alloc_ptrs().0 as i64)
}

/// `bumps() -> int`: the address of the heap's nursery cursors.
pub fn host_mem_bumps(heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(heap.inline_alloc_ptrs().1 as i64)
}

/// `layout(which) -> int`: this runtime's value of a layout entry.
pub fn host_mem_layout(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(crate::memory::layout_value(word(args, 0) as i64))
}

/// `mem::region::enter()`.
pub fn host_mem_region_enter(heap: &mut Heap, _args: &[Value]) -> Value {
    heap.region_enter();
    unit()
}

/// `mem::region::exit()`.
pub fn host_mem_region_exit(heap: &mut Heap, _args: &[Value]) -> Value {
    heap.region_exit();
    unit()
}

/// `mem::region::refill(class, size)`.
pub fn host_mem_region_refill(heap: &mut Heap, args: &[Value]) -> Value {
    let class = usize::try_from(word(args, 0)).unwrap_or(usize::MAX);
    let size = usize::try_from(word(args, 1)).unwrap_or(usize::MAX);
    Value::from(heap.region_refill(class, size) as i64)
}

/// `mem::os::map(len) -> int`.
pub fn host_mem_os_map(_heap: &mut Heap, args: &[Value]) -> Value {
    let len = usize::try_from(word(args, 0)).unwrap_or(0);
    Value::from(crate::os_pages::try_map(len) as i64)
}

/// `mem::os::unmap(addr, len)`.
pub fn host_mem_os_unmap(_heap: &mut Heap, args: &[Value]) -> Value {
    let len = usize::try_from(word(args, 1)).unwrap_or(0);
    // SAFETY: as `mem::raw`'s stores, the program's word for it: code that
    // names `mem::os` holds `--allow-memory`.
    unsafe { crate::os_pages::unmap(word(args, 0) as usize as *mut u8, len) };
    unit()
}

/// `mem::os::release(addr, len)`.
pub fn host_mem_os_release(_heap: &mut Heap, args: &[Value]) -> Value {
    let len = usize::try_from(word(args, 1)).unwrap_or(0);
    // SAFETY: as for `unmap`.
    unsafe { crate::os_pages::release(word(args, 0) as usize as *mut u8, len) };
    unit()
}

/// `mem::os::protect(addr, len, access) -> bool`.
pub fn host_mem_os_protect(_heap: &mut Heap, args: &[Value]) -> Value {
    let len = usize::try_from(word(args, 1)).unwrap_or(0);
    let done = crate::os_pages::Access::from_code(word(args, 2) as i64)
        .is_some_and(|a| crate::os_pages::protect(word(args, 0) as usize as *mut u8, len, a));
    Value::from(done)
}

/// `mem::os::page_size() -> int`.
pub fn host_mem_os_page_size(_heap: &mut Heap, _args: &[Value]) -> Value {
    Value::from(crate::os_pages::page_size() as i64)
}

/// `release_word(word, typed)`: the runtime's release of `word`'s object
/// (step 8 of `docs/internals/memory-in-coil.md`): `typed` 0 loses an
/// owner, 1 takes the last owner of a typed object word.
pub fn host_mem_release_word(heap: &mut Heap, args: &[Value]) -> Value {
    let word = args.first().copied().unwrap_or_default();
    if args.get(1).is_some_and(|t| t.as_int() == 1) {
        heap.rc_drop_typed(word);
    } else {
        heap.rc_drop(word);
    }
    unit()
}

/// HostInvoke wiring for `mem::counting::release_word` (8.69), after
/// `mem::os`.
pub const RELEASE_WORD_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MEM_RELEASE_WORD_NATIVE, 2, host_mem_release_word),
    (common::MEM_RELEASE_TREE_NATIVE, 1, host_mem_release_tree),
];

/// `release_tree(word)`: off native code, the runtime's release of a last
/// owner ([`host_mem_release_word`]'s typed one).
pub fn host_mem_release_tree(heap: &mut Heap, args: &[Value]) -> Value {
    heap.rc_drop_typed(args.first().copied().unwrap_or_default());
    unit()
}

/// The host allocator never re-enters the heap. As for raw loads, the
/// caller with a memory grant must supply valid pointers and sizes.
pub const HOST_ALLOCATOR_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MEM_HOST_AVAILABLE_NATIVE, 0, |_, args| {
        let result = unsafe {
            crate::host_allocator::invoke(
                common::MEM_HOST_AVAILABLE_ID,
                word(args, 0),
                word(args, 1),
                word(args, 2),
            )
        };
        Value::from(result != 0)
    }),
    (common::MEM_HOST_ALLOC_NATIVE, 1, |_, args| {
        let result = unsafe {
            crate::host_allocator::invoke(
                common::MEM_HOST_ALLOC_ID,
                word(args, 0),
                word(args, 1),
                word(args, 2),
            )
        };
        Value::from(result as i64)
    }),
    (common::MEM_HOST_RESIZE_NATIVE, 3, |_, args| {
        let result = unsafe {
            crate::host_allocator::invoke(
                common::MEM_HOST_RESIZE_ID,
                word(args, 0),
                word(args, 1),
                word(args, 2),
            )
        };
        Value::from(result as i64)
    }),
    (common::MEM_HOST_FREE_NATIVE, 2, |_, args| {
        let result = unsafe {
            crate::host_allocator::invoke(
                common::MEM_HOST_FREE_ID,
                word(args, 0),
                word(args, 1),
                word(args, 2),
            )
        };
        let _ = result;
        unit()
    }),
];

/// HostInvoke wiring for `mem::os` (8.68), after the strategy natives.
pub const OS_PAGES_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MEM_OS_MAP_NATIVE, 1, host_mem_os_map),
    (common::MEM_OS_UNMAP_NATIVE, 2, host_mem_os_unmap),
    (common::MEM_OS_RELEASE_NATIVE, 2, host_mem_os_release),
    (common::MEM_OS_PROTECT_NATIVE, 3, host_mem_os_protect),
    (common::MEM_OS_PAGE_SIZE_NATIVE, 0, host_mem_os_page_size),
];

/// HostInvoke wiring for the strategy natives (8.62 to 8.64), after
/// `mem::raw`'s first eleven.
pub const STRATEGY_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MEM_HEAP_NATIVE, 0, host_mem_heap),
    (common::MEM_SHARES_NATIVE, 0, host_mem_shares),
    (common::MEM_COUNT_SHARED_NATIVE, 2, host_mem_count_shared),
    (common::MEM_RELEASE_LAST_NATIVE, 1, host_mem_release_last),
    (common::MEM_COUNTERS_NATIVE, 0, host_mem_counters),
    (common::MEM_BUMPS_NATIVE, 0, host_mem_bumps),
    (common::MEM_LAYOUT_NATIVE, 1, host_mem_layout),
    (common::MEM_REGION_ENTER_NATIVE, 0, host_mem_region_enter),
    (common::MEM_REGION_EXIT_NATIVE, 0, host_mem_region_exit),
    (common::MEM_REGION_REFILL_NATIVE, 2, host_mem_region_refill),
];

/// HostInvoke wiring for `mem::raw`, after `io::wait_fd` / `wait_handle`.
pub const RAW_MEM_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::MEM_LOAD8_NATIVE, 1, host_mem_load8),
    (common::MEM_LOAD16_NATIVE, 1, host_mem_load16),
    (common::MEM_LOAD32_NATIVE, 1, host_mem_load32),
    (common::MEM_LOAD64_NATIVE, 1, host_mem_load64),
    (common::MEM_STORE8_NATIVE, 2, host_mem_store8),
    (common::MEM_STORE16_NATIVE, 2, host_mem_store16),
    (common::MEM_STORE32_NATIVE, 2, host_mem_store32),
    (common::MEM_STORE64_NATIVE, 2, host_mem_store64),
    (common::MEM_CAS64_NATIVE, 3, host_mem_cas64),
    (common::MEM_FETCH_ADD64_NATIVE, 2, host_mem_fetch_add64),
    (common::MEM_COPY_NATIVE, 3, host_mem_copy),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_stores_and_atomics_through_addresses() {
        let h = &mut Heap::default();
        let mut cells = [0u64; 4];
        let base = cells.as_mut_ptr() as i64;
        let at = |off: i64| Value::from(base + off);
        host_mem_store64(h, &[at(0), Value::from(-2i64)]);
        assert_eq!(host_mem_load64(h, &[at(0)]).as_int(), -2);
        assert_eq!(host_mem_load8(h, &[at(0)]).as_int(), 0xFE);
        assert_eq!(host_mem_load16(h, &[at(0)]).as_int(), 0xFFFE);
        assert_eq!(host_mem_load32(h, &[at(0)]).as_int(), 0xFFFF_FFFE);
        host_mem_store8(h, &[at(8), Value::from(0x1_2345i64)]);
        host_mem_store16(h, &[at(9), Value::from(0x6789i64)]);
        host_mem_store32(h, &[at(12), Value::from(0xAABB_CCDDi64)]);
        assert_eq!(
            host_mem_load64(h, &[at(8)]).as_int() as u64,
            0xAABB_CCDD_0067_8945
        );
        assert_eq!(
            host_mem_cas64(h, &[at(16), Value::from(1i64), Value::from(5i64)]).as_int(),
            0,
            "no swap"
        );
        assert_eq!(
            host_mem_cas64(h, &[at(16), Value::from(0i64), Value::from(5i64)]).as_int(),
            0
        );
        assert_eq!(
            host_mem_fetch_add64(h, &[at(16), Value::from(3i64)]).as_int(),
            5
        );
        assert_eq!(host_mem_load64(h, &[at(16)]).as_int(), 8);
        host_mem_copy(h, &[at(24), at(16), Value::from(8i64)]);
        assert_eq!(host_mem_load64(h, &[at(24)]).as_int(), 8);
        assert_eq!(cells[3], 8);
    }

    #[test]
    fn os_pages_map_protect_release_and_unmap() {
        let h = &mut Heap::default();
        let page = host_mem_os_page_size(h, &[]).as_int();
        let p = host_mem_os_map(h, &[Value::from(2 * page)]).as_int();
        assert_ne!(p, 0);
        host_mem_store64(h, &[Value::from(p + 8), Value::from(5i64)]);
        host_mem_os_release(h, &[Value::from(p), Value::from(page)]);
        assert_eq!(host_mem_load64(h, &[Value::from(p + 8)]).as_int(), 0);
        let bad = host_mem_os_protect(h, &[Value::from(p), Value::from(page), Value::from(7i64)]);
        assert!(!bad.as_bool());
        host_mem_os_unmap(h, &[Value::from(p), Value::from(2 * page)]);
    }
}

//! OS memory: the pages every memory strategy gets its memory from
//! (`docs/internals/memory-in-coil.md`, step 7). The core runtime keeps
//! this and the object layouts; the rest of memory is the strategy's.
//! `mem::os` exposes it to Coil, and the slab maps its chunks through it.
//!
//! An embedding that set its own chunk allocator (`coil_set_chunk_allocator`)
//! gets every mapping: its `map` must give zeroed memory aligned to 4096.

use std::alloc::Layout;

/// The host's own allocator for heap memory (an embedding,
/// `coil_set_chunk_allocator`): `map(len, user)` returns `len` zeroed bytes
/// aligned to 4096, or null; `unmap(ptr, len, user)` takes them back.
#[derive(Clone, Copy)]
pub struct ChunkAllocator {
    pub map: unsafe extern "C" fn(len: usize, user: *mut std::ffi::c_void) -> *mut u8,
    pub unmap: unsafe extern "C" fn(ptr: *mut u8, len: usize, user: *mut std::ffi::c_void),
    pub user: *mut std::ffi::c_void,
}

// SAFETY: the host promises its functions may be called from any thread.
unsafe impl Send for ChunkAllocator {}
// SAFETY: as for `Send`.
unsafe impl Sync for ChunkAllocator {}

// A single publication point for installation and first use. Checking a
// separate "mapped" flag before setting the callbacks lets a concurrent
// installer win between a system mapping and its unmap.
static CHUNK_ALLOCATOR: std::sync::OnceLock<Option<ChunkAllocator>> = std::sync::OnceLock::new();

fn provider() -> Option<&'static ChunkAllocator> {
    CHUNK_ALLOCATOR.get_or_init(|| None).as_ref()
}

/// Commit to the provider before deciding whether a padded buffer can
/// use a spare mapping. Host requests must keep their exact length.
pub(crate) fn use_host_pages() -> bool {
    provider().is_some()
}

/// Map heap memory with `a` from now on; false once anything was mapped,
/// or an allocator was set already (memory must go back where it came
/// from).
pub fn set_chunk_allocator(a: ChunkAllocator) -> bool {
    CHUNK_ALLOCATOR.set(Some(a)).is_ok()
}

/// Whether an embedding's allocator maps the memory: page protection and
/// release are then not the OS's to do.
pub fn host_allocator() -> bool {
    CHUNK_ALLOCATOR.get().is_some_and(Option::is_some)
}

/// The OS's page size (4096 where it cannot be asked).
pub fn page_size() -> usize {
    static SIZE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SIZE.get_or_init(os::page_size)
}

/// `len` bytes of zeroed, readable and writable memory, aligned to the page
/// size (to 4096 under an embedding's allocator); null when there is none
/// to be had. `len` is rounded up to whole pages by the OS.
pub fn try_map(len: usize) -> *mut u8 {
    // SAFETY: no existing block.
    unsafe { acquire(len, std::ptr::null_mut(), false) }
}

/// # Safety
/// A non-null recycled block is an exclusively owned mapping of exactly
/// len bytes from this provider. Only fully cleared levels may set clean.
pub(crate) unsafe fn acquire(len: usize, recycled: *mut u8, clean: bool) -> *mut u8 {
    if len == 0 {
        return std::ptr::null_mut();
    }
    match provider() {
        #[cfg(coil_linked_system_pages)]
        None => {
            // SAFETY: the stock handed off a system block or null.
            unsafe { linked::coil_bootstrap_system_map(len, recycled, clean as usize) }
        }
        _ if !recycled.is_null() => {
            if !clean {
                // SAFETY: the entire block belongs to the caller.
                unsafe { recycled.write_bytes(0, len) };
            }
            recycled
        }
        // SAFETY: the host's allocator, as it promised.
        Some(a) => unsafe { (a.map)(len, a.user) },
        #[cfg(not(coil_linked_system_pages))]
        None => os::map(len),
    }
}

/// [`try_map`] for memory the runtime cannot run without (a heap chunk):
/// says why and aborts when there is none.
pub fn map(len: usize) -> *mut u8 {
    // SAFETY: no existing block.
    unsafe { acquire_required(len, std::ptr::null_mut(), false) }
}

/// # Safety
/// The same stock handoff as [`acquire`], for infallible heap allocations.
pub(crate) unsafe fn acquire_required(len: usize, recycled: *mut u8, clean: bool) -> *mut u8 {
    let ptr = unsafe { acquire(len, recycled, clean) };
    if ptr.is_null() {
        if host_allocator() {
            eprintln!("coil: the host's allocator gave no {len}-byte heap chunk");
        } else {
            // Say why before the abort: `memory allocation of 65536 bytes
            // failed` alone does not tell an exhausted map count from
            // exhausted memory (coil-lang#804).
            let err = std::io::Error::last_os_error();
            eprintln!("coil: mmap of a {len}-byte heap chunk failed: {err}{}", os::process_memory_note());
        }
        std::alloc::handle_alloc_error(Layout::from_size_align(len.max(1), 4096).expect("layout"));
    }
    ptr
}

/// Give back `len` bytes at `ptr`.
///
/// # Safety
///
/// [`map`] or [`try_map`] gave `ptr` with that length, and nothing uses it
/// after.
pub unsafe fn unmap(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    match provider() {
        // SAFETY: `ptr` came from this allocator's `map`.
        Some(a) => unsafe { (a.unmap)(ptr, len, a.user) },
        None => os::unmap(ptr, len),
    }
}

/// Give the pages of `len` bytes at `ptr` (a range of mapped memory) back
/// while keeping the range: they read as zeros after (the host's are
/// zeroed in place).
///
/// # Safety
///
/// `ptr .. ptr + len` lies in writable memory [`map`] gave, and nothing needs
/// what it holds.
pub unsafe fn release(ptr: *mut u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    if host_allocator() {
        // SAFETY: a range of mapped memory, as the caller promised.
        unsafe { std::ptr::write_bytes(ptr, 0, len) };
    } else {
        os::release(ptr, len);
    }
}

/// Access a [`protect`] grants: none (a guard page), read, or read and
/// write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Access {
    None = 0,
    Read = 1,
    ReadWrite = 2,
}

impl Access {
    /// `mem::os::protect`'s number: 0 none, 1 read, 2 read and write.
    pub fn from_code(code: i64) -> Option<Self> {
        match code {
            0 => Some(Self::None),
            1 => Some(Self::Read),
            2 => Some(Self::ReadWrite),
            _ => None,
        }
    }
}

/// Set the access of the pages of `len` bytes at `ptr` (page aligned,
/// mapped). False when it cannot be done here (an embedding's allocator,
/// or a target without page protection).
pub fn protect(ptr: *mut u8, len: usize, access: Access) -> bool {
    if host_allocator() {
        return false;
    }
    #[cfg(not(coil_linked_system_pages))]
    if ptr.is_null() || len == 0 || !(ptr as usize).is_multiple_of(page_size()) {
        return false;
    }
    os::protect(ptr, len, access)
}

/// Memory a program touches only a little of, a stack, takes no
/// transparent huge pages: with THP set to `always`, its first touch took
/// a whole 2 MiB page (a fib's resident size went from 1.7 MB to 6 MB).
#[cfg(not(target_family = "wasm"))]
pub(crate) fn no_huge_pages(ptr: *mut u8, len: usize) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: advice on a whole mapping of ours; it changes no contents.
    unsafe {
        libc::madvise(ptr.cast(), len, libc::MADV_NOHUGEPAGE);
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = (ptr, len);
}

#[cfg(not(target_family = "wasm"))]
/// Heap-independent mem::os calls from compiled stack hooks. These must
/// use OS pages even with a host chunk allocator: its chunks do not support
/// guard pages. The caller supplies live ranges from this same interface.
pub(crate) unsafe extern "C" fn stack_pages(id: u64, a: u64, b: u64, c: u64) -> u64 {
    match id as u16 {
        common::MEM_OS_PAGE_SIZE_ID => page_size() as u64,
        common::MEM_OS_MAP_ID => {
            let at = os::stack_map(a as usize);
            if !at.is_null() {
                no_huge_pages(at, a as usize);
            }
            at as u64
        }
        common::MEM_OS_UNMAP_ID => {
            os::unmap(a as *mut u8, b as usize);
            0
        }
        common::MEM_OS_PROTECT_ID => Access::from_code(c as i64)
            .is_some_and(|access| os::protect(a as *mut u8, b as usize, access)) as u64,
        _ => 0,
    }
}

#[cfg(coil_linked_system_pages)]
mod linked {
    use super::Access;

    // Fixed private Coil entries. The target gate, integer ABI and libc
    // prototypes are checked at bootstrap, independent of user FFI.
    unsafe extern "C" {
        fn coil_bootstrap_system_page_size() -> usize;
        pub(super) fn coil_bootstrap_system_map(len: usize, recycled: *mut u8, clean: usize) -> *mut u8;
        fn coil_bootstrap_system_unmap(ptr: *mut u8, len: usize) -> usize;
        fn coil_bootstrap_system_release(ptr: *mut u8, len: usize, mask: usize) -> usize;
        fn coil_bootstrap_system_protect(ptr: *mut u8, len: usize, access: usize, mask: usize) -> usize;
    }

    pub(super) fn page_size() -> usize {
        unsafe { coil_bootstrap_system_page_size() }
    }

    pub(super) fn map(len: usize) -> *mut u8 {
        unsafe { coil_bootstrap_system_map(len, std::ptr::null_mut(), 0) }
    }

    pub(super) fn unmap(ptr: *mut u8, len: usize) {
        // SAFETY: the caller returned an entire live system mapping.
        unsafe { coil_bootstrap_system_unmap(ptr, len) };
    }

    pub(super) fn release(ptr: *mut u8, len: usize) {
        // SAFETY: the caller owns this unused writable range.
        unsafe { coil_bootstrap_system_release(ptr, len, super::page_size() - 1) };
    }

    pub(super) fn protect(ptr: *mut u8, len: usize, access: Access) -> bool {
        unsafe { coil_bootstrap_system_protect(ptr, len, access as usize, super::page_size() - 1) != 0 }
    }
}

#[cfg(unix)]
mod os {
    #[cfg(not(coil_linked_system_pages))]
    use super::Access;
    #[cfg(coil_linked_system_pages)]
    pub(super) use super::linked::{map, page_size, protect, release, unmap};
    #[cfg(not(target_family = "wasm"))]
    pub(super) use map as stack_map;

    #[cfg(not(coil_linked_system_pages))]
    pub(super) fn page_size() -> usize {
        // SAFETY: a plain query.
        let n = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        usize::try_from(n).ok().filter(|&n| n > 0).unwrap_or(4096)
    }

    #[cfg(not(coil_linked_system_pages))]
    pub(super) fn map(len: usize) -> *mut u8 {
        // SAFETY: an anonymous private mapping names no existing memory.
        let ptr = unsafe {
            libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0)
        };
        if ptr == libc::MAP_FAILED { std::ptr::null_mut() } else { ptr.cast() }
    }

    #[cfg(not(coil_linked_system_pages))]
    pub(super) fn unmap(ptr: *mut u8, len: usize) {
        // SAFETY: a mapping of ours, as the caller promised.
        unsafe {
            libc::munmap(ptr.cast(), len);
        }
    }

    #[cfg(not(coil_linked_system_pages))]
    pub(super) fn release(ptr: *mut u8, len: usize) {
        // SAFETY: unused writable bytes of our private anonymous mapping.
        unsafe {
            // Darwin's DONTNEED is only an access hint. Zero first, without
            // faulting in absent pages where the kernel supports MADV_ZERO.
            #[cfg(target_vendor = "apple")]
            {
                let page = page_size();
                if !(ptr as usize).is_multiple_of(page) || !len.is_multiple_of(page) {
                    // Advice rounds to pages. Leave adjacent bytes alone.
                    std::ptr::write_bytes(ptr, 0, len);
                    return;
                }
                release_darwin_pages(ptr, len);
            }
            #[cfg(not(target_vendor = "apple"))]
            libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED);
        }
    }

    /// Caller owns the complete, writable pages in this range. Darwin's
    /// DONTNEED is only a hint and cannot establish the zero guarantee.
    #[cfg(target_vendor = "apple")]
    #[cfg_attr(coil_linked_system_pages, unsafe(export_name = "coil_darwin_release_pages"))]
    unsafe extern "C" fn release_darwin_pages(ptr: *mut u8, len: usize) -> usize {
        // SAFETY: the caller checked both ends against the target page size.
        unsafe {
            if libc::madvise(ptr.cast(), len, libc::MADV_ZERO) != 0 {
                std::ptr::write_bytes(ptr, 0, len);
            }
            libc::madvise(ptr.cast(), len, libc::MADV_DONTNEED);
        }
        0
    }

    #[cfg(not(coil_linked_system_pages))]
    pub(super) fn protect(ptr: *mut u8, len: usize, access: Access) -> bool {
        let prot = match access {
            Access::None => libc::PROT_NONE,
            Access::Read => libc::PROT_READ,
            Access::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
        };
        // SAFETY: pages of a mapping of ours.
        unsafe { libc::mprotect(ptr.cast(), len, prot) == 0 }
    }

    /// The process's mapped and resident size and its mapping count, where
    /// `/proc` has them.
    pub(super) fn process_memory_note() -> String {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let field = |name: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .map(|v| v.trim().to_string())
                .unwrap_or_else(|| "?".to_string())
        };
        let maps = std::fs::read_to_string("/proc/self/maps").map_or(0, |m| m.lines().count());
        if status.is_empty() {
            return String::new();
        }
        format!(" (VmSize {}, VmRSS {}, {maps} mappings)", field("VmSize:"), field("VmRSS:"))
    }
}

#[cfg(windows)]
pub(crate) mod os {
    use super::Access;

    const MEM_COMMIT: u32 = 0x1000;
    const MEM_RESERVE: u32 = 0x2000;
    #[cfg(not(coil_linked_windows_pages))]
    const MEM_DECOMMIT: u32 = 0x4000;
    #[cfg(not(coil_linked_windows_pages))]
    const MEM_RELEASE: u32 = 0x8000;
    #[cfg(not(coil_linked_windows_pages))]
    const PAGE_NOACCESS: u32 = 0x01;
    #[cfg(not(coil_linked_windows_pages))]
    const PAGE_READONLY: u32 = 0x02;
    const PAGE_READWRITE: u32 = 0x04;

    #[cfg(not(coil_linked_windows_pages))]
    #[repr(C)]
    struct SystemInfo {
        processor_architecture: u16,
        reserved: u16,
        page_size: u32,
        minimum_application_address: *mut u8,
        maximum_application_address: *mut u8,
        active_processor_mask: usize,
        number_of_processors: u32,
        processor_type: u32,
        allocation_granularity: u32,
        processor_level: u16,
        processor_revision: u16,
    }

    unsafe extern "system" {
        fn VirtualAlloc(addr: *mut u8, size: usize, kind: u32, protect: u32) -> *mut u8;
        #[cfg(not(coil_linked_windows_pages))]
        fn VirtualFree(addr: *mut u8, size: usize, kind: u32) -> i32;
        #[cfg(not(coil_linked_windows_pages))]
        fn VirtualProtect(addr: *mut u8, size: usize, protect: u32, old: *mut u32) -> i32;
        #[cfg(not(coil_linked_windows_pages))]
        fn GetSystemInfo(info: *mut SystemInfo);
    }

    #[cfg(coil_linked_windows_pages)]
    pub(super) fn page_size() -> usize {
        // SYSTEM_INFO is 48 bytes on x64.
        let mut info = [0u64; 8];
        // SAFETY: the entry writes the system's answer into the buffer.
        unsafe { linked::coil_bootstrap_system_page_size(info.as_mut_ptr()) }
    }

    #[cfg(not(coil_linked_windows_pages))]
    pub(super) fn page_size() -> usize {
        let mut info = std::mem::MaybeUninit::<SystemInfo>::zeroed();
        // SAFETY: the call fills the struct.
        unsafe { GetSystemInfo(info.as_mut_ptr()) };
        // SAFETY: filled above.
        let n = unsafe { info.assume_init() }.page_size as usize;
        if n == 0 { 4096 } else { n }
    }

    pub(crate) fn guarantee() -> usize {
        unsafe extern "system" {
            fn SetThreadStackGuarantee(bytes: *mut u32) -> i32;
        }
        let mut bytes = 0;
        // SAFETY: zero queries the current thread's stack guarantee.
        unsafe { SetThreadStackGuarantee(&mut bytes) };
        let page = super::page_size();
        (bytes as usize).max(page).next_multiple_of(page)
    }

    pub(crate) fn growth_pages() -> usize {
        guarantee() + super::page_size() * if cfg!(target_pointer_width = "64") { 2 } else { 1 }
    }

    /// The kernel grows the stack at PAGE_GUARD. Commit only the top
    /// page, the moving guard and guarantee, and the low page that the
    /// Coil hook will protect as the hard guard.
    pub(super) fn stack_map(len: usize) -> *mut u8 {
        const PAGE_GUARD: u32 = 0x100;
        let page = super::page_size();
        let growth = growth_pages();
        if len < 2 * page + growth {
            return std::ptr::null_mut();
        }
        // SAFETY: all three disjoint ranges are in the fresh reservation.
        unsafe {
            let ptr = VirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE, PAGE_READWRITE);
            if ptr.is_null() {
                return ptr;
            }
            let top = ptr.add(len - page);
            if VirtualAlloc(ptr, page, MEM_COMMIT, PAGE_READWRITE).is_null()
                || VirtualAlloc(top, page, MEM_COMMIT, PAGE_READWRITE).is_null()
                || VirtualAlloc(top.sub(growth), growth, MEM_COMMIT, PAGE_READWRITE | PAGE_GUARD).is_null()
            {
                unmap(ptr, len);
                return std::ptr::null_mut();
            }
            ptr
        }
    }

    #[cfg(coil_linked_windows_pages)]
    mod linked {
        // Fixed private Coil entries (`pages_windows64.coil`).
        unsafe extern "C" {
            pub(super) fn coil_bootstrap_system_map(len: usize) -> *mut u8;
            pub(super) fn coil_bootstrap_system_unmap(ptr: *mut u8, len: usize) -> usize;
            pub(super) fn coil_bootstrap_system_release(ptr: *mut u8, len: usize, mask: usize) -> usize;
            pub(super) fn coil_bootstrap_system_page_size(info: *mut u64) -> usize;
            pub(super) fn coil_bootstrap_system_protect(ptr: *mut u8, len: usize, access: usize, mask: usize, old: *mut u64) -> usize;
        }
    }

    #[cfg(coil_linked_windows_pages)]
    pub(super) fn map(len: usize) -> *mut u8 {
        // SAFETY: a fresh reservation names no existing memory.
        unsafe { linked::coil_bootstrap_system_map(len) }
    }

    #[cfg(coil_linked_windows_pages)]
    pub(super) fn unmap(ptr: *mut u8, len: usize) {
        // SAFETY: the caller returned an entire live reservation.
        unsafe { linked::coil_bootstrap_system_unmap(ptr, len) };
    }

    #[cfg(coil_linked_windows_pages)]
    pub(super) fn release(ptr: *mut u8, len: usize) {
        // SAFETY: the caller owns this unused writable range.
        unsafe { linked::coil_bootstrap_system_release(ptr, len, super::page_size() - 1) };
    }

    #[cfg(not(coil_linked_windows_pages))]
    pub(super) fn map(len: usize) -> *mut u8 {
        // SAFETY: a fresh reservation names no existing memory; committed
        // pages read as zeros.
        unsafe { VirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) }
    }

    #[cfg(not(coil_linked_windows_pages))]
    pub(super) fn unmap(ptr: *mut u8, _len: usize) {
        // SAFETY: the base of a reservation of ours.
        unsafe { VirtualFree(ptr, 0, MEM_RELEASE) };
    }

    #[cfg(not(coil_linked_windows_pages))]
    pub(super) fn release(ptr: *mut u8, len: usize) {
        // Decommit then commit again: the pages go back and read as zeros.
        // SAFETY: a range of a reservation of ours.
        unsafe {
            VirtualFree(ptr, len, MEM_DECOMMIT);
            VirtualAlloc(ptr, len, MEM_COMMIT, PAGE_READWRITE);
        }
    }

    #[cfg(coil_linked_windows_pages)]
    pub(super) fn protect(ptr: *mut u8, len: usize, access: Access) -> bool {
        let mut old = 0u64;
        // SAFETY: pages of a reservation of ours; the entry checks the
        // range against the page mask and writes the old access to `old`.
        unsafe { linked::coil_bootstrap_system_protect(ptr, len, access as usize, super::page_size() - 1, &mut old) != 0 }
    }

    #[cfg(not(coil_linked_windows_pages))]
    pub(super) fn protect(ptr: *mut u8, len: usize, access: Access) -> bool {
        let p = match access {
            Access::None => PAGE_NOACCESS,
            Access::Read => PAGE_READONLY,
            Access::ReadWrite => PAGE_READWRITE,
        };
        let mut old = 0u32;
        // SAFETY: pages of a reservation of ours.
        unsafe { VirtualProtect(ptr, len, p, &mut old) != 0 }
    }

    pub(super) fn process_memory_note() -> String {
        String::new()
    }
}

/// No OS pages (wasm): the allocator's zeroed memory, never given back
/// before it is unmapped.
#[cfg(not(any(unix, windows)))]
mod os {
    use super::Access;
    use std::alloc::Layout;

    /// No OS pages here (wasm32): mappings come from the global allocator
    /// aligned to this, so it is the page size a program sees.
    const PAGE: usize = 4096;

    pub(super) fn page_size() -> usize {
        PAGE
    }

    fn layout(len: usize) -> Layout {
        Layout::from_size_align(len, PAGE).expect("layout")
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) use map as stack_map;

    pub(super) fn map(len: usize) -> *mut u8 {
        // A WASI request can fit usize but overflow isize after rounding
        // to PAGE. Report it just like a failed linear-memory allocation.
        #[cfg(all(target_arch = "wasm32", target_os = "wasi", target_env = "p1"))]
        let Ok(layout) = Layout::from_size_align(len, PAGE) else {
            return std::ptr::null_mut();
        };
        #[cfg(not(all(target_arch = "wasm32", target_os = "wasi", target_env = "p1")))]
        let layout = layout(len);
        // SAFETY: a non-zero size (the caller checked) and a valid layout.
        unsafe { std::alloc::alloc_zeroed(layout) }
    }

    pub(super) fn unmap(ptr: *mut u8, len: usize) {
        // SAFETY: allocated by `map` with this length.
        unsafe { std::alloc::dealloc(ptr, layout(len)) };
    }

    pub(super) fn release(ptr: *mut u8, len: usize) {
        // SAFETY: a range of memory `map` gave.
        unsafe { std::ptr::write_bytes(ptr, 0, len) };
    }

    pub(super) fn protect(_ptr: *mut u8, _len: usize, _access: Access) -> bool {
        false
    }

    pub(super) fn process_memory_note() -> String {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(coil_linked_system_pages, coil_linked_windows_pages))]
    #[test]
    fn release_clears_only_the_requested_writable_range() {
        let page = page_size();
        // SAFETY: query the target independently of the bootstrap import.
        #[cfg(coil_linked_system_pages)]
        assert_eq!(page, unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize);
        // x64 Windows pages are 4 KiB.
        #[cfg(coil_linked_windows_pages)]
        assert_eq!(page, 4096);
        let p = try_map(2 * page);
        assert!(!p.is_null());
        // SAFETY: both ranges and their neighbors lie in this live mapping.
        unsafe {
            p.write_bytes(7, 2 * page);
            release(p, page - 1);
            assert_eq!(p.add(page - 2).read(), 0);
            assert_eq!(p.add(page - 1).read(), 7);
            release(p.add(page + 1), page - 2);
            assert_eq!(p.add(page).read(), 7);
            assert_eq!(p.add(page + 1).read(), 0);
            assert_eq!(p.add(2 * page - 1).read(), 7);
            unmap(p, 2 * page);
        }
    }

    #[cfg(coil_linked_system_pages)]
    #[test]
    fn failed_mapping_and_dirty_stock_handoff() {
        assert!(try_map(0).is_null());
        assert!(try_map(isize::MAX as usize).is_null());
        for len in [32776, 65536] {
            let p = try_map(len);
            assert!(!p.is_null());
            // SAFETY: simulate an exclusive handoff of the full mapping.
            unsafe {
                p.write_bytes(7, len);
                let recycled = acquire(len, p, false);
                assert_eq!(recycled, p);
                assert!(std::slice::from_raw_parts(recycled, len).iter().all(|&b| b == 0));
                unmap(recycled, len);
            }
        }
    }

    #[test]
    fn maps_zeroed_pages_releases_and_unmaps_them() {
        let page = page_size();
        assert!(page.is_power_of_two());
        let len = 4 * page;
        let p = try_map(len);
        assert!(!p.is_null());
        assert_eq!(p as usize % page, 0);
        // SAFETY: `len` mapped bytes.
        let s = unsafe { std::slice::from_raw_parts_mut(p, len) };
        assert!(s.iter().all(|&b| b == 0));
        s[page + 7] = 9;
        // SAFETY: mapped above.
        unsafe { release(p, len) };
        // SAFETY: released pages stay mapped and read as zeros.
        assert_eq!(unsafe { *p.add(page + 7) }, 0);
        // SAFETY: mapped above with this length.
        unsafe { unmap(p, len) };
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn protects_a_page() {
        let page = page_size();
        let p = try_map(2 * page);
        assert!(protect(p, page, Access::Read));
        assert!(protect(p, page, Access::ReadWrite));
        // SAFETY: writable again.
        unsafe { *p = 1 };
        assert!(!protect(p.wrapping_add(1), page, Access::None), "unaligned");
        // SAFETY: mapped above with this length.
        unsafe { unmap(p, 2 * page) };
    }
}

//! Process-wide byte storage for strategies. The first use fixes the
//! provider, including when that provider is the system allocator.
//! Callbacks cannot call Coil or unwind. They may run on any thread.
use std::alloc::Layout;
use std::ffi::c_void;
use std::sync::OnceLock;

pub type Allocate = unsafe extern "C" fn(usize, *mut c_void) -> *mut u8;
pub type Resize = unsafe extern "C" fn(*mut u8, usize, usize, *mut c_void) -> *mut u8;
pub type Free = unsafe extern "C" fn(*mut u8, usize, *mut c_void);

struct Provider {
    alloc: Allocate,
    resize: Resize,
    free: Free,
    user: *mut c_void,
}

// SAFETY: the host supplies thread-safe callbacks and permanent user data.
unsafe impl Send for Provider {}
unsafe impl Sync for Provider {}
static PROVIDER: OnceLock<Option<Provider>> = OnceLock::new();

/// # Safety
/// Callbacks and user data must remain valid for the process lifetime on
/// all threads. Allocations are 8-byte aligned. Failed resize returns null
/// and keeps the original live. Successful resize preserves the common
/// prefix and consumes the original. No re-entry or unwinding.
pub unsafe fn install(alloc: Allocate, resize: Resize, free: Free, user: *mut c_void) -> bool {
    PROVIDER
        .set(Some(Provider {
            alloc,
            resize,
            free,
            user,
        }))
        .is_ok()
}

fn layout(n: u64) -> Option<Layout> {
    let n = usize::try_from(n).ok()?;
    if n == 0 {
        return None;
    }
    Layout::from_size_align(n, 8).ok()
}

#[cfg(coil_linked_system_bytes)]
unsafe extern "C" {
    pub(crate) fn coil_bootstrap_system_alloc(size: u64) -> u64;
    pub(crate) fn coil_bootstrap_system_resize(addr: u64, old: u64, size: u64) -> u64;
    pub(crate) fn coil_bootstrap_system_free(addr: u64, old: u64) -> u64;
}

fn provider() -> Option<&'static Provider> {
    PROVIDER.get_or_init(|| None).as_ref()
}

pub(crate) fn available() -> bool {
    provider().is_some()
}

fn existing(addr: u64, old: u64) -> Option<(*mut u8, Layout)> {
    let addr = usize::try_from(addr).ok()?;
    if addr == 0 {
        return None;
    }
    Some((addr as *mut u8, layout(old)?))
}

pub(crate) fn allocate(size: u64) -> u64 {
    let host = provider();
    #[cfg(coil_linked_system_bytes)]
    if host.is_none() {
        return unsafe { coil_bootstrap_system_alloc(size) };
    }
    let Some(l) = layout(size) else { return 0 };
    unsafe {
        match host {
            Some(h) => (h.alloc)(l.size(), h.user) as u64,
            None => std::alloc::alloc(l) as u64,
        }
    }
}

/// # Safety
/// Requires a live allocation and its exact original size.
pub(crate) unsafe fn resize(addr: u64, old: u64, size: u64) -> u64 {
    let host = provider();
    #[cfg(coil_linked_system_bytes)]
    if host.is_none() {
        return unsafe { coil_bootstrap_system_resize(addr, old, size) };
    }
    let Some((ptr, old)) = existing(addr, old) else {
        return 0;
    };
    let Some(new) = layout(size) else { return 0 };
    unsafe {
        match host {
            Some(h) => (h.resize)(ptr, old.size(), new.size(), h.user) as u64,
            None => std::alloc::realloc(ptr, old, new.size()) as u64,
        }
    }
}

/// # Safety
/// Requires a live allocation and its exact original size.
pub(crate) unsafe fn free(addr: u64, old: u64) {
    let host = provider();
    #[cfg(coil_linked_system_bytes)]
    if host.is_none() {
        unsafe { coil_bootstrap_system_free(addr, old) };
        return;
    }
    let Some((ptr, old)) = existing(addr, old) else {
        return;
    };
    unsafe {
        match host {
            Some(h) => (h.free)(ptr, old.size(), h.user),
            None => std::alloc::dealloc(ptr, old),
        }
    }
}

/// The slab primitive interface carries a dynamic operation ID.
/// # Safety
/// Same live allocation and exact size requirements as resize and free.
pub(crate) unsafe fn invoke(id: u16, a: u64, b: u64, c: u64) -> u64 {
    match id {
        common::MEM_HOST_AVAILABLE_ID => u64::from(available()),
        common::MEM_HOST_ALLOC_ID => allocate(a),
        common::MEM_HOST_RESIZE_ID => unsafe { resize(a, b, c) },
        common::MEM_HOST_FREE_ID => {
            unsafe { free(a, b) };
            0
        }
        _ => 0,
    }
}

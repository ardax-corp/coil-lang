//! Process-wide byte storage for strategies. The first use fixes the
//! provider, including when that provider is the system allocator.
//! Callbacks cannot call Coil or unwind. They may run on any thread.
use std::alloc::{self, Layout};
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

/// # Safety
/// Resize and free require a live allocation and its exact original size.
/// Called only for the four gated host memory primitives.
pub(crate) unsafe fn invoke(id: u16, a: u64, b: u64, c: u64) -> u64 {
    let host = PROVIDER.get_or_init(|| None).as_ref();
    if id == common::MEM_HOST_AVAILABLE_ID {
        return u64::from(host.is_some());
    }
    if id == common::MEM_HOST_ALLOC_ID {
        let Some(l) = layout(a) else { return 0 };
        return unsafe {
            match host {
                Some(h) => (h.alloc)(l.size(), h.user) as u64,
                None => alloc::alloc(l) as u64,
            }
        };
    }
    let Some(old) = layout(b) else { return 0 };
    let Ok(addr) = usize::try_from(a) else {
        return 0;
    };
    if addr == 0 {
        return 0;
    }
    let ptr = addr as *mut u8;
    if id == common::MEM_HOST_RESIZE_ID {
        let Some(new) = layout(c) else { return 0 };
        return unsafe {
            match host {
                Some(h) => (h.resize)(ptr, old.size(), new.size(), h.user) as u64,
                None => alloc::realloc(ptr, old, new.size()) as u64,
            }
        };
    }
    if id == common::MEM_HOST_FREE_ID {
        unsafe {
            match host {
                Some(h) => (h.free)(ptr, old.size(), h.user),
                None => alloc::dealloc(ptr, old),
            }
        }
    }
    0
}

//! The GDB JIT interface (docs/internals/embedding.md, phase 6): a program
//! a host loads registers an in-memory object with its DWARF
//! ([`crate::dwarf::jit_image`]), so gdb, and lldb where its JIT loader is
//! on, show Coil function names and source lines in loaded code, and drop
//! them when a reload frees the code.
//!
//! The debugger sets a breakpoint on `__jit_debug_register_code` and reads
//! `__jit_debug_descriptor` when it stops there. Both names are the
//! interface's: a process holds one of each, so a host that links another
//! JIT defining them (LLVM's) cannot link this one beside it.

use std::ffi::c_char;
use std::ptr;
use std::sync::Mutex;

#[repr(C)]
struct JitCodeEntry {
    next: *mut JitCodeEntry,
    prev: *mut JitCodeEntry,
    symfile_addr: *const c_char,
    symfile_size: u64,
}

#[repr(C)]
pub struct JitDescriptor {
    version: u32,
    action_flag: u32,
    relevant_entry: *mut JitCodeEntry,
    first_entry: *mut JitCodeEntry,
}

const JIT_NOACTION: u32 = 0;
const JIT_REGISTER: u32 = 1;
const JIT_UNREGISTER: u32 = 2;

/// The list the debugger reads. Only [`LOCK`]'s holder changes it.
#[unsafe(no_mangle)]
#[used]
pub static mut __jit_debug_descriptor: JitDescriptor =
    JitDescriptor { version: 1, action_flag: JIT_NOACTION, relevant_entry: ptr::null_mut(), first_entry: ptr::null_mut() };

/// Where the debugger stops to read [`__jit_debug_descriptor`].
#[unsafe(no_mangle)]
#[inline(never)]
pub extern "C" fn __jit_debug_register_code() {
    // Something the optimizer keeps, so the function and its calls stay.
    std::hint::black_box(());
}

static LOCK: Mutex<()> = Mutex::new(());

/// An object registered with the debugger, unregistered when dropped.
pub(crate) struct Registration {
    entry: *mut JitCodeEntry,
    /// The object's bytes, which the entry points into.
    _image: Box<[u8]>,
}

// SAFETY: the entry is only touched under `LOCK`.
unsafe impl Send for Registration {}
// SAFETY: as for `Send`: a shared registration gives no access to the entry.
unsafe impl Sync for Registration {}

/// Tell a debugger about the object `image`.
pub(crate) fn register(image: Vec<u8>) -> Registration {
    let image = image.into_boxed_slice();
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: the list is only changed under `LOCK`, which we hold.
    unsafe {
        let d = &raw mut __jit_debug_descriptor;
        let entry = Box::into_raw(Box::new(JitCodeEntry {
            next: (*d).first_entry,
            prev: ptr::null_mut(),
            symfile_addr: image.as_ptr().cast(),
            symfile_size: image.len() as u64,
        }));
        if let Some(first) = (*d).first_entry.as_mut() {
            first.prev = entry;
        }
        (*d).first_entry = entry;
        (*d).relevant_entry = entry;
        (*d).action_flag = JIT_REGISTER;
        __jit_debug_register_code();
        Registration { entry, _image: image }
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `register` linked `entry`, only this drop unlinks it, and
        // the list is only changed under `LOCK`.
        unsafe {
            let d = &raw mut __jit_debug_descriptor;
            let e = &mut *self.entry;
            match e.prev.as_mut() {
                Some(prev) => prev.next = e.next,
                None => (*d).first_entry = e.next,
            }
            if let Some(next) = e.next.as_mut() {
                next.prev = e.prev;
            }
            (*d).relevant_entry = self.entry;
            (*d).action_flag = JIT_UNREGISTER;
            __jit_debug_register_code();
            (*d).relevant_entry = ptr::null_mut();
            (*d).action_flag = JIT_NOACTION;
            drop(Box::from_raw(self.entry));
        }
    }
}

/// The objects registered now, newest first: what a debugger would read.
#[cfg(test)]
pub(crate) fn registered() -> Vec<Vec<u8>> {
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut out = Vec::new();
    // SAFETY: under `LOCK`; each entry points at its registration's image.
    unsafe {
        let mut e = (*(&raw const __jit_debug_descriptor)).first_entry;
        while let Some(entry) = e.as_ref() {
            out.push(std::slice::from_raw_parts(entry.symfile_addr.cast::<u8>(), entry.symfile_size as usize).to_vec());
            e = entry.next;
        }
    }
    out
}

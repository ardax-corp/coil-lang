//! Runtime library of a host application that loads Coil programs
//! (docs/internals/embedding.md, phase 4): `coil_runtime_load` reads a
//! `.ccoil`, JITs its native MIR and starts it; `coil_runtime_reload` puts
//! a new build in a runtime's place. The rest of the C API is the linked
//! runtime's (`coil_cli::embed_api`).

use std::ffi::{CStr, c_char};
use std::path::Path;

coil_cli::embed_api!();

/// The program in the `.ccoil` at `path`, started.
fn load(path: *const c_char) -> Result<Box<machine::Embedded>, String> {
    if path.is_null() {
        return Err("no path".to_string());
    }
    // SAFETY: the caller passes a NUL-terminated string.
    let path = unsafe { CStr::from_ptr(path) }.to_str().map_err(|_| "the path is not UTF-8".to_string())?;
    coil_cli::start_loaded_archive(Path::new(path), coil_native::jit_loaded)
}

/// Load the `.ccoil` at `path`, compile it and start it: its startup runs on
/// this thread, and the runtime returned is attached to it. A process may
/// load several programs, or the same one several times. Null when it
/// cannot (`coil_last_error` says why).
///
/// # Safety
/// `path` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_load(path: *const c_char) -> *mut machine::Embedded {
    machine::embed::clear_last_error();
    match load(path) {
        Ok(e) => {
            let e = Box::into_raw(e);
            machine::embed::attach(e);
            e
        }
        Err(msg) => {
            machine::embed::set_last_error(&msg);
            std::ptr::null_mut()
        }
    }
}

/// Load the `.ccoil` at `path` and put it in `rt`'s place: the new program
/// starts, then the old one shuts down as `coil_runtime_free` would (its
/// handles and its `extern fn`s' entries name nothing after). `rt` keeps its
/// address and its heap limit. 1, or 0 when the new program cannot start
/// (`coil_last_error` says why): `rt` then runs the old one still.
///
/// # Safety
/// `rt` is a live runtime with no call running on it; `path` is a
/// NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_reload(rt: *mut machine::Embedded, path: *const c_char) -> i32 {
    machine::embed::clear_last_error();
    // SAFETY: as the caller promises.
    let Some(e) = (unsafe { rt.as_mut() }) else {
        machine::embed::set_last_error("no runtime");
        return 0;
    };
    match load(path) {
        Ok(next) => {
            e.replace_with(next);
            1
        }
        Err(msg) => {
            machine::embed::set_last_error(&msg);
            0
        }
    }
}

/// The C entry of the `extern fn` named `name` in the runtime attached to
/// this thread, or null.
///
/// # Safety
/// `name` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_export_lookup(name: *const c_char) -> *const std::ffi::c_void {
    // SAFETY: an attached runtime is live; `name` as the caller promises.
    unsafe { coil_runtime_lookup(machine::embed::attached(), name) }
}

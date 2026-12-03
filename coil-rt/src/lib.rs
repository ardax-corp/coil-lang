//! Runtime library of an AOT executable (`coil package`, see
//! `docs/internals/native.md`, "AOT"): `cc` links it with the object
//! `coil_native::aot` made, which defines the compiled bodies, their tables
//! and the program's package. `main` installs the linked code, then runs the
//! package on the native driver. `coil package` links one only when native
//! code covers every body.

// The libtest build leaves out `main`, so its imports and tables go unused.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::process::exit;

unsafe extern "C" {
    static coil_aot_entries: machine::native::AotEntry;
    static coil_aot_entry_count: u64;
    static coil_aot_sites: u32;
    static coil_aot_site_count: u64;
    static coil_aot_refused_count: u64;
    static coil_aot_layout: u64;
    static coil_static_syms: machine::StaticSymbol;
    static coil_static_sym_count: u64;
    static coil_aot_host_groups: machine::AotHostGroup;
    static coil_aot_host_group_count: u64;
    static coil_aot_package: u8;
    static coil_aot_package_len: u64;
    /// `coil_ffi_link` or `coil_ffi_link_linked` below when the program makes
    /// an FFI call, else null.
    static coil_aot_ffi: *const std::ffi::c_void;
    /// The program's `extern fn`s: their count, then each one's name and C
    /// entry.
    static coil_aot_exports: u64;
}

/// The FFI this runtime offers. Only `coil_aot_ffi` names it, so an
/// executable whose program makes no FFI call links none of it.
#[unsafe(export_name = "coil_ffi_link")]
static FFI_LINK: coil_cli::FfiLink = coil_cli::FFI_LINK;

/// The FFI of a program whose libraries are all linked into the executable
/// and called directly ([`coil_cli::FFI_LINK_LINKED`]): no libffi, `dload`
/// or gate.
#[unsafe(export_name = "coil_ffi_link_linked")]
static FFI_LINK_LINKED: coil_cli::FfiLink = coil_cli::FFI_LINK_LINKED;

/// Which profile built this library, for `coil package` to warn about a
/// debug runtime (it reads the archive's bytes for this text).
#[used]
pub static PROFILE_MARK: [u8; 25] = *if cfg!(debug_assertions) { b"coil-rt profile: debug;\0\0" } else { b"coil-rt profile: release;" };

/// Install the code and tables the linked object defines. Once per process.
fn install_linked() -> Result<(), String> {
    // SAFETY: the linked object defines the tables as `aot` wrote them.
    unsafe {
        machine::native::install_aot(
            &raw const coil_aot_entries,
            coil_aot_entry_count as usize,
            &raw const coil_aot_sites,
            coil_aot_site_count as usize,
            coil_aot_refused_count == 0,
            coil_aot_layout,
        )?;
        machine::install_static_symbols(&raw const coil_static_syms, coil_static_sym_count as usize);
        machine::native::install_aot_host_groups(&raw const coil_aot_host_groups, coil_aot_host_group_count as usize);
    }
    Ok(())
}

/// The linked package and FFI.
fn linked_package() -> (&'static [u8], Option<&'static coil_cli::FfiLink>) {
    // SAFETY: the linked object defines the package as `aot` wrote it.
    let package = unsafe { std::slice::from_raw_parts(&raw const coil_aot_package, coil_aot_package_len as usize) };
    // SAFETY: the linked object defines it, null or `coil_ffi_link`.
    let ffi = unsafe { coil_aot_ffi.cast::<coil_cli::FfiLink>().as_ref() };
    (package, ffi)
}

/// A Coil program's entry: the `main` the AOT object defines (when the
/// program has one) calls it.
#[unsafe(no_mangle)]
pub extern "C" fn coil_rt_main(_argc: i32, _argv: *const *const u8) -> i32 {
    if let Err(e) = install_linked() {
        eprintln!("coil: {e}");
        exit(1);
    }
    let (package, ffi) = linked_package();
    match coil_cli::run_linked_package(package, ffi) {
        // A language `panic` exits 1, as `coil-embed`.
        Some(panicked) => i32::from(panicked),
        None => {
            eprintln!("coil: this executable's package is corrupt");
            1
        }
    }
}

// ---------------------------------------------------------------------------
// The embedding API (`coil.h`, docs/internals/embedding.md)

/// The linked code installs once per process; each runtime then starts
/// on it.
static INSTALLED: std::sync::OnceLock<Result<(), String>> = std::sync::OnceLock::new();

/// Start the linked Coil program: its startup runs on this thread, and the
/// runtime returned is attached to it, so the program's `extern fn`s run
/// on it. A process may start several, each with its own statics, heap and
/// handles. Null when it cannot start (`coil_last_error` says why).
#[unsafe(no_mangle)]
pub extern "C" fn coil_runtime_new() -> *mut machine::Embedded {
    machine::embed::clear_last_error();
    if let Err(e) = INSTALLED.get_or_init(install_linked) {
        machine::embed::set_last_error(e);
        return std::ptr::null_mut();
    }
    let (package, ffi) = linked_package();
    match coil_cli::start_linked_package(package, ffi) {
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

/// Limit `rt`'s heap to `bytes` (0: no limit). A call that outgrows it, after
/// a full collection, panics with "heap limit exceeded".
///
/// # Safety
/// `rt` is a live runtime with no call running on it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_set_heap_limit(rt: *mut machine::Embedded, bytes: u64) {
    // SAFETY: as the caller promises.
    if let Some(e) = unsafe { rt.as_mut() } {
        e.set_heap_limit((bytes != 0).then_some(bytes as usize));
    }
}

/// Run the program's remaining finalizers, join its threads and free the
/// runtime. Detaches it from this thread. Null does nothing.
///
/// # Safety
/// `rt` is null or a runtime `coil_runtime_new` returned and not yet freed,
/// with no call running on it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_free(rt: *mut machine::Embedded) {
    if rt.is_null() {
        return;
    }
    if machine::embed::attached() == rt {
        machine::embed::attach(std::ptr::null_mut());
    }
    // SAFETY: as the caller promises.
    unsafe { Box::from_raw(rt) }.shutdown();
}

/// 1 if a call into `rt` (or its startup) panicked since the last
/// `coil_runtime_clear_panic`, else 0. A panicked runtime runs no more Coil.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_panicked(rt: *const machine::Embedded) -> i32 {
    // SAFETY: as the caller promises.
    i32::from(unsafe { rt.as_ref() }.is_some_and(machine::Embedded::panicked))
}

/// Let calls into `rt` run again after a panic.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_runtime_clear_panic(rt: *mut machine::Embedded) {
    // SAFETY: as the caller promises.
    if let Some(e) = unsafe { rt.as_mut() } {
        e.clear_panic();
    }
}

/// Make `rt` the runtime this thread's calls run on. The host makes sure
/// only one thread calls into a runtime at a time.
///
/// # Safety
/// `rt` is a live runtime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_thread_attach(rt: *mut machine::Embedded) {
    machine::embed::attach(rt);
}

/// Detach this thread's runtime.
#[unsafe(no_mangle)]
pub extern "C" fn coil_thread_detach() {
    machine::embed::attach(std::ptr::null_mut());
}

/// What went wrong last on this thread, or null. Valid until the next error.
#[unsafe(no_mangle)]
pub extern "C" fn coil_last_error() -> *const std::ffi::c_char {
    machine::embed::last_error()
}

/// Release handle `h`, which an `extern fn` returned: its object loses the
/// host's hold, and is freed once nothing else holds it. Any thread may
/// release one. `0` (no handle) does nothing. Returns 1, or 0 when `h` was
/// not a live handle.
#[unsafe(no_mangle)]
pub extern "C" fn coil_handle_release(h: u64) -> i32 {
    if h == 0 {
        return 1;
    }
    if !machine::embed::release_handle(h) {
        machine::embed::set_last_error(&format!("coil_handle {h} is not a live handle"));
        return 0;
    }
    let e = machine::embed::attached();
    if !e.is_null() {
        // SAFETY: an attached runtime is live until `coil_runtime_free` detaches it.
        unsafe { (*e).drop_released() };
    }
    1
}

/// The C entry of the `extern fn` named `name`, or null if the program has
/// none of that name: for a host that finds its scripts' functions by name.
///
/// # Safety
/// `name` is a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_export_lookup(name: *const std::ffi::c_char) -> *const std::ffi::c_void {
    if name.is_null() {
        return std::ptr::null();
    }
    // SAFETY: as the caller promises.
    let want = unsafe { std::ffi::CStr::from_ptr(name) };
    // SAFETY: the AOT object lays the table out as its count, then a pair
    // of addresses per export: a NUL-terminated name and a function.
    unsafe {
        let base = &raw const coil_aot_exports;
        let n = *base as usize;
        let pairs = base.add(1).cast::<[*const std::ffi::c_void; 2]>();
        for i in 0..n {
            let [nm, f] = *pairs.add(i);
            if std::ffi::CStr::from_ptr(nm.cast()) == want {
                return f;
            }
        }
    }
    std::ptr::null()
}

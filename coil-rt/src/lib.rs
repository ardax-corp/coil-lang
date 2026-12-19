//! Runtime library of an AOT executable (`coil package`, see
//! `docs/internals/native.md`, "AOT"): `cc` links it with the object
//! `coil_native::aot` made, which defines the compiled bodies, their tables
//! and the program's package. `main` installs the linked code, then runs the
//! package on the native driver. `coil package` links one only when native
//! code covers every body.

// No tests of its own, and a test binary cannot link: the exported entries
// read the `coil_aot_*` tables only a packaged program's object defines
// (Windows keeps every export, so it links them all). The libtest build is
// empty.
#![cfg(not(test))]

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

/// Keep the compiler's desktop build ID inspectable in the static archive,
/// including when the linker would otherwise discard every CLI helper.
#[cfg(any(
    all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")),
    all(windows, target_arch = "x86_64", target_env = "gnu"),
))]
#[used]
static DESKTOP_BUILD_ID: &str = coil_build_id::BUILD_ID;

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

/// The program's argv, from `main`'s. std reads argv itself only on glibc
/// (an `.init_array` hook), macOS and Windows: in a staticlib whose `main`
/// is C's, `std::env::args()` is empty on musl (#3145). Windows keeps
/// std's, which decodes the UTF-16 command line.
#[cfg(unix)]
fn program_args(argc: i32, argv: *const *const u8) {
    if argv.is_null() || argc <= 0 {
        return;
    }
    let args = (0..argc as usize)
        .map(|i| {
            // SAFETY: `main`'s argv holds `argc` NUL-terminated strings.
            let p = unsafe { *argv.add(i) };
            if p.is_null() {
                return String::new();
            }
            // SAFETY: as above.
            unsafe { std::ffi::CStr::from_ptr(p.cast()) }.to_string_lossy().into_owned()
        })
        .collect();
    machine::env::set_program_args(args);
}

#[cfg(not(unix))]
fn program_args(_argc: i32, _argv: *const *const u8) {}

/// A Coil program's entry: the `main` the AOT object defines (when the
/// program has one) calls it.
#[unsafe(no_mangle)]
pub extern "C" fn coil_rt_main(argc: i32, argv: *const *const u8) -> i32 {
    program_args(argc, argv);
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
        Ok(mut e) => {
            e.set_exports(linked_exports());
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

coil_cli::embed_api!();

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
    let Ok(want) = unsafe { std::ffi::CStr::from_ptr(name) }.to_str() else { return std::ptr::null() };
    linked_exports().into_iter().find(|(n, _)| n == want).map_or(std::ptr::null(), |(_, f)| f as *const std::ffi::c_void)
}

/// The linked program's `extern fn`s: each one's name and C entry.
fn linked_exports() -> Vec<(String, usize)> {
    // SAFETY: the AOT object lays the table out as its count, then a pair
    // of addresses per export: a NUL-terminated name and a function.
    unsafe {
        let base = &raw const coil_aot_exports;
        let n = *base as usize;
        let pairs = base.add(1).cast::<[*const std::ffi::c_void; 2]>();
        (0..n)
            .map(|i| {
                let [nm, f] = *pairs.add(i);
                (std::ffi::CStr::from_ptr(nm.cast()).to_string_lossy().into_owned(), f as usize)
            })
            .collect()
    }
}

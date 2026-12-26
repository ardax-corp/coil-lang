//! Packaged-app runner: no interpreter, parser or linker. `coil package
//! --no-aot` appends the program, compiled with the runtime written in Coil,
//! and this maps its code and runs it. With `--runtime rust` (deprecated) it
//! appends the program's MIR, which this JITs at start on its own runtime.
//!
//! Built for `wasm32-wasip1` it runs the MIR on the interpreter instead, and
//! the program is not appended but placed in its memory
//! (`coil package --target wasm32-wasip1`, docs/internals/wasm.md).

#[cfg(not(target_family = "wasm"))]
use std::process::exit;

/// Ends the program, with what it wrote out first: Emscripten's terminal
/// holds a line until its newline, and nothing writes the last one out at
/// exit (the runtime stays up for the page).
#[cfg(target_family = "wasm")]
fn exit(code: i32) -> ! {
    flush_stdio();
    std::process::exit(code)
}

/// Writes out a last line Emscripten's terminal still holds: when the
/// program ends or returns to the page.
#[cfg(target_family = "wasm")]
fn flush_stdio() {
    #[cfg(target_os = "emscripten")]
    {
        unsafe extern "C" {
            fn fsync(fd: i32) -> i32;
        }
        // SAFETY: `fsync` of the standard descriptors; an error is ignored.
        unsafe {
            fsync(1);
            fsync(2);
        }
    }
}

/// `coil package` refuses a runner without this marker (see
/// `coil_cli::is_coil_embed_runner`).
static RUNNER_MARKER: &[u8] = b"coil-embed-runner:v2";

#[cfg(not(target_family = "wasm"))]
fn main() {
    // Keep the marker in the image through LTO and section GC.
    std::hint::black_box(RUNNER_MARKER);
    run_image();
    coil_native::install_call_stubs();
    if let Some(panicked) = coil_cli::try_run_embedded_with(coil_native::install_section) {
        // Q5: language `panic` aborts (exit 1). Uncaught `raise` is Result.Err, exit 0.
        exit(if panicked { 1 } else { 0 });
    }
    eprintln!("coil-embed: not a packaged executable (use `coil package` to build one)");
    exit(1);
}

/// Run the compiled program appended to this executable and exit with its
/// status; returns when there is none.
#[cfg(not(target_family = "wasm"))]
fn run_image() {
    let fail = |why: String| -> ! {
        eprintln!("error: {why}");
        exit(1)
    };
    let mut package = match coil_cli::embedded_image(coil_native::is_coil_image) {
        Ok(Some(package)) => package,
        Ok(None) => return,
        Err(why) => fail(why),
    };
    let program = match coil_native::load_coil(&package.code, &mut |library, symbol| package.libraries.symbol(library, symbol)) {
        Ok(program) => program,
        Err(why) => fail(format!("the packaged program does not load ({why})")),
    };
    drop(package);
    if !program.unopened.is_empty() {
        fail(program.unopened.join("; "));
    }
    if !program.unbound.is_empty() {
        fail(format!("the program calls C functions this system does not have: {}", program.unbound.join(", ")));
    }
    let args: Vec<String> = std::env::args_os().map(|a| a.to_string_lossy().into_owned()).collect();
    // SAFETY: the one run of this module in the process.
    let status = unsafe { program.run_main(&args) };
    // A thread the program left may still run its code until the exit.
    program.leak();
    match status {
        Ok(code) => exit(code),
        Err(why) => fail(why),
    }
}

/// Where `coil package --target wasm32-wasip1` says the program is: this
/// magic, then its address and length (little-endian `u32`s), which
/// packaging writes into the module's data (`src/package_wasm.rs`).
/// Unpackaged, they hold [`PAYLOAD_NONE`].
#[cfg(target_family = "wasm")]
#[repr(C)]
struct PayloadSlot {
    magic: [u8; 16],
    at: u32,
    len: u32,
}

#[cfg(target_family = "wasm")]
const PAYLOAD_NONE: (u32, u32) = (u32::from_le_bytes(*b"LIOC"), u32::MAX);

#[cfg(target_family = "wasm")]
static PAYLOAD: PayloadSlot = PayloadSlot { magic: *b"coil-wasm-pkg:v1", at: PAYLOAD_NONE.0, len: PAYLOAD_NONE.1 };

/// Where the program's compiled code is described (`coil_wasm::CodeTable`):
/// packaging writes its address and length here when it compiled any body,
/// and leaves [`PAYLOAD_NONE`] when every body runs on the interpreter.
#[cfg(target_family = "wasm")]
static CODE: PayloadSlot = PayloadSlot { magic: *b"coil-wasm-cod:v1", at: PAYLOAD_NONE.0, len: PAYLOAD_NONE.1 };

/// Whether the program has `extern fn`s, which packaging exports from the
/// module (#3516): then `main` keeps the runtime for the host's calls once
/// the program's `main` returned, and returns instead of exiting. Packaging
/// writes the count in `len`.
#[cfg(target_family = "wasm")]
static EXPORTS: PayloadSlot = PayloadSlot { magic: *b"coil-wasm-exp:v1", at: PAYLOAD_NONE.0, len: PAYLOAD_NONE.1 };

/// `n` bytes for the host to pass a string or a struct to an exported
/// `extern fn` (8-aligned; 0 when there is no room). Free it with
/// [`coil_wasm_free`].
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub extern "C" fn coil_wasm_alloc(n: usize) -> *mut u8 {
    match std::alloc::Layout::from_size_align(n.max(1), 8) {
        // SAFETY: the layout's size is not zero.
        Ok(l) => unsafe { std::alloc::alloc(l) },
        Err(_) => std::ptr::null_mut(),
    }
}

/// Free `n` bytes at `p` from [`coil_wasm_alloc`].
///
/// # Safety
/// `p` came from `coil_wasm_alloc(n)` and is not used again.
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasm_free(p: *mut u8, n: usize) {
    if let (false, Ok(l)) = (p.is_null(), std::alloc::Layout::from_size_align(n.max(1), 8)) {
        // SAFETY: as the caller promises.
        unsafe { std::alloc::dealloc(p, l) };
    }
}

/// Set by [`coil_wasm_drive_frames`]: the page drives `main`'s frames.
#[cfg(target_family = "wasm")]
static DRIVE_FRAMES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Call before `_start` when the page drives the program's frames (#3516):
/// `main` then runs as a task, `_start` returns when it first waits in
/// `task::next_frame()`, and [`coil_wasm_frame`] runs each next frame.
/// Without it, `next_frame` yields and `main` runs to its end in `_start`.
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub extern "C" fn coil_wasm_drive_frames() {
    DRIVE_FRAMES.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Run the next frame of a program whose frames the page drives: 1 while
/// `main` still runs, 0 once it returned, -1 once it panicked (the panic
/// went to stderr), and 0 when no program runs frame by frame.
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub extern "C" fn coil_wasm_frame() -> i32 {
    let e = machine::embed::attached();
    if e.is_null() {
        return 0;
    }
    // SAFETY: `main` attached it and never detaches it; the page calls in
    // on this, the only thread.
    let e = unsafe { &mut *e };
    if e.frame() {
        return 1;
    }
    flush_stdio();
    if e.panicked() { -1 } else { 0 }
}

/// The table of what packaging linked into the runner (#3515): call stubs
/// and C functions (`coil_wasm::add_c_calls`), installed before the
/// program starts. [`PAYLOAD_NONE`] when the program links no C.
#[cfg(target_family = "wasm")]
static LINK: PayloadSlot = PayloadSlot { magic: *b"coil-wasm-ffi:v1", at: PAYLOAD_NONE.0, len: PAYLOAD_NONE.1 };

// Optional synchronous-drop proof. Two lengths within CODE, never an address.
#[cfg(target_family = "wasm")]
static PROOF: PayloadSlot = PayloadSlot { magic: *b"coil-wasm-npk:v1", at: PAYLOAD_NONE.0, len: PAYLOAD_NONE.1 };

/// The compiled bodies' entries by entry id, and their panic sites, from the
/// table at `table` (`coil_wasm::CodeTable`'s layout).
#[cfg(target_family = "wasm")]
fn compiled_code(table: &[u8]) -> Option<(std::collections::HashMap<u32, machine::native::NativeEntryFn>, Vec<machine::native::NativeSite>)> {
    let word = |i: usize| table.get(i * 4..i * 4 + 4).map(|b| u32::from_le_bytes(b.try_into().expect("four bytes")));
    if table.get(..4)? != b"CWC1" || word(1)? != 1 {
        return None;
    }
    let (n, n_sites, n_data) = (word(2)? as usize, word(3)? as usize, word(4)? as usize);
    // Past the header (six words) and the data, which compiled code reads.
    let start = 6 + 2 * n_data;
    let mut entries = std::collections::HashMap::with_capacity(n);
    for i in 0..n {
        let (pc, index) = (word(start + 2 * i)?, word(start + 1 + 2 * i)?);
        // SAFETY: packaging put a function of the entry's type at this index
        // of the function table, and a wasm function pointer is its index.
        let entry = unsafe { std::mem::transmute::<usize, machine::native::NativeEntryFn>(index as usize) };
        entries.insert(pc, entry);
    }
    let base = start + 2 * n;
    let mut sites = Vec::with_capacity(n_sites);
    for i in 0..n_sites {
        let w = |k: usize| word(base + 5 * i + k);
        sites.push(machine::native::NativeSite { body_id: w(0)?, loc: common::DebugLoc { file: w(1)?, start_byte: w(2)?, end_byte: w(3)?, scope: w(4)? } });
    }
    Some((entries, sites))
}

/// Keep Emscripten's heap off what packaging placed in memory. Its
/// allocator grows from `__heap_base` through the whole memory (WASI's
/// starts past the initial memory), so the package and its tables, which
/// packaging put past the runner's initial memory, are in its way. One
/// block that reaches past them, allocated now and never freed, keeps them:
/// the allocator takes it from the top of its heap, below them, as nothing
/// allocated that far before `main`. (Moving the break itself would not do:
/// the allocator takes its heap to be one piece.)
#[cfg(target_os = "emscripten")]
fn reserve_package(slots: &[(u32, u32)]) {
    unsafe extern "C" {
        fn sbrk(increment: isize) -> *mut std::ffi::c_void;
        fn malloc(size: usize) -> *mut std::ffi::c_void;
        fn mallinfo() -> Mallinfo;
    }
    /// musl's `struct mallinfo`: ten `int`s, `keepcost` last.
    #[repr(C)]
    struct Mallinfo([i32; 10]);
    // SAFETY: as for the payload slot.
    let link = unsafe { (std::ptr::read_volatile(&LINK.at), std::ptr::read_volatile(&LINK.len)) };
    let used: Vec<(usize, usize)> = slots
        .iter()
        .chain([&link])
        .filter(|&&s| s != PAYLOAD_NONE)
        .map(|&(at, len)| (at as usize, at as usize + len as usize))
        .collect();
    let (Some(start), Some(end)) = (used.iter().map(|u| u.0).min(), used.iter().map(|u| u.1).max()) else { return };
    // SAFETY: `sbrk(0)` only reads the break.
    let brk = unsafe { sbrk(0) } as usize;
    if brk > start {
        eprintln!("coil-embed: the heap reached the packaged program before it started");
        exit(1);
    }
    // The block comes from the heap's free top, which ends at the break
    // and is `keepcost` long: one that long from below its start reaches
    // past the program. (One too short would leave the allocator's own
    // words, the next chunk's header, inside the program.)
    // SAFETY: `mallinfo` only reads the allocator's state.
    let top = unsafe { mallinfo() }.0[9].max(0) as usize;
    let n = end - brk.saturating_sub(top + 256) + 64;
    // SAFETY: a plain allocation, kept for the process.
    let p = unsafe { malloc(n) } as usize;
    if p == 0 || p > start || p + n < end {
        eprintln!("coil-embed: cannot keep the heap off the packaged program");
        exit(1);
    }
}

#[cfg(target_family = "wasm")]
fn main() {
    std::hint::black_box(RUNNER_MARKER);
    std::hint::black_box(&PAYLOAD.magic);
    std::hint::black_box(&CODE.magic);
    std::hint::black_box(&EXPORTS.magic);
    std::hint::black_box(&machine::native::COIL_WASM_MARKS);
    // Packaging changes these after the build: never fold them.
    let at = unsafe { std::ptr::read_volatile(&PAYLOAD.at) };
    let len = unsafe { std::ptr::read_volatile(&PAYLOAD.len) };
    let code_at = unsafe { std::ptr::read_volatile(&CODE.at) };
    let code_len = unsafe { std::ptr::read_volatile(&CODE.len) };
    if (at, len) == PAYLOAD_NONE {
        eprintln!("coil-embed: not a packaged program (use `coil package --target wasm32-wasip1` to build one)");
        exit(1);
    }
    #[cfg(target_os = "emscripten")]
    reserve_package(&[(at, len), (code_at, code_len)]);
    // SAFETY: packaging placed `len` bytes at `at`, in a data segment past
    // the initial heap, which nothing else uses.
    let data = unsafe { std::slice::from_raw_parts(at as usize as *const u8, len as usize) };
    let exe = std::env::args().next().unwrap_or_else(|| "program.wasm".to_string());
    std::hint::black_box(&PROOF.magic);
    let mut proof = None;
    let compiled = if (code_at, code_len) == PAYLOAD_NONE {
        None
    } else {
        // SAFETY: as for the package, which this table follows.
        let table = unsafe { std::slice::from_raw_parts(code_at as usize as *const u8, code_len as usize) };
        // SAFETY: the runner stores two patched u32 lengths in its own
        // immutable slot. They can only split an already-bounded slice.
        let (split, len) = unsafe {
            (std::ptr::read_volatile(&PROOF.at), std::ptr::read_volatile(&PROOF.len))
        };
        let table = if (split, len) != PAYLOAD_NONE && split.checked_add(len) == Some(code_len) && len > 0 {
            proof = Some(&table[split as usize..]);
            &table[..split as usize]
        } else {
            table
        };
        if table.is_empty() && proof.is_some() {
            None
        } else {
            match compiled_code(table) {
                Some(c) => Some(c),
                None => {
                    eprintln!("coil-embed: the packaged program's code table is corrupt");
                    exit(1);
                }
            }
        }
    };
    // Compiled code reads objects in place at the offsets it was built
    // against: they must be this runtime's.
    if compiled.is_some() && machine::native::wasm_layout() != machine::native::WASM32_LAYOUT {
        eprintln!(
            "coil-embed: this runtime's object layout is not the one compiled code is built against; set `WASM32_LAYOUT` in machine/src/native.rs to {:?}",
            machine::native::wasm_layout()
        );
        exit(1);
    }
    std::hint::black_box(&LINK.magic);
    // SAFETY: as for the payload slot.
    let (link_at, link_len) = unsafe { (std::ptr::read_volatile(&LINK.at), std::ptr::read_volatile(&LINK.len)) };
    if (link_at, link_len) != PAYLOAD_NONE {
        // SAFETY: as for the package, which this table follows.
        let link = unsafe { std::slice::from_raw_parts(link_at as usize as *const u8, link_len as usize) };
        if let Err(e) = machine::install_wasm_link(link) {
            eprintln!("coil-embed: the packaged program's link table is corrupt ({e})");
            exit(1);
        }
    }
    let install = move |bytes: &[u8], memory| {
        if let Some(rows) = proof {
            let (entries, sites) = compiled.unwrap_or_default();
            return coil_mir_interp::nonpark::install(bytes, memory, entries, sites, rows);
        }
        match compiled {
            Some((entries, sites)) => coil_mir_interp::install_section_mixed(bytes, memory, &entries, sites),
            None => coil_mir_interp::install_section(bytes, memory),
        }
    };
    let frames = DRIVE_FRAMES.load(std::sync::atomic::Ordering::Relaxed);
    // SAFETY: as for the payload slot.
    if frames || unsafe { std::ptr::read_volatile(&EXPORTS.at) } != PAYLOAD_NONE.0 {
        // The program's `main` (or its startup alone) runs now, or its
        // first frame when the page drives them; the runtime stays attached
        // for the next frames and the host's calls into its `extern fn`s,
        // which go through `coil_native_export`.
        match coil_cli::start_package_in_memory(data, exe.into(), frames, install) {
            Ok(Some(e)) => {
                if e.panicked() {
                    exit(1);
                }
                machine::embed::attach(Box::into_raw(e));
                flush_stdio();
                return;
            }
            Ok(None) => {
                eprintln!("coil-embed: the packaged program is corrupt");
                exit(1);
            }
            Err(msg) => {
                eprintln!("{msg}");
                exit(1);
            }
        }
    }
    match coil_cli::run_package_in_memory(data, exe.into(), install) {
        Some(panicked) => exit(if panicked { 1 } else { 0 }),
        None => {
            eprintln!("coil-embed: the packaged program is corrupt");
            exit(1);
        }
    }
}

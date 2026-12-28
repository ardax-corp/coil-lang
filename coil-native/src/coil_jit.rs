//! A program and the runtime written in Coil, compiled in memory
//! (`coil FILE`, docs/internals/coil-runtime-aot.md, "On the
//! JIT").
//!
//! The same module [`aot`](crate::aot) writes to an object: the program's
//! bodies with the runtime's, the data tables and the generated `main`,
//! here in a [`JITModule`]. The C functions the runtime and the program call
//! come from the process (the system loader's lookup). A
//! runtime symbol without a body in the module is recorded, and the program does not run ([`CoilJit::unbound`]).
use std::any::Any;
use std::mem::ManuallyDrop;
use std::collections::BTreeSet;
use std::ffi::{CString, c_char};
use std::sync::{Arc, Mutex};

use compiler::native_mir::NativeBody;
use cranelift_codegen::Context;
use cranelift_codegen::control::ControlPlane;
use cranelift_codegen::entity::EntityRef;
use cranelift_codegen::ir::{FuncRef, GlobalValue, Signature};
use cranelift_codegen::isa::TargetIsa;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{DataDescription, DataId, Init, FuncId, FuncOrDataId, Linkage, Module, ModuleDeclarations, ModuleReloc, ModuleRelocTarget, ModuleResult, default_libcall_names};

use crate::image::{Reader, Writer};
use crate::{AotEntryPoints, FuncCache, forced_refusals, Kept, HashMap, Job, StdHashMap, compile_threads, compile_while, define_linked, dwarf, func_cache, image, jit_isa, jit_reserve, linked_plan, runtime_surface};

/// The C `main` [`define_coil_main`](crate::define_coil_main) defines.
type CMain = unsafe extern "C" fn(i32, *const *const c_char) -> i32;

/// A program on the runtime written in Coil, compiled in memory.
pub struct CoilJit {
    /// The bodies compiled.
    pub compiled: Vec<String>,
    /// The bodies native code refused, with why: the program does not run.
    pub refused: Vec<(String, String)>,
    /// Each host native the code calls through the runtime's dispatcher, and
    /// a body that calls it ([`AotObject::host_calls`](crate::AotObject)).
    pub host_calls: Vec<(u16, String)>,
    /// The symbols the code names that nothing defines: runtime entries with
    /// no Coil body, and C functions the process does not have. The program
    /// does not run when there is one.
    pub unbound: Vec<String>,
    /// The functions of the program's own C libraries that cannot be called,
    /// with why ([`BindExtern`]). The program does not run when there is one.
    pub unopened: Vec<String>,
    /// The module as bytes for the code cache ([`load_coil`]), when asked
    /// for and it has a form for all of it.
    pub image: Option<Vec<u8>>,
    /// The code's debug info, with a debugger while this lives. Dropped
    /// before the code.
    debug: Mutex<Option<crate::gdb_jit::Registration>>,
    module: Arc<dyn std::any::Any + Send + Sync>,
    /// Where each exported symbol of the module starts.
    symbols: StdHashMap<String, usize>,
    /// A test run's starts ([`crate::CASE_STARTS`]) and the word `main`
    /// calls through ([`crate::CASE_START`]).
    cases: Option<(&'static [usize], *mut usize)>,
    /// The word with the table coverage probes count in ([`crate::PROBES`]).
    probes: Option<*mut usize>,
    /// The word with the table of copies and shares ([`crate::COW_COUNTS`]),
    /// and where each site it counts by is (`path:line:col`).
    cow: Option<(*mut usize, Vec<String>)>,
}

// SAFETY: `cases` and `probes` point into the module's data, which `module` keeps.
unsafe impl Send for CoilJit {}

impl CoilJit {
    /// Where the module's exported function `name` starts: `main`, or the
    /// embedding API of a library ([`common::RUNTIME_EMBED_ENTRIES`]).
    pub fn symbol(&self, name: &str) -> Option<*const u8> {
        self.symbols.get(name).map(|&at| at as *const u8)
    }

    /// Run the program's `main` with `args` as its `argv`, and return its
    /// exit status. A panic is reported on stderr and returns 1, as the
    /// executable `coil package` links does; `process::exit` ends the
    /// process.
    ///
    /// # Safety
    /// Once per process: the runtime's state is the module's data, which a
    /// second run would find used.
    pub unsafe fn run_main(&self, args: &[String]) -> Result<i32, String> {
        let main = self.symbol("main").ok_or("the program has no `main`")?;
        let args: Vec<CString> = args.iter().map(|a| CString::new(a.as_bytes()).map_err(|_| format!("argument `{a}` holds a NUL byte"))).collect::<Result<_, _>>()?;
        let mut argv: Vec<*const c_char> = args.iter().map(|a| a.as_ptr()).collect();
        argv.push(std::ptr::null());
        let argc = argv.len() as i32 - 1;
        // The runtime reads the process's command line on Windows, `coil`'s
        // here: the count's complement says `argv` is the program's, in UTF-8
        // (`init` in `rt.coil`).
        let argc = if cfg!(windows) { !argc } else { argc };
        // SAFETY: `define_coil_main` gave `main` the C signature of `CMain`,
        // and `argv` is NUL-terminated and outlives the call.
        let main: CMain = unsafe { std::mem::transmute::<*const u8, CMain>(main) };
        Ok(unsafe { main(argc, argv.as_ptr()) })
    }

    /// Make [`Self::run_main`] run test case `k` (its body `__zs_test_<k>`)
    /// in place of `main`.
    pub fn select_case(&self, k: usize) -> Result<(), String> {
        let (starts, word) = self.cases.ok_or("the module has no test cases to start")?;
        let start = starts.get(k).copied().filter(|&s| s != 0).ok_or_else(|| format!("the module has no test case {k}"))?;
        // SAFETY: the word is the module's, writable, and nothing runs yet.
        unsafe { word.write(start) };
        Ok(())
    }

    /// Count the hits of the program's coverage probes in `table`, one `u32`
    /// each, from now on. `false` when it has none.
    ///
    /// # Safety
    /// `table` has a `u32` for every probe and stays valid while the
    /// program runs.
    pub unsafe fn count_probes(&self, table: *mut u32) -> bool {
        let Some(word) = self.probes else { return false };
        // SAFETY: the word is the module's, writable, and nothing runs yet.
        unsafe { word.write(table as usize) };
        true
    }

    /// Count the program's copies from now on, and where they are made. The
    /// counts: the shares, then the copies of each site. `None` when it was
    /// not compiled to count them ([`AotEntryPoints::cow_report`]).
    pub fn count_copies(&mut self) -> Option<(&'static [std::sync::atomic::AtomicU64], Vec<String>)> {
        let (word, sites) = self.cow.take()?;
        let counts: &'static [std::sync::atomic::AtomicU64] = Box::leak((0..=sites.len()).map(|_| Default::default()).collect());
        // SAFETY: the word is the module's, writable, and nothing runs yet.
        unsafe { word.write(counts.as_ptr() as usize) };
        Some((counts, sites))
    }

    /// Call `hook` at the program's stops from now on ([`crate::stops`]).
    /// `false` when it was compiled without them.
    pub fn stop_with(&self, hook: crate::stops::DebugHook) -> bool {
        let Some(&word) = self.symbols.get(crate::stops::DEBUG_HOOK) else { return false };
        // SAFETY: the word is the module's, writable, and nothing runs yet.
        unsafe { (word as *mut usize).write(hook as usize) };
        true
    }

    /// Take the code's debug info back from a debugger.
    pub fn forget_debug(&self) {
        *self.debug.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Keep the code for the rest of the process (a thread the program left
    /// running may still be in it).
    pub fn leak(self) {
        std::mem::forget(self.module);
    }
}

/// What a symbol nothing defines resolves to, so that the module finalizes
/// and [`CoilJit::unbound`] can name them all. Code that reaches one never
/// runs.
extern "C" fn unbound_symbol() {
    std::process::abort();
}

/// Where this process has the C function `name`.
pub fn process_function(name: &str) -> Option<usize> {
    process_symbol(name).map(|at| at as usize)
}

/// A C symbol of the process, as the system's loader finds it.
#[cfg(unix)]
fn process_symbol(name: &str) -> Option<*const u8> {
    unsafe extern "C" {
        fn dlsym(handle: *mut std::ffi::c_void, symbol: *const c_char) -> *mut std::ffi::c_void;
    }
    // `RTLD_DEFAULT`.
    let default = if cfg!(target_vendor = "apple") { -2isize as *mut std::ffi::c_void } else { std::ptr::null_mut() };
    let c = CString::new(name).ok()?;
    // SAFETY: `c` is a C string; `dlsym` only reads it.
    let find = |handle| Some(unsafe { dlsym(handle, c.as_ptr()) } as *const u8).filter(|at| !at.is_null());
    find(default).or_else(|| linked_c_symbol(name)).or_else(|| find(math_library()?))
}

/// The C library's math functions, where they are a library of their own:
/// an executable that calls none of them itself (the packaged-app runner)
/// is linked without it, and the program may still call them.
#[cfg(unix)]
fn math_library() -> Option<*mut std::ffi::c_void> {
    #[cfg(any(all(target_os = "linux", target_env = "gnu"), target_os = "android"))]
    {
        unsafe extern "C" {
            fn dlopen(name: *const c_char, flags: std::ffi::c_int) -> *mut std::ffi::c_void;
        }
        /// `RTLD_NOW`.
        const NOW: std::ffi::c_int = 2;
        static HANDLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        let name = if cfg!(target_os = "android") { c"libm.so" } else { c"libm.so.6" };
        // SAFETY: the system's own library, by its name; it stays open.
        let handle = *HANDLE.get_or_init(|| unsafe { dlopen(name.as_ptr(), NOW) } as usize);
        (handle != 0).then_some(handle as *mut std::ffi::c_void)
    }
    #[cfg(not(any(all(target_os = "linux", target_env = "gnu"), target_os = "android")))]
    None
}

/// A C symbol of the process: from the C library this executable links, then
/// from the system's DLLs the runtime calls (those `coil package` links with),
/// then from the older C library, which also exports what the newer one has
/// inline (`printf`).
#[cfg(windows)]
fn process_symbol(name: &str) -> Option<*const u8> {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn LoadLibraryExA(name: *const c_char, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *const u8;
    }
    /// `LOAD_LIBRARY_SEARCH_SYSTEM32`.
    const SYSTEM32: u32 = 0x800;
    static MODULES: std::sync::OnceLock<Vec<usize>> = std::sync::OnceLock::new();
    // One of the process's own first: its state (`errno`, streams, `exit`'s
    // functions) is that library's.
    if let Some(at) = linked_c_symbol(name) {
        return Some(at);
    }
    let modules = MODULES.get_or_init(|| {
        let c = if links_ucrt() { c"ucrtbase.dll" } else { c"msvcrt.dll" };
        [c, c"kernel32.dll", c"ws2_32.dll", c"bcrypt.dll", c"advapi32.dll", c"ntdll.dll", c"msvcrt.dll"]
            .into_iter()
            // SAFETY: a system DLL, by its name, from the system's directory.
            .map(|dll| unsafe { LoadLibraryExA(dll.as_ptr(), std::ptr::null_mut(), SYSTEM32) } as usize)
            .filter(|&m| m != 0)
            .collect()
    });
    let c = CString::new(name).ok()?;
    // SAFETY: the modules stay loaded; `c` is a C string.
    modules.iter().map(|&m| unsafe { GetProcAddress(m as *mut c_void, c.as_ptr()) }).find(|at| !at.is_null())
}

/// Whether this executable's C library is the universal one (`ucrtbase`,
/// named by its API sets), and not `msvcrt`: read from its import table. A
/// process may hold both.
#[cfg(windows)]
fn links_ucrt() -> bool {
    unsafe extern "system" {
        fn GetModuleHandleA(name: *const c_char) -> *const u8;
    }
    // SAFETY: the loaded image of this executable: its headers and its import
    // table, which ends with an empty descriptor, are mapped and readable.
    unsafe {
        let base = GetModuleHandleA(std::ptr::null());
        let u32_at = |at: usize| base.add(at).cast::<u32>().read_unaligned() as usize;
        // `IMAGE_DOS_HEADER::e_lfanew`, then the second data directory of the
        // 64-bit optional header.
        let imports = u32_at(u32_at(0x3c) + 24 + 112 + 8);
        if imports == 0 {
            return false;
        }
        (0..)
            .map(|k| u32_at(imports + 20 * k + 12))
            .take_while(|&name| name != 0)
            .any(|name| {
                let dll = std::ffi::CStr::from_ptr(base.add(name).cast()).to_bytes().to_ascii_lowercase();
                dll.starts_with(b"api-ms-win-crt-") || dll.starts_with(b"ucrtbase")
            })
    }
}

/// End the process with a program's `status` as its own executable does,
/// through C's `exit`: `std::process::exit` leaves out on Windows what the
/// program or its runtime registered with `atexit` (a terminal's mode to
/// restore, say).
pub fn exit_process(status: i32) -> ! {
    unsafe extern "C" {
        fn exit(status: std::ffi::c_int) -> !;
    }
    let _ = std::io::Write::flush(&mut std::io::stdout());
    // SAFETY: C's own `exit`.
    unsafe { exit(status) }
}

/// A C library function the system's loader does not export, which an
/// executable gets from the C library's static part, as this process did:
/// `atexit` (glibc's `libc_nonshared.a`, MinGW's startup code).
fn linked_c_symbol(name: &str) -> Option<*const u8> {
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
    }
    match name {
        "atexit" => Some(atexit as *const u8),
        _ => None,
    }
}

/// Finds a function of a C library the program names: the library as its
/// `extern` block spells it, then the symbol. The library stays open.
pub type BindExtern<'a> = &'a mut dyn FnMut(&str, &str) -> Result<usize, String>;

/// What the symbols of a module resolve to when it is finalized.
#[derive(Default)]
pub(crate) struct Symbols {
    /// The functions of the program's own C libraries ([`bind_externs`]).
    externs: StdHashMap<String, usize>,
    /// The ones nothing binds, as finalizing finds them.
    unbound: BTreeSet<String>,
}

/// Bind the functions of `opened` (library and symbol) that `module` names:
/// the ones `bind` does not find, with why.
fn bind_externs(module: &JITModule, symbols: &Mutex<Symbols>, opened: &[(String, String)], bind: BindExtern<'_>) -> Vec<String> {
    let mut missing = Vec::new();
    for (library, symbol) in opened {
        if module.get_name(symbol).is_none() {
            continue;
        }
        match bind(library, symbol) {
            Ok(at) => {
                symbols.lock().unwrap_or_else(|e| e.into_inner()).externs.insert(symbol.clone(), at);
            }
            Err(e) if missing.contains(&e) => {}
            Err(e) => missing.push(e),
        }
    }
    missing
}

/// A module that keeps what is defined in it: each function's code and
/// relocations and each data object, to find the runtime functions the rest
/// reaches ([`reached_runtime`]) and for the code cache.
struct Recording<'m> {
    inner: &'m mut JITModule,
    funcs: Vec<image::Func>,
    data: Vec<(DataId, DataDescription)>,
}

impl Module for Recording<'_> {
    fn isa(&self) -> &dyn TargetIsa {
        self.inner.isa()
    }

    fn declarations(&self) -> &ModuleDeclarations {
        self.inner.declarations()
    }

    fn get_name(&self, name: &str) -> Option<FuncOrDataId> {
        self.inner.get_name(name)
    }

    fn declare_function(&mut self, name: &str, linkage: Linkage, signature: &Signature) -> ModuleResult<FuncId> {
        self.inner.declare_function(name, linkage, signature)
    }

    fn declare_anonymous_function(&mut self, signature: &Signature) -> ModuleResult<FuncId> {
        self.inner.declare_anonymous_function(signature)
    }

    fn declare_data(&mut self, name: &str, linkage: Linkage, writable: bool, tls: bool) -> ModuleResult<DataId> {
        self.inner.declare_data(name, linkage, writable, tls)
    }

    fn declare_anonymous_data(&mut self, writable: bool, tls: bool) -> ModuleResult<DataId> {
        self.inner.declare_anonymous_data(writable, tls)
    }

    fn define_function_with_control_plane(&mut self, func: FuncId, ctx: &mut Context, ctrl_plane: &mut ControlPlane) -> ModuleResult<()> {
        self.inner.define_function_with_control_plane(func, ctx, ctrl_plane)?;
        // The context holds the code it compiled.
        self.funcs.extend(image::Func::of(func, ctx));
        Ok(())
    }

    fn define_function_bytes(&mut self, func: FuncId, align: u64, bytes: &[u8], relocs: &[ModuleReloc]) -> ModuleResult<()> {
        self.inner.define_function_bytes(func, align, bytes, relocs)?;
        self.funcs.push(image::Func::raw(func, align, bytes.to_vec(), relocs.to_vec()));
        Ok(())
    }

    fn define_data(&mut self, data: DataId, description: &DataDescription) -> ModuleResult<()> {
        self.inner.define_data(data, description)?;
        self.data.push((data, description.clone()));
        Ok(())
    }
}

/// Which of `pending`, the runtime's functions lowered and not compiled
/// ([`Plan::defer_rt`](crate::Plan)), the rest of `module` reaches: from the
/// functions its code and data name, and the ones a symbol exports, through
/// what each reached one names in turn.
fn reached_runtime(module: &Recording<'_>, pending: &[Job]) -> Vec<bool> {
    let at: HashMap<FuncId, usize> = pending.iter().enumerate().map(|(k, job)| (job.id, k)).collect();
    let mut reached = vec![false; pending.len()];
    let mut stack: Vec<FuncId> = Vec::new();
    for f in &module.funcs {
        for r in &f.relocs {
            match r.name {
                ModuleRelocTarget::User { namespace: 0, index } => stack.push(FuncId::from_u32(index)),
                ModuleRelocTarget::FunctionOffset(id, _) => stack.push(id),
                _ => {}
            }
        }
    }
    for (_, data) in &module.data {
        for target in data.function_decls.values() {
            if let ModuleRelocTarget::User { namespace: 0, index } = *target {
                stack.push(FuncId::from_u32(index));
            }
        }
    }
    for job in pending {
        if matches!(module.declarations().get_function_decl(job.id).linkage, Linkage::Export | Linkage::Preemptible) {
            stack.push(job.id);
        }
    }
    while let Some(id) = stack.pop() {
        let Some(&k) = at.get(&id) else { continue };
        if std::mem::replace(&mut reached[k], true) {
            continue;
        }
        for name in pending[k].func.params.user_named_funcs().values() {
            if name.namespace == 0 {
                stack.push(FuncId::from_u32(name.index));
            }
        }
    }
    reached
}

/// A program compiled, before its module is finalized.
struct Built {
    module: JITModule,
    symbols: Arc<Mutex<Symbols>>,
    reserve: usize,
    funcs: Vec<image::Func>,
    data: Vec<(DataId, DataDescription)>,
    compiled: Vec<String>,
    refused: Vec<(String, String)>,
    host_calls: Vec<(u16, String)>,
    /// The program's functions and lines, for a debugger, when `entry` has
    /// its debug info.
    debug: Option<dwarf::DebugImage>,
    /// The sites a program that counts its copies names.
    cow_sites: Option<Vec<common::rt_layout::NativeSite>>,
}

/// Compile `bodies` for `isa` ([`jit_coil`]).
#[allow(clippy::too_many_arguments)]
fn build(isa: Arc<dyn TargetIsa>, bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>, statics: &[(String, String)], all_linked: bool, package: &[u8], entry: &AotEntryPoints, cache: Option<&Arc<FuncCache>>) -> Result<Built, String> {
    let mut excluded = forced_refusals(bodies);
    loop {
        let mut plan = linked_plan(bodies, &excluded, body_ids, entry, &isa.triple().to_string());
        plan.defer_rt = true;
        plan.func_cache = cache.cloned();
        let refused = plan.refused.clone();
        let reserve = jit_reserve(bodies, &plan);
        let (mut module, symbols) = coil_module(isa.clone(), reserve)?;
        let mut rec = Recording { inner: &mut module, funcs: Vec::new(), data: Vec::new() };
        let (ids, compiled) = match define_linked(&mut rec, bodies, body_ids, statics, all_linked, package, entry, &plan, &*isa)? {
            Ok(done) => done,
            Err(failed) => {
                excluded.extend(failed);
                continue;
            }
        };
        let pending = std::mem::take(&mut *ids.rt_pending.borrow_mut());
        let reached = reached_runtime(&rec, &pending);
        let jobs: Vec<Job> = pending.into_iter().zip(reached).filter_map(|(job, r)| r.then_some(job)).collect();
        let target = func_cache::target_digest(&*isa);
        let kept = cache.map(|cache| Kept { cache, named: Some((rec.declarations(), &target)) });
        let ((), done) = compile_while(&*isa, compile_threads(jobs.len()), kept, |submit| jobs.into_iter().for_each(submit));
        for done in done {
            let func = done.map_err(|(k, why)| format!("runtime function `{}`: {why}", plan.rt_funcs[k].name))?;
            rec.define_function_bytes(func.id, func.align, &func.bytes, &func.relocs).map_err(|e| format!("cranelift: {e:?}"))?;
        }
        let host_calls: Vec<(u16, String)> = plan.rt_host_calls.take().into_iter().collect();
        let cow_sites = plan.cow_sites.take().map(std::cell::RefCell::into_inner);
        let Recording { funcs, data, .. } = rec;
        // A debugger reads it as ELF, on the platforms whose objects are.
        let debug = match entry.debug.as_ref().filter(|_| isa.triple().binary_format == target_lexicon::BinaryFormat::Elf) {
            Some(debug) => dwarf::debug_image(&crate::debug_funcs(bodies, &ids, debug), debug, isa.create_systemv_cie())?,
            None => None,
        };
        return Ok(Built { module, symbols, reserve, funcs, data, compiled, refused, host_calls, debug, cow_sites });
    }
}

/// Compile `bodies`, which hold the runtime's (`coil_rt::*`), with the
/// program's data and `main` as [`aot`](crate::aot) would for an executable
/// on the runtime written in Coil, into memory. `entry` is what
/// `coil package` passes. Of the runtime,
/// only the functions the program reaches are compiled.
/// `opened` are the functions among `statics` whose library `bind` opens;
/// the others are the process's.
/// With `keep_image`, [`CoilJit::image`] holds the module for the code cache.
/// Functions `cache` has are not compiled again.
#[allow(clippy::too_many_arguments)]
pub fn jit_coil(
    bodies: &[NativeBody],
    body_ids: &StdHashMap<String, u32>,
    statics: &[(String, String)],
    all_linked: bool,
    opened: &[(String, String)],
    package: &[u8],
    entry: &AotEntryPoints,
    keep_image: bool,
    cache: Option<&Arc<FuncCache>>,
    bind: BindExtern<'_>,
) -> Result<CoilJit, String> {
    let built = build(jit_isa()?, bodies, body_ids, statics, all_linked, package, entry, cache)?;
    let image = keep_image.then(|| encode(&built, opened)).flatten();
    let Built { mut module, symbols, compiled, refused, host_calls, debug, cow_sites, .. } = built;
    let unopened = bind_externs(&module, &symbols, opened, bind);
    module.finalize_definitions().map_err(|e| e.to_string())?;
    let mut jit = finish(module, compiled, refused, host_calls, &symbols, debug)?;
    jit.cow = jit.symbols.get(crate::COW_COUNTS).zip(cow_sites).map(|(&word, sites)| {
        let at = |site| entry.report_debug.as_ref().and_then(|debug| common::native_site_report(debug, site).loc);
        (word as *mut usize, sites.into_iter().map(|site| at(site).unwrap_or_default()).collect())
    });
    jit.image = image;
    jit.unopened = unopened;
    Ok(jit)
}

/// A program compiled for a host to load ([`coil_image`]).
pub struct CoilImage {
    /// The module for [`load_coil`].
    pub bytes: Vec<u8>,
    /// As in [`CoilJit`].
    pub compiled: Vec<String>,
    pub refused: Vec<(String, String)>,
    pub host_calls: Vec<(u16, String)>,
    /// The runtime entries the code names that have no Coil body.
    pub surface: runtime_surface::Surface,
}

/// Compile a program as [`jit_coil`] does, but for the CPUs `entry` names
/// and into bytes that [`load_coil`] maps in another process.
pub fn coil_image(bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>, statics: &[(String, String)], all_linked: bool, opened: &[(String, String)], package: &[u8], entry: &AotEntryPoints) -> Result<CoilImage, String> {
    let isa = crate::image_isa(&entry.target_cpu, entry.target.as_deref())?;
    let built = build(isa, bodies, body_ids, statics, all_linked, package, entry, None)?;
    let bytes = encode(&built, opened).ok_or("the compiled program has a relocation the package format cannot hold")?;
    let surface = missing_runtime(&built, bodies);
    let Built { compiled, refused, host_calls, .. } = built;
    Ok(CoilImage { bytes, compiled, refused, host_calls, surface })
}

/// The runtime symbols `built` names and does not define, each with the
/// functions that name it.
fn missing_runtime(built: &Built, bodies: &[NativeBody]) -> runtime_surface::Surface {
    let names: Vec<&str> = bodies.iter().map(|b| b.name.as_str()).collect();
    let decls = built.module.declarations();
    let imported = |target: &ModuleRelocTarget| -> Option<String> {
        let decl_name = match *target {
            ModuleRelocTarget::User { namespace: 0, index } => {
                let d = decls.get_function_decl(FuncId::from_u32(index));
                d.name.clone().filter(|_| !d.linkage.is_definable())
            }
            ModuleRelocTarget::User { namespace: 1, index } => {
                let d = decls.get_data_decl(DataId::from_u32(index));
                d.name.clone().filter(|_| !d.linkage.is_definable())
            }
            _ => None,
        };
        decl_name.filter(|n| runtime_surface::is_runtime_symbol(n))
    };
    let mut surface = runtime_surface::Surface::new();
    for f in &built.funcs {
        let owner = decls.get_function_decl(f.id).name.as_deref().unwrap_or("<startup>");
        for r in &f.relocs {
            if let Some(name) = imported(&r.name) {
                surface.entry(name).or_default().insert(runtime_surface::body_of(owner, &names));
            }
        }
    }
    for (_, d) in &built.data {
        for name in d.function_decls.values().chain(d.data_decls.values()).filter_map(imported) {
            surface.entry(name).or_default().insert("<host table>".to_string());
        }
    }
    surface
}

/// A program's code, freed with its last handle.
struct Code {
    module: ManuallyDrop<JITModule>,
}

// SAFETY: a handle only keeps the finished module mapped: nothing reads or
// changes it until the last handle frees it.
unsafe impl Send for Code {}
// SAFETY: as for `Send`.
unsafe impl Sync for Code {}

impl Code {
    fn keep(module: JITModule) -> Arc<dyn Any + Send + Sync> {
        Arc::new(Self { module: ManuallyDrop::new(module) })
    }
}

impl Drop for Code {
    fn drop(&mut self) {
        // SAFETY: this was the last handle, so nothing can enter the code,
        // and `module` is not used again.
        unsafe { ManuallyDrop::take(&mut self.module).free_memory() };
    }
}

/// The smallest reservation [`coil_module`] tries for a larger `reserve`.
const LEAST_RESERVE: usize = 64 << 20;

/// A module for code on the runtime written in Coil, and what its symbols
/// resolve to.
pub(crate) fn coil_module(isa: Arc<dyn TargetIsa>, reserve: usize) -> Result<(JITModule, Arc<Mutex<Symbols>>), String> {
    let symbols = Arc::new(Mutex::new(Symbols::default()));
    let mut jb = JITBuilder::with_isa(isa, default_libcall_names());
    let seen = symbols.clone();
    jb.symbol_lookup_fn(Box::new(move |name| {
        let mut seen = seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&at) = seen.externs.get(name) {
            return Some(at as *const u8);
        }
        // Never a runtime function of this process's own.
        let found = (!runtime_surface::is_runtime_symbol(name)).then(|| process_symbol(name)).flatten();
        found.or_else(|| {
            seen.unbound.insert(name.to_string());
            Some(unbound_symbol as *const u8)
        })
    }));
    // One reservation: the code addresses its data and calls its functions
    // with 32-bit offsets, which separate allocations may be too far apart
    // for. Windows refuses one that does not fit the memory it has left; the
    // code takes far less than `reserve`.
    let least = reserve.min(LEAST_RESERVE);
    let arena = std::iter::successors(Some(reserve), |r| (*r > least).then(|| (r / 2).max(least)))
        .find_map(|r| cranelift_jit::ArenaMemoryProvider::new_with_size(r).ok())
        .ok_or_else(|| format!("no {} MiB of memory in one piece for the program's code", least.div_ceil(1 << 20)))?;
    jb.memory_provider(Box::new(arena));
    Ok((JITModule::new(jb), symbols))
}

/// The [`CoilJit`] of `module`, finalized.
fn finish(module: JITModule, compiled: Vec<String>, refused: Vec<(String, String)>, host_calls: Vec<(u16, String)>, symbols_of: &Mutex<Symbols>, debug: Option<dwarf::DebugImage>) -> Result<CoilJit, String> {
    let mut symbols = StdHashMap::new();
    let api = common::RUNTIME_EMBED_ENTRIES.iter().chain(common::RUNTIME_LOADER_ENTRIES).chain(common::RUNTIME_DEBUG_ENTRIES).map(|&(symbol, ..)| symbol);
    for name in ["main", "coil_runtime_new"].into_iter().chain(api) {
        if let Some(FuncOrDataId::Func(id)) = module.get_name(name)
            && module.declarations().get_function_decl(id).linkage.is_definable()
        {
            symbols.insert(name.to_string(), module.get_finalized_function(id) as usize);
        }
    }
    let data = |name: &str| match module.get_name(name) {
        Some(FuncOrDataId::Data(id)) if module.declarations().get_data_decl(id).linkage.is_definable() => Some(module.get_finalized_data(id)),
        _ => None,
    };
    let cases = match (data(crate::CASE_STARTS), data(crate::CASE_START)) {
        // SAFETY: a table of `n / 8` words, and one word, both kept with
        // the module for the rest of the process.
        (Some((table, n)), Some((word, _))) => Some((unsafe { std::slice::from_raw_parts(table as *const usize, n / 8) }, word as *mut usize)),
        _ => None,
    };
    for name in [crate::COW_COUNTS, crate::stops::DEBUG_HOOK] {
        if let Some((word, _)) = data(name) {
            symbols.insert(name.to_string(), word as usize);
        }
    }
    let probes = data(crate::PROBES).map(|(word, _)| word as *mut usize);
    let unbound = std::mem::take(&mut symbols_of.lock().unwrap_or_else(|e| e.into_inner()).unbound).into_iter().collect();
    let debug = match debug {
        Some(debug) => Some(crate::gdb_jit::register(debug.object(|f| module.get_finalized_function(FuncId::from_u32(f)) as u64)?)),
        None => None,
    };
    Ok(CoilJit { compiled, refused, host_calls, unbound, unopened: Vec::new(), image: None, debug: Mutex::new(debug), module: Code::keep(module), symbols, cases, probes, cow: None })
}

/// What a [`CoilJit::image`] starts with, and its layout's version: a reader
/// refuses any other.
const MAGIC: &[u8; 8] = b"COILMODL";
const FORMAT: u32 = 3;

fn write_name(w: &mut Writer, name: Option<&str>) {
    match name {
        Some(name) => {
            w.u8(1);
            w.bytes(name.as_bytes());
        }
        None => w.u8(0),
    }
}

fn read_name(r: &mut Reader<'_>) -> Result<Option<String>, String> {
    Ok(match r.u8()? {
        0 => None,
        _ => Some(r.text()?),
    })
}

fn write_linkage(w: &mut Writer, linkage: Linkage) -> Option<()> {
    w.u8(image::LINKAGES.iter().position(|l| *l == linkage)? as u8);
    Some(())
}

fn read_linkage(r: &mut Reader<'_>) -> Result<Linkage, String> {
    image::LINKAGES.get(usize::from(r.u8()?)).copied().ok_or_else(|| "code image: bad linkage".to_string())
}

/// Whether `bytes` are an image of any format ([`CoilJit::image`]), and not
/// an archive.
pub fn is_coil_image(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC)
}

/// The address space a load of `built`'s image reserves: what its functions
/// and data take, each at the start of a page, with room for the stubs and
/// table entries of each relocation. Windows counts a reservation as used
/// memory, so the first compile's generous one ([`jit_reserve`]) is not for
/// every load.
fn image_reserve(built: &Built) -> usize {
    const PAGE: usize = 16 << 10;
    const PER_RELOC: usize = 32;
    let whole = |size: usize, align: u64, relocs: usize| (size + relocs * PER_RELOC + align as usize).next_multiple_of(PAGE);
    let funcs: usize = built.funcs.iter().map(|f| whole(f.bytes.len(), f.align, f.relocs.len())).sum();
    let data: usize = built.data.iter().map(|(_, d)| whole(d.init.size(), d.align.unwrap_or(0), d.function_relocs.len() + d.data_relocs.len())).sum();
    (funcs + data + PAGE).min(built.reserve)
}

/// The image of the module `built`: every declaration in id order, so that a
/// new module gives each the same id, then what each function and data
/// object holds, the functions to open (`opened`) and the debug info.
/// `None` for what it has no form for.
fn encode(built: &Built, opened: &[(String, String)]) -> Option<Vec<u8>> {
    let mut w = Writer::default();
    w.bytes(built.module.isa().triple().to_string().as_bytes());
    w.u64(image_reserve(built) as u64);
    let decls = built.module.declarations();
    let funcs: Vec<_> = decls.get_functions().collect();
    w.len(funcs.len());
    for (_, d) in funcs {
        write_name(&mut w, d.name.as_deref());
        write_linkage(&mut w, d.linkage)?;
    }
    let data: Vec<_> = decls.get_data_objects().collect();
    w.len(data.len());
    for (_, d) in data {
        write_name(&mut w, d.name.as_deref());
        write_linkage(&mut w, d.linkage)?;
        w.u8(u8::from(d.writable) | u8::from(d.tls) << 1);
    }
    w.len(built.funcs.len());
    for f in &built.funcs {
        w.u32(f.id.as_u32());
        w.u64(f.align);
        w.bytes(&f.bytes);
        w.len(f.relocs.len());
        for r in &f.relocs {
            image::write_reloc(&mut w, r, true)?;
        }
    }
    w.len(built.data.len());
    for (id, d) in &built.data {
        w.u32(id.as_u32());
        w.u64(d.align.unwrap_or(0));
        match &d.init {
            Init::Uninitialized => return None,
            Init::Zeros { size } => {
                w.u8(0);
                w.len(*size);
            }
            Init::Bytes { contents } => {
                w.u8(1);
                w.bytes(contents);
            }
        }
        w.len(d.function_decls.len());
        for target in d.function_decls.values() {
            image::write_target(&mut w, target, true)?;
        }
        w.len(d.data_decls.len());
        for target in d.data_decls.values() {
            image::write_target(&mut w, target, true)?;
        }
        w.len(d.function_relocs.len());
        for &(at, f) in &d.function_relocs {
            w.u32(at);
            w.len(f.index());
        }
        w.len(d.data_relocs.len());
        for &(at, g, addend) in &d.data_relocs {
            w.u32(at);
            w.len(g.index());
            w.u64(addend as u64);
        }
    }
    w.len(built.compiled.len());
    built.compiled.iter().for_each(|name| w.bytes(name.as_bytes()));
    w.len(built.host_calls.len());
    for (id, body) in &built.host_calls {
        w.u16(*id);
        w.bytes(body.as_bytes());
    }
    w.len(opened.len());
    for text in opened.iter().flat_map(|(library, symbol)| [library, symbol]) {
        w.bytes(text.as_bytes());
    }
    w.u8(u8::from(built.debug.is_some()));
    if let Some(debug) = &built.debug {
        w.len(debug.funcs.len());
        for (id, name, len) in &debug.funcs {
            w.u32(*id);
            w.bytes(name.as_bytes());
            w.u32(*len);
        }
        w.len(debug.sections.len());
        for s in &debug.sections {
            w.bytes(s.name.as_bytes());
            w.bytes(&s.data);
            w.len(s.addresses.len());
            for &(offset, func, addend) in &s.addresses {
                w.u32(offset);
                w.u32(func);
                w.u64(addend);
            }
        }
    }
    Some(image::seal(MAGIC, FORMAT, &w.0))
}

fn read_debug(r: &mut Reader<'_>) -> Result<Option<dwarf::DebugImage>, String> {
    if r.u8()? == 0 {
        return Ok(None);
    }
    let funcs = (0..r.len()?).map(|_| Ok((r.u32()?, r.text()?, r.u32()?))).collect::<Result<Vec<_>, String>>()?;
    let sections = (0..r.len()?)
        .map(|_| {
            let (name, data) = (r.text()?, r.bytes()?.to_vec());
            let addresses = (0..r.len()?).map(|_| Ok((r.u32()?, r.u32()?, r.u64()?))).collect::<Result<Vec<_>, String>>()?;
            Ok(dwarf::DebugSection { name, data, addresses })
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(Some(dwarf::DebugImage { funcs, sections }))
}

/// Whether code for `target` can run in this process.
fn runs_here(target: &str) -> bool {
    use target_lexicon::OperatingSystem::{Darwin, MacOSX};
    let Ok(target) = target.parse::<target_lexicon::Triple>() else { return false };
    let host = target_lexicon::Triple::host();
    let os = |t: &target_lexicon::Triple| if matches!(t.operating_system, Darwin(_) | MacOSX(_)) { "macos".to_string() } else { t.operating_system.to_string() };
    target.architecture == host.architecture && os(&target) == os(&host)
}

/// The program in `image` ([`CoilJit::image`], [`CoilImage::bytes`]),
/// mapped and relocated for this process: nothing is compiled. The C
/// functions it calls are looked up again, its own libraries' with `bind`.
pub fn load_coil(image: &[u8], bind: BindExtern<'_>) -> Result<CoilJit, String> {
    let payload = image::unseal(MAGIC, FORMAT, image)?;
    let mut r = Reader { bytes: payload, at: 0 };
    let e = |e: cranelift_module::ModuleError| e.to_string();
    let target = r.text()?;
    if !runs_here(&target) {
        return Err(format!("its code is for {target}, not for {}", target_lexicon::Triple::host()));
    }
    let reserve = r.u64()? as usize;
    let (mut module, symbols) = coil_module(jit_isa()?, reserve)?;
    let sig = module.make_signature();
    for k in 0..r.len()? {
        let name = read_name(&mut r)?;
        let linkage = read_linkage(&mut r)?;
        let id = match name {
            Some(name) => module.declare_function(&name, linkage, &sig),
            None => module.declare_anonymous_function(&sig),
        }
        .map_err(e)?;
        if id.as_u32() as usize != k {
            return Err("code image: a function out of order".to_string());
        }
    }
    for k in 0..r.len()? {
        let name = read_name(&mut r)?;
        let linkage = read_linkage(&mut r)?;
        let flags = r.u8()?;
        let (writable, tls) = (flags & 1 != 0, flags & 2 != 0);
        let id = match name {
            Some(name) => module.declare_data(&name, linkage, writable, tls),
            None => module.declare_anonymous_data(writable, tls),
        }
        .map_err(e)?;
        if id.as_u32() as usize != k {
            return Err("code image: a data object out of order".to_string());
        }
    }
    for _ in 0..r.len()? {
        let id = FuncId::from_u32(r.u32()?);
        let align = r.u64()?;
        let bytes = r.bytes()?;
        let relocs = (0..r.len()?).map(|_| image::read_reloc(&mut r, true)).collect::<Result<Vec<_>, _>>()?;
        module.define_function_bytes(id, align, bytes, &relocs).map_err(e)?;
    }
    for _ in 0..r.len()? {
        let id = DataId::from_u32(r.u32()?);
        let mut d = DataDescription::new();
        d.align = Some(r.u64()?).filter(|&a| a != 0);
        d.init = match r.u8()? {
            0 => Init::Zeros { size: r.len()? },
            _ => Init::Bytes { contents: r.bytes()?.into() },
        };
        for _ in 0..r.len()? {
            d.function_decls.push(image::read_target(&mut r, true)?);
        }
        for _ in 0..r.len()? {
            d.data_decls.push(image::read_target(&mut r, true)?);
        }
        for _ in 0..r.len()? {
            let at = r.u32()?;
            d.function_relocs.push((at, FuncRef::new(r.len()?)));
        }
        for _ in 0..r.len()? {
            let (at, g, addend) = (r.u32()?, r.len()?, r.u64()? as i64);
            d.data_relocs.push((at, GlobalValue::new(g), addend));
        }
        module.define_data(id, &d).map_err(e)?;
    }
    let compiled = (0..r.len()?).map(|_| r.text()).collect::<Result<Vec<_>, _>>()?;
    let mut host_calls = Vec::new();
    for _ in 0..r.len()? {
        host_calls.push((r.u16()?, r.text()?));
    }
    let opened = (0..r.len()?).map(|_| Ok((r.text()?, r.text()?))).collect::<Result<Vec<_>, String>>()?;
    let debug = read_debug(&mut r)?;
    let unopened = bind_externs(&module, &symbols, &opened, bind);
    module.finalize_definitions().map_err(|e| e.to_string())?;
    let mut jit = finish(module, compiled, Vec::new(), host_calls, &symbols, debug)?;
    jit.unopened = unopened;
    Ok(jit)
}

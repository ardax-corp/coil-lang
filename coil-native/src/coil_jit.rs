//! A program and the runtime written in Coil, compiled in memory
//! (`coil FILE --runtime coil`, docs/internals/coil-runtime-aot.md, "On the
//! JIT").
//!
//! The same module [`aot`](crate::aot) writes to an object: the program's
//! bodies with the runtime's, the data tables and the generated `main`,
//! here in a [`JITModule`]. The C functions the runtime and the program call
//! come from the process (the system loader's lookup). No Rust runtime
//! helper is bound: a runtime symbol without a body in the module is
//! recorded, and the program does not run ([`CoilJit::unbound`]).
use std::collections::BTreeSet;
use std::ffi::{CString, c_char};
use std::sync::{Arc, Mutex};

use compiler::native_mir::NativeBody;
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncOrDataId, Module, default_libcall_names};

use crate::{AotEntryPoints, Code, HashMap, StdHashMap, define_linked, jit_isa, jit_reserve, linked_plan, runtime_surface};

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
    module: Arc<dyn std::any::Any + Send + Sync>,
    /// Where each exported symbol of the module starts.
    symbols: StdHashMap<String, usize>,
}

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
        // SAFETY: `define_coil_main` gave `main` the C signature of `CMain`,
        // and `argv` is NUL-terminated and outlives the call.
        let main: CMain = unsafe { std::mem::transmute::<*const u8, CMain>(main) };
        Ok(unsafe { main(argv.len() as i32 - 1, argv.as_ptr()) })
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
    let at = unsafe { dlsym(default, c.as_ptr()) };
    (!at.is_null()).then_some(at as *const u8).or_else(|| linked_c_symbol(name))
}

#[cfg(not(unix))]
fn process_symbol(_: &str) -> Option<*const u8> {
    None
}

/// A C library function the system's loader does not export, which an
/// executable gets from the C library's static part, as this process did:
/// glibc's `atexit` (`libc_nonshared.a`).
#[cfg(unix)]
fn linked_c_symbol(name: &str) -> Option<*const u8> {
    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> std::ffi::c_int;
    }
    match name {
        "atexit" => Some(atexit as *const u8),
        _ => None,
    }
}

/// Compile `bodies`, which hold the runtime's (`coil_rt::*`), with the
/// program's data and `main` as [`aot`](crate::aot) would for an executable
/// on the runtime written in Coil, into memory. `entry` is what
/// `coil package` passes; its `coil_runtime` must be set.
pub fn jit_coil(bodies: &[NativeBody], body_ids: &StdHashMap<String, u32>, statics: &[(String, String)], all_linked: bool, package: &[u8], entry: &AotEntryPoints) -> Result<CoilJit, String> {
    if !entry.coil_runtime {
        return Err("`jit_coil` compiles a program on the runtime written in Coil".to_string());
    }
    let mut excluded = HashMap::default();
    loop {
        let isa = jit_isa()?;
        let plan = linked_plan(bodies, &excluded, body_ids, entry, &isa.triple().to_string());
        let refused = plan.refused.clone();
        let unbound = Arc::new(Mutex::new(BTreeSet::new()));
        let mut jb = JITBuilder::with_isa(isa.clone(), default_libcall_names());
        let seen = unbound.clone();
        jb.symbol_lookup_fn(Box::new(move |name| {
            let unbound = |name: &str| {
                seen.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string());
                Some(unbound_symbol as *const u8)
            };
            // Never the Rust runtime's, which this process also carries.
            if runtime_surface::is_runtime_symbol(name) {
                return unbound(name);
            }
            match cfg!(unix) {
                true => process_symbol(name).or_else(|| unbound(name)),
                // The system's lookup, which the builder tries next.
                false => None,
            }
        }));
        // One reservation, as for the JIT on the Rust runtime ([`jit_module`]).
        if let Ok(arena) = cranelift_jit::ArenaMemoryProvider::new_with_size(jit_reserve(bodies, &plan)) {
            jb.memory_provider(Box::new(arena));
        }
        let mut module = JITModule::new(jb);
        let (_ids, compiled) = match define_linked(&mut module, bodies, body_ids, statics, all_linked, package, entry, &plan, &*isa)? {
            Ok(done) => done,
            Err(failed) => {
                excluded.extend(failed);
                continue;
            }
        };
        module.finalize_definitions().map_err(|e| e.to_string())?;
        let mut symbols = StdHashMap::new();
        for name in std::iter::once("main").chain(common::RUNTIME_EMBED_ENTRIES.iter().map(|&(symbol, ..)| symbol)) {
            if let Some(FuncOrDataId::Func(id)) = module.get_name(name)
                && module.declarations().get_function_decl(id).linkage.is_definable()
            {
                symbols.insert(name.to_string(), module.get_finalized_function(id) as usize);
            }
        }
        let host_calls = plan.rt_host_calls.take().into_iter().collect();
        let unbound = std::mem::take(&mut *unbound.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
        return Ok(CoilJit { compiled, refused, host_calls, unbound, module: Code::keep(module), symbols });
    }
}

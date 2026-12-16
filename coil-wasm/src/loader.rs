//! Compiled code for `coil` built for wasm (the playground's compiler, `coil`
//! and `coil test`): the program's bodies compile into a module of their
//! own, which the host instantiates beside the running one (`docs/internals/wasm.md`, "Compiled code
//! in the playground").
//!
//! The handshake goes through [`LOADER`], a file only such a host provides:
//! `coil` writes the number of entries (a little-endian `u32`) and the
//! module, then reads back four bytes, the function table index the host
//! put the entries at, or `-1` when the module did not load. With no such
//! file, or `COIL_WASM_CODEGEN=0`, the interpreter runs everything.

use std::collections::HashMap;
use std::io::{Read, Write};

use compiler::native_mir::NativeBody;
use machine::native::{NativeEntryFn, NativeSite};

/// The file a host that loads compiled code provides.
pub const LOADER: &str = "/.coil-wasm-code";

/// The `u64` words compiled code first gets for its data: more means a
/// second compile.
const DATA_WORDS: usize = 8192;

/// Whether this host loads compiled code: [`LOADER`] is there, and
/// `COIL_WASM_CODEGEN` is not `0`.
#[must_use]
pub fn available() -> bool {
    !std::env::var_os("COIL_WASM_CODEGEN").is_some_and(|v| v == "0") && std::path::Path::new(LOADER).exists()
}

/// The program's compiled entries and panic sites, or `None` when the
/// interpreter runs it all.
pub fn compile(bodies: &[NativeBody], pcs: &HashMap<String, u32>, custom_strategy: bool) -> Option<(HashMap<u32, NativeEntryFn>, Vec<NativeSite>)> {
    if !available() {
        return None;
    }
    let mut loader = std::fs::OpenOptions::new().read(true).write(true).open(LOADER).ok()?;
    // Compiled code reads objects in place at the offsets it is built
    // against.
    if machine::native::wasm_layout() != machine::native::WASM32_LAYOUT {
        eprintln!("warning: this runtime's object layout is not the one compiled code is built against; running the interpreter");
        return None;
    }
    let hosts = machine::native::direct_host_natives();
    let direct: Vec<(u16, u32)> = machine::native::COIL_WASM_DIRECT
        .iter()
        .filter_map(|d| {
            // SAFETY: a `'static` string's bytes.
            let name = unsafe { std::slice::from_raw_parts(d.name, d.name_len) };
            let id = std::str::from_utf8(name).ok().and_then(common::host_native_id)?;
            // A wasm function pointer is its function table index.
            crate::direct_ok(hosts, id).then_some(())?;
            Some((u16::try_from(id).ok()?, d.func as usize as u32))
        })
        .collect();
    let mut words = DATA_WORDS;
    let (data, code) = loop {
        // Compiled code reads it for the rest of the process.
        let data: &'static mut [u64] = Box::leak(vec![0u64; words].into_boxed_slice());
        let at = data.as_ptr() as usize as u32;
        let code = match crate::compile_standalone(bodies, pcs, &machine::native::WASM_ABI, &direct, at, custom_strategy) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("warning: compiled code: {e}; running the interpreter");
                return None;
            }
        };
        if code.data.len() <= data.len() {
            break (data, code);
        }
        words = code.data.len();
    };
    data[..code.data.len()].copy_from_slice(&code.data);
    if std::env::var_os("COIL_WASM_REFUSALS").is_some() {
        for (name, why) in &code.refused {
            eprintln!("wasm: `{name}` interpreted: {why}");
        }
    }
    let mut head = (code.entries.len() as u32).to_le_bytes().to_vec();
    head.extend_from_slice(&code.module);
    loader.write_all(&head).ok()?;
    let mut base = [0u8; 4];
    loader.read_exact(&mut base).ok()?;
    let base = i32::from_le_bytes(base);
    let base = u32::try_from(base).ok()?;
    let entries = code
        .entries
        .iter()
        .map(|&(pc, k)| {
            // SAFETY: the host put the module's element `k`, a function of
            // the entry's type, at `base + k` of the function table, and a
            // wasm function pointer is its index.
            (pc, unsafe { std::mem::transmute::<usize, NativeEntryFn>((base + k) as usize) })
        })
        .collect();
    Some((entries, code.sites))
}

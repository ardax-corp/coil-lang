//! Runs a WebAssembly module inside the compiler: the code `coil-wasm`
//! makes of a program and Coil's own runtime, for what is computed while
//! compiling and where nothing else can run a module.
//!
//! It is a sandbox. A module reaches its memory and its [`Host`], and the
//! host sees each call out of it, counts its steps ([`Instance::fuel`]) and
//! bounds its memory ([`Instance::max_bytes`]). See
//! `docs/internals/wasm-interp.md`.

mod code;
mod memory;
mod module;
mod run;
pub mod wasi;

pub use memory::Memory;
pub use module::{FuncTy, Import, Module, PAGE, Ty, Watch};
pub use run::{Enter, Host, Instance, Saved, Trap};
pub use wasi::{Wasi, errno};

impl Host for Wasi {
    fn call(&mut self, memory: &mut Memory, index: u32, args: &[u64]) -> Result<u64, Trap> {
        Wasi::call(self, memory, index, args)
    }
}

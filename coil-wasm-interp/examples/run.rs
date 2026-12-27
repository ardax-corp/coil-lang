//! `run MODULE.wasm [ARGS...]`: a WASI program on the interpreter.

use std::sync::Arc;

use coil_wasm_interp::{Instance, Module, Trap, Wasi};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let module = Arc::new(Module::read(std::fs::read(&args[0]).expect("a module")).expect("a module"));
    let start = module.export("_start").expect("its start");
    let mut wasi = Wasi::new(&module);
    wasi.args = args;
    wasi.env = std::env::vars().collect();
    wasi.stdin = true;
    let mut instance = Instance::new(module, 3 << 30).expect("an instance");
    let status = match instance.call(&mut wasi, start, &[]) {
        Ok(_) => 0,
        Err(Trap::Exit(status)) => status,
        Err(trap) => {
            eprintln!("trap: {trap:?}");
            134
        }
    };
    std::process::exit(status);
}

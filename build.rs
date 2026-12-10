//! Built for wasm, `coil` exports its function table (growable) and shadow stack
//! pointer: the code it compiles for a program is a module of its own, which
//! the host instantiates against them (docs/internals/wasm.md, "Compiled
//! code in the playground").

fn main() {
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm")) {
        println!("cargo:rustc-link-arg-bin=coil=--export-table");
        println!("cargo:rustc-link-arg-bin=coil=--growable-table");
        println!("cargo:rustc-link-arg-bin=coil=--export=__stack_pointer");
    }
}

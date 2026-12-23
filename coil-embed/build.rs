//! Built for wasm, the runner exports its shadow stack pointer: code that
//! `coil package --target wasm32-wasip1` compiles into the module keeps the
//! words it hands the runtime there (docs/internals/wasm.md, "Compiled code").

fn main() {
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm")) {
        println!("cargo:rustc-link-arg-bins=--export=__stack_pointer");
        // What an exported `extern fn` calls, and what a host passes it
        // strings with (#3516).
        for name in ["coil_native_export", "coil_wasm_alloc", "coil_wasm_free"] {
            println!("cargo:rustc-link-arg-bins=--export={name}");
        }
    }
}

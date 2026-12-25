//! Built for wasm, the runner exports its shadow stack pointer: code that
//! `coil package --target wasm32-wasip1` compiles into the module keeps the
//! words it hands the runtime there (docs/internals/wasm.md, "Compiled code").

fn main() {
    if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm")) {
        println!("cargo:rustc-link-arg-bins=--export=__stack_pointer");
        // What an exported `extern fn` calls, what a host passes it
        // strings with, how a page drives `main`'s frames (#3516), and
        // what a C callback's thunk calls (#3515).
        for name in ["coil_native_export", "coil_wasm_alloc", "coil_wasm_free", "coil_wasm_drive_frames", "coil_wasm_frame", "coil_wasm_thunk"] {
            println!("cargo:rustc-link-arg-bins=--export={name}");
        }
    }
}

//! Built for wasm, the runner exports its shadow stack pointer: code that
//! `coil package --target wasm32-wasip1` (or `wasm32-unknown-emscripten`)
//! compiles into the module keeps the words it hands the runtime there
//! (docs/internals/wasm.md, "Compiled code").

/// What an exported `extern fn` calls, what a host passes it strings with,
/// how a page drives `main`'s frames (#3516), and what a C callback's thunk
/// calls (#3515): a WASI link exports them by these flags.
const EXPORTS: [&str; 6] = ["coil_native_export", "coil_wasm_alloc", "coil_wasm_free", "coil_wasm_drive_frames", "coil_wasm_frame", "coil_wasm_thunk"];

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "emscripten" {
        // emcc links: wasm-ld's flags go through `-Wl,`. The module's export
        // names stay as they are (packaging finds them by name), memory
        // grows as the runtime asks, and the stack is WASI's: 1 MiB (the
        // runtime's stack budget is a quarter of it; Emscripten's 64 KiB is
        // too little) at the bottom of memory, where running off its end
        // traps rather than writes over the data.
        println!("cargo:rustc-link-arg-bins=-Wl,--export=__stack_pointer");
        println!("cargo:rustc-link-arg-bins=-sSTACK_SIZE=1048576");
        println!("cargo:rustc-link-arg-bins=-Wl,--stack-first");
        println!("cargo:rustc-link-arg-bins=-sDECLARE_ASM_MODULE_EXPORTS=0");
        println!("cargo:rustc-link-arg-bins=-sALLOW_MEMORY_GROWTH=1");
        // The threaded runner (#3519, built with atomics): web workers for
        // threads, made before `main` so a thread can start while the page's
        // thread waits for it.
        if std::env::var("CARGO_CFG_TARGET_FEATURE").is_ok_and(|f| f.split(',').any(|f| f == "atomics")) {
            println!("cargo:rustc-link-arg-bins=-pthread");
            println!("cargo:rustc-link-arg-bins=-sPTHREAD_POOL_SIZE=8");
        }
        // rustc already tells emcc to export every `#[no_mangle]` function
        // (`EXPORTED_FUNCTIONS`), and a second list would replace its.
        // Packaging finds the data compiled code reads (no data is
        // exported) through `machine::native::COIL_WASM_MARKS`.
    } else if std::env::var("CARGO_CFG_TARGET_FAMILY").is_ok_and(|f| f.split(',').any(|f| f == "wasm")) {
        println!("cargo:rustc-link-arg-bins=--export=__stack_pointer");
        for name in EXPORTS {
            println!("cargo:rustc-link-arg-bins=--export={name}");
        }
    }
}

//! Compile the reserved Coil slab at build time. The bootstrap heap has
//! neither a program nor a JIT. Native builds link a Cranelift object.
mod bootstrap_native;
mod bootstrap_wasm;
use compiler::native_mir::{self, MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};

// These helpers belong to the linked bootstrap object only.
fn bootstrap_hooks() -> impl Iterator<Item = &'static str> {
    common::SLAB_HOOKS.into_iter().chain(common::BOOTSTRAP_HOOKS)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=../compiler/src/prelude");
    println!("cargo:rerun-if-changed=bootstrap_native.rs");
    println!("cargo:rerun-if-changed=bootstrap_wasm.rs");
    println!("cargo:rerun-if-changed=../coil-wasm/src/enc.rs");
    println!("cargo:rerun-if-changed=src/memory/counting/spill.coil");
    let bodies = std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(|| {
            native_mir::start_native_capture();
            let mut pipeline = compiler::Pipeline::new();
            // Keep both native-only spill planning and the shared slab helpers
            // in the build-time capture. User programs do not carry them.
            pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|path: &str| {
                path == "<coil>/mem_slab.coil" || path.ends_with("<input>.coil")
            })));
            pipeline
                .compile_src(include_str!("src/memory/counting/spill.coil"))
                .expect("compile bootstrap slab");
            native_mir::take_native_capture()
        })
        .unwrap()
        .join()
        .unwrap();
    let hooks: Vec<_> = bootstrap_hooks()
        .map(|name| {
            let f = &bodies
                .iter()
                .find(|b| b.name == name)
                .unwrap_or_else(|| panic!("missing {name}"))
                .mir;
            assert_eq!(f.params.len(), 2);
            f
        })
        .collect();
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    if std::env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "wasm32" {
        bootstrap_wasm::emit(&hooks, &out);
    } else {
        let mut m = bootstrap_native::module(&std::env::var("TARGET").unwrap());
        for f in hooks {
            bootstrap_native::emit(&mut m, f, f.name.strip_prefix("mem_slab::").unwrap());
        }
        let plan = bodies.iter().find(|b| b.name == "spill_plan" || b.name.ends_with("::spill_plan"))
            .expect("missing Counting spill planner");
        bootstrap_native::emit(&mut m, &plan.mir, "rc_spill_plan");
        bootstrap_native::finish(m, &out);
    }
}

//! Compile the reserved Coil slab at build time. The bootstrap heap has
//! neither a program nor a JIT. Native builds link a Cranelift object.
mod bootstrap_native;
mod bootstrap_wasm;
use compiler::native_mir::{self, MirConst, MirFunc, MirInst, MirUnaryOp, Terminator};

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
            pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|p| p.ends_with("<input>.coil"))));
            pipeline
                .compile_src(include_str!("src/memory/counting/spill.coil"))
                .expect("compile bootstrap slab");
            native_mir::take_native_capture()
        })
        .unwrap()
        .join()
        .unwrap();
    let hooks = common::SLAB_HOOKS.map(|name| {
        let f = &bodies
            .iter()
            .find(|b| b.name == name)
            .unwrap_or_else(|| panic!("missing {name}"))
            .mir;
        assert_eq!(f.params.len(), 2);
        f
    });
    let plan = bodies.iter().find(|b| b.name == "spill_plan" || b.name.ends_with("::spill_plan"))
        .expect("missing Counting spill planner");
    assert_eq!(plan.mir.params.len(), 2);
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    if std::env::var("CARGO_CFG_TARGET_ARCH").unwrap() == "wasm32" {
        bootstrap_wasm::emit(&hooks, &plan.mir, &out);
    } else {
        let mut m = bootstrap_native::module(&std::env::var("TARGET").unwrap());
        for f in hooks {
            bootstrap_native::emit(&mut m, f, f.name.strip_prefix("mem_slab::").unwrap());
        }
        bootstrap_native::emit(&mut m, &plan.mir, "rc_spill_plan");
        bootstrap_native::finish(m, &out);
    }
}

//! Private bootstrap unit. No user MIR can select the host import.
use super::*;

pub fn compile() -> Vec<native_mir::NativeBody> {
    native_mir::start_native_capture();
    let mut pipeline = compiler::Pipeline::new();
    let mut grants = compiler::HostGrants { allow_libc: true, ..Default::default() };
    grants.allow_memory.push(String::new());
    pipeline.set_host_grants(grants);
    pipeline.set_memory(common::MemoryStrategy::NoFree);
    pipeline.set_opt_level(compiler::OptLevel::None);
    pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|p: &str| p.ends_with("<input>.coil"))));
    pipeline.compile_src(include_str!("src/lifetime.coil")).expect("compile lifetime entries");
    native_mir::take_native_capture()
}

pub fn emit(m: &mut cranelift_object::ObjectModule, bodies: &[native_mir::NativeBody]) {
    for name in ["drive_cleanup", "claim_drop", "capture_span", "capture_homes", "publish_stop", "wait_access", "pending_cleanup", "generator_view"] {
        let f = &bodies.iter().find(|b| b.name == name).expect("missing lifetime entry").mir;
        let driver = name == "drive_cleanup";
        assert_eq!(f.params.len(), if driver { 3 } else { 2 });
        assert!(f.params.iter().all(|&v| f.ty(v) == native_mir::MirTy::I64));
        assert_eq!(f.ret_ty, Some(native_mir::MirTy::I64));
        let mut calls = 0;
        for block in &f.blocks {
            for inst in &block.insts {
                if let MirInst::ExternCall { sig, args, .. } = inst {
                    assert!(driver);
                    assert_eq!(sig.symbol, "coil_cleanup_host");
                    assert_eq!(args.len(), 6);
                    assert_eq!(sig.params, vec![common::tag::INT; 3]);
                    assert_eq!(sig.ret, common::tag::INT);
                    assert!(sig.variadic.is_none() && sig.structs.is_empty());
                    calls += 1;
                }
            }
        }
        if driver {
            assert_eq!(calls, 5);
            bootstrap_native::emit_linked(m, f, name, &["coil_cleanup_host"]);
        } else {
            bootstrap_native::emit(m, f, name);
        }
    }
}

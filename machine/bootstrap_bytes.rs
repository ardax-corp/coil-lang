//! A fixed, private allocation unit. Its import allowlist never applies to
//! user MIR, dynamic FFI, or any of the strategy and slab hooks.
use super::*;
use cranelift_object::ObjectModule;

pub fn compile() -> Vec<native_mir::NativeBody> {
    native_mir::start_native_capture();
    let mut pipeline = compiler::Pipeline::new();
    pipeline.grant_libc();
    // Only raw integer ABI words and the extern binding statics. There is
    // no managed heap in this object, including during process startup.
    pipeline.set_memory(common::MemoryStrategy::NoFree);
    pipeline.set_opt_level(compiler::OptLevel::None);
    pipeline.set_keep_fns_in(Some(std::sync::Arc::new(|p: &str| {
        p.ends_with("<input>.coil")
    })));
    pipeline
        .compile_src(include_str!("src/memory/bytes_linux_x86_64.coil"))
        .expect("compile byte provider");
    native_mir::take_native_capture()
}

pub fn emit(module: &mut ObjectModule, bodies: &[native_mir::NativeBody]) {
    for (name, arity, symbol, operands) in [
        ("system_alloc", 1, "malloc", &[0][..]),
        ("system_resize", 3, "realloc", &[0, 2][..]),
        ("system_free", 2, "free", &[0][..]),
    ] {
        let f = &bodies
            .iter()
            .find(|b| b.name == name)
            .expect("missing byte entry")
            .mir;
        assert_eq!(f.params.len(), arity);
        assert_eq!(f.ret_ty, Some(native_mir::MirTy::I64));
        assert!(f.ret_hi_ty.is_none() && f.ret_more_tys.is_empty());
        assert!(f.params.iter().all(|&v| f.ty(v) == native_mir::MirTy::I64));
        let mut bindings = Vec::new();
        let mut calls = 0;
        for block in &f.blocks {
            for inst in &block.insts {
                match inst {
                    MirInst::LoadStatic { dest, .. } => bindings.push(*dest),
                    MirInst::ExternCall { sig, args, .. } => {
                        // Only the library, descriptor and address prefix
                        // is replaced by the direct linker's relocation.
                        assert_eq!(bindings.len(), 3);
                        assert_eq!(&args[..3], bindings.as_slice());
                        assert!(
                            args[3..]
                                .iter()
                                .copied()
                                .eq(operands.iter().map(|&i| f.params[i]))
                        );
                        assert_eq!(sig.symbol, symbol);
                        assert!(sig.variadic.is_none() && sig.structs.is_empty());
                        assert_eq!(sig.params, vec![common::tag::INT; operands.len()]);
                        assert_eq!(
                            sig.ret,
                            if symbol == "free" {
                                common::tag::VOID
                            } else {
                                common::tag::INT
                            }
                        );
                        calls += 1;
                    }
                    MirInst::Phi { .. }
                    | MirInst::Const { .. }
                    | MirInst::Cmp { .. }
                    | MirInst::Bin { .. } => {}
                    _ => panic!("unsupported byte instruction {inst:?}"),
                }
            }
        }
        assert_eq!(calls, 1);
        assert_eq!(bindings.len(), 3);
        for block in &f.blocks {
            for inst in &block.insts {
                if !matches!(inst, MirInst::ExternCall { .. }) {
                    assert!(inst.operands().iter().all(|v| !bindings.contains(v)));
                }
            }
            assert!(
                block
                    .term
                    .as_ref()
                    .unwrap()
                    .uses()
                    .all(|v| !bindings.contains(&v))
            );
        }
        bootstrap_native::emit_linked(module, f, name, symbol, operands.len());
    }
}

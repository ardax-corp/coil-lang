//! AOT backend for the restricted slab MIR. The regular backend depends
//! on machine, so it cannot be a build dependency of this crate.
use super::*;
use cranelift_codegen::{
    ir::{AbiParam, InstBuilder, MemFlagsData, condcodes::IntCC, types::I64},
    settings::{self, Configurable},
};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{Linkage, Module, default_libcall_names};
use cranelift_object::{ObjectBuilder, ObjectModule};

pub fn module(target: &str) -> ObjectModule {
    let mut flags = settings::builder();
    flags.set("is_pic", "true").unwrap();
    flags.set("opt_level", "speed").unwrap();
    let isa = cranelift_codegen::isa::lookup(target.parse().unwrap())
        .unwrap()
        .finish(settings::Flags::new(flags))
        .unwrap();
    ObjectModule::new(ObjectBuilder::new(isa, "coil_bootstrap", default_libcall_names()).unwrap())
}

pub fn emit(m: &mut ObjectModule, f: &MirFunc, name: &str) {
    assert_eq!(f.params.len(), 2);
    emit_body(m, f, name, None);
}

pub fn emit_linked(m: &mut ObjectModule, f: &MirFunc, name: &str, imports: &[&str]) {
    emit_body(m, f, name, Some(imports));
}

fn emit_body(m: &mut ObjectModule, f: &MirFunc, name: &str, linked: Option<&[&str]>) {
    let symbol = format!("coil_bootstrap_{name}");
    let mut ctx = m.make_context();
    let context = usize::from(linked.is_none());
    ctx.func
        .signature
        .params
        .extend(vec![AbiParam::new(I64); context + f.params.len()]);
    ctx.func.signature.returns.push(AbiParam::new(I64));
    let id = m
        .declare_function(&symbol, Linkage::Export, &ctx.func.signature)
        .unwrap();
    // Declare the generic service only on a real use. An unused import
    // still appears in the relocatable object's undefined symbol table.
    let mut service = None;
    let imports: Vec<_> = linked
        .unwrap_or_default()
        .iter()
        .map(|&symbol| {
            let (params, result) = bootstrap_bytes::abi(symbol);
            let mut sig = m.make_signature();
            sig.params.extend(params.iter().copied().map(AbiParam::new));
            sig.returns.extend(result.map(AbiParam::new));
            let id = m.declare_function(symbol, Linkage::Import, &sig).unwrap();
            (symbol, m.declare_func_in_func(id, &mut ctx.func))
        })
        .collect();
    let mut provider = m.make_signature();
    provider.params.extend([AbiParam::new(I64); 4]);
    provider.returns.push(AbiParam::new(I64));
    let provider = ctx.func.import_signature(provider);
    let mut fb = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fb);
    let regs: Vec<_> = f.types.iter().map(|_| b.declare_var(I64)).collect();
    let entry = b.create_block();
    let blocks: Vec<_> = f.blocks.iter().map(|_| b.create_block()).collect();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let args = b.block_params(entry).to_vec();
    for (param, &arg) in f.params.iter().zip(&args[context..]) {
        b.def_var(regs[param.index()], arg);
    }
    let zero = b.ins().iconst(I64, 0);
    let atomic = matches!(name, "chunk_of" | "publish" | "unlink_chunk" | "chunk_register" | "slot_owner");
    b.ins().jump(blocks[f.entry.index()], &[]);
    for (i, bb) in f.blocks.iter().enumerate() {
        for inst in &bb.insts {
            if matches!(inst, MirInst::Phi { .. }) {
                b.append_block_param(blocks[i], I64);
            }
        }
    }
    for (i, bb) in f.blocks.iter().enumerate() {
        b.switch_to_block(blocks[i]);
        let mut phi = 0;
        macro_rules! read {
            ($v:expr) => {
                b.use_var(regs[$v.index()])
            };
        }
        for inst in &bb.insts {
            let (dst, v) = match inst {
                // bootstrap_bytes validated the exact import and all uses
                // of its three static binding words before entering here.
                MirInst::LoadStatic { .. } if linked.is_some() => continue,
                MirInst::ExternCall {
                    dest, args, sig, ..
                } if linked.is_some() => {
                    let &(symbol, import) = imports.iter().find(|(s, _)| *s == sig.symbol).unwrap();
                    let (types, result) = bootstrap_bytes::abi(symbol);
                    let params: Vec<_> = args[3..]
                        .iter()
                        .zip(types)
                        .map(|(p, &ty)| {
                            let word = read!(p);
                            if ty == I64 {
                                word
                            } else {
                                b.ins().ireduce(ty, word)
                            }
                        })
                        .collect();
                    let call = b.ins().call(import, &params);
                    let value = match result {
                        None => zero,
                        Some(I64) => b.inst_results(call)[0],
                        Some(_) => {
                            let value = b.inst_results(call)[0];
                            b.ins().sextend(I64, value)
                        }
                    };
                    (dest, value)
                }
                MirInst::Probe { .. } => continue,
                MirInst::Phi { dest, .. } => {
                    let v = b.block_params(blocks[i])[phi];
                    phi += 1;
                    (dest, v)
                }
                MirInst::Const {
                    dest,
                    c: MirConst::I64(x),
                } => (dest, b.ins().iconst(I64, *x)),
                MirInst::Const {
                    dest,
                    c: MirConst::Bool(x),
                } => (dest, b.ins().iconst(I64, i64::from(*x))),
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Not,
                    src,
                } => {
                    let x = read!(src);
                    (dest, b.ins().bxor_imm_u(x, 1))
                }
                MirInst::Unary {
                    dest,
                    op: MirUnaryOp::Neg,
                    src,
                } => {
                    let x = read!(src);
                    (dest, b.ins().ineg(x))
                }
                MirInst::Bin {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirBinOp::*;
                    let (l, r) = (read!(lhs), read!(rhs));
                    (
                        dest,
                        match op {
                            BitAnd => b.ins().band(l, r),
                            BitOr => b.ins().bor(l, r),
                            Xor => b.ins().bxor(l, r),
                            Shl => b.ins().ishl(l, r),
                            Shr => b.ins().sshr(l, r),
                            _ => panic!("unsupported {op:?}"),
                        },
                    )
                }
                MirInst::Select {
                    dest, cond, then, els, ..
                } => {
                    let (c, t, e) = (read!(cond), read!(then), read!(els));
                    (dest, b.ins().select(c, t, e))
                }
                MirInst::Cmp {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirCmpOp::*;
                    let cc = match op {
                        Eq => IntCC::Equal,
                        Ne => IntCC::NotEqual,
                        Lt => IntCC::SignedLessThan,
                        Le => IntCC::SignedLessThanOrEqual,
                        Gt => IntCC::SignedGreaterThan,
                        Ge => IntCC::SignedGreaterThanOrEqual,
                        ULt => IntCC::UnsignedLessThan,
                        ULe => IntCC::UnsignedLessThanOrEqual,
                        UGt => IntCC::UnsignedGreaterThan,
                        UGe => IntCC::UnsignedGreaterThanOrEqual,
                    };
                    let (l, r) = (read!(lhs), read!(rhs));
                    let cmp = b.ins().icmp(cc, l, r);
                    (dest, b.ins().uextend(I64, cmp))
                }
                MirInst::HostInvoke {
                    dest,
                    native_id,
                    args: params,
                    ..
                } => {
                    assert!(params.len() <= 3);
                    let mut a = [zero; 3];
                    for (word, p) in a.iter_mut().zip(params) {
                        *word = read!(p);
                    }
                    // In particular, stack_words samples raw stack bytes
                    // directly. Do not materialize uninitialized words in Rust.
                    let mem = MemFlagsData::new().with_notrap();
                    let v = match *native_id {
                        common::MEM_LOAD8_ID => b.ins().uload8(I64, mem, a[0], 0),
                        common::MEM_LOAD32_ID => b.ins().uload32(mem, a[0], 0),
                        common::MEM_LOAD64_ID if atomic => {
                            b.ins().atomic_load(I64, MemFlagsData::trusted(), a[0])
                        }
                        common::MEM_LOAD64_ID => b.ins().load(I64, mem, a[0], 0),
                        common::MEM_STORE8_ID => {
                            b.ins().istore8(mem, a[1], a[0], 0);
                            zero
                        }
                        common::MEM_STORE32_ID => {
                            b.ins().istore32(mem, a[1], a[0], 0);
                            zero
                        }
                        common::MEM_STORE64_ID => {
                            b.ins().store(mem, a[1], a[0], 0);
                            zero
                        }
                        common::MEM_CAS64_ID => {
                            b.ins()
                                .atomic_cas(MemFlagsData::trusted(), a[0], a[1], a[2])
                        }
                        common::NUM_WRAPPING_ADD_ID => b.ins().iadd(a[0], a[1]),
                        common::NUM_WRAPPING_SUB_ID => b.ins().isub(a[0], a[1]),
                        common::NUM_WRAPPING_MUL_ID => b.ins().imul(a[0], a[1]),
                        common::MEM_COPY_ID if matches!(name, "vector_edit" | "rc_string_join") => {
                            b.call_memmove(m.target_config(), a[0], a[1], a[2]);
                            zero
                        }
                        // This private object must link with only a byte provider.
                        id if name == "vector_edit" => {
                            assert!(matches!(id, common::MEM_HOST_ALLOC_ID |
                                common::MEM_HOST_RESIZE_ID | common::MEM_HOST_FREE_ID));
                            let op = b.ins().iconst(I64, i64::from(id));
                            let function = b.ins().load(I64, mem, args[0], 0);
                            let call = b.ins().call_indirect(provider, function, &[op, a[0], a[1], a[2]]);
                            b.inst_results(call)[0]
                        }
                        id => {
                            assert!(!vector_symbol(name), "unexpected vector primitive {id}");
                            let service = *service.get_or_insert_with(|| {
                                let mut sig = m.make_signature();
                                sig.params.extend([AbiParam::new(I64); 6]);
                                sig.returns.push(AbiParam::new(I64));
                                let id = m.declare_function("coil_bootstrap_primitive", Linkage::Import, &sig).unwrap();
                                m.declare_func_in_func(id, b.func)
                            });
                            let op = b.ins().iconst(I64, i64::from(id));
                            let call = b
                                .ins()
                                .call(service, &[args[0], op, a[0], a[1], a[2], zero]);
                            b.inst_results(call)[0]
                        }
                    };
                    (dest, v)
                }
                _ => panic!("unsupported {inst:?} in {name}"),
            };
            b.def_var(regs[dst.index()], v);
        }
        let mut edge = |j: usize| {
            f.blocks[j]
                .insts
                .iter()
                .filter_map(|inst| {
                    let MirInst::Phi { args, .. } = inst else {
                        return None;
                    };
                    let (_, src) = args
                        .iter()
                        .find(|(from, _)| from.index() == i)
                        .expect("phi edge");
                    Some(cranelift_codegen::ir::BlockArg::from(read!(src)))
                })
                .collect::<Vec<_>>()
        };
        match bb.term.as_ref().unwrap() {
            Terminator::Jump { dest } => {
                let a = edge(dest.index());
                b.ins().jump(blocks[dest.index()], &a);
            }
            Terminator::Br {
                cond,
                taken,
                not_taken,
            } => {
                let a = edge(taken.index());
                let c = edge(not_taken.index());
                let test = read!(cond);
                b.ins().brif(
                    test,
                    blocks[taken.index()],
                    &a,
                    blocks[not_taken.index()],
                    &c,
                );
            }
            Terminator::Return { lo, .. } => {
                let v = read!(lo.unwrap());
                b.ins().return_(&[v]);
            }
            other => panic!("unsupported {other:?} in {name}"),
        }
    }
    b.seal_all_blocks();
    b.finalize(m.target_config());
    m.define_function(id, &mut ctx).unwrap();
}

pub fn finish(m: ObjectModule, vectors: ObjectModule, system: Option<ObjectModule>, out: &std::path::Path) {
    let path = out.join("coil_bootstrap.o");
    std::fs::write(&path, m.finish().emit().unwrap()).unwrap();
    let core = out.join("coil_vectors.o");
    std::fs::write(&core, vectors.finish().emit().unwrap()).unwrap();
    let mut archive = cc::Build::new();
    archive.object(path).object(core);
    if let Some(system) = system {
        let path = out.join("coil_system_bytes.o");
        std::fs::write(&path, system.finish().emit().unwrap()).unwrap();
        archive.object(path);
    }
    archive.compile("coil_bootstrap");
}

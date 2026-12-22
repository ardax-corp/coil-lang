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

// The vector bodies: they go into their own object, which links with
// only a byte provider.
pub(crate) fn vector_symbol(name: &str) -> bool {
    name.starts_with("vector_") || name == "rc_vector_release"
}

// Hosted code uses native floating registers. The restricted word ABI
// bitcasts at its boundary only. Both use the same signed conversion
// (saturating on overflow, NaN to zero) and unordered comparison rules.
pub(crate) fn number_cast(
    b: &mut FunctionBuilder<'_>,
    kind: native_mir::MirCastKind,
    value: cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    use native_mir::MirCastKind::*;
    match kind {
        IntToFloat => b.ins().fcvt_from_sint(cranelift_codegen::ir::types::F64, value),
        FloatToInt => b.ins().fcvt_to_sint_sat(I64, value),
        _ => unreachable!(),
    }
}

pub(crate) fn float_binary(
    b: &mut FunctionBuilder<'_>,
    op: native_mir::MirBinOp,
    a: cranelift_codegen::ir::Value,
    c: cranelift_codegen::ir::Value,
) -> Option<cranelift_codegen::ir::Value> {
    use native_mir::MirBinOp::*;
    Some(match op {
        Add => b.ins().fadd(a, c),
        Sub => b.ins().fsub(a, c),
        Mul => b.ins().fmul(a, c),
        Div => b.ins().fdiv(a, c),
        _ => return None,
    })
}

pub(crate) fn float_condition(op: native_mir::MirCmpOp) -> Option<cranelift_codegen::ir::condcodes::FloatCC> {
    use cranelift_codegen::ir::condcodes::FloatCC;
    use native_mir::MirCmpOp::*;
    Some(match op {
        Lt => FloatCC::LessThan,
        Le => FloatCC::LessThanOrEqual,
        Gt => FloatCC::GreaterThan,
        Ge => FloatCC::GreaterThanOrEqual,
        Eq => FloatCC::Equal,
        Ne => FloatCC::NotEqual,
        ULt | ULe | UGt | UGe => return None,
    })
}

/// Materialize a contiguous, eight-byte aligned word array for a native call.
/// Even the zero-argument thunk passes a valid address. The caller supplies
/// ABI conversions and keeps any managed pointees live.
pub(crate) fn addressable_words<'a>(
    b: &mut FunctionBuilder<'a>,
    count: usize,
    mut word: impl FnMut(&mut FunctionBuilder<'a>, usize) -> cranelift_codegen::ir::Value,
) -> cranelift_codegen::ir::Value {
    use cranelift_codegen::ir::{StackSlotData, StackSlotKind};
    let size = i32::try_from(count.max(1).checked_mul(8).unwrap()).unwrap();
    let slot = b.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot, size as u32, 3,
    ));
    for k in 0..count {
        let value = word(b, k);
        b.ins().stack_store(I64, value, slot, (k * 8) as i32);
    }
    b.ins().stack_addr(I64, slot, 0)
}

// Both backends supply a validated, naturally aligned cell address. Keep
// the ordering and the returned pre-update value identical on every ISA.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AtomicWord { Load, Store, Add, Swap, Cas }

impl AtomicWord {
    pub(super) const OPS: [(Self, u16, usize, &'static str); 5] = [
        (Self::Load, common::THREAD_ATOMIC_LOAD_ID, 1, "rf_atomic_load"),
        (Self::Store, common::THREAD_ATOMIC_STORE_ID, 2, "rf_atomic_store"),
        (Self::Add, common::THREAD_ATOMIC_ADD_ID, 2, "rf_atomic_add"),
        (Self::Swap, common::THREAD_ATOMIC_SWAP_ID, 2, "rf_atomic_swap"),
        (Self::Cas, common::THREAD_ATOMIC_CAS_ID, 3, "rf_atomic_cas"),
    ];

    pub(crate) fn emit(self, b: &mut FunctionBuilder<'_>, [at, x, y]: [cranelift_codegen::ir::Value; 3]) -> cranelift_codegen::ir::Value {
        use cranelift_codegen::ir::AtomicRmwOp;
        let t = MemFlagsData::trusted();
        match self {
            Self::Load => b.ins().atomic_load(I64, t, at),
            Self::Store => {
                b.ins().atomic_store(t, x, at);
                b.ins().iconst(I64, 0)
            }
            Self::Add => b.ins().atomic_rmw(I64, t, AtomicRmwOp::Add, at, x),
            Self::Swap => b.ins().atomic_rmw(I64, t, AtomicRmwOp::Xchg, at, x),
            Self::Cas => b.ins().atomic_cas(t, at, x, y),
        }
    }
}

pub fn module(target: &str) -> ObjectModule {
    configured_module(target, settings::builder())
}

pub fn configured_module(target: &str, mut flags: settings::Builder) -> ObjectModule {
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
    emit_body(m, f, name, None, None);
}

pub fn emit_linked(m: &mut ObjectModule, f: &MirFunc, name: &str, imports: &[&str]) {
    emit_body(m, f, name, Some(imports), None);
}

// Only the application backend supplies classified native signatures.
// A None result denotes C void. The bool requests sign extension.
pub type Returns = std::collections::BTreeMap<String, Option<(cranelift_codegen::ir::Type, bool)>>;
// Application-only declarations. The CLI uses the normal native signature
// builder for each Coil body, including calls with multiple return words.
pub struct Words<'a> {
    pub returns: &'a Returns,
    pub functions: std::collections::BTreeMap<u32, cranelift_module::FuncId>,
}
#[allow(dead_code)]
pub fn emit_words(
    m: &mut ObjectModule,
    f: &MirFunc,
    id: cranelift_module::FuncId,
    words: &Words<'_>,
) {
    emit_body(m, f, "application", Some(&[]), Some((id, words)));
}

// Keep arithmetic errors out of CPU traps (including MIN / -1 on x86).
fn reject(m: &mut ObjectModule, b: &mut FunctionBuilder<'_>, bad: cranelift_codegen::ir::Value) {
    let fail = b.create_block();
    let ok = b.create_block();
    b.ins().brif(bad, fail, &[], ok, &[]);
    b.switch_to_block(fail);
    let sig = m.make_signature();
    let id = m
        .declare_function("rf_arithmetic_error", Linkage::Import, &sig)
        .unwrap();
    let import = m.declare_func_in_func(id, b.func);
    b.ins().call(import, &[]);
    b.ins()
        .trap(cranelift_codegen::ir::TrapCode::INTEGER_OVERFLOW);
    b.switch_to_block(ok);
}

fn emit_body(
    m: &mut ObjectModule,
    f: &MirFunc,
    name: &str,
    linked: Option<&[&str]>,
    words: Option<(cranelift_module::FuncId, &Words<'_>)>,
) {
    let mut ctx = m.make_context();
    let context = usize::from(linked.is_none());
    let id = if let Some((id, _)) = words {
        ctx.func.signature = m.declarations().get_function_decl(id).signature.clone();
        id
    } else {
        ctx.func
            .signature
            .params
            .extend(vec![AbiParam::new(I64); context + f.params.len()]);
        ctx.func.signature.returns.push(AbiParam::new(I64));
        m.declare_function(
            &format!("coil_bootstrap_{name}"),
            Linkage::Export,
            &ctx.func.signature,
        )
        .unwrap()
    };
    // Even an unused undefined symbol can require resolution on COFF.
    // Declare the host service only if a primitive actually calls it.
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
    let atomic = matches!(name, "chunk_of" | "publish" | "unlink_chunk");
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
            if let Some((_, app)) = words {
                if let MirInst::Call {
                    dest,
                    dest_hi,
                    dest_more,
                    target,
                    args,
                    ..
                } = inst
                {
                    let import = m.declare_func_in_func(app.functions[&target.0], b.func);
                    let params: Vec<_> = args.iter().map(|p| read!(p)).collect();
                    let call = b.ins().call(import, &params);
                    for (index, dst) in std::iter::once(dest).chain(dest_hi).chain(dest_more).enumerate() {
                        let value = b.inst_results(call)[index];
                        b.def_var(regs[dst.index()], value);
                    }
                    continue;
                }
                if let MirInst::ExternCall { dest, sig, args } = inst {
                    let symbol = &sig.symbol;
                    let inputs = &args[3..];
                    if let Some((op, _, _, _)) = AtomicWord::OPS.iter().find(|(_, _, n, s)| symbol == *s && *n == inputs.len()) {
                        let mut args = [zero; 3];
                        for (word, v) in args.iter_mut().zip(inputs) {
                            *word = read!(v);
                        }
                        let result = op.emit(&mut b, args);
                        b.def_var(regs[dest.index()], result);
                        continue;
                    }
                    if symbol == "rf_load_float32" && inputs.len() == 1 {
                        use cranelift_codegen::ir::types::{F32, F64};
                        let ptr = read!(&inputs[0]);
                        let n = b.ins().load(F32, MemFlagsData::new(), ptr, 0);
                        let n = b.ins().fpromote(F64, n);
                        let result = b.ins().bitcast(I64, MemFlagsData::new(), n);
                        b.def_var(regs[dest.index()], result);
                        continue;
                    }
                    if matches!(symbol.as_str(), "rf_out_cell" | "rf_record") {
                        let addr = addressable_words(&mut b, inputs.len(), |b, k| {
                            b.use_var(regs[inputs[k].index()])
                        });
                        b.def_var(regs[dest.index()], addr);
                        continue;
                    }
                    let operands = &sig.params;
                    let indirect = symbol.is_empty().then(||format!(":{}",sig.ret));
                    let mut sig = m.make_signature();
                    sig.params.resize(inputs.len(), AbiParam::new(I64));
                    let result = app
                        .returns
                        .get(indirect.as_ref().unwrap_or(symbol))
                        .copied()
                        .unwrap_or(Some((I64, false)));
                    if let Some((ty, _)) = result {
                        sig.returns.push(AbiParam::new(ty));
                    }
                    // Match hosted CArg::Int for signed 32-bit C arguments.
                    let params: Vec<_> = inputs.iter().enumerate().map(|(k, p)| {
                        let value = read!(p);
                        if operands.get(k) == Some(&common::tag::INT32) {
                            let low = b.ins().ireduce(cranelift_codegen::ir::types::I32, value);
                            b.ins().sextend(I64, low)
                        } else {
                            value
                        }
                    }).collect();
                    // As in hosted MIR, an empty symbol denotes a typed call
                    // at operand 2. Only verified bindings enter this emitter.
                    let call = if symbol.is_empty() {
                        let address = read!(&args[2]);
                        let signature = b.import_signature(sig);
                        b.ins().call_indirect(signature, address, &params)
                    } else {
                        let id = m.declare_function(symbol, Linkage::Import, &sig).unwrap();
                        let import = m.declare_func_in_func(id, b.func);
                        b.ins().call(import, &params)
                    };
                    let v = match result {
                        None => zero,
                        Some((I64, _)) => b.inst_results(call)[0],
                        Some((ty, signed)) => {
                            let r = b.inst_results(call)[0];
                            if ty == cranelift_codegen::ir::types::I8 {
                                let flag = b.ins().icmp_imm_u(IntCC::NotEqual, r, 0);
                                b.ins().uextend(I64, flag)
                            } else if signed {
                                b.ins().sextend(I64, r)
                            } else {
                                b.ins().uextend(I64, r)
                            }
                        }
                    };
                    b.def_var(regs[dest.index()], v);
                    continue;
                }
            }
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
                // Bool words already carry zero or one in this emitter.
                MirInst::Cast { dest, kind, src, .. } if words.is_some() => {
                    use native_mir::MirCastKind::*;
                    let v = read!(src);
                    let value = match kind {
                        Word => v,
                        IntToFloat => {
                            let n = number_cast(&mut b, *kind, v);
                            b.ins().bitcast(I64, MemFlagsData::new(), n)
                        }
                        FloatToInt => {
                            let n = b.ins().bitcast(cranelift_codegen::ir::types::F64, MemFlagsData::new(), v);
                            number_cast(&mut b, *kind, n)
                        }
                        RoundF32 => {
                            use cranelift_codegen::ir::types::{F32, F64};
                            let n = b.ins().bitcast(F64, MemFlagsData::new(), v);
                            let narrow = b.ins().fdemote(F32, n);
                            let n = b.ins().fpromote(F64, narrow);
                            b.ins().bitcast(I64, MemFlagsData::new(), n)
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
                MirInst::Const { dest, c: MirConst::F64(bits) } if words.is_some() =>
                    (dest, b.ins().iconst(I64, *bits as i64)),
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
                    if words.is_some() && f.types[src.index()] == native_mir::MirTy::F64 {
                        let n = b.ins().bitcast(cranelift_codegen::ir::types::F64, MemFlagsData::new(), x);
                        let neg = b.ins().fneg(n);
                        (dest, b.ins().bitcast(I64, MemFlagsData::new(), neg))
                    } else {
                        (dest, b.ins().ineg(x))
                    }
                }
                MirInst::Bin {dest, op, lhs, rhs, ty: native_mir::MirTy::F64}
                    if words.is_some() && matches!(op, native_mir::MirBinOp::Add | native_mir::MirBinOp::Sub
                        | native_mir::MirBinOp::Mul | native_mir::MirBinOp::Div) =>
                {
                    use cranelift_codegen::ir::types::F64;
                    let (l, r) = (read!(lhs), read!(rhs));
                    let l = b.ins().bitcast(F64, MemFlagsData::new(), l);
                    let r = b.ins().bitcast(F64, MemFlagsData::new(), r);
                    let result = float_binary(&mut b, *op, l, r).expect("verified float operation");
                    (dest, b.ins().bitcast(I64, MemFlagsData::new(), result))
                }
                MirInst::Bin {
                    dest, op, lhs, rhs, ..
                } => {
                    use native_mir::MirBinOp::*;
                    let (l, r) = (read!(lhs), read!(rhs));
                    (
                        dest,
                        match op {
                            Add | Sub | Mul if words.is_some() => {
                                let (result, overflow) = match op {
                                    Add => b.ins().sadd_overflow(l, r),
                                    Sub => b.ins().ssub_overflow(l, r),
                                    _ => b.ins().smul_overflow(l, r),
                                };
                                reject(m, &mut b, overflow);
                                result
                            }
                            // The strict verifier admits only positive constant divisors.
                            Rem if words.is_some() => b.ins().srem(l, r),
                            Div if words.is_some() => {
                                let zero = b.ins().icmp_imm_s(IntCC::Equal, r, 0);
                                let minus_one = b.ins().icmp_imm_s(IntCC::Equal, r, -1);
                                let min = b.ins().icmp_imm_s(IntCC::Equal, l, i64::MIN);
                                let overflow = b.ins().band(min, minus_one);
                                let bad = b.ins().bor(zero, overflow);
                                reject(m, &mut b, bad);
                                b.ins().sdiv(l, r)
                            }
                            BitAnd => b.ins().band(l, r),
                            BitOr => b.ins().bor(l, r),
                            Xor => b.ins().bxor(l, r),
                            Shl => b.ins().ishl(l, r),
                            Shr => b.ins().sshr(l, r),
                            _ => panic!("unsupported {op:?}"),
                        },
                    )
                }
                MirInst::Cmp {dest, op, lhs, rhs, ty: native_mir::MirTy::F64} if words.is_some() => {
                    use cranelift_codegen::ir::types::F64;
                    let (l, r) = (read!(lhs), read!(rhs));
                    let l = b.ins().bitcast(F64, MemFlagsData::new(), l);
                    let r = b.ins().bitcast(F64, MemFlagsData::new(), r);
                    let cc = float_condition(*op).unwrap();
                    let cmp = b.ins().fcmp(cc,l,r);
                    (dest,b.ins().uextend(I64,cmp))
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
                        common::MEM_COPY_ID if name == "vector_edit" => {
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
                                let id = m
                                    .declare_function(
                                        "coil_bootstrap_primitive",
                                        Linkage::Import,
                                        &sig,
                                    )
                                    .unwrap();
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
            Terminator::Return { lo, hi, more } => {
                let v = read!(lo.unwrap());
                if words.is_some() && hi.is_some() {
                    let results: Vec<_> = lo.iter().chain(hi).chain(more).map(|id| read!(id)).collect();
                    b.ins().return_(&results);
                } else {
                    b.ins().return_(&[v]);
                }
            }
            Terminator::Unreachable if words.is_some() => {
                // A terminal diagnostic has already exited the process.
                b.ins().trap(cranelift_codegen::ir::TrapCode::unwrap_user(1));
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

//! The runtime's extern calls and callbacks through Cranelift
//! (docs/internals/c-abi-layer.md, step 4): a call stub per C signature and
//! a thunk per callback, made on first use and kept for the process. The
//! MIR interpreter (and native code's calls through the runtime) call C
//! through these instead of libffi once [`install`] ran.

use std::collections::HashMap;
use std::sync::Mutex;

use common::c_abi::{ArgPlan, CType, Fill, Loc, Piece, Reg, RetPlan};
use cranelift_codegen::ir::{AbiParam, ArgumentPurpose, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, Value, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module, default_libcall_names};

use super::{CAbi, Image, ImageSlot};

/// The stubs and thunks made so far, in a module of their own.
struct Stubs {
    module: JITModule,
    stubs: HashMap<machine::StubSig, usize>,
    thunks: HashMap<(u64, u32), usize>,
    abi: CAbi,
}

// SAFETY: the module is only used under the lock; its code is immutable
// once finalized.
unsafe impl Send for Stubs {}

static STUBS: Mutex<Option<Stubs>> = Mutex::new(None);

/// Make the runtime's extern calls and callbacks go through Cranelift
/// stubs and thunks rather than libffi.
pub fn install() {
    machine::install_call_stubs(make_stub, make_thunk);
}

fn with_stubs<R>(f: impl FnOnce(&mut Stubs) -> Result<R, String>) -> Result<R, String> {
    let mut guard = STUBS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if guard.is_none() {
        let isa = super::jit_isa()?;
        let abi = CAbi::of(&*isa);
        let mut jb = JITBuilder::with_isa(isa, default_libcall_names());
        for &(name, ptr) in machine::native::helper_symbols() {
            jb.symbol(name, ptr);
        }
        jb.symbol("coil_ffi_thunk_entry", machine::coil_ffi_thunk_entry as *const u8);
        *guard = Some(Stubs { module: JITModule::new(jb), stubs: HashMap::new(), thunks: HashMap::new(), abi });
    }
    f(guard.as_mut().expect("just made"))
}

fn make_stub(sig: &machine::StubSig) -> Result<machine::CallStub, String> {
    let code = with_stubs(|s| {
        if let Some(&code) = s.stubs.get(sig) {
            return Ok(code);
        }
        let code = build_stub(s, sig)?;
        s.stubs.insert(sig.clone(), code);
        Ok(code)
    })?;
    // SAFETY: the stub was compiled with this signature.
    Ok(unsafe { std::mem::transmute::<usize, machine::CallStub>(code) })
}

fn make_thunk(state: u64, aux: u32) -> Result<*const std::ffi::c_void, String> {
    with_stubs(|s| {
        if let Some(&code) = s.thunks.get(&(state, aux)) {
            return Ok(code as *const std::ffi::c_void);
        }
        let code = build_thunk(s, state, aux)?;
        s.thunks.insert((state, aux), code);
        Ok(code as *const std::ffi::c_void)
    })
}

/// Compile, define and finalize one function: its code address.
fn finish(s: &mut Stubs, name: &str, sig: Signature, body: impl FnOnce(&mut FunctionBuilder, &mut JITModule)) -> Result<usize, String> {
    let id = s.module.declare_function(name, Linkage::Local, &sig).map_err(|e| e.to_string())?;
    let mut ctx = s.module.make_context();
    ctx.func.signature = sig;
    let mut fbc = FunctionBuilderContext::new();
    let fcfg = s.module.isa().frontend_config();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
        body(&mut b, &mut s.module);
        b.seal_all_blocks();
        b.finalize(fcfg);
    }
    s.module.define_function(id, &mut ctx).map_err(|e| format!("cranelift stub: {e:?}"))?;
    s.module.clear_context(&mut ctx);
    s.module.finalize_definitions().map_err(|e| e.to_string())?;
    Ok(s.module.get_finalized_function(id) as usize)
}

/// A callback thunk: the C arguments of signature `aux` as words, to
/// [`machine::coil_ffi_thunk_entry`] with `state`.
fn build_thunk(s: &mut Stubs, state: u64, aux: u32) -> Result<usize, String> {
    let (params, ret) = super::callback_c_types(aux).ok_or_else(|| format!("callback signature {aux}"))?;
    let mut sig = s.module.make_signature();
    sig.params.extend(params.iter().map(|&t| AbiParam::new(t)));
    sig.returns.extend(ret.map(AbiParam::new));
    let mut entry_sig = s.module.make_signature();
    entry_sig.params.extend([AbiParam::new(types::I64); 4]);
    entry_sig.returns.push(AbiParam::new(types::I64));
    let entry = s.module.declare_function("coil_ffi_thunk_entry", Linkage::Import, &entry_sig).map_err(|e| e.to_string())?;
    let name = format!("coil_ffi_thunk_{}", s.thunks.len());
    finish(s, &name, sig, |b, module| {
        let callee = module.declare_func_in_func(entry, b.func);
        super::thunk_body(b, callee, state, u64::from(aux), &[]);
    })
}

/// A call stub for `sig`: `(addr, args, ret)`, each argument's bytes
/// placed where the classifier's plan says, the result stored at `ret`.
fn build_stub(s: &mut Stubs, sig: &machine::StubSig) -> Result<usize, String> {
    let c_abi = s.abi.c_abi().ok_or("extern calls have no C calling convention on this target")?;
    let plan = common::c_abi::classify(c_abi, &sig.params, sig.variadic.as_deref(), sig.ret.as_ref()).map_err(|e| e.to_string())?;
    let (gprs, fprs) = c_abi.arg_regs();
    let image = Image { plan, gprs, fprs, va: s.abi == CAbi::SysV64 && sig.variadic.is_some(), win64: s.abi == CAbi::Win64 };
    let mut fsig = s.module.make_signature();
    fsig.params.extend([AbiParam::new(types::I64); 3]);
    let conv = s.module.isa().default_call_conv();
    let va_sig = s.module.make_signature();
    let va_call = s.module.declare_function("coil_native_va_call_p", Linkage::Import, &va_sig).map_err(|e| e.to_string())?;
    let name = format!("coil_ffi_stub_{}", s.stubs.len());
    let ret_c = sig.ret.clone();
    finish(s, &name, fsig, |b, module| {
        let blk = b.create_block();
        b.append_block_params_for_function_params(blk);
        b.switch_to_block(blk);
        let p = b.block_params(blk).to_vec();
        let (addr, argv, ret) = (p[0], p[1], p[2]);
        let stack = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, image.plan.stack_size + 8, 3));
        let mut regs: HashMap<Reg, Value> = HashMap::new();
        if let RetPlan::Indirect { reg } = image.plan.ret {
            regs.insert(reg, ret);
        }
        let flags = MemFlagsData::trusted();
        for (i, a) in image.plan.args.iter().enumerate() {
            let at = b.ins().load(types::I64, flags, argv, (i * 8) as i32);
            match a {
                // The address of the caller's copy.
                ArgPlan::Indirect { loc } => match *loc {
                    Loc::Reg(r) => {
                        regs.insert(r, at);
                    }
                    Loc::Stack(off) => {
                        b.ins().stack_store(types::I64, at, stack, off as i32);
                    }
                },
                ArgPlan::Direct(pieces) => {
                    for pc in pieces {
                        place(b, &mut regs, stack, at, pc);
                    }
                }
            }
        }
        let mut csig = Signature::new(conv);
        let mut cargs = Vec::new();
        for (slot, t) in image.slots() {
            let v = match slot {
                ImageSlot::Sret => {
                    csig.params.push(AbiParam::special(t, ArgumentPurpose::StructReturn));
                    cargs.push(regs[&Reg::Gpr(8)]);
                    continue;
                }
                ImageSlot::Gpr(n) => regs.get(&Reg::Gpr(n)).copied().unwrap_or_else(|| b.ins().iconst(types::I64, 0)),
                ImageSlot::Fpr(n) => regs.get(&Reg::Fpr(n)).copied().unwrap_or_else(|| b.ins().f64const(0.0)),
                ImageSlot::Word(off) => b.ins().stack_load(types::I64, types::I64, stack, off as i32),
            };
            csig.params.push(AbiParam::new(t));
            cargs.push(v);
        }
        let ret_pieces: Vec<Piece> = match &image.plan.ret {
            RetPlan::Direct(pieces) => pieces.clone(),
            _ => Vec::new(),
        };
        for pc in &ret_pieces {
            csig.returns.push(AbiParam::new(if matches!(pc.loc, Loc::Reg(Reg::Fpr(_))) { types::F64 } else { types::I64 }));
        }
        let csig = b.import_signature(csig);
        let results = if image.va {
            // x86-64 System V variadic: `al` set by the thunk, the address
            // in the pinned register for the call alone.
            let thunk = module.declare_func_in_func(va_call, b.func);
            let thunk = b.ins().func_addr(types::I64, thunk);
            let old = b.ins().get_pinned_reg(types::I64);
            b.ins().set_pinned_reg(addr);
            let call = b.ins().call_indirect(csig, thunk, &cargs);
            b.ins().set_pinned_reg(old);
            b.inst_results(call).to_vec()
        } else {
            let call = b.ins().call_indirect(csig, addr, &cargs);
            b.inst_results(call).to_vec()
        };
        // The result: a scalar extended to a word as its type's sign says;
        // a struct's registers whole at their offsets.
        let scalar = matches!(ret_c, Some(CType::Scalar(_)));
        for (&r, pc) in results.iter().zip(&ret_pieces) {
            let w = match (scalar, pc.fill, b.func.dfg.value_type(r)) {
                (true, Fill::Int { signed }, types::I64) if pc.size < 8 => {
                    let narrow = b.ins().ireduce(int_type(pc.size), r);
                    if signed { b.ins().sextend(types::I64, narrow) } else { b.ins().uextend(types::I64, narrow) }
                }
                _ => r,
            };
            b.ins().store(flags, w, ret, pc.src as i32);
        }
        b.ins().return_(&[]);
    })
}

fn int_type(size: u32) -> cranelift_codegen::ir::Type {
    match size {
        1 => types::I8,
        2 => types::I16,
        4 => types::I32,
        _ => types::I64,
    }
}

/// The `size` bytes at `at + src` as an `i64`, zero extended (or sign
/// extended, `signed`), read in 4-, 2- and 1-byte parts so nothing past
/// them is read.
fn load_bytes(b: &mut FunctionBuilder, at: Value, src: u32, size: u32, signed: bool) -> Value {
    let flags = MemFlagsData::trusted();
    if matches!(size, 1 | 2 | 4 | 8) {
        let t = int_type(size);
        let x = b.ins().load(t, flags, at, src as i32);
        return match (t, signed) {
            (types::I64, _) => x,
            (_, true) => b.ins().sextend(types::I64, x),
            (_, false) => b.ins().uextend(types::I64, x),
        };
    }
    let mut acc = b.ins().iconst(types::I64, 0);
    let mut k = 0;
    for n in [4, 2, 1] {
        while size - k >= n {
            let x = b.ins().load(int_type(n), flags, at, (src + k) as i32);
            let x = b.ins().uextend(types::I64, x);
            let x = b.ins().ishl_imm_u(x, i64::from(k * 8));
            acc = b.ins().bor(acc, x);
            k += n;
        }
    }
    acc
}

/// One piece of an argument whose bytes are at `at`: into its register,
/// or onto the stack image.
fn place(b: &mut FunctionBuilder, regs: &mut HashMap<Reg, Value>, stack: cranelift_codegen::ir::StackSlot, at: Value, pc: &Piece) {
    let flags = MemFlagsData::trusted();
    let signed = matches!(pc.fill, Fill::Int { signed: true });
    match pc.loc {
        Loc::Reg(r @ Reg::Gpr(_)) => {
            let w = load_bytes(b, at, pc.src, pc.size, signed);
            regs.insert(r, w);
        }
        Loc::Reg(r @ Reg::Fpr(_)) => {
            let w = if pc.size == 8 {
                b.ins().load(types::F64, flags, at, pc.src as i32)
            } else {
                let x = load_bytes(b, at, pc.src, pc.size, false);
                b.ins().bitcast(types::F64, MemFlagsData::new(), x)
            };
            regs.insert(r, w);
        }
        Loc::Stack(off) => match pc.fill {
            // An integer as its slot takes it: a whole word, or (Apple
            // arm64) at least 32 bits, extended as C callers do.
            Fill::Int { .. } => {
                let w = load_bytes(b, at, pc.src, pc.size, signed);
                let w = if pc.width >= 8 { w } else { b.ins().ireduce(types::I32, w) };
                b.ins().stack_store(types::I64, w, stack, off as i32);
            }
            // The bytes as they are.
            Fill::Bytes => {
                let mut k = 0;
                for n in [8, 4, 2, 1] {
                    while pc.size - k >= n {
                        let x = b.ins().load(int_type(n), flags, at, (pc.src + k) as i32);
                        b.ins().stack_store(types::I64, x, stack, (off + k) as i32);
                        k += n;
                    }
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::c_abi::{CStruct, Scalar};

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Pair {
        x: i64,
        y: i64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Big {
        a: i64,
        b: f64,
        c: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Odd {
        a: u8,
        b: u8,
        c: u8,
    }

    extern "C" fn mix(a: i32, b: f32, c: u8, p: Pair, d: f64, g: Odd, e: i16, f: i64, h: i64, i: i64, j: i64, k: i32) -> i64 {
        i64::from(a) + (b as f64 * 10.0) as i64 + i64::from(c) * 100 + p.x * 1000 + p.y * 10000 + (d * 100000.0) as i64
            + i64::from(g.a) + i64::from(g.b) * 2 + i64::from(g.c) * 3
            + i64::from(e) * 1_000_000 + f + h + i + j + i64::from(k) * 7
    }

    extern "C" fn neg8(x: i8) -> i8 {
        -x
    }

    extern "C" fn big(n: i64, p: Pair) -> Big {
        Big { a: n + p.x, b: p.y as f64 / 2.0, c: -3 }
    }

    extern "C" fn half(x: f32) -> f32 {
        x / 2.0
    }

    fn pair() -> CType {
        CType::Struct(CStruct::of(&[Scalar::I64, Scalar::I64]))
    }

    fn call(sig: StubSigParts, f: usize, args: &[*const u8], ret: &mut [u64; 8]) {
        let stub = make_stub(&machine::StubSig { params: sig.0, variadic: None, ret: sig.1 }).expect("stub");
        // SAFETY: `f` has the signature the stub was made for.
        unsafe { stub(f as *const std::ffi::c_void, args.as_ptr(), ret.as_mut_ptr().cast()) };
    }

    type StubSigParts = (Vec<CType>, Option<CType>);

    /// Arguments of every kind, past the registers, and results of every
    /// kind, through stubs against Rust functions the platform's C
    /// convention compiled.
    #[test]
    fn a_stub_calls_c_with_the_platform_convention() {
        let s = |x: Scalar| CType::Scalar(x);
        let odd = CType::Struct(CStruct::of(&[Scalar::U8, Scalar::U8, Scalar::U8]));
        let (a, b, c, p, d, g, e) = (5i32, 2.5f32, 3u8, Pair { x: 1, y: 2 }, 0.5f64, Odd { a: 1, b: 2, c: 3 }, -2i16);
        let (f, h, i, j, k) = (10i64, 20i64, 30i64, 40i64, 6i32);
        let ptr = |x: *const u8| x;
        let args = [
            ptr((&raw const a).cast()),
            ptr((&raw const b).cast()),
            ptr((&raw const c).cast()),
            ptr((&raw const p).cast()),
            ptr((&raw const d).cast()),
            ptr((&raw const g).cast()),
            ptr((&raw const e).cast()),
            ptr((&raw const f).cast()),
            ptr((&raw const h).cast()),
            ptr((&raw const i).cast()),
            ptr((&raw const j).cast()),
            ptr((&raw const k).cast()),
        ];
        let params = vec![s(Scalar::I32), s(Scalar::F32), s(Scalar::U8), pair(), s(Scalar::F64), odd, s(Scalar::I16), s(Scalar::I64), s(Scalar::I64), s(Scalar::I64), s(Scalar::I64), s(Scalar::I32)];
        let mut ret = [0u64; 8];
        call((params, Some(s(Scalar::I64))), mix as *const () as usize, &args, &mut ret);
        assert_eq!(ret[0] as i64, mix(a, b, c, p, d, g, e, f, h, i, j, k));
        // A narrow result, sign extended to a word.
        let x = 5i8;
        call((vec![s(Scalar::I8)], Some(s(Scalar::I8))), neg8 as *const () as usize, &[(&raw const x).cast()], &mut ret);
        assert_eq!(ret[0] as i64, -5);
        // A C `float` result in the first four bytes.
        let x = 3.0f32;
        call((vec![s(Scalar::F32)], Some(s(Scalar::F32))), half as *const () as usize, &[(&raw const x).cast()], &mut ret);
        assert_eq!(f32::from_bits(ret[0] as u32), 1.5);
        // A struct result through memory.
        let n = 7i64;
        let big_t = CType::Struct(CStruct::of(&[Scalar::I64, Scalar::F64, Scalar::I32]));
        call((vec![s(Scalar::I64), pair()], Some(big_t)), big as *const () as usize, &[(&raw const n).cast(), (&raw const p).cast()], &mut ret);
        assert_eq!((ret[0] as i64, f64::from_bits(ret[1]), ret[2] as i32), (8, 1.0, -3));
    }

    unsafe fn twice(_program: *mut std::ffi::c_void, offset: u32, _aux: u32, words: *const u64, n: usize) -> u64 {
        // SAFETY: the thunk passes its `n` words.
        let words = unsafe { std::slice::from_raw_parts(words, n) };
        words.iter().sum::<u64>() * 2 + u64::from(offset)
    }

    /// A thunk passes its C arguments as words to the program's call.
    #[test]
    fn a_thunk_calls_the_program_with_its_arguments_as_words() {
        install();
        let aux = common::encode_callback_sig(&[common::tag::INT, common::tag::INT], common::tag::INT).expect("signature");
        let c = machine::make_callback(std::ptr::null_mut(), 100, aux, twice).expect("thunk");
        assert!(matches!(c, machine::OwnedClosure::Thunk(_)));
        // SAFETY: a thunk of signature `(int, int) -> int`.
        let f: extern "C" fn(i64, i64) -> i64 = unsafe { std::mem::transmute(c.code_ptr_usize()) };
        assert_eq!(f(3, 4), 114);
    }
}

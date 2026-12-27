//! The C a package on the runtime written in Coil links (`docs/internals/
//! wasm.md`, "Linking C"): a function per C signature the program calls
//! with, which does what native code does around the call
//! (`coil-native`'s `direct_extern_call`), and a C function per callback.
//!
//! A program's extern call passes the C function's address, an index of the
//! function table, and its arguments' words. The runtime makes each pointer
//! (`coil_rt::ffi_arg`) and packs each struct (`coil_rt::ffi_struct_in`) on
//! the shadow stack; the C function is then called with the types of the
//! wasm32 C ABI ([`crate::ccall`]).

use common::c_abi::{CStruct, CType, Scalar};
use common::tag;
use compiler::native_mir::{MirCStruct, MirExternSig};
use machine::native as rt;

use crate::ccall::{self, CStub, Pass};
use crate::enc::{self, Code, F64, I32, I64};
use crate::module::FuncType;

/// `f32`.
const F32: u8 = 0x7d;

/// How a call passes one argument.
enum Arg {
    /// The word as this scalar.
    Word(Scalar),
    /// The pointer `coil_rt::ffi_arg` makes of the word (`FFI_ARG_*`).
    Ptr(u64),
    /// Struct `id`'s C bytes in a buffer of `size`; `lends`: a field points
    /// at data made for the call.
    Struct { id: u32, size: u32, lends: bool },
    /// The C function pointer for the function, by callback signature.
    Callback(u32),
}

/// The functions of the runtime a call uses, by body name, as function
/// indices.
pub struct Calls<'a> {
    pub rt: &'a dyn Fn(&str) -> u32,
    /// The shadow stack pointer.
    pub sp: u32,
    /// The context's `bail`.
    pub bail: u32,
    /// Whether C may call back into the program during a call.
    pub calls_back: bool,
}

/// The runtime's bodies [`Calls::rt`] may be asked for.
pub const BODIES: &[&str] = &["coil_rt::ffi", "coil_rt::ffi_arg", "coil_rt::ffi_done", "coil_rt::ffi_str", "coil_rt::ffi_struct_in", "coil_rt::ffi_struct_out"];
/// Those of a program that gives C callbacks.
pub const CALLBACK_BODIES: &[&str] = &["coil_rt::cb_fn", "coil_rt::cb_enter", "coil_rt::cb_leave", "coil_rt::callback"];

/// A number's or bool's C scalar.
fn scalar(t: u32) -> Option<Scalar> {
    Some(match t {
        tag::INT => Scalar::I64,
        tag::UINT64 => Scalar::U64,
        tag::FLOAT => Scalar::F64,
        tag::FLOAT32 => Scalar::F32,
        tag::BOOL | tag::UINT8 => Scalar::U8,
        tag::INT8 => Scalar::I8,
        tag::INT16 => Scalar::I16,
        tag::UINT16 => Scalar::U16,
        tag::INT32 => Scalar::I32,
        tag::UINT32 => Scalar::U32,
        _ => return None,
    })
}

fn c_struct(st: &MirCStruct) -> Option<CStruct> {
    if st.size == 0 || st.fields.is_empty() {
        return None;
    }
    // A field that is no number is a pointer the runtime makes.
    let fields = st.fields.iter().map(|&(off, t)| (off, scalar(t).unwrap_or(Scalar::Ptr))).collect();
    Some(CStruct { size: st.size, align: st.align.max(1), fields })
}

/// What stands for a value of C type `t` after `...`: a struct of one field
/// is that field, and any other goes by the address of a copy.
fn rest(t: &CType) -> Scalar {
    match ccall::pass(t) {
        Pass::Value(s, _) => s,
        Pass::Pointer => Scalar::Ptr,
    }
}

/// Whether a callback of signature `aux` runs the closure C passes back.
pub fn takes_closure(aux: u32) -> bool {
    common::decode_callback_sig(aux).is_some_and(|(ps, _)| ps.contains(&tag::USERDATA))
}

/// A C signature the program calls with.
pub struct Call {
    args: Vec<Arg>,
    /// Of `args`, the declared ones; the rest are after `...`.
    fixed: usize,
    params: Vec<CType>,
    variadic: Option<Vec<CType>>,
    ret: u32,
    ret_c: Option<CType>,
}

impl Call {
    pub fn of(sig: &MirExternSig) -> Result<Self, String> {
        let unknown = |t: u32| format!("the C function `{}`: an argument or result of tag {t} on wasm32", sig.symbol);
        let struct_of = |id: u32| sig.struct_layout(id).and_then(|st| Some((st, CType::Struct(c_struct(st)?)))).ok_or_else(|| format!("the C function `{}`: a struct with no C layout", sig.symbol));
        let ptr = || CType::Scalar(Scalar::Ptr);
        let mut args = Vec::new();
        let (mut params, mut tail) = (Vec::new(), Vec::new());
        let all = sig.variadic.as_deref().unwrap_or(&sig.params);
        for (i, &w) in all.iter().enumerate() {
            let (t, aux) = common::decode_tag_operand(w);
            let last = i >= sig.params.len();
            let (a, c) = match t {
                // C's default promotions, after `...`.
                tag::BOOL if last => (Arg::Word(Scalar::I64), CType::Scalar(Scalar::I64)),
                tag::FLOAT32 if last => (Arg::Word(Scalar::F64), CType::Scalar(Scalar::F64)),
                tag::INT8 | tag::INT16 | tag::UINT8 | tag::UINT16 if last => (Arg::Word(Scalar::I32), CType::Scalar(Scalar::I32)),
                tag::STRING => (Arg::Ptr(rt::FFI_ARG_CSTR), ptr()),
                tag::CONST_BYTES => (Arg::Ptr(rt::FFI_ARG_CONST_BYTES), ptr()),
                tag::BYTES => (Arg::Ptr(rt::FFI_ARG_BYTES), ptr()),
                tag::FLOATS32 => (Arg::Ptr(rt::FFI_ARG_FLOATS32), ptr()),
                tag::STRINGS => (Arg::Ptr(rt::FFI_ARG_STRINGS), ptr()),
                tag::INTS => (Arg::Ptr(rt::FFI_ARG_INTS | (u64::from(aux) << 16)), ptr()),
                tag::PTR => (Arg::Ptr(rt::FFI_ARG_PTR), ptr()),
                tag::USERDATA => (Arg::Word(Scalar::U32), ptr()),
                tag::CALLBACK => (Arg::Callback(aux), ptr()),
                tag::STRUCTS | tag::CONST_STRUCTS | tag::STRUCT_REF | tag::STRUCT_MUT => {
                    let flags = match t {
                        tag::STRUCTS => 0,
                        tag::CONST_STRUCTS => rt::FFI_STRUCTS_CONST,
                        tag::STRUCT_REF => rt::FFI_STRUCTS_ONE | rt::FFI_STRUCTS_CONST,
                        _ => rt::FFI_STRUCTS_ONE,
                    };
                    let (st, _) = struct_of(aux)?;
                    (Arg::Ptr(rt::ffi_arg_structs(aux, st.size, flags)), ptr())
                }
                tag::STRUCT => {
                    let (st, c) = struct_of(aux)?;
                    let lends = st.fields.iter().any(|&(_, t)| scalar(t).is_none());
                    (Arg::Struct { id: aux, size: st.size.next_multiple_of(16), lends }, c)
                }
                t => {
                    let s = scalar(t).ok_or_else(|| unknown(t))?;
                    (Arg::Word(s), CType::Scalar(s))
                }
            };
            args.push(a);
            if last { tail.push(c) } else { params.push(c) }
        }
        let ret_c = match common::decode_tag_operand(sig.ret) {
            (tag::VOID, _) => None,
            (tag::STRING | tag::PTR, _) => Some(ptr()),
            (tag::STRUCT, id) => Some(struct_of(id)?.1),
            (t, _) => Some(CType::Scalar(scalar(t).ok_or_else(|| unknown(t))?)),
        };
        Ok(Self { args, fixed: params.len(), params, variadic: sig.variadic.is_some().then_some(tail), ret: sig.ret, ret_c })
    }

    /// The C function's wasm type, and whether its result goes through a
    /// pointer passed first.
    pub fn c_type(&self) -> Result<(FuncType, bool), String> {
        ccall::c_func_type(&CStub { key: "", params: &self.params, variadic: self.variadic.as_deref(), ret: self.ret_c.as_ref() })
    }

    /// The function's own type: the context, the C function's address and
    /// the arguments' words, to the result's word.
    pub fn own_type(&self) -> FuncType {
        let mut params = vec![I32, I32];
        params.resize(2 + self.args.len(), I64);
        FuncType { params, results: vec![I64] }
    }

    /// Whether it takes a callback.
    pub fn callbacks(&self) -> impl Iterator<Item = u32> {
        self.args.iter().filter_map(|a| if let Arg::Callback(aux) = a { Some(*aux) } else { None })
    }

    /// The function's body; `c_ty` is [`Self::c_type`]'s index.
    pub fn body(&self, calls: &Calls, c_ty: u32) -> Result<Vec<u8>, String> {
        let (_, sret) = self.c_type()?;
        let n = self.args.len() as u32;
        let (ctx, func, word) = (0, 1, |i: usize| 2 + i as u32);
        // Locals: the frame, the result's word, a result of each type, then
        // the function pointer of each callback (in its word's local).
        let (at, out, r32, rf32, rf64) = (2 + n, 3 + n, 4 + n, 5 + n, 6 + n);
        // The frame: a pointer per argument that has one, the structs, the
        // result's bytes and the variadic arguments.
        let mut frame = 0u32;
        let mut room = |bytes: u32, align: u32| {
            frame = frame.next_multiple_of(align);
            let at = frame;
            frame += bytes;
            at
        };
        let places: Vec<u32> = self
            .args
            .iter()
            .map(|a| match a {
                Arg::Ptr(_) => room(8, 8),
                Arg::Struct { size, .. } => room(*size, 16),
                _ => 0,
            })
            .collect();
        let ret_struct = match common::decode_tag_operand(self.ret) {
            (tag::STRUCT, id) => Some(id),
            _ => None,
        };
        let ret_at = match &self.ret_c {
            Some(CType::Struct(s)) => room(s.size.next_multiple_of(16), 16),
            _ => 0,
        };
        let mut va = Vec::new();
        let mut va_size = 0u32;
        for t in self.variadic.iter().flatten() {
            let a = ccall::size(rest(t)).max(4);
            va_size = va_size.next_multiple_of(a);
            va.push(va_size);
            va_size += a;
        }
        let va_at = room(va_size, 16);
        let frame = frame.next_multiple_of(16);

        let mut c = Code::default();
        let ctx64 = |c: &mut Code| {
            c.local_get(ctx).raw(enc::I64_EXTEND_I32_U);
        };
        let place = |c: &mut Code, off: u32| {
            c.local_get(at).i32_const(off as i32).i32_add();
        };
        if frame != 0 {
            c.global_get(calls.sp).i32_const(frame as i32).i32_sub().local_tee(at).global_set(calls.sp);
        }
        let give_back = |c: &mut Code| {
            if frame != 0 {
                c.local_get(at).i32_const(frame as i32).i32_add().global_set(calls.sp);
            }
        };
        let mut checked = false;
        for (i, a) in self.args.iter().enumerate() {
            match *a {
                Arg::Ptr(kind) => {
                    // A buffer C holds while the program may run is a copy.
                    let kind = if calls.calls_back && kind != rt::FFI_ARG_CSTR { kind | rt::FFI_ARG_SHARED } else { kind };
                    ctx64(&mut c);
                    c.i64_const(kind as i64);
                    if !calls.calls_back && matches!(kind, rt::FFI_ARG_CONST_BYTES | rt::FFI_ARG_BYTES | rt::FFI_ARG_FLOATS32) {
                        // One that is another argument too is one as well.
                        for j in (0..self.args.len()).filter(|&j| j != i) {
                            c.local_get(word(i)).local_get(word(j)).raw(enc::I64_EQ).raw(enc::I64_EXTEND_I32_U).i64_const(8).raw(enc::I64_SHL).raw(enc::I64_OR);
                        }
                    }
                    c.local_get(word(i));
                    place(&mut c, places[i]);
                    c.raw(enc::I64_EXTEND_I32_U).call((calls.rt)("coil_rt::ffi_arg")).drop_();
                    checked = true;
                }
                Arg::Struct { id, .. } => {
                    ctx64(&mut c);
                    c.i64_const(i64::from(id)).local_get(word(i));
                    place(&mut c, places[i]);
                    c.raw(enc::I64_EXTEND_I32_U).call((calls.rt)("coil_rt::ffi_struct_in")).drop_();
                    checked = true;
                }
                Arg::Callback(aux) => {
                    ctx64(&mut c);
                    // A closure's is the signature's one: C passes it back.
                    if takes_closure(aux) {
                        c.i64_const(i64::from(u32::MAX));
                    } else {
                        c.local_get(word(i));
                    }
                    c.i64_const(i64::from(aux)).call((calls.rt)("coil_rt::cb_fn")).local_set(word(i));
                    checked = true;
                }
                Arg::Word(_) => {}
            }
        }
        let stop = |c: &mut Code| {
            c.local_get(ctx).i64_load(calls.bail).i64_eqz().i32_eqz().if_();
            give_back(c);
            c.i64_const(0).ret().end();
        };
        if checked {
            stop(&mut c);
        }
        for (k, (&off, i)) in va.iter().zip(self.fixed..).enumerate() {
            place(&mut c, va_at);
            let t = self.variadic.as_ref().and_then(|v| v.get(k)).expect("sized above");
            self.push(&mut c, i, word(i), at, places[i]);
            ccall::store(&mut c, rest(t), off);
        }
        if calls.calls_back {
            ctx64(&mut c);
            c.call((calls.rt)("coil_rt::cb_enter")).drop_();
        }
        if sret {
            place(&mut c, ret_at);
        }
        for (i, to) in places.iter().enumerate().take(self.fixed) {
            self.push(&mut c, i, word(i), at, *to);
        }
        if self.variadic.is_some() {
            place(&mut c, va_at);
        }
        c.local_get(func).raw(0x11);
        enc::uleb(&mut c.b, u64::from(c_ty));
        c.raw(0);
        if let (Some(t), false) = (&self.ret_c, sret) {
            let Pass::Value(s, off) = ccall::pass(t) else { unreachable!("not through a pointer") };
            let local = match ccall::val(s) {
                I64 => out,
                F32 => rf32,
                F64 => rf64,
                _ => r32,
            };
            c.local_set(local);
            if ret_struct.is_some() {
                place(&mut c, ret_at);
                c.local_get(local);
                ccall::store(&mut c, s, off);
            } else {
                match common::decode_tag_operand(self.ret).0 {
                    tag::BOOL => _ = c.local_get(r32).i32_eqz().i32_eqz().raw(enc::I64_EXTEND_I32_U).local_set(out),
                    tag::FLOAT => _ = c.local_get(rf64).raw(enc::I64_REINTERPRET_F64).local_set(out),
                    tag::FLOAT32 => _ = c.local_get(rf32).raw(enc::F64_PROMOTE_F32).raw(enc::I64_REINTERPRET_F64).local_set(out),
                    // A result narrower than its register comes extended.
                    _ if ccall::val(s) == I32 => _ = c.local_get(r32).raw(if s.is_signed() { 0xac } else { enc::I64_EXTEND_I32_U }).local_set(out),
                    _ => {}
                }
            }
        }
        if calls.calls_back {
            ctx64(&mut c);
            c.i64_const(0).call((calls.rt)("coil_rt::cb_leave")).drop_();
            stop(&mut c);
        }
        if let Some(id) = ret_struct {
            ctx64(&mut c);
            c.i64_const(i64::from(id));
            place(&mut c, ret_at);
            c.raw(enc::I64_EXTEND_I32_U).call((calls.rt)("coil_rt::ffi_struct_out")).local_set(out);
        } else if common::decode_tag_operand(self.ret).0 == tag::STRING {
            ctx64(&mut c);
            c.local_get(out).call((calls.rt)("coil_rt::ffi_str")).local_set(out);
        }
        // A returned string may be an argument's copy: it is read first.
        if self.args.iter().any(|a| matches!(a, Arg::Ptr(_) | Arg::Struct { lends: true, .. })) {
            ctx64(&mut c);
            c.call((calls.rt)("coil_rt::ffi_done")).drop_();
        }
        give_back(&mut c);
        c.local_get(out).end();
        let mut b = vec![5, 1, I32, 1, I64, 1, I32, 1, F32, 1, F64];
        b.extend_from_slice(&c.b);
        Ok(b)
    }

    /// Push argument `i`, whose word is in local `w` and whose bytes (a
    /// pointer the runtime made, a struct) are at `place` of the frame.
    fn push(&self, c: &mut Code, i: usize, w: u32, frame: u32, place: u32) {
        match &self.args[i] {
            Arg::Word(s) => {
                c.local_get(w);
                match s {
                    Scalar::I64 | Scalar::U64 => {}
                    Scalar::F64 => _ = c.raw(enc::F64_REINTERPRET_I64),
                    Scalar::F32 => _ = c.raw(enc::F64_REINTERPRET_I64).raw(enc::F32_DEMOTE_F64),
                    s => {
                        c.raw(enc::I32_WRAP_I64);
                        // C callers extend a narrow integer to 32 bits.
                        match s {
                            Scalar::I8 => _ = c.raw(0xc0),
                            Scalar::I16 => _ = c.raw(0xc1),
                            Scalar::U8 => _ = c.i32_const(0xff).raw(enc::I32_AND),
                            Scalar::U16 => _ = c.i32_const(0xffff).raw(enc::I32_AND),
                            _ => {}
                        }
                    }
                }
            }
            Arg::Ptr(_) => _ = c.local_get(frame).i32_load(place),
            Arg::Callback(_) => _ = c.local_get(w).raw(enc::I32_WRAP_I64),
            Arg::Struct { .. } => {
                c.local_get(frame).i32_const(place as i32).i32_add();
                let rest = self.variadic.as_deref().unwrap_or_default();
                let c_ty = self.params.get(i).unwrap_or_else(|| &rest[i - self.fixed]);
                if let Pass::Value(s, off) = ccall::pass(c_ty) {
                    ccall::load(c, s, off);
                }
            }
        }
    }
}

/// A C function for a callback of signature `aux` that runs body `pc`
/// (`u32::MAX`: the closure C passes back) through `callback`
/// (`coil_rt::callback(pc, aux, words, n)`).
pub fn thunk(pc: u32, aux: u32, sp: u32, callback: u32) -> Option<(FuncType, Vec<u8>)> {
    let (params, ret) = common::decode_callback_sig(aux)?;
    Some((ccall::thunk_type(&params, ret), ccall::thunk_body(&params, ret, sp, |c, buf, n| {
        c.i64_const(i64::from(pc)).i64_const(i64::from(aux)).local_get(buf).raw(enc::I64_EXTEND_I32_U).i64_const(i64::from(n)).call(callback);
    })))
}

/// A body of the runtime that the linked C library does instead, so both
/// sides share one heap and one end of the program.
pub fn own_body(name: &str, f: &dyn Fn(&str) -> Option<u32>) -> Option<Vec<u8>> {
    let mut b = Code::default();
    let ptr = |b: &mut Code, i: u32| {
        b.local_get(i).raw(enc::I32_WRAP_I64);
    };
    match name {
        "coil_rt::wasi_malloc" => {
            // A size past the address space has no block.
            b.local_get(0).i64_const(0xffff_0000).raw(enc::I64_GT_U).if_().i64_const(0).ret().end();
            ptr(&mut b, 0);
            b.call(f("malloc")?).raw(enc::I64_EXTEND_I32_U);
        }
        "coil_rt::wasi_realloc" => {
            b.local_get(1).i64_const(0xffff_0000).raw(enc::I64_GT_U).if_().i64_const(0).ret().end();
            ptr(&mut b, 0);
            ptr(&mut b, 1);
            b.call(f("realloc")?).raw(enc::I64_EXTEND_I32_U);
        }
        "coil_rt::wasi_free" => {
            ptr(&mut b, 0);
            b.call(f("free")?).i64_const(0);
        }
        "coil_rt::wasi_exit" => {
            ptr(&mut b, 0);
            b.call(f("coil_web_exit").or_else(|| f("exit"))?).i64_const(0);
        }
        // Emscripten's memory grows where its JavaScript learns of it.
        "coil_rt::wasi_sbrk" => {
            let pages = f("coil_web_pages")?;
            b.local_get(0).i64_const(0x7fff_0000).raw(enc::I64_GT_U).if_().i64_const(0).ret().end();
            ptr(&mut b, 0);
            ptr(&mut b, 1);
            b.call(pages).raw(enc::I64_EXTEND_I32_U);
        }
        _ => return None,
    }
    b.end();
    let mut code = vec![0u8];
    code.extend_from_slice(&b.b);
    Some(code)
}

/// The bodies [`own_body`] has another of, which call C's `malloc`,
/// `realloc`, `free` and `exit`.
pub const C_BODIES: &[&str] = &["coil_rt::wasi_malloc", "coil_rt::wasi_realloc", "coil_rt::wasi_free", "coil_rt::wasi_exit"];

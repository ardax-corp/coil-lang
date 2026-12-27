//! Calls into C linked into the runner (#3515): the call stubs the
//! runtime's extern calls go through, and the C functions themselves in
//! the function table.
//!
//! The runtime calls a C function as native code does, through a call stub
//! of its signature (`machine::ffi::CallStub`: the function, a pointer to
//! each argument's bytes, where the result goes). Native code makes stubs
//! as it runs; a wasm module cannot, so packaging appends one per
//! signature the program calls with, and each C function it names to the
//! table, whose index is that function's address here. The table of both
//! (`LINK_MAGIC`) goes to the runner, which installs them at start
//! (`machine::ffi::install_wasm_link`).
//!
//! A stub calls with the wasm32 C ABI (clang's): an integer of 32 bits or
//! less, a pointer and a `bool` as an `i32`, a 64-bit integer as an `i64`,
//! `float` and `double` as themselves, a struct of a single scalar as that
//! scalar and any other struct by a pointer to its bytes. A struct result
//! of more than one scalar goes through a pointer the caller passes first.
//! The arguments after `...` go in a buffer, each at its alignment, whose
//! address is the last argument.

use common::c_abi::{CStruct, CType, Scalar};

use crate::enc::{self, Code, F64, I32, I64};
use crate::module::{FuncType, Runner};

/// `f32`.
const F32: u8 = 0x7d;

/// The start of the table [`add_c_calls`] makes.
pub const LINK_MAGIC: &[u8; 4] = b"CFF2";

/// How many thunks packaging makes of each callback signature: how many
/// different Coil functions a program can hand C as callbacks of one
/// signature.
pub const THUNKS_PER_SIGNATURE: usize = 16;

/// A callback signature's C types on wasm32, from its tags
/// (`common::decode_callback_sig`): Coil's `int` is an `int64_t`, a
/// `bool`, a string and a pointer an `i32`.
fn callback_val(tag: u32) -> Option<u8> {
    use common::tag;
    match tag {
        tag::VOID => None,
        tag::FLOAT => Some(F64),
        tag::FLOAT32 => Some(F32),
        tag::BOOL | tag::PTR | tag::STRING | tag::USERDATA => Some(I32),
        _ => Some(I64),
    }
}

/// The body of a callback thunk of `params` returning `ret`: its arguments
/// as words in a buffer on the shadow stack (`sp`), as
/// `machine::ffi::coil_ffi_thunk_entry` takes them (a C `float` widened to
/// a `double`, an `i32` zero-extended), then `call` (of the buffer's local
/// and the word count), whose word is the result.
pub(crate) fn thunk_body(params: &[u32], ret: u32, sp: u32, call: impl FnOnce(&mut Code, u32, u32)) -> Vec<u8> {
    let n = params.len() as u32;
    let buf = n;
    let frame = (n * 8).next_multiple_of(16).max(16) as i32;
    let mut c = Code::default();
    c.global_get(sp).i32_const(frame).i32_sub().local_tee(buf).global_set(sp);
    for (k, &t) in params.iter().enumerate() {
        let k = k as u32;
        c.local_get(buf).local_get(k);
        match callback_val(t) {
            Some(F64) => {
                store(&mut c, Scalar::F64, k * 8);
            }
            Some(F32) => {
                // f64.promote_f32
                c.raw(0xbb);
                store(&mut c, Scalar::F64, k * 8);
            }
            Some(I32) => {
                // i64.extend_i32_u
                c.raw(0xad);
                store(&mut c, Scalar::I64, k * 8);
            }
            _ => {
                store(&mut c, Scalar::I64, k * 8);
            }
        }
    }
    call(&mut c, buf, n);
    c.local_get(buf).i32_const(frame).i32_add().global_set(sp);
    match callback_val(ret) {
        None => {
            c.drop_();
        }
        // f64.reinterpret_i64
        Some(F64) => {
            c.raw(0xbf);
        }
        // the word is a `double`'s bits: f64.reinterpret_i64, f32.demote_f64
        Some(F32) => {
            c.raw(0xbf).raw(0xb6);
        }
        // i32.wrap_i64
        Some(I32) => {
            c.raw(0xa7);
        }
        _ => {}
    }
    c.end();
    let mut b = vec![1, 1, I32];
    b.extend_from_slice(&c.b);
    b
}

/// A callback signature's wasm type, from its tags.
pub(crate) fn thunk_type(params: &[u32], ret: u32) -> FuncType {
    FuncType { params: params.iter().map(|&t| callback_val(t).unwrap_or(I64)).collect(), results: callback_val(ret).into_iter().collect() }
}

/// One call stub: the key the runtime finds it by (`StubSig::key`), and the
/// C signature it calls with.
pub struct CStub<'a> {
    pub key: &'a str,
    pub params: &'a [CType],
    pub variadic: Option<&'a [CType]>,
    pub ret: Option<&'a CType>,
}

/// One C function the program calls: its library's stem and its symbol,
/// a function the runner exports, and the stub (an index of the stubs)
/// of the one signature the program calls it with, if it has one.
pub struct CFunction<'a> {
    pub stem: &'a str,
    pub symbol: &'a str,
    pub stub: Option<usize>,
}

/// The body of an adapter of type `declared` that calls function `index`
/// of type `actual`, `None` when one cannot pass for the other. A 64-bit
/// integer stands for a 32-bit one (cut to it), and a 32-bit result widens
/// as a signed one: Coil's `int` for a C `int`, and a `userdata` (Coil
/// passes the closure's word as an `int`) for a C `void *`.
pub(crate) fn adapter_body(declared: &FuncType, actual: &FuncType, index: u32) -> Option<Vec<u8>> {
    if declared.params.len() != actual.params.len() || declared.results.len() != actual.results.len() {
        return None;
    }
    let mut c = Code::default();
    for (k, (&d, &a)) in declared.params.iter().zip(&actual.params).enumerate() {
        c.local_get(k as u32);
        match (d, a) {
            _ if d == a => {}
            // i32.wrap_i64
            (I64, I32) => {
                c.raw(0xa7);
            }
            _ => return None,
        }
    }
    c.call(index);
    match (declared.results.first(), actual.results.first()) {
        (Some(d), Some(a)) if d == a => {}
        // i64.extend_i32_s
        (Some(&I64), Some(&I32)) => {
            c.raw(0xac);
        }
        (None, None) => {}
        _ => return None,
    }
    c.end();
    let mut b = vec![0];
    b.extend_from_slice(&c.b);
    Some(b)
}

/// How a C value travels on wasm32.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Pass {
    /// As one wasm value: the scalar, and its offset in the argument's bytes
    /// (a struct of one scalar).
    Value(Scalar, u32),
    /// By the address of its bytes.
    Pointer,
}

/// The scalar a struct of one scalar passes as.
fn single(s: &CStruct) -> Option<(Scalar, u32)> {
    match s.fields.as_slice() {
        [(off, f)] => Some((*f, *off)),
        _ => None,
    }
}

pub(crate) fn pass(t: &CType) -> Pass {
    match t {
        CType::Scalar(s) => Pass::Value(*s, 0),
        CType::Struct(s) => single(s).map_or(Pass::Pointer, |(f, off)| Pass::Value(f, off)),
    }
}

/// The wasm type of a scalar on wasm32.
pub(crate) fn val(s: Scalar) -> u8 {
    match s {
        Scalar::I64 | Scalar::U64 => I64,
        Scalar::F32 => F32,
        Scalar::F64 => F64,
        _ => I32,
    }
}

/// A scalar's size on wasm32 (a pointer is 4 bytes).
pub(crate) fn size(s: Scalar) -> u32 {
    match s {
        Scalar::Ptr => 4,
        s => s.size(),
    }
}

/// The C function's wasm type, and whether its result goes through a
/// pointer passed first.
pub(crate) fn c_func_type(stub: &CStub<'_>) -> Result<(FuncType, bool), String> {
    let mut params = Vec::new();
    let mut results = Vec::new();
    let mut sret = false;
    match stub.ret.map(pass) {
        None => {}
        Some(Pass::Value(s, _)) => results.push(val(s)),
        Some(Pass::Pointer) => {
            sret = true;
            params.push(I32);
        }
    }
    for p in stub.params {
        params.push(match pass(p) {
            Pass::Value(s, _) => val(s),
            Pass::Pointer => I32,
        });
    }
    if let Some(v) = stub.variadic {
        if v.iter().any(|t| matches!(t, CType::Struct(_))) {
            return Err("a struct passed after `...` cannot be called on wasm32".to_string());
        }
        params.push(I32);
    }
    Ok((FuncType { params, results }, sret))
}

/// The type of every call stub: `(function, argument pointers, result)`.
fn stub_type() -> FuncType {
    FuncType { params: vec![I32, I32, I32], results: vec![] }
}

/// Push the load of scalar `s` at `offset` from the address on the stack.
pub(crate) fn load(c: &mut Code, s: Scalar, offset: u32) {
    let op = match s {
        Scalar::I8 => 0x2c,
        Scalar::U8 => 0x2d,
        Scalar::I16 => 0x2e,
        Scalar::U16 => 0x2f,
        Scalar::I32 | Scalar::U32 | Scalar::Ptr => 0x28,
        Scalar::I64 | Scalar::U64 => 0x29,
        Scalar::F32 => 0x2a,
        Scalar::F64 => 0x2b,
    };
    c.raw(op).raw(0);
    enc::uleb(&mut c.b, u64::from(offset));
}

/// Push the store of the scalar `s` value on the stack at `offset` from the
/// address below it, at the scalar's own size.
pub(crate) fn store(c: &mut Code, s: Scalar, offset: u32) {
    let op = match s {
        Scalar::I8 | Scalar::U8 => 0x3a,
        Scalar::I16 | Scalar::U16 => 0x3b,
        Scalar::I32 | Scalar::U32 | Scalar::Ptr => 0x36,
        Scalar::I64 | Scalar::U64 => 0x37,
        Scalar::F32 => 0x38,
        Scalar::F64 => 0x39,
    };
    c.raw(op).raw(0);
    enc::uleb(&mut c.b, u64::from(offset));
}

/// The body of the stub for `stub`, whose C function has type `ty_index`
/// (an index of the merged module); `sp` is the shadow stack pointer.
fn stub_body(stub: &CStub<'_>, sret: bool, ty_index: u32, sp: u32) -> Vec<u8> {
    // Parameters: the function, the argument pointers, the result. One
    // local: the variadic buffer's address.
    let (func, args, ret, buf) = (0, 1, 2, 3);
    let mut c = Code::default();
    // The variadic arguments' buffer on the shadow stack.
    let mut frame = 0;
    if let Some(v) = stub.variadic {
        let mut at = 0u32;
        let mut offsets = Vec::with_capacity(v.len());
        for t in v {
            let CType::Scalar(s) = t else { unreachable!("refused in c_func_type") };
            let a = size(*s).max(4);
            at = at.next_multiple_of(a);
            offsets.push(at);
            at += a;
        }
        frame = at.next_multiple_of(16).max(16) as i32;
        c.global_get(sp).i32_const(frame).i32_sub().local_tee(buf).global_set(sp);
        for (k, (t, &off)) in v.iter().zip(&offsets).enumerate() {
            let CType::Scalar(s) = t else { unreachable!() };
            let k = (stub.params.len() + k) as u32;
            c.local_get(buf);
            c.local_get(args).i32_load(k * 4);
            load(&mut c, *s, 0);
            // An integer narrower than 32 bits widens to an `int`.
            let wide = match s {
                Scalar::I8 | Scalar::I16 | Scalar::U8 | Scalar::U16 => Scalar::I32,
                s => *s,
            };
            store(&mut c, wide, off);
        }
    }
    if sret {
        c.local_get(ret);
    }
    for (k, p) in stub.params.iter().enumerate() {
        c.local_get(args).i32_load(k as u32 * 4);
        if let Pass::Value(s, off) = pass(p) {
            load(&mut c, s, off);
        }
    }
    if stub.variadic.is_some() {
        c.local_get(buf);
    }
    c.local_get(func);
    // call_indirect (type), table 0
    c.raw(0x11);
    enc::uleb(&mut c.b, u64::from(ty_index));
    c.raw(0);
    if let Some(Pass::Value(s, off)) = stub.ret.map(pass) {
        // The result in a local, then stored as `CallStub` says.
        let tmp = match val(s) {
            I64 => 5,
            F32 => 6,
            F64 => 7,
            _ => 4,
        };
        c.local_set(tmp).local_get(ret).local_get(tmp);
        match (stub.ret, s) {
            // A struct's bytes as they are.
            (Some(CType::Struct(_)), s) => store(&mut c, s, off),
            (_, Scalar::F32) => store(&mut c, s, 0),
            (_, Scalar::F64) | (_, Scalar::I64) | (_, Scalar::U64) => store(&mut c, s, 0),
            // An integer of 32 bits or less, or a pointer, extended to 8
            // bytes as its sign says.
            (_, s) => {
                c.raw(if s.is_signed() { 0xac } else { 0xad });
                store(&mut c, Scalar::I64, 0);
            }
        }
    }
    if frame != 0 {
        c.local_get(buf).i32_const(frame).i32_add().global_set(sp);
    }
    c.end();
    // Locals: the buffer's address (3), then a result of each wasm type
    // (4 to 7).
    let mut b = vec![4, 2, I32, 1, I64, 1, F32, 1, F64];
    b.extend_from_slice(&c.b);
    b
}

/// `module` (a runner linked with the program's C libraries) with a call
/// stub for each of `stubs`, each of `functions` in its function table and
/// [`THUNKS_PER_SIGNATURE`] thunks of each of the callback signatures
/// `callbacks` (`tag::CALLBACK` auxes), and the table of all three that the
/// runner installs. `Err` when the runner does not export one of the
/// functions, or a signature has no wasm32 call.
pub fn add_c_calls(module: &[u8], stubs: &[CStub<'_>], functions: &[CFunction<'_>], callbacks: &[u32]) -> Result<(Vec<u8>, Vec<u8>), String> {
    let runner = Runner::parse(module)?;
    let sp = runner.global("__stack_pointer")?;
    let mut types: Vec<FuncType> = vec![stub_type()];
    let base_types = runner.types.len() as u32;
    let mut funcs = Vec::with_capacity(stubs.len());
    let mut table = Vec::with_capacity(stubs.len() + functions.len());
    for s in stubs {
        let (ty, sret) = c_func_type(s).map_err(|e| format!("calling C with `{}`: {e}", s.key))?;
        let t = match types.iter().position(|t| *t == ty) {
            Some(t) => t,
            None => {
                types.push(ty);
                types.len() - 1
            }
        };
        funcs.push((0, stub_body(s, sret, base_types + t as u32, sp)));
        table.push(runner.next_func() + funcs.len() as u32 - 1);
    }
    for f in functions {
        let (index, actual) = runner.func(f.symbol).map_err(|_| format!("the C function `{}` of `{}` is not in the linked module (is it in the library `--link-static` names?)", f.symbol, f.stem))?;
        let declared = match f.stub {
            Some(k) => Some(c_func_type(&stubs[k])?.0),
            None => None,
        };
        match declared {
            Some(d) if d != *actual => {
                let body = adapter_body(&d, actual, index).ok_or_else(|| format!("the C function `{}` of `{}` is `{actual:?}` on wasm32, which its declaration (`{d:?}`) cannot call: declare its C types", f.symbol, f.stem))?;
                let t = match types.iter().position(|t| *t == d) {
                    Some(t) => t,
                    None => {
                        types.push(d);
                        types.len() - 1
                    }
                };
                funcs.push((t as u32, body));
                table.push(runner.next_func() + funcs.len() as u32 - 1);
            }
            _ => table.push(index),
        }
    }
    let mut thunks = Vec::new();
    if !callbacks.is_empty() {
        let (entry, ty) = runner.func("coil_wasm_thunk").map_err(|_| "this wasm runner has no callback entry (`coil_wasm_thunk`): build it from this coil".to_string())?;
        if *ty != (FuncType { params: vec![I32, I32, I32], results: vec![I64] }) {
            return Err("this wasm runner's `coil_wasm_thunk` has another type: build it from this coil".to_string());
        }
        for &aux in callbacks {
            let (params, ret) = common::decode_callback_sig(aux).ok_or_else(|| format!("callback signature {aux}"))?;
            let ty = thunk_type(&params, ret);
            let t = match types.iter().position(|t| *t == ty) {
                Some(t) => t,
                None => {
                    types.push(ty);
                    types.len() - 1
                }
            };
            for _ in 0..THUNKS_PER_SIGNATURE {
                let slot = thunks.len() as u32;
                // `coil_wasm_thunk(slot, words, n) -> word`.
                funcs.push((t as u32, thunk_body(&params, ret, sp, |c, buf, n| {
                    c.i32_const(slot as i32).local_get(buf).i32_const(n as i32).call(entry);
                })));
                thunks.push((stubs.len() + functions.len() + slot as usize, aux));
                table.push(runner.next_func() + funcs.len() as u32 - 1);
            }
        }
    }
    let base = runner.table_base();
    let merged = runner.merge(&types, &funcs, &table, &[])?;
    let mut blob = LINK_MAGIC.to_vec();
    let put = |b: &mut Vec<u8>, v: u32| b.extend_from_slice(&v.to_le_bytes());
    let put_str = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(&(s.len() as u32).to_le_bytes());
        b.extend_from_slice(s.as_bytes());
    };
    put(&mut blob, stubs.len() as u32);
    for (k, s) in stubs.iter().enumerate() {
        put(&mut blob, base + k as u32);
        put_str(&mut blob, s.key);
    }
    put(&mut blob, functions.len() as u32);
    for (k, f) in functions.iter().enumerate() {
        put(&mut blob, base + (stubs.len() + k) as u32);
        put_str(&mut blob, f.stem);
        put_str(&mut blob, f.symbol);
    }
    put(&mut blob, thunks.len() as u32);
    for &(k, aux) in &thunks {
        put(&mut blob, base + k as u32);
        put(&mut blob, aux);
    }
    Ok((merged, blob))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub<'a>(params: &'a [CType], variadic: Option<&'a [CType]>, ret: Option<&'a CType>) -> CStub<'a> {
        CStub { key: "k", params, variadic, ret }
    }

    #[test]
    fn scalars_pass_as_their_wasm32_types() {
        let params = [CType::Scalar(Scalar::I32), CType::Scalar(Scalar::Ptr), CType::Scalar(Scalar::I64), CType::Scalar(Scalar::F32)];
        let ret = CType::Scalar(Scalar::U8);
        let (ty, sret) = c_func_type(&stub(&params, None, Some(&ret))).unwrap();
        assert_eq!(ty, FuncType { params: vec![I32, I32, I64, F32], results: vec![I32] });
        assert!(!sret);
    }

    #[test]
    fn a_struct_of_one_scalar_passes_as_it_and_others_by_pointer() {
        let one = CType::Struct(CStruct::of(&[Scalar::F64]));
        let two = CType::Struct(CStruct::of(&[Scalar::I32, Scalar::I32]));
        let (ty, sret) = c_func_type(&stub(&[one.clone(), two.clone()], None, Some(&two))).unwrap();
        assert_eq!(ty, FuncType { params: vec![I32, F64, I32], results: vec![] });
        assert!(sret);
        let (ty, sret) = c_func_type(&stub(&[], None, Some(&one))).unwrap();
        assert_eq!(ty, FuncType { params: vec![], results: vec![F64] });
        assert!(!sret);
    }

    #[test]
    fn variadic_arguments_go_through_a_trailing_buffer() {
        let params = [CType::Scalar(Scalar::Ptr)];
        let rest = [CType::Scalar(Scalar::I64)];
        let ret = CType::Scalar(Scalar::I32);
        let (ty, _) = c_func_type(&stub(&params, Some(&rest), Some(&ret))).unwrap();
        assert_eq!(ty, FuncType { params: vec![I32, I32], results: vec![I32] });
        let st = [CType::Struct(CStruct::of(&[Scalar::I32, Scalar::I32]))];
        assert!(c_func_type(&stub(&params, Some(&st), None)).is_err());
    }

    #[test]
    fn a_callback_thunk_has_its_signature_s_wasm32_type() {
        use common::tag;
        let ty = thunk_type(&[tag::INT, tag::USERDATA, tag::FLOAT32, tag::STRING], tag::BOOL);
        assert_eq!(ty, FuncType { params: vec![I64, I32, F32, I32], results: vec![I32] });
        assert_eq!(thunk_type(&[], tag::VOID), FuncType { params: vec![], results: vec![] });
    }

    #[test]
    fn an_adapter_cuts_a_64_bit_integer_for_a_32_bit_one_only() {
        let declared = FuncType { params: vec![I64, F64], results: vec![I64] };
        let actual = FuncType { params: vec![I32, F64], results: vec![I32] };
        assert!(adapter_body(&declared, &actual, 7).is_some());
        let floats = FuncType { params: vec![F64, F64], results: vec![I32] };
        assert!(adapter_body(&declared, &floats, 7).is_none());
        assert!(adapter_body(&actual, &declared, 7).is_none());
    }
}

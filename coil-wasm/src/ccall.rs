//! Calls of C linked into the module (#3515), with the wasm32 C ABI
//! (clang's): an integer of 32 bits or less, a pointer and a `bool` as an
//! `i32`, a 64-bit integer as an `i64`, `float` and `double` as themselves, a
//! struct of a single scalar as that scalar and any other struct by a
//! pointer to its bytes. A struct result of more than one scalar goes
//! through a pointer the caller passes first. The arguments after `...` go in
//! a buffer, each at its alignment, whose address is the last argument.

use common::c_abi::{CStruct, CType, Scalar};

use crate::enc::{self, Code, F64, I32, I64};
use crate::module::FuncType;

/// `f32`.
const F32: u8 = 0x7d;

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

/// The C signature a call passes its arguments with.
pub struct CStub<'a> {
    pub params: &'a [CType],
    pub variadic: Option<&'a [CType]>,
    pub ret: Option<&'a CType>,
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
    if stub.variadic.is_some() {
        params.push(I32);
    }
    Ok((FuncType { params, results }, sret))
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
#[cfg(test)]
mod tests {
    use super::*;

    fn stub<'a>(params: &'a [CType], variadic: Option<&'a [CType]>, ret: Option<&'a CType>) -> CStub<'a> {
        CStub { params, variadic, ret }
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

//! A packaged program's `extern fn`s as exports of its module (#3516): a
//! host page or runtime calls each by its C name, with the C signature on
//! wasm32, after `_start` returned.
//!
//! Each export is a small function of the module, as the native backend's
//! thunk ([`coil_native`'s `thunk_body`]) is: it stores its arguments as
//! words on the shadow stack, then the layout ids of its structs, and calls
//! the runtime's `coil_rt::wasi_export(ctx, pc, signature, words, n)`, which
//! runs the body; the result word goes back in the C type.

use common::{ExportSig, ExportType};

use crate::enc::{self, Code, F64, I32, I64};
use crate::module::FuncType;

/// One `extern fn` to export: its body's id and its signature.
pub struct WasmExport<'a> {
    pub pc: u32,
    pub sig: &'a ExportSig,
}

/// The wasm type a C value of `t` has on wasm32 (pointers are 32 bits).
fn c_type(t: ExportType) -> Option<u8> {
    match t {
        ExportType::Void => None,
        ExportType::Int | ExportType::Handle => Some(I64),
        ExportType::Float => Some(F64),
        ExportType::Bool | ExportType::Ptr | ExportType::String | ExportType::Struct(_) => Some(I32),
    }
}

/// The C function's wasm type: its parameters, a trailing `T *out` for a
/// struct result (which then returns nothing), and its result.
pub(crate) fn export_type(sig: &ExportSig) -> FuncType {
    let mut params: Vec<u8> = sig.params.iter().filter_map(|&t| c_type(t)).collect();
    let results = match sig.ret {
        ExportType::Struct(_) => {
            params.push(I32);
            Vec::new()
        }
        t => c_type(t).into_iter().collect(),
    };
    FuncType { params, results }
}

/// What an export calls: the body of `coil_rt::wasi_export(ctx, pc,
/// signature, words, n)`, with the context at this address.
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub func: u32,
    pub ctx: u32,
}

/// The body of export `x` of wasm type `ty`.
pub(crate) fn body(ty: &FuncType, x: &WasmExport<'_>, word: u64, call: Entry, sp: u32) -> Vec<u8> {
    let n = ty.params.len() as u32;
    let ids = x.sig.struct_ids();
    // 16-byte aligned, as the shadow stack is.
    let frame = (((n as usize + ids.len()).max(1) * 8 + 15) & !15) as i32;
    // Locals past the parameters: the frame's address, the result word.
    let (at, out) = (n, n + 1);
    let mut c = Code::default();
    c.global_get(sp).i32_const(frame).i32_sub().local_tee(at).global_set(sp);
    for (k, &p) in ty.params.iter().enumerate() {
        c.local_get(at).local_get(k as u32);
        match p {
            F64 => {
                // i64.reinterpret_f64
                c.raw(0xbd);
            }
            I32 => {
                // i64.extend_i32_u: a pointer, or a C `bool` (0 or 1).
                c.raw(0xad);
            }
            _ => {}
        }
        c.i64_store(k as u32 * 8);
    }
    for (k, &id) in ids.iter().enumerate() {
        c.local_get(at).i64_const(i64::from(id)).i64_store((n as usize + k) as u32 * 8);
    }
    c.i64_const(i64::from(call.ctx));
    c.i64_const(i64::from(x.pc)).i64_const(word as i64).local_get(at);
    c.raw(enc::I64_EXTEND_I32_U);
    c.i64_const(i64::from(n)).call(call.func).local_set(out);
    c.local_get(at).i32_const(frame).i32_add().global_set(sp);
    match ty.results.first() {
        None => {}
        Some(&F64) => {
            // f64.reinterpret_i64
            c.local_get(out).raw(0xbf);
        }
        Some(&I32) => {
            // i32.wrap_i64
            c.local_get(out).raw(0xa7);
        }
        Some(_) => {
            c.local_get(out);
        }
    }
    c.end();
    let mut b = Vec::new();
    // Two local groups: the frame's address, the result word.
    enc::uleb(&mut b, 2);
    b.extend_from_slice(&[1, I32, 1, I64]);
    b.extend_from_slice(&c.b);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_struct_result_is_written_through_a_trailing_pointer() {
        let sig = ExportSig { params: vec![ExportType::Int, ExportType::String], ret: ExportType::Struct(3) };
        assert_eq!(export_type(&sig), FuncType { params: vec![I64, I32, I32], results: vec![] });
        let sig = ExportSig { params: vec![ExportType::Float, ExportType::Bool], ret: ExportType::Float };
        assert_eq!(export_type(&sig), FuncType { params: vec![F64, I32], results: vec![F64] });
        let sig = ExportSig { params: vec![], ret: ExportType::Void };
        assert_eq!(export_type(&sig), FuncType { params: vec![], results: vec![] });
    }
}

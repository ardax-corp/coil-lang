//! C calls and callbacks through code the native engine generates
//! (`coil-native`'s Cranelift call stubs and callback thunks), so the
//! runtime's own extern calls need no libffi (docs/internals/c-abi-layer.md,
//! step 4). `machine` cannot depend on the code generator: the engine
//! installs its makers here, as it installs the FFI hook.

use std::ffi::c_void;
use std::sync::OnceLock;

use common::c_abi::{CStruct, CType, Scalar};

use super::signature::FfiError;
use crate::memory::{CStructLayout, FfiType};

/// A call stub: calls the C function at `addr` with the arguments whose
/// bytes `args` points at (one pointer per argument: a scalar's storage at
/// its C size, a struct's C bytes) and stores the result at `ret`: an
/// integer extended to 8 bytes as its type's sign says, a `double` (or a C
/// `float`, in its first four bytes) in 8, a struct's bytes (at least 32
/// bytes and the struct's size, plus 8).
pub type CallStub = unsafe extern "C" fn(addr: *const c_void, args: *const *const u8, ret: *mut u8);

/// The C signature of a call: its declared parameters, a variadic call's
/// arguments after `...` (as C's default promotions make them), and its
/// result (`None`: `void`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct StubSig {
    pub params: Vec<CType>,
    pub variadic: Option<Vec<CType>>,
    pub ret: Option<CType>,
}

/// Makes (or finds) the stub for a signature.
pub type StubMaker = fn(&StubSig) -> Result<CallStub, String>;

/// Makes (or finds) a C function pointer of callback signature `aux` that
/// passes its arguments as words to [`coil_ffi_thunk_entry`] with `state`
/// (a [`ThunkState`]). It lives as long as the process.
pub type ThunkMaker = fn(state: u64, aux: u32) -> Result<*const c_void, String>;

/// What a callback thunk calls: the body at `offset` of `program`, with
/// callback signature `aux`, through `call`.
pub struct ThunkState {
    program: *mut c_void,
    offset: u32,
    aux: u32,
    call: super::ProgramCallFn,
}

/// A callback thunk's call into the program: `state` is its
/// [`ThunkState`], `words` its `n` C arguments as words (an integer or
/// pointer as its bits, a `double`'s bits, a C `float` widened, a `bool` 0
/// or 1); its result word the same way.
///
/// # Safety
/// `state` is a live [`ThunkState`]; `words` points at `n` words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_ffi_thunk_entry(state: u64, _aux: u64, words: *const u64, n: u64) -> u64 {
    // SAFETY: the thunk passes the state it was made for.
    let s = unsafe { &*(state as *const ThunkState) };
    // SAFETY: as the caller promises.
    unsafe { (s.call)(s.program, s.offset, s.aux, words, n as usize) }
}

static STUBS: OnceLock<StubMaker> = OnceLock::new();
static THUNKS: OnceLock<ThunkMaker> = OnceLock::new();

/// Install the native engine's stub and thunk makers (once per process; a
/// later call changes nothing).
pub fn install_call_stubs(stubs: StubMaker, thunks: ThunkMaker) {
    let _ = STUBS.set(stubs);
    let _ = THUNKS.set(thunks);
}

/// Whether the native engine installed its makers.
pub(crate) fn installed() -> bool {
    STUBS.get().is_some()
}

/// The stub for `sig` (the native engine installed its maker).
pub(crate) fn call_stub(sig: &StubSig) -> Result<CallStub, FfiError> {
    let make = STUBS.get().ok_or_else(|| FfiError::Unsupported("extern calls need the native engine".into()))?;
    make(sig).map_err(FfiError::Unsupported)
}

/// A C function pointer that runs the body at `offset` of `program` with
/// callback signature `aux` through `call` (the native engine installed
/// its maker). Each state is kept for the process, as its thunk is: one
/// per (program, body, signature).
pub(crate) fn callback_thunk(program: *mut c_void, offset: u32, aux: u32, call: super::ProgramCallFn) -> Result<*const c_void, FfiError> {
    use std::collections::HashMap;
    use std::sync::Mutex;
    /// Each (program, body, signature, call)'s state, as an address.
    type States = HashMap<(usize, u32, u32, usize), u64>;
    static STATES: Mutex<Option<States>> = Mutex::new(None);
    let make = THUNKS.get().ok_or_else(|| FfiError::Unsupported("callbacks need the native engine".into()))?;
    let state = {
        let mut states = STATES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *states.get_or_insert_with(HashMap::new).entry((program as usize, offset, aux, call as usize)).or_insert_with(|| {
            Box::into_raw(Box::new(ThunkState { program, offset, aux, call })) as u64
        })
    };
    make(state, aux).map_err(FfiError::Unsupported)
}

/// The C type an argument or result of FFI type `ty` is: pointers for
/// everything passed by address.
pub(crate) fn c_type(ty: FfiType, layouts: &[CStructLayout]) -> Result<CType, FfiError> {
    Ok(match ty {
        FfiType::Struct(id) => CType::Struct(c_struct(id, layouts)?),
        _ => CType::Scalar(c_scalar(ty).ok_or_else(|| FfiError::Unsupported(format!("`{ty:?}` has no C calling convention here")))?),
    })
}

/// A scalar FFI type's C scalar (`bool` a byte; everything passed by
/// address a pointer).
fn c_scalar(ty: FfiType) -> Option<Scalar> {
    Some(match ty {
        FfiType::Int => Scalar::I64,
        FfiType::UInt64 => Scalar::U64,
        FfiType::Float => Scalar::F64,
        FfiType::Float32 => Scalar::F32,
        FfiType::Bool | FfiType::UInt8 => Scalar::U8,
        FfiType::Int8 => Scalar::I8,
        FfiType::Int16 => Scalar::I16,
        FfiType::UInt16 => Scalar::U16,
        FfiType::Int32 => Scalar::I32,
        FfiType::UInt32 => Scalar::U32,
        FfiType::String
        | FfiType::Ptr
        | FfiType::Callback(_)
        | FfiType::Bytes
        | FfiType::ConstBytes
        | FfiType::Floats32
        | FfiType::Structs(_)
        | FfiType::ConstStructs(_)
        | FfiType::StructRef(_)
        | FfiType::StructMut(_)
        | FfiType::Ints(_)
        | FfiType::Strings => Scalar::Ptr,
        FfiType::Void | FfiType::Struct(_) | FfiType::Array(..) => return None,
    })
}

/// Struct `id` flattened to its scalar fields at their byte offsets
/// (nested structs and C arrays in place).
fn c_struct(id: u32, layouts: &[CStructLayout]) -> Result<CStruct, FfiError> {
    fn walk(id: u32, base: u32, layouts: &[CStructLayout], out: &mut Vec<(u32, Scalar)>, depth: u32) -> Result<(), FfiError> {
        let layout = layouts.get(id as usize).filter(|_| depth <= 64).ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
        for ((_, fty), &off) in layout.fields.iter().zip(&layout.offsets) {
            let at = base + off as u32;
            match *fty {
                FfiType::Struct(sub) => walk(sub, at, layouts, out, depth + 1)?,
                FfiType::Array(..) => {
                    let (elem, len) = fty.as_array().ok_or_else(|| FfiError::Unsupported("a C array field".into()))?;
                    let s = c_scalar(elem).ok_or_else(|| FfiError::Unsupported(format!("a C array of `{elem:?}`")))?;
                    out.extend((0..len as u32).map(|i| (at + i * s.size(), s)));
                }
                f => out.push((at, c_scalar(f).ok_or_else(|| FfiError::Unsupported(format!("field type `{f:?}`")))?)),
            }
        }
        Ok(())
    }
    let layout = layouts.get(id as usize).ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
    let mut fields = Vec::new();
    walk(id, 0, layouts, &mut fields, 0)?;
    fields.sort_by_key(|&(off, _)| off);
    Ok(CStruct { size: layout.size as u32, align: layout.align.max(1) as u32, fields })
}

//! C calls and callbacks through code the native engine generates
//! (`coil-native`'s Cranelift call stubs and callback thunks): the
//! runtime's own extern calls (docs/internals/c-abi-layer.md). `machine`
//! cannot depend on the code generator: the engine installs its makers
//! here, as it installs the FFI hook. Without them (comptime in the
//! compiler, a bare `coil-mir-interp`) an extern call is an error.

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

impl StubSig {
    /// The text a wasm module's table of call stubs names this signature by
    /// (`coil_wasm::add_c_calls`): the same in `coil` and in the runner.
    pub fn key(&self) -> String {
        format!("{self:?}")
    }

    /// The signature of a call of `args` (`variadic`: the types after
    /// `...`, promoted) returning `ret`, with the program's struct
    /// `layouts`.
    pub fn of(args: &[FfiType], variadic: Option<&[FfiType]>, ret: FfiType, layouts: &[CStructLayout]) -> Result<Self, FfiError> {
        let c = |t: &FfiType| c_type(*t, layouts);
        Ok(StubSig {
            params: args.iter().map(c).collect::<Result<_, _>>()?,
            variadic: variadic.map(|v| v.iter().map(c).collect::<Result<_, _>>()).transpose()?,
            ret: if ret == FfiType::Void { None } else { Some(c_type(ret, layouts)?) },
        })
    }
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

/// The stub for `sig` (the native engine installed its maker).
pub(crate) fn call_stub(sig: &StubSig) -> Result<CallStub, FfiError> {
    #[cfg(test)]
    test_stubs::install();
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
    #[cfg(test)]
    test_stubs::install();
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

/// `machine`'s own tests have no native engine: stubs and thunks through
/// libffi (a dev-dependency only), with the same contract as the engine's.
#[cfg(test)]
mod test_stubs {
    use std::cell::RefCell;
    use std::ffi::c_void;

    use common::c_abi::{CType, Scalar};
    use libffi::middle::{Cif, ClosureOnce, Type};

    use super::{CallStub, StubSig};

    thread_local! {
        /// The CIF of the stub made last on this thread: a call makes its
        /// stub right before it calls it.
        static CIF: RefCell<Option<Cif>> = const { RefCell::new(None) };
    }

    pub(super) fn install() {
        super::install_call_stubs(make_stub, make_thunk);
    }

    fn scalar(s: Scalar) -> Type {
        match s {
            Scalar::I8 => Type::i8(),
            Scalar::U8 => Type::u8(),
            Scalar::I16 => Type::i16(),
            Scalar::U16 => Type::u16(),
            Scalar::I32 => Type::i32(),
            Scalar::U32 => Type::u32(),
            Scalar::I64 => Type::i64(),
            Scalar::U64 => Type::u64(),
            Scalar::F32 => Type::f32(),
            Scalar::F64 => Type::f64(),
            Scalar::Ptr => Type::pointer(),
        }
    }

    fn ty(c: &CType) -> Type {
        match c {
            CType::Scalar(s) => scalar(*s),
            CType::Struct(st) => Type::structure(st.fields.iter().map(|&(_, s)| scalar(s))),
        }
    }

    fn make_stub(sig: &StubSig) -> Result<CallStub, String> {
        let ret = sig.ret.as_ref().map_or_else(Type::void, ty);
        let mut args: Vec<Type> = sig.params.iter().map(ty).collect();
        let cif = match &sig.variadic {
            Some(tail) => {
                let n = args.len();
                args.extend(tail.iter().map(ty));
                Cif::new_variadic(args, n, ret)
            }
            None => Cif::new(args, ret),
        };
        CIF.with_borrow_mut(|c| *c = Some(cif));
        Ok(stub)
    }

    unsafe extern "C" fn stub(addr: *const c_void, args: *const *const u8, ret: *mut u8) {
        CIF.with_borrow(|cif| {
            let cif = cif.as_ref().expect("a stub was made for this call");
            // SAFETY: the arguments were packed for this CIF's signature;
            // `addr` is a C function of it.
            unsafe { libffi::raw::ffi_call(cif.as_raw_ptr(), Some(std::mem::transmute::<*const c_void, unsafe extern "C" fn()>(addr)), ret.cast(), args as *mut *mut c_void) };
        });
    }

    struct Thunk {
        state: u64,
        aux: u32,
        params: Vec<u32>,
        ret: u32,
    }

    unsafe extern "C" fn trampoline(_cif: &libffi::low::ffi_cif, result: &mut u64, args: *const *const c_void, t: &mut Option<Thunk>) {
        use common::tag;
        let Some(t) = t.as_ref() else { return };
        let mut words = [0u64; common::CALLBACK_MAX_PARAMS];
        for (i, &p) in t.params.iter().enumerate() {
            // SAFETY: libffi passes one pointer per parameter.
            let at = unsafe { *args.add(i) };
            words[i] = unsafe {
                match p {
                    tag::FLOAT => (*(at as *const f64)).to_bits(),
                    tag::FLOAT32 => f64::from(*(at as *const f32)).to_bits(),
                    tag::BOOL => u64::from(*(at as *const u8) != 0),
                    _ => *(at as *const i64) as u64,
                }
            };
        }
        // SAFETY: the state is the one the thunk was made for.
        let r = unsafe { super::coil_ffi_thunk_entry(t.state, u64::from(t.aux), words.as_ptr(), t.params.len() as u64) };
        *result = if t.ret == tag::FLOAT32 { u64::from((f64::from_bits(r) as f32).to_bits()) } else { r };
    }

    fn make_thunk(state: u64, aux: u32) -> Result<*const c_void, String> {
        use common::tag;
        let (params, ret) = common::decode_callback_sig(aux).ok_or_else(|| format!("callback signature {aux}"))?;
        let t = |p: u32| match p {
            tag::FLOAT => Type::f64(),
            tag::FLOAT32 => Type::f32(),
            tag::BOOL => Type::u8(),
            tag::VOID => Type::void(),
            _ => Type::i64(),
        };
        let cif = Cif::new(params.iter().map(|&p| t(p)), t(ret));
        let closure = ClosureOnce::new(cif, trampoline, Thunk { state, aux, params, ret });
        let code = *closure.code_ptr() as *const c_void;
        // Kept for the process, as the engine's thunks are.
        std::mem::forget(closure);
        Ok(code)
    }
}

/// A wasm module's call stubs, by [`StubSig::key`]: functions packaging
/// appended (`coil_wasm::add_c_calls`), whose table indices are their
/// addresses.
#[cfg(target_family = "wasm")]
static WASM_STUBS: OnceLock<std::collections::HashMap<String, usize>> = OnceLock::new();

/// The stub packaging made for `sig`.
#[cfg(target_family = "wasm")]
fn wasm_stub(sig: &StubSig) -> Result<CallStub, String> {
    let at = WASM_STUBS.get().and_then(|s| s.get(&sig.key()).copied());
    let at = at.ok_or_else(|| format!("no call stub for the C signature {sig:?}: packaging makes one for each call the program declares"))?;
    // SAFETY: on wasm a function pointer is its table index, and packaging
    // put a function of `CallStub`'s type there.
    Ok(unsafe { std::mem::transmute::<usize, CallStub>(at) })
}

/// A wasm module's callback thunks: functions packaging appended, a few of
/// each callback signature the program passes, each calling
/// [`coil_wasm_thunk`] with its slot.
#[cfg(target_family = "wasm")]
struct WasmThunks {
    /// Each slot's thunk: its callback signature and table index.
    slots: Vec<(u32, usize)>,
    /// Each slot's [`ThunkState`], once [`wasm_thunk`] gave it out.
    states: Vec<std::sync::atomic::AtomicU64>,
}

#[cfg(target_family = "wasm")]
static WASM_THUNKS: OnceLock<WasmThunks> = OnceLock::new();

/// A free thunk of signature `aux`, now calling `state`. Each state comes
/// here once ([`callback_thunk`] keeps it), so a slot is taken for good.
#[cfg(target_family = "wasm")]
fn wasm_thunk(state: u64, aux: u32) -> Result<*const c_void, String> {
    use std::sync::atomic::Ordering;
    let t = WASM_THUNKS.get().ok_or("no callback thunks in this module")?;
    let mut made = 0;
    for (slot, &(a, at)) in t.slots.iter().enumerate() {
        if a != aux {
            continue;
        }
        made += 1;
        if t.states[slot].compare_exchange(0, state, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            return Ok(at as *const c_void);
        }
    }
    let sig = common::decode_callback_sig(aux);
    Err(if made == 0 {
        format!("no callback thunk of signature {sig:?}: packaging makes them for each callback type the program's extern calls take")
    } else {
        format!("more than {made} different functions passed to C as callbacks of signature {sig:?}, which is all a wasm module has")
    })
}

/// What the callback thunk in `slot` calls: its state's body, on its `n`
/// argument words at `words` ([`coil_ffi_thunk_entry`]).
///
/// # Safety
/// `words` points at `n` words.
#[cfg(target_family = "wasm")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn coil_wasm_thunk(slot: u32, words: *const u64, n: u32) -> u64 {
    use std::sync::atomic::Ordering;
    let Some(t) = WASM_THUNKS.get() else { return 0 };
    let (Some(&(aux, _)), Some(state)) = (t.slots.get(slot as usize), t.states.get(slot as usize)) else { return 0 };
    let state = state.load(Ordering::Acquire);
    if state == 0 {
        return 0;
    }
    // SAFETY: the state is a live `ThunkState`; the words as the caller promises.
    unsafe { coil_ffi_thunk_entry(state, u64::from(aux), words, u64::from(n)) }
}

/// Install what packaging linked into this wasm module (#3515): its call
/// stubs, the C functions in its table and its callback thunks, from the
/// table `coil_wasm::add_c_calls` wrote. `Err` when `blob` is not one.
#[cfg(target_family = "wasm")]
pub fn install_wasm_link(blob: &[u8]) -> Result<(), String> {
    use std::collections::HashMap;
    struct R<'a>(&'a [u8]);
    impl R<'_> {
        fn u32(&mut self) -> Result<u32, String> {
            let (h, t) = self.0.split_first_chunk::<4>().ok_or("truncated link table")?;
            self.0 = t;
            Ok(u32::from_le_bytes(*h))
        }
        fn str(&mut self) -> Result<String, String> {
            let n = self.u32()? as usize;
            let s = self.0.get(..n).ok_or("truncated link table")?;
            self.0 = &self.0[n..];
            Ok(String::from_utf8_lossy(s).into_owned())
        }
    }
    let mut r = R(blob.strip_prefix(b"CFF2").ok_or("not a link table")?);
    let mut stubs = HashMap::new();
    for _ in 0..r.u32()? {
        let at = r.u32()? as usize;
        stubs.insert(r.str()?, at);
    }
    let mut libs: HashMap<String, super::StaticLibrary> = HashMap::new();
    for _ in 0..r.u32()? {
        let at = r.u32()? as usize;
        let stem = r.str()?;
        libs.entry(stem).or_default().insert(r.str()?, at);
    }
    let mut slots = Vec::new();
    for _ in 0..r.u32()? {
        let at = r.u32()? as usize;
        slots.push((r.u32()?, at));
    }
    let states = slots.iter().map(|_| std::sync::atomic::AtomicU64::new(0)).collect();
    let _ = WASM_STUBS.set(stubs);
    let _ = WASM_THUNKS.set(WasmThunks { slots, states });
    super::static_libs::install_libraries(libs);
    install_call_stubs(wasm_stub, wasm_thunk);
    Ok(())
}

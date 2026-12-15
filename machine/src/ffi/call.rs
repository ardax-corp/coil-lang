//! libffi call preparation and invocation.

use std::ffi::{c_char, c_void, CStr};

use common::Value;
use libffi::middle::{Arg, Cif, CodePtr, Type};

use crate::memory::{CStructLayout, FfiType, Heap, ObjString, Object};

use super::direct::{
    SizedInts, StructArray, StructBack, store_struct_element, struct_array_elements, array_buffer_from_value, byte_arg_from_value, copy_array_buffers_back, copy_byte_buffers_back, copy_singles_buffers_back,
    singles_arg_from_value,
};
use super::signature::{FfiError, FfiSignature};

pub struct PreparedCall {
    pub cif: Cif,
    pub addr: CodePtr,
}

impl PreparedCall {
    /// The C function's address, for a direct call.
    pub fn address(&self) -> u64 {
        self.addr.as_ptr() as u64
    }

    /// This call's signature at the C function `addr` (a function pointer
    /// call, #3272).
    pub fn at(&self, addr: u64) -> PreparedCall {
        PreparedCall { cif: self.cif.clone(), addr: CodePtr::from_ptr(addr as *mut c_void) }
    }
}

pub struct InvokeContext {
    heap: *mut Heap,
    struct_layouts: *const CStructLayout,
    struct_layouts_len: usize,
    /// Packed byte arrays may be lent to C in place (see
    /// [`Self::lending_arrays`]).
    lend_arrays: bool,
}

impl InvokeContext {
    pub fn new(heap: *mut Heap, struct_layouts: &[CStructLayout]) -> Self {
        Self {
            heap,
            struct_layouts: struct_layouts.as_ptr(),
            struct_layouts_len: struct_layouts.len(),
            lend_arrays: false,
        }
    }

    /// Lend packed `Bytes` / `ConstBytes` arrays to C in place instead of
    /// copying them. Only sound when no coil code can run during the call
    /// (no callback closure exists), since that code could grow, unpack or
    /// free the array under C.
    pub fn lending_arrays(mut self, lend: bool) -> Self {
        self.lend_arrays = lend;
        self
    }

    fn heap(&mut self) -> &mut Heap {
        // SAFETY: runtime is single-threaded; reentrant callbacks may borrow the heap
        // while libffi is active, so this cannot overlap with `&mut Heap` borrows
        // held across the native call.
        unsafe { &mut *self.heap }
    }

    fn layouts(&self) -> &[CStructLayout] {
        unsafe { std::slice::from_raw_parts(self.struct_layouts, self.struct_layouts_len) }
    }

    /// The struct layouts, not tied to a borrow of `self`, so a call can
    /// hold them while it borrows the heap through `self` (#3321: copying
    /// the whole table per struct argument made each call cost O(every
    /// struct in the program)).
    fn layouts_for_call<'a>(&self) -> &'a [CStructLayout] {
        // SAFETY: the runtime keeps its layout table alive and unchanged
        // for the whole call (the same assumption `layouts` makes).
        unsafe { std::slice::from_raw_parts(self.struct_layouts, self.struct_layouts_len) }
    }
}

fn ffi_type_to_libffi(ty: FfiType, layouts: &[CStructLayout]) -> Result<Type, FfiError> {
    match ty {
        FfiType::Int => Ok(Type::i64()),
        FfiType::Float => Ok(Type::f64()),
        FfiType::Float32 => Ok(Type::f32()),
        FfiType::String
        | FfiType::Ptr
        | FfiType::Bytes
        | FfiType::ConstBytes
        | FfiType::Floats32
        | FfiType::Ints(_)
        | FfiType::Strings
        | FfiType::Structs(_)
        | FfiType::ConstStructs(_)
        | FfiType::StructRef(_)
        | FfiType::StructMut(_)
        | FfiType::Callback(_) => {
            Ok(Type::pointer())
        }
        FfiType::Void => Ok(Type::void()),
        FfiType::Bool => Ok(Type::u8()),
        FfiType::Int8 => Ok(Type::i8()),
        FfiType::Int16 => Ok(Type::i16()),
        FfiType::Int32 => Ok(Type::i32()),
        FfiType::UInt8 => Ok(Type::u8()),
        FfiType::UInt16 => Ok(Type::u16()),
        FfiType::UInt32 => Ok(Type::u32()),
        FfiType::UInt64 => Ok(Type::u64()),
        FfiType::Struct(id) => {
            let layout = layouts
                .get(id as usize)
                .ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
            let fields: Result<Vec<Type>, FfiError> = layout
                .fields
                .iter()
                .map(|(_, fty)| ffi_type_to_libffi(*fty, layouts))
                .collect();
            Ok(Type::structure(fields?))
        }
        // libffi has no array type: a C array lays out (and classifies)
        // as a struct of its elements.
        FfiType::Array(..) => {
            let (elem, len) = ty.as_array().expect("an array");
            let elem = ffi_type_to_libffi(elem, layouts)?;
            Ok(Type::structure(std::iter::repeat_n(elem, len)))
        }
    }
}

pub fn prepare_cif(
    sig: &FfiSignature,
    layouts: &[CStructLayout],
) -> Result<PreparedCall, FfiError> {
    let arg_types: Result<Vec<Type>, FfiError> = sig
        .args
        .iter()
        .copied()
        .map(|t| ffi_type_to_libffi(t, layouts))
        .collect();
    let ret_type = ffi_type_to_libffi(sig.ret, layouts)?;
    let cif = Cif::new(arg_types?, ret_type);
    Ok(PreparedCall {
        cif,
        addr: CodePtr::from_ptr(std::ptr::null_mut()),
    })
}

/// Prepare a per-invoke CIF for a C varargs call (`ffi_prep_cif_var`).
pub fn prepare_variadic_cif(
    arg_types: &[FfiType],
    nfixed: usize,
    ret: FfiType,
    layouts: &[CStructLayout],
) -> Result<Cif, FfiError> {
    if nfixed > arg_types.len() {
        return Err(FfiError::ArityMismatch {
            expected: nfixed,
            got: arg_types.len(),
        });
    }
    let libffi_args: Result<Vec<Type>, FfiError> = arg_types
        .iter()
        .copied()
        .map(|t| ffi_type_to_libffi(t, layouts))
        .collect();
    let ret_type = ffi_type_to_libffi(ret, layouts)?;
    Ok(Cif::new_variadic(libffi_args?, nfixed, ret_type))
}

/// Default C argument promotions for the `...` region.
pub fn promote_variadic_arg_type(ty: FfiType) -> FfiType {
    match ty {
        FfiType::Bool | FfiType::Int8 | FfiType::Int16 | FfiType::UInt8 | FfiType::UInt16 => {
            FfiType::Int
        }
        // C promotes a `float` passed through `...` to `double`.
        FfiType::Float32 => FfiType::Float,
        // Float is already f64 in our ABI mapping (matches `float` → `double` promotion).
        other => other,
    }
}

pub fn prepare_cif_for_symbol(
    sig: &FfiSignature,
    library: &libloading::Library,
    symbol: &str,
    layouts: &[CStructLayout],
) -> Result<PreparedCall, FfiError> {
    // Variadic: resolve symbol now; CIF is rebuilt per invoke. We still
    // prepare a fixed-prefix CIF as a placeholder so `PreparedCall` stays
    // uniform (call path ignores it when `sig.variadic`).
    let mut prepared = prepare_cif(sig, layouts)?;
    prepared.addr = resolve_symbol(library, symbol)?;
    Ok(prepared)
}

pub fn resolve_symbol(library: &libloading::Library, symbol: &str) -> Result<CodePtr, FfiError> {
    type FnPtr = unsafe extern "C" fn();
    let sym_bytes: &[u8] = symbol.as_bytes();
    let sym: libloading::Symbol<FnPtr> = unsafe {
        library
            .get(sym_bytes)
            .map_err(|_| FfiError::SymbolNotFound {
                name: symbol.to_string(),
            })?
    };
    let ptr: *mut c_void = unsafe { std::mem::transmute(sym.into_raw()) };
    Ok(CodePtr::from_ptr(ptr))
}

fn intern_string_arg(heap: &mut Heap, value: &Value) -> Result<*const c_char, FfiError> {
    let raw = value.bits();
    if raw == 0 {
        return heap
            .intern_ffi_bytes(b"")
            .map_err(|_| FfiError::InteriorNul);
    }
    match heap.cstr_from_addr(raw) {
        Ok(Some(p)) => Ok(p),
        Ok(None) => heap
            .intern_ffi_bytes(b"")
            .map_err(|_| FfiError::InteriorNul),
        Err(crate::memory::InteriorNul) => Err(FfiError::InteriorNul),
    }
}

struct FfiStringReset {
    heap: *mut Heap,
}

impl Drop for FfiStringReset {
    fn drop(&mut self) {
        unsafe {
            (*self.heap).reset_ffi_strings();
        }
    }
}

/// The slot of `layout`'s field `i` in a record: records are slotted
/// objects whose slots are their fields sorted by name.
fn struct_record_slot(layout: &CStructLayout, i: usize) -> usize {
    layout.slots.get(i).copied().unwrap_or_else(|| {
        let name = &layout.fields[i].0;
        layout.fields.iter().filter(|(f, _)| f < name).count()
    })
}

fn instance_field(heap: &mut Heap, addr: u64, layout: &CStructLayout, i: usize) -> Result<Value, FfiError> {
    let fname = &layout.fields[i].0;
    let obj = heap
        .find_object_by_addr(addr)
        .ok_or_else(|| FfiError::Unsupported("struct value not found on heap".into()))?;
    match obj {
        // A record: the field's slot.
        Object::Instance(gc) => gc
            .as_ref()
            .slot(struct_record_slot(layout, i))
            .ok_or_else(|| FfiError::Unsupported(format!("missing field `{fname}`"))),
        _ => Err(FfiError::Unsupported(
            "struct argument must be a record/dict instance".into(),
        )),
    }
}

fn put_bytes(buf: &mut [u8], offset: usize, src: &[u8]) -> Result<(), FfiError> {
    let end = offset
        .checked_add(src.len())
        .ok_or_else(|| FfiError::Unsupported("struct field offset overflow".into()))?;
    if end > buf.len() {
        return Err(FfiError::Unsupported("struct pack buffer too small".into()));
    }
    buf[offset..end].copy_from_slice(src);
    Ok(())
}

/// What a call's `readonly` struct fields lend C (#3272): each buffer
/// lives until the call returns, then goes with this.
#[derive(Default)]
pub struct Lends {
    words: Vec<Vec<u64>>,
    bytes: Vec<Vec<u8>>,
    singles: Vec<Vec<f32>>,
    ints: Vec<SizedInts>,
}

impl Lends {
    /// `n` bytes of zeroed, word-aligned storage that lives as long as this.
    fn block(&mut self, n: usize) -> &mut [u8] {
        self.words.push(vec![0u64; n.div_ceil(8).max(1)]);
        let w = self.words.last_mut().expect("just pushed");
        // SAFETY: the words hold at least `n` bytes.
        unsafe { std::slice::from_raw_parts_mut(w.as_mut_ptr().cast::<u8>(), n) }
    }
}

/// Whether `val` is an empty `Vec`, which a lending field passes as `NULL`.
fn lends_nothing(heap: &Heap, val: &Value) -> bool {
    val.bits() == 0 || matches!(heap.find_object_by_addr(val.bits()), Some(Object::Array(gc)) if gc.as_ref().is_empty())
}

/// A `readonly` struct field's C pointer (#3272): the data it lends, made
/// for the call in `lends`; `NULL` for an empty `Vec`.
fn lend_field(heap: &mut Heap, val: &Value, fty: FfiType, layouts: &[CStructLayout], lends: &mut Lends) -> Result<u64, FfiError> {
    if !matches!(fty, FfiType::StructRef(_)) && lends_nothing(heap, val) {
        return Ok(0);
    }
    let layout_of = |id: u32| {
        layouts
            .get(id as usize)
            .cloned()
            .ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))
    };
    Ok(match fty {
        FfiType::StructRef(id) | FfiType::ConstStructs(id) => {
            let layout = layout_of(id)?;
            let elements = match fty {
                FfiType::StructRef(_) => vec![*val],
                _ => struct_array_elements(heap, val)?,
            };
            let mut packed = vec![0u8; layout.size * elements.len()];
            let mut buf = Vec::new();
            for (k, e) in elements.iter().enumerate() {
                pack_struct(heap, e, &layout, layouts, &mut buf, lends)?;
                packed[k * layout.size..(k + 1) * layout.size].copy_from_slice(&buf);
            }
            let block = lends.block(packed.len());
            block.copy_from_slice(&packed);
            block.as_ptr() as u64
        }
        FfiType::Ints(aux) => {
            let mut ints = SizedInts::pack(heap, val, aux | common::INTS_CONST)?;
            let p = ints.as_mut_ptr() as u64;
            lends.ints.push(ints);
            p
        }
        FfiType::ConstBytes => byte_arg_from_value(heap, val, false, false, &mut lends.bytes)?.0 as u64,
        FfiType::Floats32 => singles_arg_from_value(heap, val, false, &mut lends.singles)?.0 as u64,
        FfiType::Strings => strings_arg(heap, val, lends)?,
        other => return Err(FfiError::Unsupported(format!("field type `{other:?}` does not lend data"))),
    })
}

/// A `readonly Vec<string>` as C's `const char *const *` (#3272): each
/// string NUL-terminated for the call (the heap's call strings).
fn strings_arg(heap: &mut Heap, val: &Value, lends: &mut Lends) -> Result<u64, FfiError> {
    let elements = match heap.find_object_by_addr(val.bits()) {
        Some(Object::Array(gc)) => gc.as_ref().iter().collect::<Vec<_>>(),
        _ => return Err(FfiError::Unsupported("a const char ** must be a Vec<string>".into())),
    };
    let mut ptrs = Vec::with_capacity(elements.len());
    for e in &elements {
        ptrs.push(intern_string_arg(heap, e)? as u64);
    }
    let block = lends.block(ptrs.len() * 8);
    for (k, p) in ptrs.iter().enumerate() {
        block[k * 8..(k + 1) * 8].copy_from_slice(&p.to_ne_bytes());
    }
    Ok(block.as_ptr() as u64)
}

fn write_field_at(
    buf: &mut [u8],
    offset: usize,
    val: &Value,
    fty: FfiType,
    heap: &mut Heap,
    layouts: &[CStructLayout],
    lends: &mut Lends,
) -> Result<(), FfiError> {
    match fty {
        FfiType::StructRef(_) | FfiType::ConstStructs(_) | FfiType::Ints(_) | FfiType::ConstBytes | FfiType::Floats32 | FfiType::Strings => {
            let p = lend_field(heap, val, fty, layouts, lends)?;
            put_bytes(buf, offset, &p.to_ne_bytes())
        }
        FfiType::Int => put_bytes(buf, offset, &val.as_int().to_ne_bytes()),
        FfiType::Int8 => put_bytes(buf, offset, &[val.as_int() as i8 as u8]),
        FfiType::Int16 => put_bytes(buf, offset, &(val.as_int() as i16).to_ne_bytes()),
        FfiType::Int32 => put_bytes(buf, offset, &(val.as_int() as i32).to_ne_bytes()),
        FfiType::UInt8 => put_bytes(buf, offset, &[val.as_int() as u8]),
        FfiType::UInt16 => put_bytes(buf, offset, &(val.as_int() as u16).to_ne_bytes()),
        FfiType::UInt32 => put_bytes(buf, offset, &(val.as_int() as u32).to_ne_bytes()),
        FfiType::UInt64 => put_bytes(buf, offset, &(val.as_int() as u64).to_ne_bytes()),
        FfiType::Float => put_bytes(buf, offset, &val.as_float().to_ne_bytes()),
        FfiType::Float32 => put_bytes(buf, offset, &(val.as_float() as f32).to_ne_bytes()),
        FfiType::Bool => put_bytes(buf, offset, &[if val.as_bool() { 1 } else { 0 }]),
        FfiType::Ptr | FfiType::Callback(_) => {
            put_bytes(buf, offset, &(val.bits()).to_ne_bytes())
        }
        FfiType::String => {
            let p = intern_string_arg(heap, val)? as usize as u64;
            put_bytes(buf, offset, &p.to_ne_bytes())
        }
        FfiType::Struct(id) => {
            let sub = layouts
                .get(id as usize)
                .ok_or_else(|| FfiError::Unsupported(format!("unknown nested struct id {id}")))?
                .clone();
            let mut nested = Vec::new();
            pack_struct(heap, val, &sub, layouts, &mut nested, lends)?;
            put_bytes(buf, offset, &nested)
        }
        FfiType::Array(..) => {
            let (elem, len) = fty.as_array().expect("an array");
            let size = field_byte_size(elem, layouts)?;
            for (i, v) in c_array_elements(heap, val, len)?.iter().enumerate() {
                write_field_at(buf, offset + i * size, v, elem, heap, layouts, lends)?;
            }
            Ok(())
        }
        other => Err(FfiError::Unsupported(format!(
            "field type `{other:?}` not supported in struct pack"
        ))),
    }
}

/// The `len` elements of the coil array `val`, a C array field's value.
fn c_array_elements(heap: &Heap, val: &Value, len: usize) -> Result<Vec<Value>, FfiError> {
    match heap.find_object_by_addr(val.bits()) {
        Some(Object::Array(gc)) if gc.as_ref().len() == len => Ok((0..len).filter_map(|i| gc.as_ref().get(i)).collect()),
        Some(Object::Array(gc)) => Err(FfiError::Unsupported(format!(
            "a C array field of {len} elements was given {}",
            gc.as_ref().len()
        ))),
        _ => Err(FfiError::Unsupported("a C array field must be an array".into())),
    }
}

/// A new coil array of the C array field's `elements` (numbers or bools).
fn new_c_array(heap: &mut Heap, elements: Vec<Value>) -> Value {
    use crate::memory::ObjArray;
    let (obj, _) = heap.alloc(ObjArray::new(elements).of_kind(common::WORD_SCALAR), Object::Array);
    Value::from(obj.addr())
}

fn pack_struct(
    heap: &mut Heap,
    value: &Value,
    layout: &CStructLayout,
    layouts: &[CStructLayout],
    out: &mut Vec<u8>,
    lends: &mut Lends,
) -> Result<(), FfiError> {
    out.clear();
    out.resize(layout.size, 0);
    let addr = value.bits();
    for (i, (_, fty)) in layout.fields.iter().enumerate() {
        let off = *layout
            .offsets
            .get(i)
            .ok_or_else(|| FfiError::Unsupported("struct layout missing field offset".into()))?;
        let val = instance_field(heap, addr, layout, i)?;
        write_field_at(out, off, &val, *fty, heap, layouts, lends)?;
    }
    Ok(())
}

/// Struct `id`'s C bytes of the record `value` into `out` (at least the
/// layout's size), for a direct extern call; `false` when it cannot be
/// packed here (the runtime's call then packs it and reports the error).
pub fn pack_struct_into(heap: &mut Heap, value: Value, id: u32, layouts: &[CStructLayout], out: &mut [u8]) -> bool {
    /// The record at `addr` as `layout`'s bytes at `base`: numbers and
    /// bools only, nested records in place, no allocation.
    fn put(heap: &Heap, addr: u64, layout: &CStructLayout, layouts: &[CStructLayout], out: &mut [u8], base: usize, depth: u32) -> Option<()> {
        let Some(Object::Instance(gc)) = heap.find_object_by_addr(addr) else { return None };
        for (i, ((_, fty), &off)) in layout.fields.iter().zip(&layout.offsets).enumerate() {
            let v = gc.as_ref().slot(struct_record_slot(layout, i))?;
            let at = base + off;
            match *fty {
                FfiType::Struct(sub) if depth < 64 => put(heap, v.bits(), layouts.get(sub as usize)?, layouts, out, at, depth + 1)?,
                FfiType::Array(..) => {
                    let (elem, len) = fty.as_array()?;
                    let size = field_byte_size(elem, layouts).ok()?;
                    let Some(Object::Array(arr)) = heap.find_object_by_addr(v.bits()) else { return None };
                    if arr.as_ref().len() != len {
                        return None;
                    }
                    for i in 0..len {
                        put_scalar(out, at + i * size, elem, arr.as_ref().get(i)?)?;
                    }
                }
                _ => put_scalar(out, at, *fty, v)?,
            }
        }
        Some(())
    }
    /// A number or bool field's C bytes at `at`.
    fn put_scalar(out: &mut [u8], at: usize, fty: FfiType, v: Value) -> Option<()> {
        let mut put_bytes = |b: &[u8]| out.get_mut(at..at + b.len()).map(|d| d.copy_from_slice(b));
        match fty {
            FfiType::Int | FfiType::UInt64 => put_bytes(&v.as_int().to_ne_bytes()),
            FfiType::Int32 | FfiType::UInt32 => put_bytes(&(v.as_int() as i32).to_ne_bytes()),
            FfiType::Int16 | FfiType::UInt16 => put_bytes(&(v.as_int() as i16).to_ne_bytes()),
            FfiType::Int8 | FfiType::UInt8 => put_bytes(&[v.as_int() as u8]),
            FfiType::Float => put_bytes(&v.as_float().to_ne_bytes()),
            FfiType::Float32 => put_bytes(&(v.as_float() as f32).to_ne_bytes()),
            FfiType::Bool => put_bytes(&[u8::from(v.as_bool())]),
            _ => None,
        }
    }
    layouts.get(id as usize).is_some_and(|layout| put(heap, value.bits(), layout, layouts, out, 0, 0).is_some())
}

/// Struct `id`'s C bytes of the record `value` into `out` (at least the
/// layout's size) as the runtime's call packs them: `string`, `ptr`,
/// callback and lending fields too, the data they point at kept in `lends`
/// until the call returns.
pub fn pack_struct_lending(heap: &mut Heap, value: Value, id: u32, layouts: &[CStructLayout], out: &mut [u8], lends: &mut Lends) -> Result<(), FfiError> {
    let layout = layouts.get(id as usize).ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
    let mut buf = Vec::new();
    pack_struct(heap, &value, layout, layouts, &mut buf, lends)?;
    out.get_mut(..buf.len()).ok_or_else(|| FfiError::Unsupported("struct buffer too small".into()))?.copy_from_slice(&buf);
    Ok(())
}

/// A new record of struct `id` from its C bytes `buf` as the runtime's
/// call makes one: `string` and `ptr` fields too.
pub fn unpack_struct_any(heap: &mut Heap, id: u32, layouts: &[CStructLayout], buf: &[u8]) -> Result<Value, FfiError> {
    let layout = layouts.get(id as usize).ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
    unpack_struct(heap, layout, layouts, buf)
}

/// A new record of struct `id` from its C bytes `buf`, as a direct extern
/// call's result; `None` when the layout is unknown.
pub fn unpack_struct_from(heap: &mut Heap, id: u32, layouts: &[CStructLayout], buf: &[u8]) -> Option<Value> {
    /// A record of `layout`'s bytes at `base`: numbers and bools, nested
    /// records made the same way.
    fn take(heap: &mut Heap, layout: &CStructLayout, layouts: &[CStructLayout], buf: &[u8], base: usize, depth: u32) -> Option<Value> {
        use crate::memory::ObjInstance;
        let mut slots = vec![Value::default(); layout.fields.len()];
        for (i, ((_, fty), &off)) in layout.fields.iter().zip(&layout.offsets).enumerate() {
            let at = base + off;
            let v = match *fty {
                FfiType::Struct(sub) if depth < 64 => take(heap, layouts.get(sub as usize)?, layouts, buf, at, depth + 1)?,
                FfiType::Array(..) => {
                    let (elem, len) = fty.as_array()?;
                    let size = field_byte_size(elem, layouts).ok()?;
                    let elements = (0..len).map(|i| take_scalar(buf, at + i * size, elem)).collect::<Option<Vec<_>>>()?;
                    new_c_array(heap, elements)
                }
                _ => take_scalar(buf, at, *fty)?,
            };
            *slots.get_mut(struct_record_slot(layout, i))? = v;
        }
        let (obj, _) = heap.alloc(ObjInstance::with_slots(common::FFI_STRUCT_TYPE_ID, slots), Object::Instance);
        Some(Value::from(obj.addr()))
    }
    /// A number or bool field of its C bytes at `at`.
    fn take_scalar(buf: &[u8], at: usize, fty: FfiType) -> Option<Value> {
        let bytes = |n: usize| buf.get(at..at + n);
        Some(match fty {
            FfiType::Int => Value::from(i64::from_ne_bytes(bytes(8)?.try_into().ok()?)),
            FfiType::UInt64 => Value::from(u64::from_ne_bytes(bytes(8)?.try_into().ok()?) as i64),
            FfiType::Float => Value::from(f64::from_ne_bytes(bytes(8)?.try_into().ok()?)),
            FfiType::Float32 => Value::from(f64::from(f32::from_ne_bytes(bytes(4)?.try_into().ok()?))),
            FfiType::Int32 => Value::from(i64::from(i32::from_ne_bytes(bytes(4)?.try_into().ok()?))),
            FfiType::UInt32 => Value::from(i64::from(u32::from_ne_bytes(bytes(4)?.try_into().ok()?))),
            FfiType::Int16 => Value::from(i64::from(i16::from_ne_bytes(bytes(2)?.try_into().ok()?))),
            FfiType::UInt16 => Value::from(i64::from(u16::from_ne_bytes(bytes(2)?.try_into().ok()?))),
            FfiType::Int8 => Value::from(i64::from(bytes(1)?[0] as i8)),
            FfiType::UInt8 => Value::from(i64::from(bytes(1)?[0])),
            FfiType::Bool => Value::from(bytes(1)?[0] != 0),
            _ => return None,
        })
    }
    let layout = layouts.get(id as usize)?;
    take(heap, layout, layouts, buf, 0, 0)
}

/// C's bytes `buf` of struct `id` written into the fields of the record
/// `record` in place, for a `mut S` argument after the call (#3272): a
/// number or bool field is set, a nested record filled the same way, and a
/// C array field gets a new array (arrays are copy-on-write, so the old one
/// may have other names). `false` when `record` is not such a record.
pub fn unpack_struct_into(heap: &mut Heap, record: Value, id: u32, layouts: &[CStructLayout], buf: &[u8]) -> bool {
    fn fill(heap: &mut Heap, addr: u64, layout: &CStructLayout, layouts: &[CStructLayout], buf: &[u8], base: usize, depth: u32) -> Option<()> {
        for (i, ((_, fty), &off)) in layout.fields.iter().zip(&layout.offsets).enumerate() {
            let slot = struct_record_slot(layout, i);
            let at = base + off;
            let Some(Object::Instance(mut gc)) = heap.find_object_by_addr(addr) else { return None };
            match *fty {
                FfiType::Struct(sub) if depth < 64 => {
                    let inner = gc.as_ref().slot(slot)?;
                    fill(heap, inner.bits(), layouts.get(sub as usize)?, layouts, buf, at, depth + 1)?;
                }
                FfiType::Array(..) => {
                    let (elem, len) = fty.as_array()?;
                    let size = field_byte_size(elem, layouts).ok()?;
                    let elements = (0..len)
                        .map(|k| read_field_bytes(buf, at + k * size, elem, heap, layouts).ok().map(|(v, _)| v))
                        .collect::<Option<Vec<_>>>()?;
                    let new = new_c_array(heap, elements);
                    let Some(Object::Instance(mut gc)) = heap.find_object_by_addr(addr) else { return None };
                    let old = gc.as_ref().slot(slot)?;
                    heap.rc_retain(new);
                    gc.as_mut().set_slot(slot, new);
                    heap.rc_drop(old);
                }
                // A field that lent data keeps it.
                fty if common::is_lend_field(fty.tag()) => {}
                _ => {
                    let (v, _) = read_field_bytes(buf, at, *fty, heap, layouts).ok()?;
                    gc.as_mut().set_slot(slot, v);
                }
            }
        }
        Some(())
    }
    layouts.get(id as usize).is_some_and(|layout| fill(heap, record.bits(), layout, layouts, buf, 0, 0).is_some())
}

fn field_byte_size(fty: FfiType, layouts: &[CStructLayout]) -> Result<usize, FfiError> {
    Ok(match fty {
        FfiType::Int | FfiType::UInt64 | FfiType::Float => 8,
        FfiType::Int32 | FfiType::UInt32 | FfiType::Float32 => 4,
        FfiType::Int16 | FfiType::UInt16 => 2,
        FfiType::Int8 | FfiType::UInt8 | FfiType::Bool => 1,
        // A field that lends data is a C pointer.
        FfiType::StructRef(_) | FfiType::ConstStructs(_) | FfiType::Ints(_) | FfiType::ConstBytes | FfiType::Floats32 | FfiType::Strings => 8,
        FfiType::Struct(id) => {
            let layout = layouts
                .get(id as usize)
                .ok_or_else(|| FfiError::Unsupported(format!("unknown nested struct id {id}")))?;
            struct_byte_size(layout, layouts)?
        }
        FfiType::Array(..) => {
            let (elem, len) = fty.as_array().expect("an array");
            field_byte_size(elem, layouts)? * len
        }
        other => {
            return Err(FfiError::Unsupported(format!(
                "field type `{other:?}` not supported in struct size"
            )));
        }
    })
}

fn struct_byte_size(layout: &CStructLayout, _layouts: &[CStructLayout]) -> Result<usize, FfiError> {
    Ok(layout.size)
}

fn read_field_bytes(
    buf: &[u8],
    offset: usize,
    fty: FfiType,
    heap: &mut Heap,
    layouts: &[CStructLayout],
) -> Result<(Value, usize), FfiError> {
    let size = field_byte_size(fty, layouts)?;
    if offset + size > buf.len() {
        return Err(FfiError::Unsupported(
            "struct return buffer too small".into(),
        ));
    }
    let slice = &buf[offset..offset + size];
    let val = match fty {
        FfiType::Int => Value::from(i64::from_ne_bytes(slice.try_into().unwrap())),
        FfiType::UInt64 => Value::from(u64::from_ne_bytes(slice.try_into().unwrap()) as i64),
        FfiType::Float => Value::from(f64::from_ne_bytes(slice.try_into().unwrap())),
        FfiType::Float32 => Value::from(f64::from(f32::from_ne_bytes(slice.try_into().unwrap()))),
        FfiType::Int32 => Value::from(i32::from_ne_bytes(slice.try_into().unwrap()) as i64),
        FfiType::UInt32 => Value::from(u32::from_ne_bytes(slice.try_into().unwrap()) as i64),
        FfiType::Int16 => Value::from(i16::from_ne_bytes(slice.try_into().unwrap()) as i64),
        FfiType::UInt16 => Value::from(u16::from_ne_bytes(slice.try_into().unwrap()) as i64),
        FfiType::Int8 => Value::from(slice[0] as i8 as i64),
        FfiType::UInt8 => Value::from(slice[0] as i64),
        FfiType::Bool => Value::from(slice[0] != 0),
        FfiType::Struct(id) => {
            let sub = layouts
                .get(id as usize)
                .ok_or_else(|| FfiError::Unsupported(format!("unknown nested struct id {id}")))?;
            unpack_struct(heap, sub, layouts, slice)?
        }
        FfiType::Array(..) => {
            let (elem, len) = fty.as_array().expect("an array");
            let size = field_byte_size(elem, layouts)?;
            let elements = (0..len)
                .map(|i| read_field_bytes(slice, i * size, elem, heap, layouts).map(|(v, _)| v))
                .collect::<Result<Vec<_>, _>>()?;
            new_c_array(heap, elements)
        }
        other => {
            return Err(FfiError::Unsupported(format!(
                "field type `{other:?}` not supported in struct unpack"
            )));
        }
    };
    Ok((val, size))
}

fn unpack_struct(
    heap: &mut Heap,
    layout: &CStructLayout,
    layouts: &[CStructLayout],
    buf: &[u8],
) -> Result<Value, FfiError> {
    use crate::memory::ObjInstance;
    // A record: a slotted object, its slots the fields sorted by name.
    let slots = vec![Value::default(); layout.fields.len()];
    let (obj, mut gc) = heap.alloc(ObjInstance::with_slots(common::FFI_STRUCT_TYPE_ID, slots), Object::Instance);
    for (i, (_, fty)) in layout.fields.iter().enumerate() {
        let off = *layout
            .offsets
            .get(i)
            .ok_or_else(|| FfiError::Unsupported("struct layout missing field offset".into()))?;
        let (val, _nbytes) = read_field_bytes(buf, off, *fty, heap, layouts)?;
        // A nested record is a new object the record owns (reference
        // counts); the allocation counted only its initial words.
        if matches!(fty, FfiType::Struct(_) | FfiType::Array(..)) {
            heap.rc_retain(val);
        }
        gc.as_mut().set_slot(struct_record_slot(layout, i), val);
    }
    Ok(Value::from(obj.addr()))
}


/// After a call that lent packed arrays of structs: the elements C
/// changed go back into their arrays as new records. Sized integer
/// arrays C changed go back too.
fn copy_struct_arrays_back(ctx: &mut InvokeContext, arrays: &[StructArray], sized: &[SizedInts]) -> Result<(), FfiError> {
    for s in sized {
        s.write_back(ctx.heap());
    }
    if arrays.is_empty() {
        return Ok(());
    }
    let layouts: &[CStructLayout] = ctx.layouts_for_call();
    for array in arrays {
        let Some(layout) = layouts.get(array.id as usize) else { continue };
        for i in array.changed() {
            if array.back == StructBack::Record {
                unpack_struct_into(ctx.heap(), Value::from(array.addr), array.id, layouts, array.element(i));
                continue;
            }
            let record = unpack_struct(ctx.heap(), layout, layouts, array.element(i))?;
            store_struct_element(ctx.heap(), array.addr, i, record);
        }
    }
    Ok(())
}

pub fn invoke_via_libffi(
    prepared: &PreparedCall,
    sig: &FfiSignature,
    args: &[Value],
    // Full per-arg FFI types for variadic calls (length == `args.len()`),
    // before default promotions on the `...` tail. Ignored when not variadic.
    variadic_arg_types: Option<&[FfiType]>,
    ctx: &mut InvokeContext,
    _callback_closures: &mut Vec<*mut c_void>,
) -> Result<Option<Value>, FfiError> {
    ctx.heap().reset_ffi_strings();
    let _reset = FfiStringReset { heap: ctx.heap };
    let nfixed = sig.arity();
    let effective_types: std::borrow::Cow<'_, [FfiType]> = if sig.variadic {
        if args.len() < nfixed {
            return Err(FfiError::ArityMismatch {
                expected: nfixed,
                got: args.len(),
            });
        }
        let tags = variadic_arg_types.ok_or_else(|| {
            FfiError::Unsupported("variadic FFI invoke requires per-argument type tags".into())
        })?;
        if tags.len() != args.len() {
            return Err(FfiError::ArityMismatch {
                expected: args.len(),
                got: tags.len(),
            });
        }
        tags.iter()
            .enumerate()
            .map(|(i, ty)| {
                if i < nfixed {
                    // Prefer the declared fixed type when present.
                    sig.args.get(i).copied().unwrap_or(*ty)
                } else {
                    promote_variadic_arg_type(*ty)
                }
            })
            .collect::<Vec<_>>()
            .into()
    } else {
        if args.len() != nfixed {
            return Err(FfiError::ArityMismatch {
                expected: nfixed,
                got: args.len(),
            });
        }
        std::borrow::Cow::Borrowed(sig.args.as_slice())
    };

    // For variadic calls, build a fresh CIF; fixed-arity uses the declare-time CIF.
    let variadic_cif;
    let cif: &Cif = if sig.variadic {
        variadic_cif = prepare_variadic_cif(&effective_types, nfixed, sig.ret, ctx.layouts())?;
        &variadic_cif
    } else {
        &prepared.cif
    };

    // libffi 5's `Arg<'arg>` borrows the marshalling storage, so we cannot
    // push into a Vec while an Arg still holds a reference into it. Phase 1
    // fills typed storage; phase 2 builds Args from the finished buffers.
    enum ArgSlot {
        I64(usize),
        I8(usize),
        I16(usize),
        I32(usize),
        U8(usize),
        U16(usize),
        U32(usize),
        U64(usize),
        F64(usize),
        F32(usize),
        Ptr(usize),
        Struct(usize),
    }

    let mut i64_storage: Vec<i64> = Vec::new();
    let mut i8_storage: Vec<i8> = Vec::new();
    let mut i16_storage: Vec<i16> = Vec::new();
    let mut i32_storage: Vec<i32> = Vec::new();
    let mut u8_storage: Vec<u8> = Vec::new();
    let mut u16_storage: Vec<u16> = Vec::new();
    let mut u32_storage: Vec<u32> = Vec::new();
    let mut u64_storage: Vec<u64> = Vec::new();
    let mut f64_storage: Vec<f64> = Vec::new();
    let mut f32_storage: Vec<f32> = Vec::new();
    let mut ptr_storage: Vec<*mut c_void> = Vec::new();
    let mut array_buffers: Vec<Vec<i64>> = Vec::new();
    let mut array_copy_back: Vec<(u64, usize)> = Vec::new();
    let mut byte_buffers: Vec<Vec<u8>> = Vec::new();
    let mut byte_copy_back: Vec<(u64, usize)> = Vec::new();
    let mut singles_buffers: Vec<Vec<f32>> = Vec::new();
    let mut singles_copy_back: Vec<(u64, usize)> = Vec::new();
    let mut struct_bufs: Vec<Vec<u8>> = Vec::new();
    let mut struct_arrays: Vec<StructArray> = Vec::new();
    let mut sized: Vec<SizedInts> = Vec::new();
    // What `readonly` struct fields and `readonly Vec<string>` lend C.
    let mut lends = Lends::default();
    let mut slots: Vec<ArgSlot> = Vec::with_capacity(effective_types.len());

    fn value_is_stream(heap: &Heap, value: &Value) -> bool {
        matches!(
            heap.find_object_by_addr(value.bits()),
            Some(Object::Stream(_))
        )
    }

    fn int_from_value(heap: &Heap, value: &Value) -> Result<i64, FfiError> {
        if value_is_stream(heap, value) {
            return Err(FfiError::Unsupported(
                "FFI integer types do not accept a Stream (no silent fd coercion)".into(),
            ));
        }
        Ok(value.as_int())
    }

    for (i, (ty, value)) in effective_types.iter().zip(args.iter()).enumerate() {
        match ty {
            FfiType::Int => {
                slots.push(ArgSlot::I64(i64_storage.len()));
                i64_storage.push(int_from_value(ctx.heap(), value)?);
            }
            FfiType::Int8 => {
                slots.push(ArgSlot::I8(i8_storage.len()));
                i8_storage.push(int_from_value(ctx.heap(), value)? as i8);
            }
            FfiType::Int16 => {
                slots.push(ArgSlot::I16(i16_storage.len()));
                i16_storage.push(int_from_value(ctx.heap(), value)? as i16);
            }
            FfiType::Int32 => {
                slots.push(ArgSlot::I32(i32_storage.len()));
                i32_storage.push(int_from_value(ctx.heap(), value)? as i32);
            }
            FfiType::UInt8 => {
                slots.push(ArgSlot::U8(u8_storage.len()));
                u8_storage.push(int_from_value(ctx.heap(), value)? as u8);
            }
            FfiType::UInt16 => {
                slots.push(ArgSlot::U16(u16_storage.len()));
                u16_storage.push(int_from_value(ctx.heap(), value)? as u16);
            }
            FfiType::UInt32 => {
                slots.push(ArgSlot::U32(u32_storage.len()));
                u32_storage.push(int_from_value(ctx.heap(), value)? as u32);
            }
            FfiType::UInt64 => {
                slots.push(ArgSlot::U64(u64_storage.len()));
                u64_storage.push(int_from_value(ctx.heap(), value)? as u64);
            }
            FfiType::Float => {
                slots.push(ArgSlot::F64(f64_storage.len()));
                f64_storage.push(value.as_float());
            }
            FfiType::Float32 => {
                slots.push(ArgSlot::F32(f32_storage.len()));
                f32_storage.push(value.as_float() as f32);
            }
            FfiType::Bool => {
                slots.push(ArgSlot::U8(u8_storage.len()));
                u8_storage.push(if value.as_bool() { 1 } else { 0 });
            }
            FfiType::String => {
                let ptr = intern_string_arg(ctx.heap(), value)?;
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(ptr as *mut c_void);
            }
            FfiType::Ptr => {
                // Lent only when no other argument is the same word.
                let lend = ctx.lend_arrays
                    && args.iter().filter(|a| a.bits() == value.bits()).count() == 1;
                let (ptr, heap_addr) =
                    array_buffer_from_value(ctx.heap(), value, lend, &mut array_buffers)?;
                if let Some(addr) = heap_addr {
                    array_copy_back.push((addr, array_buffers.len() - 1));
                }
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(ptr);
            }
            FfiType::Bytes | FfiType::ConstBytes => {
                // Lent only when no other argument is the same word.
                let lend = ctx.lend_arrays
                    && args.iter().filter(|a| a.bits() == value.bits()).count() == 1;
                let writable = matches!(ty, FfiType::Bytes);
                let (ptr, heap_addr) =
                    byte_arg_from_value(ctx.heap(), value, writable, lend, &mut byte_buffers)?;
                if let Some(addr) = heap_addr {
                    byte_copy_back.push((addr, byte_buffers.len() - 1));
                }
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(ptr);
            }
            FfiType::Floats32 => {
                // Lent only when no other argument is the same word.
                let lend = ctx.lend_arrays
                    && args.iter().filter(|a| a.bits() == value.bits()).count() == 1;
                let (ptr, heap_addr) = singles_arg_from_value(ctx.heap(), value, lend, &mut singles_buffers)?;
                if let Some(addr) = heap_addr {
                    singles_copy_back.push((addr, singles_buffers.len() - 1));
                }
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(ptr);
            }
            FfiType::Callback(_) => {
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(value.raw() as *mut c_void);
            }
            FfiType::Strings => {
                let p = strings_arg(ctx.heap(), value, &mut lends)?;
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(p as *mut c_void);
            }
            FfiType::Ints(aux) => {
                // A `Vec` of a sized integer type as a packed C array
                // (#3272), written back unless `readonly`.
                let mut ints = SizedInts::pack(ctx.heap(), value, *aux)?;
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(ints.as_mut_ptr());
                sized.push(ints);
            }
            FfiType::Structs(id) | FfiType::ConstStructs(id) | FfiType::StructRef(id) | FfiType::StructMut(id) => {
                // A packed C array of the records (#3271), or one record by
                // pointer (#3272), and what goes back after the call.
                let layouts: &[CStructLayout] = ctx.layouts_for_call();
                let layout = layouts
                    .get(*id as usize)
                    .ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?;
                let (elements, back) = match ty {
                    FfiType::Structs(_) => (struct_array_elements(ctx.heap(), value)?, StructBack::Elements),
                    FfiType::ConstStructs(_) => (struct_array_elements(ctx.heap(), value)?, StructBack::Nothing),
                    FfiType::StructRef(_) => (vec![*value], StructBack::Nothing),
                    _ => (vec![*value], StructBack::Record),
                };
                let mut array = StructArray::new(value.bits(), *id, layout.size, elements.len()).with_back(back);
                let mut buf = Vec::new();
                for (k, e) in elements.iter().enumerate() {
                    pack_struct(ctx.heap(), e, layout, layouts, &mut buf, &mut lends)?;
                    array.element_mut(k).copy_from_slice(&buf);
                }
                array.packed();
                slots.push(ArgSlot::Ptr(ptr_storage.len()));
                ptr_storage.push(array.as_mut_ptr());
                struct_arrays.push(array);
            }
            FfiType::Struct(id) => {
                let layouts: &[CStructLayout] = ctx.layouts_for_call();
                let layout = layouts
                    .get(*id as usize)
                    .ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?
                    .clone();
                let mut buf = Vec::new();
                pack_struct(ctx.heap(), value, &layout, layouts, &mut buf, &mut lends)?;
                struct_bufs.push(buf);
                slots.push(ArgSlot::Struct(struct_bufs.len() - 1));
            }
            FfiType::Array(..) => {
                return Err(FfiError::Unsupported("a C array is a struct field type, not an argument type".into()));
            }
            FfiType::Void => return Err(FfiError::VoidArgument { index: i }),
        }
    }

    let ffi_args: Vec<Arg> = slots
        .iter()
        .map(|slot| match *slot {
            ArgSlot::I64(i) => Arg::new(&i64_storage[i]),
            ArgSlot::I8(i) => Arg::new(&i8_storage[i]),
            ArgSlot::I16(i) => Arg::new(&i16_storage[i]),
            ArgSlot::I32(i) => Arg::new(&i32_storage[i]),
            ArgSlot::U8(i) => Arg::new(&u8_storage[i]),
            ArgSlot::U16(i) => Arg::new(&u16_storage[i]),
            ArgSlot::U32(i) => Arg::new(&u32_storage[i]),
            ArgSlot::U64(i) => Arg::new(&u64_storage[i]),
            ArgSlot::F64(i) => Arg::new(&f64_storage[i]),
            ArgSlot::F32(i) => Arg::new(&f32_storage[i]),
            ArgSlot::Ptr(i) => Arg::new(&ptr_storage[i]),
            ArgSlot::Struct(i) => {
                // CIF type is the struct; libffi wants a pointer to the bytes.
                Arg::new(unsafe { &*struct_bufs[i].as_ptr() })
            }
        })
        .collect();

    match sig.ret {
        FfiType::Bytes
        | FfiType::ConstBytes
        | FfiType::Floats32
        | FfiType::Ints(_)
        | FfiType::Strings
        | FfiType::Structs(_)
        | FfiType::ConstStructs(_)
        | FfiType::StructRef(_)
        | FfiType::StructMut(_) => Err(FfiError::Unsupported(
            "Bytes, ConstBytes, a Vec of float32 or a sized integer, a Vec of an extern struct and a struct by pointer are argument types; return a Ptr or the struct instead".into(),
        )),
        FfiType::Array(..) => Err(FfiError::Unsupported("a C array is a struct field type, not a result type".into())),
        FfiType::Void => {
            unsafe {
                cif.call::<()>(prepared.addr, &ffi_args);
            }
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(None)
        }
        FfiType::Int | FfiType::Int32 | FfiType::Int16 | FfiType::Int8 => {
            let ret = unsafe { cif.call::<i64>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret)))
        }
        FfiType::UInt8 | FfiType::UInt16 | FfiType::UInt32 | FfiType::UInt64 => {
            let ret = unsafe { cif.call::<u64>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret as i64)))
        }
        FfiType::Float => {
            let ret = unsafe { cif.call::<f64>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret)))
        }
        FfiType::Float32 => {
            let ret = unsafe { cif.call::<f32>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(f64::from(ret))))
        }
        FfiType::Bool => {
            let ret = unsafe { cif.call::<u8>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret != 0)))
        }
        FfiType::String => {
            let ret = unsafe { cif.call::<*mut c_char>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            if ret.is_null() {
                Ok(Some(Value::from(0u64)))
            } else {
                let s = unsafe { CStr::from_ptr(ret) };
                let data = s.to_string_lossy();
                let (obj, _gc) = ctx
                    .heap()
                    .alloc(ObjString::from(data.as_ref()), Object::String);
                Ok(Some(Value::from(obj.addr())))
            }
        }
        FfiType::Ptr => {
            let ret = unsafe { cif.call::<*mut c_void>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret as u64)))
        }
        // Opaque function pointer — same representation as Ptr. Re-invoking
        // requires a host/`declare` of the pointed-to symbol; no trampoline
        // is built from a returned callback address in this phase.
        FfiType::Callback(_) => {
            let ret = unsafe { cif.call::<*mut c_void>(prepared.addr, &ffi_args) };
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            Ok(Some(Value::from(ret as u64)))
        }
        FfiType::Struct(id) => {
            let layouts: &[CStructLayout] = ctx.layouts_for_call();
            let layout = layouts
                .get(id as usize)
                .ok_or_else(|| FfiError::Unsupported(format!("unknown struct layout id {id}")))?
                .clone();
            let nbytes = struct_byte_size(&layout, layouts)?;
            // libffi may write at least a full register; pad the buffer.
            let buf_len = nbytes.max(16);
            let mut ret_buf = vec![0u8; buf_len];
            unsafe {
                libffi::raw::ffi_call(
                    cif.as_raw_ptr(),
                    Some(*prepared.addr.as_safe_fun()),
                    ret_buf.as_mut_ptr() as *mut c_void,
                    ffi_args.as_ptr() as *mut *mut c_void,
                );
            }
            copy_array_buffers_back(ctx.heap(), &array_copy_back, &array_buffers);
            copy_byte_buffers_back(ctx.heap(), &byte_copy_back, &byte_buffers);
            copy_singles_buffers_back(ctx.heap(), &singles_copy_back, &singles_buffers);
            copy_struct_arrays_back(ctx, &struct_arrays, &sized)?;
            let val = unpack_struct(ctx.heap(), &layout, layouts, &ret_buf[..nbytes])?;
            Ok(Some(val))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::FfiSignatureBuilder;
    use crate::ffi::library_candidates;

    fn open_libc_ungated() -> Option<std::sync::Arc<libloading::Library>> {
        for c in library_candidates("c", None, &[]) {
            if let Ok(lib) = unsafe { libloading::Library::new(&c) } {
                return Some(std::sync::Arc::new(lib));
            }
        }
        None
    }

    #[cfg(not(target_os = "windows"))]
    fn resolve_granted(
        stem: &str,
        path: &std::path::Path,
    ) -> Result<std::sync::Arc<libloading::Library>, crate::ffi::FfiError> {
        let mut gate = crate::ffi::DloadGate::deny_all();
        gate.grant_file(stem, path)?;
        crate::ffi::resolve_library(path.to_str().unwrap(), None, &[], &gate)
    }

    extern "C" fn add_two(a: i64, b: i64) -> i64 {
        a + b
    }

    #[test]
    fn prepare_cif_accepts_int_int_to_int() {
        let sig = FfiSignature::from_parts("add", vec![FfiType::Int, FfiType::Int], FfiType::Int)
            .unwrap();
        assert!(prepare_cif(&sig, &[]).is_ok());
    }

    #[test]
    fn invoke_rust_fn_via_libffi() {
        let sig = FfiSignature::from_parts("add", vec![FfiType::Int, FfiType::Int], FfiType::Int)
            .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut heap = Heap::default();
        let args = [Value::from(40_i64), Value::from(2_i64)];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert_eq!(ret.as_int(), 42);
    }

    #[test]
    fn invoke_void_return_pushes_nothing() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static HITS: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn touch(v: i64) {
            HITS.fetch_add(v as usize, Ordering::SeqCst);
        }
        let sig = FfiSignature::from_parts("touch", vec![FfiType::Int], FfiType::Void).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(touch as *mut c_void);
        let mut heap = Heap::default();
        let args = [Value::from(3_i64)];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures).unwrap();
        assert!(ret.is_none());
        assert_eq!(HITS.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn invoke_bytes_arg_round_trips_and_copies_back() {
        // Reads the bytes it is given, then overwrites them.
        extern "C" fn sum_then_fill(buf: *mut u8, n: i64) -> i64 {
            let bytes = unsafe { std::slice::from_raw_parts_mut(buf, n as usize) };
            let sum = bytes.iter().map(|&b| i64::from(b)).sum();
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = 200 + i as u8;
            }
            sum
        }
        use crate::memory::ObjArray;
        let sig = FfiSignature::from_parts(
            "sum_then_fill",
            vec![FfiType::Bytes, FfiType::Int],
            FfiType::Int,
        )
        .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(sum_then_fill as *mut c_void);
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(
            ObjArray::new(vec![Value::from(1_i64), Value::from(2_i64), Value::from(255_i64)]),
            Object::Array,
        );
        let args = [Value::from(obj.addr()), Value::from(3_i64)];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert_eq!(ret.as_int(), 258);
        let after: Vec<i64> = gc.as_ref().iter().map(|v| v.as_int()).collect();
        assert_eq!(after, vec![200, 201, 202]);
    }

    #[test]
    fn invoke_bytes_return_is_rejected() {
        let sig = FfiSignature::from_parts("f", vec![], FfiType::Bytes).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut heap = Heap::default();
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err = invoke_via_libffi(&prepared, &sig, &[], None, &mut ctx, &mut closures);
        assert!(matches!(err, Err(FfiError::Unsupported(_))));
    }

    // Per thread: the ConstBytes tests run in parallel, and each reads
    // back the pointer its own call was handed.
    thread_local! {
        static CONST_BYTES_SEEN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// Sums `n` bytes at `buf` and records the pointer it was handed.
    extern "C" fn sum_const_bytes(buf: *const u8, n: i64) -> i64 {
        CONST_BYTES_SEEN.set(buf as usize);
        let bytes = unsafe { std::slice::from_raw_parts(buf, n as usize) };
        bytes.iter().map(|&b| i64::from(b)).sum()
    }

    fn const_bytes_call(heap: &mut Heap, arg: Value, n: i64) -> Result<Option<Value>, FfiError> {
        let sig = FfiSignature::from_parts(
            "sum_const_bytes",
            vec![FfiType::ConstBytes, FfiType::Int],
            FfiType::Int,
        )
        .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(sum_const_bytes as *mut c_void);
        let mut ctx = InvokeContext::new(heap, &[]);
        let mut closures = Vec::new();
        invoke_via_libffi(&prepared, &sig, &[arg, Value::from(n)], None, &mut ctx, &mut closures)
    }

    #[test]
    fn invoke_const_bytes_lends_a_string_in_place() {
        use crate::memory::ObjString;
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(ObjString::from("AB\u{e9}"), Object::String);
        let ret = const_bytes_call(&mut heap, Value::from(obj.addr()), 4).unwrap().unwrap();
        assert_eq!(ret.as_int(), 65 + 66 + 0xc3 + 0xa9);
        let data = gc.as_ref().data.as_bytes().as_ptr() as usize;
        assert_eq!(CONST_BYTES_SEEN.get(), data);
    }

    #[test]
    fn invoke_const_bytes_copies_a_vec_and_leaves_it_alone() {
        use crate::memory::ObjArray;
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(
            ObjArray::new(vec![Value::from(1_i64), Value::from(2_i64), Value::from(255_i64)]),
            Object::Array,
        );
        let ret = const_bytes_call(&mut heap, Value::from(obj.addr()), 3).unwrap().unwrap();
        assert_eq!(ret.as_int(), 258);
        let after: Vec<i64> = gc.as_ref().iter().map(|v| v.as_int()).collect();
        assert_eq!(after, vec![1, 2, 255]);
    }

    /// Sums `n` bytes at `buf`, adds one to each, and records the pointer.
    extern "C" fn bump_bytes(buf: *mut u8, n: i64) -> i64 {
        CONST_BYTES_SEEN.set(buf as usize);
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf, n as usize) };
        let sum = bytes.iter().map(|&b| i64::from(b)).sum();
        for b in bytes.iter_mut() {
            *b = b.wrapping_add(1);
        }
        sum
    }

    /// `f(arg, n)` with `f` taking `ty` then `Int`, lending arrays when `lend`.
    fn byte_call(
        heap: &mut Heap,
        f: *mut c_void,
        ty: FfiType,
        args: &[Value],
        lend: bool,
    ) -> Result<Option<Value>, FfiError> {
        let mut types = vec![ty; args.len() - 1];
        types.push(FfiType::Int);
        let sig = FfiSignature::from_parts("f", types, FfiType::Int).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(f);
        let mut ctx = InvokeContext::new(heap, &[]).lending_arrays(lend);
        let mut closures = Vec::new();
        invoke_via_libffi(&prepared, &sig, args, None, &mut ctx, &mut closures)
    }

    #[test]
    fn packed_arrays_are_lent_in_place_when_allowed() {
        use crate::memory::ObjArray;
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(ObjArray::from_bytes(vec![1, 2, 255]), Object::Array);
        let arr = Value::from(obj.addr());
        let storage = || gc.as_ref().bytes().unwrap().as_ptr() as usize;
        // `Bytes`: C writes the array itself.
        let (bump, n) = (bump_bytes as *mut c_void, Value::from(3_i64));
        let ret = byte_call(&mut heap, bump, FfiType::Bytes, &[arr, n], true);
        assert_eq!(ret.unwrap().unwrap().as_int(), 258);
        assert_eq!(CONST_BYTES_SEEN.get(), storage());
        assert_eq!(gc.as_ref().bytes(), Some(&[2u8, 3, 0][..]));
        // `ConstBytes`: lent read-only.
        let sum = sum_const_bytes as *mut c_void;
        let ret = byte_call(&mut heap, sum, FfiType::ConstBytes, &[arr, n], true);
        assert_eq!(ret.unwrap().unwrap().as_int(), 5);
        assert_eq!(CONST_BYTES_SEEN.get(), storage());
    }

    /// Doubles `n` floats at `xs` in place and records the pointer.
    extern "C" fn double_floats(xs: *mut f32, n: i64) -> i64 {
        CONST_BYTES_SEEN.set(xs as usize);
        let xs = unsafe { std::slice::from_raw_parts_mut(xs, n as usize) };
        xs.iter_mut().for_each(|x| *x *= 2.0);
        n
    }

    #[test]
    fn float32_vecs_are_lent_as_float_pointers_or_copied_back() {
        use crate::memory::ObjArray;
        let mut heap = Heap::default();
        let f = double_floats as *mut c_void;
        let n = Value::from(3_i64);
        // `f32` storage: C writes the array's own singles.
        let (obj, gc) = heap.alloc(ObjArray::from_singles(vec![0.5, 1.5, -2.0]), Object::Array);
        let arr = Value::from(obj.addr());
        let ret = byte_call(&mut heap, f, FfiType::Floats32, &[arr, n], true);
        assert_eq!(ret.unwrap().unwrap().as_int(), 3);
        assert_eq!(CONST_BYTES_SEEN.get(), gc.as_ref().singles().unwrap().as_ptr() as usize);
        assert_eq!(gc.as_ref().singles(), Some(&[1.0f32, 3.0, -4.0][..]));
        // Lending off: a copy, written back.
        let ret = byte_call(&mut heap, f, FfiType::Floats32, &[arr, n], false);
        assert_eq!(ret.unwrap().unwrap().as_int(), 3);
        assert_ne!(CONST_BYTES_SEEN.get(), gc.as_ref().singles().unwrap().as_ptr() as usize);
        assert_eq!(gc.as_ref().singles(), Some(&[2.0f32, 6.0, -8.0][..]));
        // Word storage holding singles' values: copied in as singles and back.
        let words = vec![Value::from(0.25), Value::from(4.0), Value::from(1.0)];
        let (obj, gc) = heap.alloc(ObjArray::new(words), Object::Array);
        let ret = byte_call(&mut heap, f, FfiType::Floats32, &[Value::from(obj.addr()), n], true);
        assert_eq!(ret.unwrap().unwrap().as_int(), 3);
        let after: Vec<f64> = gc.as_ref().iter().map(|v| v.as_float()).collect();
        assert_eq!(after, vec![0.5, 8.0, 2.0]);
    }

    #[test]
    fn arrays_are_copied_when_lending_is_off_or_aliased() {
        use crate::memory::ObjArray;
        extern "C" fn bump_first(dst: *mut u8, _src: *const u8, n: i64) -> i64 {
            bump_bytes(dst, n)
        }
        let mut heap = Heap::default();
        let (obj, gc) = heap.alloc(ObjArray::from_bytes(vec![1, 2]), Object::Array);
        let arr = Value::from(obj.addr());
        let storage = || gc.as_ref().bytes().unwrap().as_ptr() as usize;
        // A callback could run: a copy, written back.
        let (bump, n) = (bump_bytes as *mut c_void, Value::from(2_i64));
        let ret = byte_call(&mut heap, bump, FfiType::Bytes, &[arr, n], false);
        assert_eq!(ret.unwrap().unwrap().as_int(), 3);
        assert_ne!(CONST_BYTES_SEEN.get(), storage());
        assert_eq!(gc.as_ref().bytes(), Some(&[2u8, 3][..]));
        // The same array twice: two copies, written back in argument order
        // (the unchanged second one last), as before lending.
        let bump = bump_first as *mut c_void;
        let ret = byte_call(&mut heap, bump, FfiType::Bytes, &[arr, arr, n], true);
        assert_eq!(ret.unwrap().unwrap().as_int(), 5);
        assert_ne!(CONST_BYTES_SEEN.get(), storage());
        assert_eq!(gc.as_ref().bytes(), Some(&[2u8, 3][..]));
    }

    #[test]
    fn invoke_const_bytes_empty_string_is_not_null() {
        use crate::memory::ObjString;
        let mut heap = Heap::default();
        let (obj, _gc) = heap.alloc(ObjString::from(""), Object::String);
        let ret = const_bytes_call(&mut heap, Value::from(obj.addr()), 0).unwrap().unwrap();
        assert_eq!(ret.as_int(), 0);
        assert_ne!(CONST_BYTES_SEEN.get(), 0);
    }

    #[test]
    fn invoke_const_bytes_rejects_other_values_and_returns() {
        let mut heap = Heap::default();
        let err = const_bytes_call(&mut heap, Value::from(5_i64), 0);
        assert!(matches!(err, Err(FfiError::Unsupported(_))));
        let sig = FfiSignature::from_parts("f", vec![], FfiType::ConstBytes).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err = invoke_via_libffi(&prepared, &sig, &[], None, &mut ctx, &mut closures);
        assert!(matches!(err, Err(FfiError::Unsupported(_))));
    }

    #[test]
    fn invoke_float_round_trip() {
        extern "C" fn mul(a: f64, b: f64) -> f64 {
            a * b
        }
        let sig =
            FfiSignature::from_parts("mul", vec![FfiType::Float, FfiType::Float], FfiType::Float)
                .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(mul as *mut c_void);
        let mut heap = Heap::default();
        let args = [Value::from(2.5_f64), Value::from(4.0_f64)];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert!((ret.as_float() - 10.0).abs() < f64::EPSILON);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn invoke_libc_strlen_via_libffi() {
        let lib = match open_libc_ungated() {
            Some(l) => l,
            None => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: libc not reachable via dlopen");
                }
                eprintln!("skipping: libc not reachable via dlopen");
                return;
            }
        };
        let sig = FfiSignature::from_parts("strlen", vec![FfiType::String], FfiType::Int).unwrap();
        let prepared = match prepare_cif_for_symbol(&sig, &lib, "strlen", &[]) {
            Ok(p) => p,
            Err(e) => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: {e}");
                }
                eprintln!("skipping: {e}");
                return;
            }
        };
        let mut heap = Heap::default();
        let (obj, _gc) = heap.alloc(ObjString::from("hello"), Object::String);
        let args = [Value::from(obj.addr())];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert_eq!(ret.as_int(), 5);
    }

    #[test]
    fn resolve_symbol_system_succeeds_when_libc_opens() {
        let lib = match open_libc_ungated() {
            Some(lib) => lib,
            None => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: libc not reachable via dlopen");
                }
                eprintln!("skipping: libc not reachable via dlopen");
                return;
            }
        };
        resolve_symbol(&lib, "system").expect("hand-written code may resolve system");
    }

    #[test]
    fn resolve_symbol_execve_succeeds_when_libc_opens() {
        let lib = match open_libc_ungated() {
            Some(lib) => lib,
            None => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: libc not reachable via dlopen");
                }
                eprintln!("skipping: libc not reachable via dlopen");
                return;
            }
        };
        // POSIX `execve` is not exported by Windows CRT; `_wsystem` is the
        // classified FFI-exec symbol that opens with the same libc handle.
        let name = if cfg!(windows) { "_wsystem" } else { "execve" };
        resolve_symbol(&lib, name).expect("hand-written code may resolve FFI exec symbols");
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn apply_cb_rust_callback() {
        extern "C" fn doubler(x: i64) -> i64 {
            x * 2
        }
        let Some((_, lib_path)) = crate::ffi::require_examples_libsum() else {
            return;
        };
        let lib = match resolve_granted("sum", &lib_path) {
            Ok(l) => l,
            Err(e) => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: {e}");
                }
                eprintln!("skipping: {e}");
                return;
            }
        };
        let sig = FfiSignature::from_parts(
            "apply_cb",
            vec![FfiType::Callback(0), FfiType::Int],
            FfiType::Int,
        )
        .unwrap();
        let prepared = prepare_cif_for_symbol(&sig, &lib, "apply_cb", &[]).unwrap();
        let mut heap = Heap::default();
        let args = [
            Value::from(doubler as *const () as u64),
            Value::from(21_i64),
        ];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert_eq!(ret.as_int(), 42);
    }

    #[test]
    fn libffi_closure_int_to_int_trampoline_only() {
        use libffi::middle::{Cif, Type};
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicI64, Ordering};
        static LAST: AtomicI64 = AtomicI64::new(0);
        unsafe extern "C" fn tramp(
            _cif: &libffi::low::ffi_cif,
            result: &mut i64,
            args: *const *const c_void,
            _userdata: &(),
        ) {
            let arg_ptr = unsafe { *args };
            let arg = unsafe { *(arg_ptr as *const i64) };
            LAST.store(arg, Ordering::SeqCst);
            *result = arg * 2;
        }
        let cif = Cif::new(vec![Type::i64()], Type::i64());
        let ud = ();
        let closure = libffi::middle::Closure::new(cif, tramp, &ud);
        type Cb = unsafe extern "C" fn(i64) -> i64;
        let cb: Cb = unsafe { std::mem::transmute(*closure.code_ptr()) };
        assert_eq!(unsafe { cb(21) }, 42);
        assert_eq!(LAST.load(Ordering::SeqCst), 21);
    }

    #[test]
    fn invoke_fails_on_wrong_arity() {
        let sig = FfiSignature::from_parts("add", vec![FfiType::Int, FfiType::Int], FfiType::Int)
            .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut heap = Heap::default();
        let args = [Value::from(1_i64)];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err =
            invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures).unwrap_err();
        assert!(matches!(
            err,
            FfiError::ArityMismatch {
                expected: 2,
                got: 1
            }
        ));
    }

    #[test]
    fn promote_variadic_arg_type_widens_narrow_ints() {
        assert_eq!(promote_variadic_arg_type(FfiType::Bool), FfiType::Int);
        assert_eq!(promote_variadic_arg_type(FfiType::Int8), FfiType::Int);
        assert_eq!(promote_variadic_arg_type(FfiType::Int16), FfiType::Int);
        assert_eq!(promote_variadic_arg_type(FfiType::UInt8), FfiType::Int);
        assert_eq!(promote_variadic_arg_type(FfiType::UInt16), FfiType::Int);
        assert_eq!(promote_variadic_arg_type(FfiType::Float), FfiType::Float);
        assert_eq!(promote_variadic_arg_type(FfiType::String), FfiType::String);
        assert_eq!(promote_variadic_arg_type(FfiType::Int), FfiType::Int);
    }

    #[test]
    fn variadic_invoke_requires_at_least_nfixed_args() {
        let sig = FfiSignatureBuilder::new("printf")
            .arg(FfiType::String)
            .ret(FfiType::Int)
            .variadic()
            .build()
            .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut heap = Heap::default();
        let args: [Value; 0] = [];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err = invoke_via_libffi(&prepared, &sig, &args, Some(&[]), &mut ctx, &mut closures)
            .unwrap_err();
        assert!(matches!(
            err,
            FfiError::ArityMismatch {
                expected: 1,
                got: 0
            }
        ));
    }

    #[test]
    fn variadic_invoke_requires_type_tags() {
        let sig = FfiSignatureBuilder::new("printf")
            .arg(FfiType::String)
            .ret(FfiType::Int)
            .variadic()
            .build()
            .unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(add_two as *mut c_void);
        let mut heap = Heap::default();
        let (obj, _gc) = heap.alloc(ObjString::from("hi"), Object::String);
        let args = [Value::from(obj.addr())];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err =
            invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures).unwrap_err();
        assert!(matches!(err, FfiError::Unsupported(_)));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn variadic_invoke_libc_snprintf_formats_int() {
        use std::ffi::CStr;

        let lib = match open_libc_ungated() {
            Some(l) => l,
            None => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: libc not reachable via dlopen");
                }
                eprintln!("skipping: libc not reachable via dlopen");
                return;
            }
        };

        // Fixed prefix: Ptr (buf), Int (size), String (fmt); then variadic Int.
        let sig = FfiSignatureBuilder::new("snprintf")
            .arg(FfiType::Ptr)
            .arg(FfiType::Int)
            .arg(FfiType::String)
            .ret(FfiType::Int)
            .variadic()
            .build()
            .unwrap();
        let prepared = match prepare_cif_for_symbol(&sig, &lib, "snprintf", &[]) {
            Ok(p) => p,
            Err(e) => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: {e}");
                }
                eprintln!("skipping: {e}");
                return;
            }
        };

        let mut heap = Heap::default();
        let mut buf = vec![0u8; 64];
        let (fmt_obj, _gc) = heap.alloc(ObjString::from("hello %i"), Object::String);
        let args = [
            Value::from(buf.as_mut_ptr() as u64),
            Value::from(64_i64),
            Value::from(fmt_obj.addr()),
            Value::from(42_i64),
        ];
        let tags = [FfiType::Ptr, FfiType::Int, FfiType::String, FfiType::Int];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, Some(&tags), &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert!(ret.as_int() > 0);
        let s = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) };
        assert_eq!(s.to_string_lossy(), "hello 42");
    }
    /// COI-234: `declare(..., Int)` must reject a Stream. Do not inspect an fd.
    #[test]
    fn invoke_int_rejects_stream_argument() {
        extern "C" fn sink(_v: i64) {}
        let sig = FfiSignature::from_parts("sink", vec![FfiType::Int], FfiType::Void).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(sink as *mut c_void);
        let mut heap = Heap::default();
        let stream = crate::io::stream_stdout(&mut heap).expect("stdout stream");
        let args = [stream];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let result = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures);
        assert!(
            result.is_err(),
            "FFI Int must not coerce a Stream (no silent fd())"
        );
    }

    fn layout_from_fields(name: &str, fields: Vec<(String, FfiType)>) -> CStructLayout {
        let encoded: Vec<(String, u32)> = fields
            .iter()
            .map(|(n, ty)| (n.clone(), common::encode_tag_operand(ty.tag(), ty.aux())))
            .collect();
        let archived = common::compute_c_struct_layout(name.into(), encoded, &[]).unwrap();
        CStructLayout::from_archive(&archived)
    }

    fn instance_int(heap: &mut Heap, addr: u64, layout: &CStructLayout, name: &str) -> i64 {
        let i = layout.fields.iter().position(|(f, _)| f == name).unwrap();
        instance_field(heap, addr, layout, i).unwrap().as_int()
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Padded {
        a: u8,
        b: i32,
        c: u8,
    }

    extern "C" fn check_padded(p: Padded) -> i64 {
        if p.a == 1 && p.b == 0x11223344 && p.c == 7 {
            1
        } else {
            0
        }
    }

    #[test]
    fn padded_struct_round_trip_matches_repr_c() {
        assert_eq!(std::mem::size_of::<Padded>(), 12);
        let layout = layout_from_fields(
            "Padded",
            vec![
                ("a".into(), FfiType::UInt8),
                ("b".into(), FfiType::Int32),
                ("c".into(), FfiType::UInt8),
            ],
        );
        assert_eq!(layout.offsets, vec![0, 4, 8]);
        assert_eq!(layout.size, 12);
        assert_eq!(layout.align, 4);

        let mut heap = Heap::default();
        // A record: its slots are the fields sorted by name.
        let slots = vec![Value::from(1i64), Value::from(0x11223344i64), Value::from(7i64)];
        let (obj, _) = heap.alloc(
            crate::memory::ObjInstance::with_slots(common::FFI_STRUCT_TYPE_ID, slots),
            Object::Instance,
        );
        let value = Value::from(obj.addr());
        let mut packed = Vec::new();
        pack_struct(
            &mut heap,
            &value,
            &layout,
            std::slice::from_ref(&layout),
            &mut packed,
            &mut Lends::default(),
        )
        .unwrap();
        assert_eq!(packed.len(), 12);
        // Field bytes only: #[repr(C)] padding is uninitialized on a
        // Rust struct literal, so we do not memcmp the whole object.
        assert_eq!(packed[0], 1);
        assert_eq!(&packed[4..8], &0x11223344i32.to_ne_bytes());
        assert_eq!(packed[8], 7);

        let unpacked =
            unpack_struct(&mut heap, &layout, std::slice::from_ref(&layout), &packed).unwrap();
        let uaddr = unpacked.bits();
        assert_eq!(instance_int(&mut heap, uaddr, &layout, "a"), 1);
        assert_eq!(instance_int(&mut heap, uaddr, &layout, "b"), 0x11223344);
        assert_eq!(instance_int(&mut heap, uaddr, &layout, "c"), 7);

        let layouts = vec![layout];
        let sig = FfiSignature::from_parts("check_padded", vec![FfiType::Struct(0)], FfiType::Int)
            .unwrap();
        let mut prepared = prepare_cif(&sig, &layouts).unwrap();
        prepared.addr = CodePtr::from_ptr(check_padded as *mut c_void);
        let args = [value];
        let mut ctx = InvokeContext::new(&mut heap, &layouts);
        let mut closures = Vec::new();
        let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
            .unwrap()
            .unwrap();
        assert_eq!(ret.as_int(), 1, "libffi must pass the padded C layout");
    }

    #[test]
    fn invoke_string_interior_nul_is_error() {
        extern "C" fn sink(_s: *const c_char) {}
        let sig = FfiSignature::from_parts("sink", vec![FfiType::String], FfiType::Void).unwrap();
        let mut prepared = prepare_cif(&sig, &[]).unwrap();
        prepared.addr = CodePtr::from_ptr(sink as *mut c_void);
        let mut heap = Heap::default();
        let (obj, _) = heap.alloc(ObjString::from("a\0b"), Object::String);
        let args = [Value::from(obj.addr())];
        let mut ctx = InvokeContext::new(&mut heap, &[]);
        let mut closures = Vec::new();
        let err =
            invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures).unwrap_err();
        assert!(matches!(err, FfiError::InteriorNul));
        assert_eq!(heap.ffi_string_live_count(), 0);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn tight_ffi_string_loop_resets_cstring_arena() {
        let lib = match open_libc_ungated() {
            Some(l) => l,
            None => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: libc not reachable via dlopen");
                }
                eprintln!("skipping: libc not reachable via dlopen");
                return;
            }
        };
        let sig = FfiSignature::from_parts("strlen", vec![FfiType::String], FfiType::Int).unwrap();
        let prepared = match prepare_cif_for_symbol(&sig, &lib, "strlen", &[]) {
            Ok(p) => p,
            Err(e) => {
                if std::env::var_os("CI").is_some() {
                    panic!("FFI soft-skip forbidden in CI: {e}");
                }
                eprintln!("skipping: {e}");
                return;
            }
        };
        let mut heap = Heap::default();
        let (obj, _gc) = heap.alloc(ObjString::from("hello"), Object::String);
        let args = [Value::from(obj.addr())];
        for _ in 0..10_000 {
            let mut ctx = InvokeContext::new(&mut heap, &[]);
            let mut closures = Vec::new();
            let ret = invoke_via_libffi(&prepared, &sig, &args, None, &mut ctx, &mut closures)
                .unwrap()
                .unwrap();
            assert_eq!(ret.as_int(), 5);
            assert_eq!(
                heap.ffi_string_live_count(),
                0,
                "CString arena must reset after each invoke"
            );
        }
    }
}

//! Pointer arguments of direct extern calls from native code, and the
//! copies a call needs (`coil_native_ffi_arg`).

use std::ffi::c_void;

use common::Value;

use crate::memory::{Heap, Object};

use super::signature::FfiError;

/// How a direct extern call passes a pointer argument.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectPtr {
    /// A `string` as a NUL-terminated copy for the call.
    CStr,
    /// A `string` or `Vec<byte>` as `const uint8_t *`.
    ConstBytes,
    /// A `Vec<byte>` as `uint8_t *`, written back.
    Bytes,
    /// A `Vec<float32>` as `float *`, written back.
    Floats32,
    /// A `ptr`: an `int` address, or an `int` array or tuple as a
    /// temporary `int64_t[]` written back.
    Ptr,
    /// A `Vec<intN>`: a packed C array of the sized integer `aux` names
    /// ([`common::tag::INTS`]), written back widened unless `readonly`.
    Ints(u32),
    /// A `readonly Vec<string>` as `const char *const *`
    /// ([`common::tag::STRINGS`]): each a NUL-terminated copy.
    Strings,
}

/// The copies the pointer arguments of one direct extern call made, until
/// [`Self::finish`] writes them back after the call.
#[derive(Default)]
pub struct DirectCopies {
    ints: Vec<Vec<i64>>,
    ints_back: Vec<(u64, usize)>,
    bytes: Vec<Vec<u8>>,
    bytes_back: Vec<(u64, usize)>,
    singles: Vec<Vec<f32>>,
    singles_back: Vec<(u64, usize)>,
    structs: Vec<StructArray>,
    sized: Vec<SizedInts>,
    /// What struct arguments' pointer and lending fields point at.
    lends: Vec<super::Lends>,
}

impl DirectCopies {
    /// `value` as the C pointer a direct extern call passes for `kind`,
    /// with the same rules as the runtime's call: a buffer is lent in place
    /// when `lend` (no other argument is the same word) and it is packed,
    /// else copied (and written back by [`Self::finish`] for `Bytes` and an
    /// array `Ptr`).
    pub fn arg(
        &mut self,
        heap: &mut Heap,
        kind: DirectPtr,
        value: Value,
        lend: bool,
    ) -> Result<u64, FfiError> {
        Ok(match kind {
            DirectPtr::CStr => match heap.cstr_from_addr(value.bits()) {
                Ok(Some(p)) => p as u64,
                Ok(None) => heap
                    .intern_ffi_bytes(b"")
                    .map_err(|_| FfiError::InteriorNul)? as u64,
                Err(crate::memory::InteriorNul) => return Err(FfiError::InteriorNul),
            },
            DirectPtr::ConstBytes | DirectPtr::Bytes => {
                let writable = kind == DirectPtr::Bytes;
                let (p, back) = byte_arg_from_value(heap, &value, writable, lend, &mut self.bytes)?;
                if let Some(addr) = back {
                    self.bytes_back.push((addr, self.bytes.len() - 1));
                }
                p as u64
            }
            DirectPtr::Floats32 => {
                let (p, back) = singles_arg_from_value(heap, &value, lend, &mut self.singles)?;
                if let Some(addr) = back {
                    self.singles_back.push((addr, self.singles.len() - 1));
                }
                p as u64
            }
            DirectPtr::Ptr => {
                let (p, back) = array_buffer_from_value(heap, &value, lend, &mut self.ints)?;
                if let Some(addr) = back {
                    self.ints_back.push((addr, self.ints.len() - 1));
                }
                p as u64
            }
            DirectPtr::Ints(aux) => {
                let mut array = SizedInts::pack(heap, &value, aux)?;
                let p = array.as_mut_ptr() as u64;
                self.sized.push(array);
                p
            }
            DirectPtr::Strings => {
                let mut lends = super::Lends::default();
                let p = super::strings_arg(heap, &value, &mut lends)?;
                self.lends.push(lends);
                p
            }
        })
    }

    /// Keep a packed array of structs for the call; its C pointer.
    pub fn struct_array(&mut self, mut array: StructArray) -> u64 {
        let p = array.as_mut_ptr() as u64;
        self.structs.push(array);
        p
    }

    /// The call's packed arrays of structs, to write back
    /// ([`StructArray::changed`]) before [`Self::finish`].
    pub fn take_struct_arrays(&mut self) -> Vec<StructArray> {
        std::mem::take(&mut self.structs)
    }

    /// A call that does not run after all (an argument failed): drop the
    /// copies without writing them back, with the call's C strings.
    pub fn discard(&mut self, heap: &mut Heap) {
        self.ints.clear();
        self.ints_back.clear();
        self.bytes.clear();
        self.bytes_back.clear();
        self.singles.clear();
        self.singles_back.clear();
        self.structs.clear();
        self.sized.clear();
        self.lends.clear();
        heap.reset_ffi_strings();
    }

    /// Struct `id`'s C bytes of the record `value` into `out`, with
    /// `string`, `ptr` and lending fields: what they point at lives until
    /// [`Self::finish`].
    pub fn pack_struct(
        &mut self,
        heap: &mut Heap,
        value: Value,
        id: u32,
        layouts: &[crate::memory::CStructLayout],
        out: &mut [u8],
    ) -> Result<(), FfiError> {
        let mut lends = super::Lends::default();
        super::pack_struct_lending(heap, value, id, layouts, out, &mut lends)?;
        self.lends.push(lends);
        Ok(())
    }

    /// After the call: write the copies back and drop them, with the
    /// call's C strings.
    pub fn finish(&mut self, heap: &mut Heap) {
        copy_array_buffers_back(heap, &self.ints_back, &self.ints);
        copy_byte_buffers_back(heap, &self.bytes_back, &self.bytes);
        copy_singles_buffers_back(heap, &self.singles_back, &self.singles);
        for array in &self.sized {
            array.write_back(heap);
        }
        self.discard(heap);
    }
}

/// A `ptr` argument as C sees it: an `int` or `float` array as an
/// `int64_t[]` / `double[]` (a word is the element's bits), a tuple as a
/// copy of its words, anything else as its word (an address). `Some(addr)`
/// when the words are a copy that goes back into that array after the call.
///
/// An array of numbers is lent in place when `lend` (no coil callback can
/// run during the call and no other argument is the same array, the rules
/// [`byte_arg_from_value`] lends by): its words are the C array, so the
/// callee reads and writes it with no copy either way. An array that may
/// hold references, or that is not stored one word per element, is copied.
pub(super) fn array_buffer_from_value(
    heap: &Heap,
    value: &Value,
    lend: bool,
    bufs: &mut Vec<Vec<i64>>,
) -> Result<(*mut c_void, Option<u64>), FfiError> {
    let addr = value.bits();
    if let Some(obj) = heap.find_object_by_addr(addr) {
        if lend
            && let Object::Array(gc) = &obj
            && gc.as_ref().holds_no_refs()
            && let Some((words, n)) = gc.as_ref().words_view_for_load()
            && n > 0
        {
            return Ok((words.cast::<c_void>(), None));
        }
        let mut buf: Vec<i64> = match &obj {
            Object::Array(gc) => gc.as_ref().iter().map(|v| v.as_int()).collect(),
            Object::Enum(gc) if gc.as_ref().is_tuple() => {
                gc.as_ref().elements().iter().map(|v| v.as_int()).collect()
            }
            _ => Vec::new(),
        };
        if !buf.is_empty() {
            let ptr = buf.as_mut_ptr() as *mut c_void;
            bufs.push(buf);
            return Ok((ptr, Some(addr)));
        }
    }
    Ok((value.raw() as *mut c_void, None))
}

/// Backing for an empty byte view, so C never gets a dangling pointer.
static EMPTY_CONST_BYTES: [u8; 1] = [0];

/// A byte argument as C sees it: a `Vec<byte>` (or byte tuple) as `Bytes`
/// (`uint8_t *`, `writable`), or a `string` / `Vec<byte>` (or byte tuple) as
/// `ConstBytes` (read-only `const uint8_t *`). No NUL terminator; the callee
/// takes the length separately. `Some(addr)` when the bytes are a copy that
/// goes back into that array after the call.
///
/// A string is lent in place: its bytes never move or change while the
/// string lives (`memory::strbuf`), and the interpreter roots the call's arguments
/// until it returns. A packed array is lent in place too when `lend` (no
/// coil callback can run during the call, so nothing can grow, unpack or
/// free it) and no other argument names the same array (so C sees no
/// aliasing a copy would not have had): a `Bytes` callee then writes the
/// array itself, which is what copying back gave. Anything else (a
/// word-stored array, a tuple, an empty array) is copied in, and a
/// `Bytes` array copied back, as before.
pub(super) fn byte_arg_from_value(
    heap: &Heap,
    value: &Value,
    writable: bool,
    lend: bool,
    bufs: &mut Vec<Vec<u8>>,
) -> Result<(*mut c_void, Option<u64>), FfiError> {
    let addr = value.bits();
    if addr == 0 && !writable {
        return Ok((EMPTY_CONST_BYTES.as_ptr() as *mut c_void, None));
    }
    let (mut buf, copy_back): (Vec<u8>, bool) = match heap.find_object_by_addr(addr) {
        Some(Object::String(gc)) if !writable => {
            let bytes = gc.as_ref().data.as_bytes();
            if bytes.is_empty() {
                return Ok((EMPTY_CONST_BYTES.as_ptr() as *mut c_void, None));
            }
            return Ok((bytes.as_ptr() as *mut c_void, None));
        }
        Some(Object::Array(mut gc)) => {
            if lend
                && let Some(bytes) = gc.as_mut().bytes_mut()
                && !bytes.is_empty()
            {
                return Ok((bytes.as_mut_ptr() as *mut c_void, None));
            }
            (gc.as_ref().to_byte_vec(), writable)
        }
        Some(Object::Enum(gc)) if gc.as_ref().is_tuple() => (
            gc.as_ref()
                .elements()
                .iter()
                .map(|v| v.as_int() as u8)
                .collect(),
            false,
        ),
        _ => {
            return Err(FfiError::Unsupported(if writable {
                "Bytes argument must be a Vec<byte>".into()
            } else {
                "ConstBytes argument must be a string or Vec<byte>".into()
            }));
        }
    };
    // Never hand C a dangling pointer for an empty buffer.
    buf.reserve(1);
    let ptr = buf.as_mut_ptr() as *mut c_void;
    bufs.push(buf);
    Ok((ptr, copy_back.then_some(addr)))
}

/// A `Vec<float32>` argument as C's `float *`. Its `f32` storage is lent
/// in place under [`byte_arg_from_value`]'s rules (`lend`, not empty);
/// anything else (word storage, a tuple, an empty array) is copied in as
/// singles, `Some(addr)` then naming the array the copy goes back into
/// after the call ([`copy_singles_buffers_back`]).
pub(super) fn singles_arg_from_value(
    heap: &Heap,
    value: &Value,
    lend: bool,
    bufs: &mut Vec<Vec<f32>>,
) -> Result<(*mut c_void, Option<u64>), FfiError> {
    let addr = value.bits();
    let (mut singles, back): (Vec<f32>, bool) = match heap.find_object_by_addr(addr) {
        Some(Object::Array(mut gc)) => {
            if lend
                && let Some(s) = gc.as_mut().singles_mut()
                && !s.is_empty()
            {
                return Ok((s.as_mut_ptr().cast::<c_void>(), None));
            }
            (
                gc.as_ref().iter().map(|v| v.as_float() as f32).collect(),
                true,
            )
        }
        Some(Object::Enum(gc)) if gc.as_ref().is_tuple() => (
            gc.as_ref()
                .elements()
                .iter()
                .map(|v| v.as_float() as f32)
                .collect(),
            false,
        ),
        _ => {
            return Err(FfiError::Unsupported(
                "a float * argument must be a Vec<float32>".into(),
            ));
        }
    };
    // Never hand C a dangling pointer for an empty buffer.
    singles.reserve(1);
    let ptr = singles.as_mut_ptr();
    bufs.push(singles);
    Ok((ptr.cast::<c_void>(), back.then_some(addr)))
}

pub(super) fn copy_singles_buffers_back(
    heap: &mut Heap,
    targets: &[(u64, usize)],
    bufs: &[Vec<f32>],
) {
    for &(addr, buf_idx) in targets {
        if let Some(buf) = bufs.get(buf_idx) {
            heap.update_array_singles(addr, buf);
        }
    }
}

pub(super) fn copy_byte_buffers_back(heap: &mut Heap, targets: &[(u64, usize)], bufs: &[Vec<u8>]) {
    for &(addr, buf_idx) in targets {
        let Some(buf) = bufs.get(buf_idx) else {
            continue;
        };
        heap.update_array_bytes(addr, buf);
    }
}

pub(super) fn copy_array_buffers_back(
    heap: &mut Heap,
    targets: &[(u64, usize)],
    bufs: &[Vec<i64>],
) {
    for &(addr, buf_idx) in targets {
        let Some(buf) = bufs.get(buf_idx) else {
            continue;
        };
        heap.update_array_elements(addr, buf);
    }
}

/// What goes back after a call that lent a [`StructArray`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructBack {
    /// Nothing: C got a `const S *` (`readonly`).
    Nothing,
    /// The elements C changed, as new records in the `Vec` (`Vec<S>`).
    Elements,
    /// C's bytes into the fields of the one record (`mut S`, #3272).
    Record,
}

/// A `Vec<S>` of `extern struct` `S` as the packed C array `S *` a call
/// passes (#3271), or one record of it by pointer (#3272): each record in
/// the struct's C layout, `size` bytes apart. C may write it: after the
/// call what [`Self::back`] says goes back ([`Self::changed`],
/// [`store_struct_element`]).
pub struct StructArray {
    /// The coil array the elements came from, or the record.
    pub addr: u64,
    /// What goes back after the call.
    pub back: StructBack,
    /// The struct's id.
    pub id: u32,
    /// The struct's C size, the array's stride.
    pub size: usize,
    /// How many elements.
    pub len: usize,
    /// The C bytes, in words so the array is 8-byte aligned (at least one,
    /// so C never gets a dangling pointer).
    words: Vec<u64>,
    /// The bytes as packed, to tell which elements C changed.
    before: Vec<u8>,
}

impl StructArray {
    /// Room for `len` structs of `size` bytes, zeroed.
    pub fn new(addr: u64, id: u32, size: usize, len: usize) -> Self {
        let words = vec![0u64; (size * len).div_ceil(8).max(1)];
        Self {
            addr,
            back: StructBack::Elements,
            id,
            size,
            len,
            words,
            before: Vec::new(),
        }
    }

    /// Element `i`'s bytes.
    pub fn element_mut(&mut self, i: usize) -> &mut [u8] {
        let size = self.size;
        &mut self.bytes_mut()[i * size..(i + 1) * size]
    }

    /// Element `i`'s bytes.
    pub fn element(&self, i: usize) -> &[u8] {
        &self.bytes()[i * self.size..(i + 1) * self.size]
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: the words hold at least `size * len` bytes.
        unsafe {
            std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.size * self.len)
        }
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the words hold at least `size * len` bytes.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.words.as_mut_ptr().cast::<u8>(),
                self.size * self.len,
            )
        }
    }

    /// Once every element is packed: remember the bytes C is given.
    pub fn packed(&mut self) {
        self.before = self.bytes().to_vec();
    }

    /// The C pointer.
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.words.as_mut_ptr().cast::<c_void>()
    }

    /// With `back` going back after the call.
    pub fn with_back(mut self, back: StructBack) -> Self {
        self.back = back;
        self
    }

    /// The elements whose bytes C changed (none when nothing goes back).
    pub fn changed(&self) -> Vec<usize> {
        if self.back == StructBack::Nothing {
            return Vec::new();
        }
        let size = self.size.max(1);
        (0..self.len)
            .filter(|&i| self.before.get(i * size..(i + 1) * size) != Some(self.element(i)))
            .collect()
    }
}

/// The elements of the array `value`, a `Vec<S>` of an `extern struct`
/// (#3271): the records a packed C array is made of.
pub fn struct_array_elements(heap: &Heap, value: &Value) -> Result<Vec<Value>, FfiError> {
    match heap.find_object_by_addr(value.bits()) {
        Some(Object::Array(gc)) => Ok(gc.as_ref().iter().collect()),
        _ => Err(FfiError::Unsupported(
            "an array of extern structs must be a Vec of its records".into(),
        )),
    }
}

/// After a call that changed element `i` of the packed array the coil
/// array `addr` was lent as: the new record `record` takes its place (the
/// array owns it; the old one loses that owner). Nothing when the array
/// is gone or shorter now (a callback changed it).
pub fn store_struct_element(heap: &mut Heap, addr: u64, i: usize, record: Value) {
    let Some(Object::Array(mut gc)) = heap.find_object_by_addr(addr) else {
        return;
    };
    let Some(old) = gc.as_ref().get(i) else {
        return;
    };
    heap.rc_retain(record);
    gc.as_mut().set(i, record);
    heap.rc_drop(old);
}

/// A `Vec<intN>` as the packed C array of the sized integer a call passes
/// (#3272): each element narrowed to the C type; after the call, unless
/// `readonly`, the elements go back widened (sign or zero extended) when C
/// changed any.
pub struct SizedInts {
    addr: u64,
    elem: u32,
    size: usize,
    len: usize,
    back: bool,
    words: Vec<u64>,
    before: Vec<u8>,
}

impl SizedInts {
    /// The array `value` packed for [`common::tag::INTS`] aux `aux`.
    pub fn pack(heap: &Heap, value: &Value, aux: u32) -> Result<Self, FfiError> {
        let elem = aux & (common::INTS_CONST - 1);
        let size = common::sized_int_bytes(elem)
            .ok_or_else(|| FfiError::Unsupported(format!("not a sized integer tag {elem}")))?;
        let values: Vec<i64> = match heap.find_object_by_addr(value.bits()) {
            Some(Object::Array(gc)) => gc.as_ref().iter().map(|v| v.as_int()).collect(),
            _ => {
                return Err(FfiError::Unsupported(
                    "a C array of sized integers must be a Vec<int>".into(),
                ));
            }
        };
        let len = values.len();
        let mut array = Self {
            addr: value.bits(),
            elem,
            size,
            len,
            back: aux & common::INTS_CONST == 0,
            words: vec![0u64; (size * len).div_ceil(8).max(1)],
            before: Vec::new(),
        };
        let bytes = array.bytes_mut();
        for (i, v) in values.iter().enumerate() {
            bytes[i * size..(i + 1) * size].copy_from_slice(&v.to_ne_bytes()[..size]);
        }
        if array.back {
            array.before = array.bytes_mut().to_vec();
        }
        Ok(array)
    }

    fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: the words hold at least `size * len` bytes.
        unsafe {
            std::slice::from_raw_parts_mut(
                self.words.as_mut_ptr().cast::<u8>(),
                self.size * self.len,
            )
        }
    }

    fn bytes(&self) -> &[u8] {
        // SAFETY: as in `bytes_mut`.
        unsafe {
            std::slice::from_raw_parts(self.words.as_ptr().cast::<u8>(), self.size * self.len)
        }
    }

    /// The C pointer.
    pub fn as_mut_ptr(&mut self) -> *mut c_void {
        self.words.as_mut_ptr().cast::<c_void>()
    }

    /// After the call: C's values widened back into the array, when it
    /// changed any and the parameter is not `readonly`.
    pub fn write_back(&self, heap: &mut Heap) {
        if !self.back || self.before == self.bytes() {
            return;
        }
        use common::tag;
        let values: Vec<i64> = self
            .bytes()
            .chunks_exact(self.size)
            .map(|c| match self.elem {
                tag::INT8 => i64::from(c[0] as i8),
                tag::UINT8 => i64::from(c[0]),
                tag::INT16 => i64::from(i16::from_ne_bytes([c[0], c[1]])),
                tag::UINT16 => i64::from(u16::from_ne_bytes([c[0], c[1]])),
                tag::INT32 => i64::from(i32::from_ne_bytes([c[0], c[1], c[2], c[3]])),
                tag::UINT32 => i64::from(u32::from_ne_bytes([c[0], c[1], c[2], c[3]])),
                _ => i64::from_ne_bytes(c.try_into().unwrap_or([0; 8])),
            })
            .collect();
        heap.update_array_elements(self.addr, &values);
    }
}

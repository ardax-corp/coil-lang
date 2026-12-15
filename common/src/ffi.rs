//! Shared FFI type tags and names (compiler + runtime must agree).

/// Tag integers embedded in `CONST` operands and `FFIType` enum variants.
pub mod tag {
    pub const INT: u32 = 0;
    pub const FLOAT: u32 = 1;
    pub const STRING: u32 = 2;
    pub const VOID: u32 = 3;
    pub const BOOL: u32 = 4;
    pub const INT8: u32 = 5;
    pub const INT16: u32 = 6;
    pub const INT32: u32 = 7;
    pub const UINT8: u32 = 8;
    pub const UINT16: u32 = 9;
    pub const UINT32: u32 = 10;
    pub const UINT64: u32 = 11;
    pub const PTR: u32 = 12;
    pub const CALLBACK: u32 = 13;
    /// Struct-by-value; operand carries struct layout id in upper bits at declare time.
    pub const STRUCT: u32 = 14;
    /// Byte buffer (`Vec<byte>`): passed as `uint8_t *`, copied back after the call.
    pub const BYTES: u32 = 15;
    /// Read-only byte view (`string` or `Vec<byte>`): passed as `const uint8_t *`,
    /// never copied back; a string is lent in place.
    pub const CONST_BYTES: u32 = 16;
    /// A 32-bit C `float`: a coil `float` narrowed for an argument or a
    /// struct field and widened back for a result (#2997).
    pub const FLOAT32: u32 = 17;
    /// Highest tag; operands above it carry an aux id (see [`super::encode_tag_operand`]).
    pub const LAST: u32 = FLOAT32;
    /// A fixed-size C array, as an `extern struct` field only (`float m[16]`
    /// is `m: [float32; 16]`). Never bare: its aux holds the element tag and
    /// the length ([`super::encode_array_aux`]), so it is not a variant of
    /// `ffi::types` and sits above [`LAST`].
    pub const ARRAY: u32 = 18;
    /// A C callback's `void *` userdata, in a callback signature's second
    /// form only (archive 8.26): the parameter where C passes back what
    /// the extern call gave it, which a closure callback is called through.
    /// Never bare, so it sits above [`LAST`].
    pub const USERDATA: u32 = 19;
    /// A `float32` buffer (`Vec<float32>`, archive 8.39): passed as
    /// `float *`, its `f32` storage lent in place or a copy written back.
    /// Never written by name: an `extern` parameter typed `Vec<float32>`
    /// gets it, so it is not a variant of `ffi::types` and sits above
    /// [`LAST`] (bare, with no aux).
    pub const FLOATS32: u32 = 20;
    /// An array of `extern struct`s (`Vec<S>`, archive 8.49): passed as a
    /// packed C array `S *` of the struct (id in the aux, as for
    /// [`STRUCT`]), copied in and written back after the call (#3271).
    /// Never written by name: an `extern` parameter typed `Vec<S>` gets
    /// it, so it sits above [`LAST`].
    pub const STRUCTS: u32 = 21;
    /// One `extern struct` by pointer, read-only (`readonly S s`, archive
    /// 8.50): passed as `const S *` to a copy of the record in C layout
    /// (id in the aux). Never written by name; above [`LAST`].
    pub const STRUCT_REF: u32 = 22;
    /// One `extern struct` by pointer, written back (`mut S s`, archive
    /// 8.50): passed as `S *` to a copy of the record in C layout, and C's
    /// bytes go back into the record's fields after the call (#3272).
    pub const STRUCT_MUT: u32 = 23;
    /// A read-only array of `extern struct`s (`readonly Vec<S>`, archive
    /// 8.50): a packed `const S *` as [`STRUCTS`], with nothing written back.
    pub const CONST_STRUCTS: u32 = 24;
    /// A `Vec` of a sized integer type (`Vec<int32>`, `Vec<uint16>`, …,
    /// archive 8.51): passed as a packed C array of that type (`int32_t *`),
    /// each element narrowed, and written back widened unless the aux's
    /// [`super::INTS_CONST`] bit says `readonly` (#3272). The aux's low 5
    /// bits are the element's tag. Never written by name; above [`LAST`].
    pub const INTS: u32 = 25;
    /// `readonly Vec<string>` (archive 8.52): a `const char *const *`, each
    /// string NUL-terminated for the call only (#3272). As a parameter or
    /// an `extern struct` field. Above [`LAST`], no aux.
    pub const STRINGS: u32 = 26;
}

/// Whether `tag` is an `extern struct` field that lends data for the call
/// only (#3272): `readonly S`, `readonly Vec<..>` of a struct, a sized
/// integer, `byte`, `float32` or `string`. Such a field is a C pointer; an
/// empty `Vec` is `NULL`.
pub fn is_lend_field(tag: u32) -> bool {
    matches!(tag, tag::STRUCT_REF | tag::CONST_STRUCTS | tag::INTS | tag::CONST_BYTES | tag::FLOATS32 | tag::STRINGS)
}

/// [`tag::INTS`]'s aux bit: a `readonly Vec<intN>` (`const intN_t *`),
/// nothing written back.
pub const INTS_CONST: u32 = 1 << 5;

/// The C size in bytes of a sized integer element tag of [`tag::INTS`].
pub fn sized_int_bytes(elem: u32) -> Option<usize> {
    match elem {
        tag::INT8 | tag::UINT8 => Some(1),
        tag::INT16 | tag::UINT16 => Some(2),
        tag::INT32 | tag::UINT32 => Some(4),
        tag::UINT64 => Some(8),
        _ => None,
    }
}

const _: () = assert!(tag::ARRAY > tag::LAST && tag::ARRAY < (1 << ARRAY_ELEM_BITS));

/// Bits of an [`tag::ARRAY`] operand's aux that hold the element tag.
const ARRAY_ELEM_BITS: u32 = 5;

/// The longest C array an `extern struct` field can be: the length shares
/// the operand's 16 aux bits with the element tag.
pub const MAX_C_ARRAY_LEN: u32 = (1 << (16 - ARRAY_ELEM_BITS)) - 1;

/// Whether a C array field can hold elements of tag `elem`: numbers and
/// bools (a pointer-sized word, a string or a struct cannot).
pub fn is_c_array_elem(elem: u32) -> bool {
    matches!(
        elem,
        tag::INT
            | tag::FLOAT
            | tag::FLOAT32
            | tag::BOOL
            | tag::INT8
            | tag::INT16
            | tag::INT32
            | tag::UINT8
            | tag::UINT16
            | tag::UINT32
            | tag::UINT64
    )
}

/// The aux of a `[elem; len]` field's [`tag::ARRAY`] operand; `None` for an
/// element [`is_c_array_elem`] refuses or a length outside
/// `1..=`[`MAX_C_ARRAY_LEN`].
pub fn encode_array_aux(elem: u32, len: u32) -> Option<u32> {
    (is_c_array_elem(elem) && (1..=MAX_C_ARRAY_LEN).contains(&len)).then_some((len << ARRAY_ELEM_BITS) | elem)
}

/// `(element tag, length)` of an [`tag::ARRAY`] operand's aux.
pub fn decode_array_aux(aux: u32) -> (u32, u32) {
    (aux & ((1 << ARRAY_ELEM_BITS) - 1), aux >> ARRAY_ELEM_BITS)
}

pub const BUILTIN_FFI_TYPE_ENUM: &str = "FFIType";

/// Built-in `FFIType` variant names in tag order (must match runtime decoder).
pub const BUILTIN_FFI_TYPE_VARIANTS: &[&str] = &[
    "Int", "Float", "String", "Void", "Bool", "Int8", "Int16", "Int32", "UInt8", "UInt16",
    "UInt32", "UInt64", "Ptr", "Callback", "Struct", "Bytes", "ConstBytes", "Float32",
];

/// Map a bare type name (extern blocks, aliases) to a tag.
pub fn tag_from_type_name(name: &str) -> Option<u32> {
    match name.to_ascii_lowercase().as_str() {
        "int" | "int64" | "i64" => Some(tag::INT),
        "float" | "f64" | "double" => Some(tag::FLOAT),
        "float32" => Some(tag::FLOAT32),
        "string" | "str" | "cstring" => Some(tag::STRING),
        "void" => Some(tag::VOID),
        "bool" | "boolean" => Some(tag::BOOL),
        "int8" | "i8" => Some(tag::INT8),
        "int16" | "i16" => Some(tag::INT16),
        "int32" | "i32" => Some(tag::INT32),
        "uint8" | "u8" => Some(tag::UINT8),
        "uint16" | "u16" => Some(tag::UINT16),
        "uint32" | "u32" => Some(tag::UINT32),
        "uint64" | "u64" => Some(tag::UINT64),
        "ptr" | "pointer" => Some(tag::PTR),
        "callback" => Some(tag::CALLBACK),
        "bytes" => Some(tag::BYTES),
        "constbytes" | "const_bytes" => Some(tag::CONST_BYTES),
        "userdata" => Some(tag::USERDATA),
        _ => None,
    }
}

/// Surface module path for FFI type tags (`use ffi::types::*;`).
pub const FFI_TYPES_MODULE: &str = "ffi::types";

/// True when `name` is the reserved built-in FFI enum (legacy `FFIType`
/// or the namespaced `ffi::types` path).
pub fn is_builtin_ffi_enum(name: &str) -> bool {
    name == BUILTIN_FFI_TYPE_ENUM || name == FFI_TYPES_MODULE
}

/// True when `enum_name::variant` is a built-in FFI type constructor.
pub fn is_builtin_ffi_variant(enum_name: &str, variant_name: &str) -> bool {
    if !is_builtin_ffi_enum(enum_name) {
        return false;
    }
    BUILTIN_FFI_TYPE_VARIANTS.contains(&variant_name)
}

/// Encode a tag (and optional aux id) into a CONST operand for declare/invoke:
/// the tag in the low 5 bits, the aux's low 16 bits in the high 16 and
/// its bits 16 to 26 in bits 5 to 15 (every tag is below 32, so a word
/// whose aux fits 16 bits is what it always was).
pub fn encode_tag_operand(tag: u32, aux: u32) -> u32 {
    if aux == 0 {
        tag
    } else {
        debug_assert!(tag < 32 && aux < 1 << 27, "tag {tag} aux {aux}");
        (aux << 16) | ((aux >> 16) << 5) | (tag & 0x1F)
    }
}

/// The parameter tags a C callback can take, by their digit in
/// [`encode_callback_sig`]'s first form (`0` ends the list).
const CALLBACK_PARAMS: [u32; 5] = [tag::INT, tag::FLOAT, tag::BOOL, tag::PTR, tag::STRING];
/// The result tags a C callback can return, by their digit.
const CALLBACK_RETS: [u32; 5] = [tag::VOID, tag::INT, tag::FLOAT, tag::BOOL, tag::PTR];
/// The second form's parameter tags (archive 8.26): the first form's, a
/// C `float` and the userdata pointer.
const CALLBACK_PARAMS_WIDE: [u32; 7] = [tag::INT, tag::FLOAT, tag::BOOL, tag::PTR, tag::STRING, tag::FLOAT32, tag::USERDATA];
/// The second form's result tags.
const CALLBACK_RETS_WIDE: [u32; 6] = [tag::VOID, tag::INT, tag::FLOAT, tag::BOOL, tag::PTR, tag::FLOAT32];
/// Where the second form's auxes start: above every first-form one.
const CALLBACK_WIDE_BASE: u32 = 1 << 16;

/// An `extern fn`: a Coil function a host application calls through the C
/// ABI by the symbol `symbol` (docs/internals/embedding.md). Its C entry
/// stores its arguments as words and calls into the runtime the host
/// started with its body and [`ExportSig`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedFn {
    /// The C symbol: the function's name.
    pub symbol: String,
    /// The function's table key, as `ProgramDebug::fn_symbols` names its body.
    pub function: String,
    /// Its C signature.
    pub sig: ExportSig,
}

/// The C form of an `extern fn`'s parameter or result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExportType {
    /// No result (`void`); never a parameter.
    Void,
    /// `int`: `int64_t`.
    Int,
    /// `float`: `double`.
    Float,
    /// `bool`: `bool`.
    Bool,
    /// `ptr`: `void *`.
    Ptr,
    /// `string`: `const char *`. A parameter is copied into a new string;
    /// a result stays valid until the next call on the thread returns one.
    String,
    /// A class instance: an opaque `coil_handle` (`uint64_t`) the host
    /// holds until `coil_handle_release`.
    Handle,
    /// An `extern struct` (its layout id): a parameter is `const T *`,
    /// copied into a record; a result is written through a trailing `T *out`
    /// parameter and the C function returns `void`.
    Struct(u32),
}

impl ExportType {
    const ALL: [ExportType; 8] = [Self::Void, Self::Int, Self::Float, Self::Bool, Self::Ptr, Self::String, Self::Handle, Self::Struct(0)];

    fn code(self) -> u64 {
        match self {
            Self::Struct(_) => 7,
            t => Self::ALL.iter().position(|&a| a == t).unwrap_or(0) as u64,
        }
    }

    fn from_code(c: u64) -> Option<Self> {
        Self::ALL.get(c as usize).copied()
    }

    /// The C type it is in a header, `struct_name` naming an extern
    /// struct's layout; a struct parameter is a pointer to it.
    pub fn c_type(self, struct_name: impl Fn(u32) -> String) -> String {
        match self {
            Self::Void => "void".into(),
            Self::Int => "int64_t".into(),
            Self::Float => "double".into(),
            Self::Bool => "bool".into(),
            Self::Ptr => "void *".into(),
            Self::String => "const char *".into(),
            Self::Handle => "coil_handle".into(),
            Self::Struct(id) => format!("const {} *", struct_name(id)),
        }
    }
}

/// An `extern fn`'s C signature. It packs into one word
/// ([`Self::encode`]), which its C entry passes to the runtime: the
/// result's code in bits 0-2, the parameter count in bits 3-7 and each
/// parameter's code in 3 bits from bit 8. A struct's layout id is not in
/// the word: the C entry stores the ids ([`Self::struct_ids`]) after its
/// argument words, and [`Self::with_struct_ids`] puts them back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportSig {
    pub params: Vec<ExportType>,
    pub ret: ExportType,
}

impl ExportSig {
    /// The most parameters an `extern fn` takes.
    pub const MAX_PARAMS: usize = 16;

    /// The signature as one word; `None` with more than [`Self::MAX_PARAMS`]
    /// parameters or a `void` one.
    pub fn encode(&self) -> Option<u64> {
        if self.params.len() > Self::MAX_PARAMS || self.params.contains(&ExportType::Void) {
            return None;
        }
        let mut w = self.ret.code() | (self.params.len() as u64) << 3;
        for (i, p) in self.params.iter().enumerate() {
            w |= p.code() << (8 + 3 * i);
        }
        Some(w)
    }

    /// The layout ids of its struct parameters, then of a struct result.
    pub fn struct_ids(&self) -> Vec<u32> {
        self.params.iter().chain([&self.ret]).filter_map(|t| if let ExportType::Struct(id) = t { Some(*id) } else { None }).collect()
    }

    /// How many of its parameters and result are structs.
    pub fn struct_count(&self) -> usize {
        self.params.iter().chain([&self.ret]).filter(|t| matches!(t, ExportType::Struct(_))).count()
    }

    /// The signature with its structs' layout ids `ids`, in
    /// [`Self::struct_ids`]'s order; `None` with too few.
    pub fn with_struct_ids(mut self, ids: &[u32]) -> Option<Self> {
        let mut ids = ids.iter();
        for t in self.params.iter_mut().chain([&mut self.ret]) {
            if let ExportType::Struct(id) = t {
                *id = *ids.next()?;
            }
        }
        Some(self)
    }

    /// Inverse of [`Self::encode`], each struct's id `0` until
    /// [`Self::with_struct_ids`].
    pub fn decode(w: u64) -> Option<Self> {
        let n = ((w >> 3) & 0x1F) as usize;
        if n > Self::MAX_PARAMS {
            return None;
        }
        let params = (0..n).map(|i| ExportType::from_code((w >> (8 + 3 * i)) & 7)).collect::<Option<Vec<_>>>()?;
        if params.contains(&ExportType::Void) {
            return None;
        }
        Some(Self { params, ret: ExportType::from_code(w & 7)? })
    }
}

/// The most parameters a callback signature (a [`tag::CALLBACK`] aux) holds.
pub const CALLBACK_MAX_PARAMS: usize = 8;
/// The most parameters the first, 16-bit form holds.
const CALLBACK_NARROW_PARAMS: usize = 5;

/// A C callback's signature as a [`tag::CALLBACK`] tag's aux. `0` (no aux)
/// is `int (*)(int64_t)`, what `ffi::types::Callback` has always meant.
/// The first form, for up to five parameters of the first types: the
/// result's digit plus five times the parameters' digits in base 6, plus
/// one (below 2^16). The second form (archive 8.26), for up to
/// [`CALLBACK_MAX_PARAMS`] parameters, C `float`s and a userdata pointer:
/// its code `c` is the result's digit plus six times the parameters'
/// digits in base 8, and the aux is 2^16 + 1 + `c` + `c` / 65535, which
/// skips every value whose low 16 bits are zero (below 2^27). `None`: a
/// type a callback cannot take or return, or too many.
pub fn encode_callback_sig(params: &[u32], ret: u32) -> Option<u32> {
    let narrow = params.len() <= CALLBACK_NARROW_PARAMS
        && CALLBACK_RETS.contains(&ret)
        && params.iter().all(|p| CALLBACK_PARAMS.contains(p));
    if narrow {
        let r = CALLBACK_RETS.iter().position(|&t| t == ret)? as u32;
        let mut digits = 0u32;
        for &p in params.iter().rev() {
            digits = digits * 6 + 1 + CALLBACK_PARAMS.iter().position(|&t| t == p)? as u32;
        }
        return Some(1 + r + 5 * digits);
    }
    if params.len() > CALLBACK_MAX_PARAMS {
        return None;
    }
    let r = CALLBACK_RETS_WIDE.iter().position(|&t| t == ret)? as u32;
    let mut digits = 0u32;
    for &p in params.iter().rev() {
        digits = digits * 8 + 1 + CALLBACK_PARAMS_WIDE.iter().position(|&t| t == p)? as u32;
    }
    let c = r + 6 * digits;
    Some(CALLBACK_WIDE_BASE + 1 + c + c / 0xFFFF)
}

/// Inverse of [`encode_callback_sig`]: the parameters' and the result's
/// tags.
pub fn decode_callback_sig(aux: u32) -> Option<(Vec<u32>, u32)> {
    if aux == 0 {
        return Some((vec![tag::INT], tag::INT));
    }
    let (n, base, max, ps, rs): (u32, u32, usize, &[u32], &[u32]) = if aux < CALLBACK_WIDE_BASE {
        (aux - 1, 6, CALLBACK_NARROW_PARAMS, &CALLBACK_PARAMS, &CALLBACK_RETS)
    } else {
        let k = aux - CALLBACK_WIDE_BASE - 1;
        if (aux & 0xFFFF) == 0 {
            return None;
        }
        (k - k / 0x10000, 8, CALLBACK_MAX_PARAMS, &CALLBACK_PARAMS_WIDE, &CALLBACK_RETS_WIDE)
    };
    let nrets = rs.len() as u32;
    let ret = rs[(n % nrets) as usize];
    let mut digits = n / nrets;
    let mut params = Vec::new();
    while digits != 0 {
        let d = digits % base;
        if d == 0 || params.len() == max {
            return None;
        }
        params.push(ps[d as usize - 1]);
        digits /= base;
    }
    Some((params, ret))
}

/// Inverse of [`encode_tag_operand`].
pub fn decode_tag_operand(enc: u32) -> (u32, u32) {
    if enc <= tag::LAST {
        (enc, 0)
    } else {
        (enc & 0x1F, (enc >> 16) | (((enc >> 5) & 0x7FF) << 16))
    }
}

/// Tag for a built-in `FFIType::Variant` name.
pub fn tag_from_variant_name(variant_name: &str) -> Option<u32> {
    BUILTIN_FFI_TYPE_VARIANTS
        .iter()
        .position(|v| *v == variant_name)
        .map(|i| i as u32)
}

/// The FFI operations native code asks the runtime for.
pub const FFI_OP_LOAD: u8 = 0;
pub const FFI_OP_DECLARE: u8 = 1;
pub const FFI_OP_INVOKE: u8 = 2;
/// An `extern` call on its words (`ExternCall`): library, function id,
/// the `n` arguments (operand bits 0..16) and, with operand bit 16, the
/// `n` arguments' type tags. The result is the C function's word; an error
/// panics.
pub const FFI_OP_CALL: u8 = 3;
/// [`FFI_OP_CALL`]'s operand bit (#3272): a call through a C function
/// pointer. Its words are `0`, the address, the `n` arguments, then the
/// parameters' encoded tags and the result's.
pub const FFI_CALL_AT: u64 = 1 << 17;
/// The most words an [`FFI_OP_CALL`] passes the runtime: library, function
/// id, the arguments and a variadic call's tags: room for the 127
/// parameters C promises with their tags. A call with more keeps the
/// argument tuple.
pub const FFI_CALL_MAX_WORDS: usize = 512;
/// The C address of a declared function: library and function id. Its
/// `Result` holds the address word (module setup stores it for a direct
/// call).
pub const FFI_OP_ADDR: u8 = 4;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variant_tags_match_declaration_order() {
        assert_eq!(tag_from_variant_name("Int"), Some(tag::INT));
        assert_eq!(tag_from_variant_name("Void"), Some(tag::VOID));
        assert_eq!(tag_from_variant_name("Ptr"), Some(tag::PTR));
        assert_eq!(tag_from_variant_name("Bytes"), Some(tag::BYTES));
        assert_eq!(tag_from_variant_name("ConstBytes"), Some(tag::CONST_BYTES));
        assert_eq!(tag_from_variant_name("Float32"), Some(tag::FLOAT32));
        assert_eq!(BUILTIN_FFI_TYPE_VARIANTS.len() as u32, tag::LAST + 1);
    }

    #[test]
    fn array_operands_round_trip() {
        let aux = encode_array_aux(tag::FLOAT32, 16).unwrap();
        assert_eq!(decode_tag_operand(encode_tag_operand(tag::ARRAY, aux)), (tag::ARRAY, aux));
        assert_eq!(decode_array_aux(aux), (tag::FLOAT32, 16));
        assert_eq!(decode_array_aux(encode_array_aux(tag::UINT8, MAX_C_ARRAY_LEN).unwrap()), (tag::UINT8, MAX_C_ARRAY_LEN));
        assert_eq!(encode_array_aux(tag::INT, 0), None);
        assert_eq!(encode_array_aux(tag::INT, MAX_C_ARRAY_LEN + 1), None);
        assert_eq!(encode_array_aux(tag::STRING, 4), None);
        assert_eq!(encode_array_aux(tag::STRUCT, 4), None);
    }

    #[test]
    fn type_name_aliases_resolve() {
        assert_eq!(tag_from_type_name("int32"), Some(tag::INT32));
        assert_eq!(tag_from_type_name("float32"), Some(tag::FLOAT32));
        // A tag with no aux id round-trips as itself, the last one too.
        assert_eq!(decode_tag_operand(encode_tag_operand(tag::FLOAT32, 0)), (tag::FLOAT32, 0));
        assert_eq!(tag_from_type_name("pointer"), Some(tag::PTR));
        assert_eq!(tag_from_type_name("const_bytes"), Some(tag::CONST_BYTES));
    }

    #[test]
    fn encode_decode_tag_operand_round_trip() {
        assert_eq!(
            decode_tag_operand(encode_tag_operand(tag::INT, 0)),
            (tag::INT, 0)
        );
        assert_eq!(
            decode_tag_operand(encode_tag_operand(tag::STRUCT, 3)),
            (tag::STRUCT, 3)
        );
        assert_eq!(
            decode_tag_operand(encode_tag_operand(tag::BYTES, 0)),
            (tag::BYTES, 0)
        );
        assert_eq!(
            decode_tag_operand(encode_tag_operand(tag::CONST_BYTES, 0)),
            (tag::CONST_BYTES, 0)
        );
    }
}

#[cfg(test)]
mod callback_sig_tests {
    use super::*;

    #[test]
    fn an_export_signature_round_trips_through_its_word() {
        use ExportType::*;
        let sigs = [
            ExportSig { params: vec![], ret: Void },
            ExportSig { params: vec![Int, Float, Bool, Ptr, String, Handle], ret: Handle },
            ExportSig { params: vec![Handle; ExportSig::MAX_PARAMS], ret: String },
            ExportSig { params: vec![Struct(3), Int, Struct(1)], ret: Struct(2) },
        ];
        for sig in sigs {
            let back = ExportSig::decode(sig.encode().expect("encodes")).and_then(|s| s.with_struct_ids(&sig.struct_ids()));
            assert_eq!(back, Some(sig));
        }
        assert_eq!(ExportSig { params: vec![Int; ExportSig::MAX_PARAMS + 1], ret: Int }.encode(), None);
        assert_eq!(ExportSig { params: vec![Void], ret: Int }.encode(), None);
    }

    #[test]
    fn a_callback_signature_round_trips_through_its_aux() {
        let sigs: &[(&[u32], u32)] = &[
            (&[], tag::VOID),
            (&[tag::INT], tag::INT),
            (&[tag::PTR, tag::PTR], tag::INT),
            (&[tag::FLOAT, tag::BOOL, tag::STRING], tag::FLOAT),
            (&[tag::STRING; 5], tag::PTR),
        ];
        for &(params, ret) in sigs {
            let aux = encode_callback_sig(params, ret).expect("encodes");
            assert!(aux != 0 && aux <= 0xFFFF);
            assert_eq!(decode_callback_sig(aux), Some((params.to_vec(), ret)));
            let (t, a) = decode_tag_operand(encode_tag_operand(tag::CALLBACK, aux));
            assert_eq!((t, a), (tag::CALLBACK, aux));
        }
        assert_eq!(decode_callback_sig(0), Some((vec![tag::INT], tag::INT)));
        // The second form: more than five parameters, or C `float`s.
        let wide: &[(&[u32], u32)] = &[
            (&[tag::INT; 6], tag::INT),
            (&[tag::FLOAT32, tag::FLOAT32], tag::FLOAT32),
            (&[tag::FLOAT32], tag::VOID),
            (&[tag::FLOAT32; 8], tag::FLOAT32),
            (&[tag::INT, tag::FLOAT, tag::FLOAT32, tag::INT, tag::BOOL, tag::INT, tag::INT, tag::STRING], tag::FLOAT),
            (&[tag::INT, tag::USERDATA], tag::INT),
            (&[tag::USERDATA; 8], tag::FLOAT32),
        ];
        for &(params, ret) in wide {
            let aux = encode_callback_sig(params, ret).expect("encodes");
            assert!(aux > 0xFFFF && aux < 1 << 27 && aux & 0xFFFF != 0);
            assert_eq!(decode_callback_sig(aux), Some((params.to_vec(), ret)));
            let word = encode_tag_operand(tag::CALLBACK, aux);
            assert!(word > 0xFFFF);
            assert_eq!(decode_tag_operand(word), (tag::CALLBACK, aux));
        }
        // A first-form signature keeps its aux, as archives hold it.
        assert_eq!(encode_callback_sig(&[tag::INT], tag::INT), Some(1 + 1 + 5));
        assert_eq!(encode_callback_sig(&[tag::INT; 9], tag::INT), None);
        assert_eq!(encode_callback_sig(&[tag::STRUCT], tag::INT), None);
        assert_eq!(encode_callback_sig(&[], tag::STRING), None);
    }
}

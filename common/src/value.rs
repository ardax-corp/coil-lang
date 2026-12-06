//! Untagged runtime values: immediates and heap pointers in one word.

/// A value's static scalar or heap type, as the compiler tags it (a
/// `STRINGIFY` operand names one; [`stringify_operand`]).
#[repr(u16)]
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ValueTag {
    Int = 0,
    Float = 1,
    Bool = 2,
    String = 3,
    Enum = 4,
    Instance = 5,
    Tuple = 6,
    Array = 7,
    Record = 8,
    Coroutine = 9,
    Ptr = 10,
    Unit = 11,
    PolyFn = 12,
}

impl ValueTag {
    /// Convert a raw `u16` to `ValueTag`; returns `None` for unknown tags.
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            0 => Some(Self::Int),
            1 => Some(Self::Float),
            2 => Some(Self::Bool),
            3 => Some(Self::String),
            4 => Some(Self::Enum),
            5 => Some(Self::Instance),
            6 => Some(Self::Tuple),
            7 => Some(Self::Array),
            8 => Some(Self::Record),
            9 => Some(Self::Coroutine),
            10 => Some(Self::Ptr),
            11 => Some(Self::Unit),
            12 => Some(Self::PolyFn),
            _ => None,
        }
    }
}

/// `STRINGIFY` operand for an immediate of static type `tag` (`Int`,
/// `Float`, `Bool`, `Unit`): `1 + tag`. Operand `0` (values with no static
/// scalar type) inspects the word: a heap string as itself, anything else
/// as an `int`.
pub const fn stringify_operand(tag: ValueTag) -> u32 {
    1 + tag as u32
}

/// A `STRINGIFY` instruction's tag for a `float32`: not a [`ValueTag`] (a
/// `float32` boxes as the `Float` holding it), but its own scalar kind, so
/// it prints its shortest single form (`0.1`, not `0.10000000149011612`).
pub const STRINGIFY_FLOAT32_TAG: u32 = 0x100;

/// The operand a `STRINGIFY` instruction's tag packs to: `0` for none or an
/// unknown tag, [`stringify_operand`] for a [`ValueTag`], `1 + tag` for
/// [`STRINGIFY_FLOAT32_TAG`].
pub fn stringify_instruction_operand(tag: Option<u32>) -> u32 {
    match tag {
        Some(STRINGIFY_FLOAT32_TAG) => 1 + STRINGIFY_FLOAT32_TAG,
        Some(t) => u16::try_from(t).ok().and_then(ValueTag::from_u16).map_or(0, stringify_operand),
        None => 0,
    }
}

/// Whether a `STRINGIFY` operand names a `float32`.
pub const fn stringify_operand_is_float32(operand: u32) -> bool {
    operand == 1 + STRINGIFY_FLOAT32_TAG
}

/// The scalar type a `STRINGIFY` operand names, or `None` for operand `0`.
pub fn stringify_tag(operand: u32) -> Option<ValueTag> {
    let raw = operand.checked_sub(1)?;
    ValueTag::from_u16(u16::try_from(raw).ok()?)
}

type Storage = u64;

/// The word a [`Value`] lives in. 64-bit targets keep a pointer so heap
/// references keep their provenance; 32-bit targets (wasm32) need a full
/// `u64` so ints and floats are not cut to the pointer width.
#[cfg(target_pointer_width = "64")]
type Word = *mut u8;
#[cfg(not(target_pointer_width = "64"))]
type Word = u64;

#[derive(Default, Copy, Clone, Eq)]
#[repr(transparent)]
pub struct Value(Word);

// `self.0 as u64` is a no-op where the word is already a `u64`.
#[cfg_attr(not(target_pointer_width = "64"), allow(clippy::unnecessary_cast))]
impl Value {
    #[inline(always)]
    fn word_bits(self) -> u64 {
        self.0 as u64
    }
}

impl From<i64> for Value {
    fn from(value: i64) -> Self {
        Self::new(value as _)
    }
}

impl PartialEq for Value {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq(&other.0)
    }
}

impl From<i32> for Value {
    fn from(value: i32) -> Self {
        Self::new(value as _)
    }
}

impl From<f64> for Value {
    fn from(value: f64) -> Self {
        Self::new(value.to_bits() as _)
    }
}

impl From<bool> for Value {
    fn from(value: bool) -> Self {
        Self::new(value as u8 as _)
    }
}

impl From<u64> for Value {
    fn from(value: u64) -> Self {
        Self::new(value as _)
    }
}

impl<T> From<*mut T> for Value {
    fn from(value: *mut T) -> Self {
        Self::new(value as _)
    }
}

impl Value {
    const fn new(raw: Storage) -> Self {
        Self(raw as _)
    }

    pub const fn replace(&mut self, value: Storage) {
        self.0 = value as _;
    }
}

impl Value {
    /// ```
    /// use common::Value;
    /// assert_eq!(Value::from(42).as_int(), 42);
    /// ```
    #[inline]
    pub fn as_int(&self) -> i64 {
        self.0 as _
    }

    /// ```
    /// use common::Value;
    /// assert_eq!(Value::from(true).as_bool(), true);
    /// ```
    #[inline]
    pub fn as_bool(&self) -> bool {
        self.0 as u8 == 1
    }

    /// ```
    /// use common::Value;
    /// assert_eq!(1.2, Value::from(1.2).as_float());
    /// ```
    #[inline]
    pub fn as_float(&self) -> f64 {
        f64::from_bits(self.0 as _)
    }

    #[inline]
    pub fn as_ptr<T>(&self) -> *mut T {
        self.raw() as _
        // NonNull::without_provenance(
        //     NonZero::new(self.raw() as _).expect("Invalid pointer address"),
        // )
    }

    /// ```
    /// use common::Value;
    /// assert_eq!(Value::from(42).raw(), 42 as _);
    /// ```
    #[inline]
    pub fn raw(&self) -> *mut u8 {
        self.0 as _
        // (self.0 as usize >> 3) as _
    }

    /// All 64 bits of the word, whatever the pointer width.
    ///
    /// ```
    /// use common::Value;
    /// assert_eq!(Value::from(5_000_000_000_i64).bits(), 5_000_000_000);
    /// ```
    #[inline]
    pub fn bits(&self) -> u64 {
        self.word_bits()
    }

    /// The all-zero word: `None`, `false`, `0`, a null pointer.
    #[inline]
    pub fn is_zero(&self) -> bool {
        self.bits() == 0
    }

    /// Heap address with the Result `Err` low bit cleared (`pointer | 1`).
    ///
    /// `Ok` is an aligned object pointer; `Err` sets bit 0. GC and root
    /// marking must look up the aligned address. Immediates and `Option`
    /// (`None` = 0) are unchanged: `0 & !1 == 0`.
    #[inline]
    pub fn heap_addr(&self) -> u64 {
        self.word_bits() & !1
    }
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0 as Storage,)
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0 as Storage,)
    }
}

#[cfg(test)]
mod tests {
    use crate::Value;

    const MIN_FLOAT: f64 = f64::MIN;
    const MAX_FLOAT: f64 = f64::MAX;

    const MIN_INT: i64 = i64::MIN;
    const MAX_INT: i64 = i64::MAX;

    #[test]
    fn ptr_tagging() {
        assert_eq!(Value::from(0).as_int(), 0);
        assert_eq!(Value::from(0).heap_addr(), 0);
        let tagged = Value::from(0x100u64 | 1);
        assert_eq!(tagged.heap_addr(), 0x100);
        assert_eq!(Value::from(0x100u64).heap_addr(), 0x100);
        assert_eq!(Value::from(0.0).as_float(), 0.0);

        assert_eq!(Value::from(MIN_INT).as_int(), MIN_INT);
        assert_eq!(Value::from(MIN_FLOAT).as_float(), MIN_FLOAT);

        assert_eq!(Value::from(MAX_INT).as_int(), MAX_INT);
        assert_eq!(Value::from(MAX_FLOAT).as_float(), MAX_FLOAT);

        assert_eq!(Value::from(false).as_int(), 0);
        assert_eq!(Value::from(true).as_int(), 1);

        assert_eq!(Value::from(32).as_int(), 32);
        assert_eq!(Value::default().as_int(), 0);
        assert_eq!(Value::from(1.2).as_float(), 1.2);

        assert_eq!(Value::default().raw(), std::ptr::null_mut());
        assert_eq!(Value::from(13).raw(), 13 as _);
        assert_eq!(Value::from(1.2).raw(), (1.2_f64).to_bits() as _);
    }
}

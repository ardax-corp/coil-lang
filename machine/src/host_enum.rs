//! Explicit Option/Result pack/unpack at the HostInvoke edge.
//!
//! Host natives construct **one** representation for a call — boxed `ObjEnum`
//! or a pointer niche — instead of allocating a box and silently unwrapping
//! it to a niche. Tag and payload must agree; mismatches return
//! [`HostEnumMismatch`] (fail closed).
//!
//! The layout for a given invoke is the `HostInvoke` operand bits
//! (`common::host_invoke_enum_layout`); the runtime installs it for the duration
//! of `NativeFn::invoke` via [`with_host_enum_layout`].

use std::cell::Cell;

use common::{
    HOST_ENUM_LAYOUT_BOXED, HOST_ENUM_LAYOUT_OPTION_NICHE, HOST_ENUM_LAYOUT_PAIR,
    HOST_ENUM_LAYOUT_RESULT_NICHE, Value,
};

use crate::io::{alloc_option_none, alloc_option_some, alloc_result_err, alloc_result_ok};
use crate::memory::{Heap, Object};

thread_local! {
    static HOST_ENUM_LAYOUT: Cell<u32> = const { Cell::new(HOST_ENUM_LAYOUT_BOXED) };
    /// The tag a [`HostEnumLayout::Pair`] pack left for its call.
    static PAIR_TAG: Cell<Option<u64>> = const { Cell::new(None) };
}

/// A two-word result's payload word, its tag left for the call to take.
fn pack_pair(tag: u64, payload: Option<Value>) -> Value {
    PAIR_TAG.with(|t| t.set(Some(tag)));
    payload.unwrap_or_default()
}

/// The tag the last [`HostEnumLayout::Pair`] pack left, taken.
pub fn take_pair_tag() -> Option<u64> {
    PAIR_TAG.with(Cell::take)
}

/// A [`HostEnumLayout::Pair`] call's two words: the payload and the tag
/// its pack left, or, for a native that built its enum object anyway, the
/// object's first payload word and tag. `None` when the word is no enum
/// object of at most one payload word.
pub fn split_pair_result(heap: &mut Heap, word: Value) -> Option<(u64, u64)> {
    if let Some(tag) = take_pair_tag() {
        return Some((word.bits(), tag));
    }
    match heap.find_object_by_addr(word.bits())? {
        obj @ Object::Enum(e) => {
            let e = e.as_ref();
            if e.payload.len() > 1 {
                return None;
            }
            let payload = if e.payload.is_empty() {
                0
            } else {
                e.payload[0].bits()
            };
            let tag = u64::from(e.tag);
            // The words go to the caller; a fresh box with them.
            heap.rc_unbox(obj);
            Some((payload, tag))
        }
        _ => None,
    }
}

/// How Option/Result crosses one HostInvoke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HostEnumLayout {
    /// Boxed `ObjEnum` (`Option<int>`, mixed Result, nested, default).
    #[default]
    Boxed,
    /// `None` = `0`, `Some` = heap object address.
    OptionNiche,
    /// `Ok` = aligned heap pointer, `Err` = `pointer | 1`.
    ResultNiche,
    /// The payload word, its tag the call's second word ([`take_pair_tag`]).
    Pair,
}

impl HostEnumLayout {
    /// Decode operand bits. `0` is Boxed; `1`/`2` are niches; `3` is the
    /// two-word pair.
    ///
    /// Any other code maps to [`Self::Boxed`] on purpose: an unknown layout
    /// must not select a niche (immediates would panic in pack).
    pub fn from_u32(bits: u32) -> Self {
        match common::host_layout_base(bits) {
            HOST_ENUM_LAYOUT_OPTION_NICHE => Self::OptionNiche,
            HOST_ENUM_LAYOUT_RESULT_NICHE => Self::ResultNiche,
            HOST_ENUM_LAYOUT_PAIR => Self::Pair,
            HOST_ENUM_LAYOUT_BOXED => Self::Boxed,
            _ => Self::Boxed,
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Boxed => HOST_ENUM_LAYOUT_BOXED,
            Self::OptionNiche => HOST_ENUM_LAYOUT_OPTION_NICHE,
            Self::ResultNiche => HOST_ENUM_LAYOUT_RESULT_NICHE,
            Self::Pair => HOST_ENUM_LAYOUT_PAIR,
        }
    }
}

/// Tag/payload disagreement at the host Option/Result edge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostEnumMismatch(pub &'static str);

impl std::fmt::Display for HostEnumMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "host Option/Result layout mismatch: {}", self.0)
    }
}

/// Install `layout` for the duration of `f` (HostInvoke body).
pub fn with_host_enum_layout<T>(layout: HostEnumLayout, f: impl FnOnce() -> T) -> T {
    HOST_ENUM_LAYOUT.with(|cell| {
        let prev = cell.replace(layout.as_u32());
        let out = f();
        cell.set(prev);
        out
    })
}

/// [`with_host_enum_layout`] of a `HostInvoke`'s whole layout bits: its
/// layout and, for a boxed result, its payloads' word kinds
/// ([`host_payload_kind`]).
pub fn with_host_enum_bits<T>(bits: u32, f: impl FnOnce() -> T) -> T {
    HOST_ENUM_LAYOUT.with(|cell| {
        let prev = cell.replace(bits);
        let out = f();
        cell.set(prev);
        out
    })
}

/// [`with_host_enum_bits`], skipping the set and restore when `bits` are
/// already current.
#[inline(always)]
pub fn in_host_enum_bits<T>(bits: u32, f: impl FnOnce() -> T) -> T {
    if HOST_ENUM_LAYOUT.with(Cell::get) == bits {
        f()
    } else {
        with_host_enum_bits(bits, f)
    }
}

/// The word kind the current `HostInvoke` gives a boxed result's payload of
/// `variant` (`0`: `Some` / `Ok`, `1`: `Err`); unknown outside one.
pub fn host_payload_kind(variant: u32) -> u8 {
    HOST_ENUM_LAYOUT.with(|cell| common::host_payload_kind(cell.get(), variant))
}

/// [`with_host_enum_layout`], skipping the set and restore when `layout` is
/// already current (the common case: most natives run under `Boxed`).
#[inline(always)]
pub fn in_host_enum_layout<T>(layout: HostEnumLayout, f: impl FnOnce() -> T) -> T {
    if HOST_ENUM_LAYOUT.with(Cell::get) == layout.as_u32() {
        f()
    } else {
        with_host_enum_layout(layout, f)
    }
}

/// The current `HostInvoke`'s whole layout bits ([`with_host_enum_bits`]).
pub fn current_host_enum_bits() -> u32 {
    HOST_ENUM_LAYOUT.with(Cell::get)
}

/// Layout the current HostInvoke asked the native to construct.
pub fn current_host_enum_layout() -> HostEnumLayout {
    HOST_ENUM_LAYOUT.with(|cell| HostEnumLayout::from_u32(cell.get()))
}

/// Build an Option in `layout` once. Does not allocate a box then unwrap.
pub fn pack_option(
    heap: &mut Heap,
    layout: HostEnumLayout,
    value: Option<Value>,
) -> Result<Value, HostEnumMismatch> {
    match layout {
        HostEnumLayout::Boxed => Ok(match value {
            None => alloc_option_none(heap),
            Some(payload) => alloc_option_some(heap, payload),
        }),
        HostEnumLayout::OptionNiche => match value {
            None => Ok(Value::from(0i64)),
            Some(payload) => pack_option_niche_some(heap, payload),
        },
        HostEnumLayout::ResultNiche => Err(HostEnumMismatch(
            "pack_option called with ResultNiche layout",
        )),
        HostEnumLayout::Pair => Ok(match value {
            None => pack_pair(0, None),
            Some(payload) => pack_pair(1, Some(payload)),
        }),
    }
}

/// Read an Option that must already be in `layout`. Boxed Option at a niche
/// boundary is not unwrapped.
pub fn unpack_option(
    heap: &Heap,
    layout: HostEnumLayout,
    value: Value,
) -> Result<Option<Value>, HostEnumMismatch> {
    match layout {
        HostEnumLayout::Boxed => unpack_boxed_option(heap, value),
        HostEnumLayout::OptionNiche => unpack_option_niche(heap, value),
        HostEnumLayout::ResultNiche => Err(HostEnumMismatch(
            "unpack_option called with ResultNiche layout",
        )),
        HostEnumLayout::Pair => Err(HostEnumMismatch("unpack_option called with Pair layout")),
    }
}

/// Build a Result in `layout` once.
pub fn pack_result(
    heap: &mut Heap,
    layout: HostEnumLayout,
    value: Result<Value, Value>,
) -> Result<Value, HostEnumMismatch> {
    match layout {
        HostEnumLayout::Boxed => Ok(match value {
            Ok(payload) => alloc_result_ok(heap, payload),
            Err(payload) => alloc_result_err(heap, payload),
        }),
        HostEnumLayout::ResultNiche => match value {
            Ok(payload) => pack_result_niche_ok(heap, payload),
            Err(payload) => pack_result_niche_err(heap, payload),
        },
        // `Result<(), E>` is Option-shaped: Ok = 0, Err = heap pointer.
        HostEnumLayout::OptionNiche => pack_result_unit(
            heap,
            layout,
            match value {
                Ok(payload) if payload.is_zero() => Ok(()),
                Ok(_) => {
                    return Err(HostEnumMismatch(
                        "pack_result OptionNiche Ok payload is not unit",
                    ));
                }
                Err(payload) => Err(payload),
            },
        ),
        HostEnumLayout::Pair => Ok(match value {
            Ok(payload) => pack_pair(0, Some(payload)),
            Err(payload) => pack_pair(1, Some(payload)),
        }),
    }
}

/// Read a Result that must already be in `layout`.
pub fn unpack_result(
    heap: &Heap,
    layout: HostEnumLayout,
    value: Value,
) -> Result<Result<Value, Value>, HostEnumMismatch> {
    match layout {
        HostEnumLayout::Boxed => unpack_boxed_result(heap, value),
        HostEnumLayout::ResultNiche => unpack_result_niche(heap, value),
        HostEnumLayout::OptionNiche => unpack_result_unit_niche(heap, value),
        HostEnumLayout::Pair => Err(HostEnumMismatch("unpack_result called with Pair layout")),
    }
}

/// `Result<(), E>` (E ground heap): same word as Option (`Ok` = `None` = `0`).
pub fn pack_result_unit(
    heap: &mut Heap,
    layout: HostEnumLayout,
    value: Result<(), Value>,
) -> Result<Value, HostEnumMismatch> {
    match layout {
        HostEnumLayout::Boxed => pack_result(
            heap,
            HostEnumLayout::Boxed,
            value.map(|()| Value::default()),
        ),
        HostEnumLayout::OptionNiche => pack_option(heap, HostEnumLayout::OptionNiche, value.err()),
        HostEnumLayout::ResultNiche => Err(HostEnumMismatch(
            "pack_result_unit called with ResultNiche layout",
        )),
        HostEnumLayout::Pair => {
            pack_result(heap, HostEnumLayout::Pair, value.map(|()| Value::default()))
        }
    }
}

/// Pack using the layout installed by the current HostInvoke.
pub fn pack_option_edge(heap: &mut Heap, value: Option<Value>) -> Result<Value, HostEnumMismatch> {
    pack_option(heap, current_host_enum_layout(), value)
}

/// Pack using the layout installed by the current HostInvoke.
pub fn pack_result_edge(
    heap: &mut Heap,
    value: Result<Value, Value>,
) -> Result<Value, HostEnumMismatch> {
    pack_result(heap, current_host_enum_layout(), value)
}

/// Pack `Result<(), E>` using the current HostInvoke layout.
pub fn pack_result_unit_edge(
    heap: &mut Heap,
    value: Result<(), Value>,
) -> Result<Value, HostEnumMismatch> {
    pack_result_unit(heap, current_host_enum_layout(), value)
}

/// Pack once at the host edge; panic on tag/payload disagreement.
pub fn pack_result_or_panic(heap: &mut Heap, value: Result<Value, Value>) -> Value {
    pack_result_edge(heap, value).unwrap_or_else(|e| panic!("{e}"))
}

/// Pack `Result<(), E>` once at the host edge; panic on disagreement.
pub fn pack_result_unit_or_panic(heap: &mut Heap, value: Result<(), Value>) -> Value {
    pack_result_unit_edge(heap, value).unwrap_or_else(|e| panic!("{e}"))
}

// Packing checks that a payload names a heap object only in debug builds:
// the payload is the native's own result, so a miss is a runtime bug, and
// the slot search cost about a third of a short string slice.
fn pack_option_niche_some(heap: &Heap, payload: Value) -> Result<Value, HostEnumMismatch> {
    let raw = payload.bits();
    if raw == 0 {
        return Err(HostEnumMismatch("OptionNiche Some payload is 0"));
    }
    if raw & 1 != 0 {
        return Err(HostEnumMismatch(
            "OptionNiche Some payload has Result Err bit set",
        ));
    }
    if cfg!(debug_assertions) && heap.find_object_by_addr(raw).is_none() {
        return Err(HostEnumMismatch(
            "OptionNiche Some payload is not a heap object",
        ));
    }
    Ok(payload)
}

fn unpack_option_niche(heap: &Heap, value: Value) -> Result<Option<Value>, HostEnumMismatch> {
    let raw = value.bits();
    if raw == 0 {
        return Ok(None);
    }
    if raw & 1 != 0 {
        return Err(HostEnumMismatch("OptionNiche word has Result Err bit set"));
    }
    if heap.find_object_by_addr(raw).is_none() {
        return Err(HostEnumMismatch(
            "OptionNiche Some word is not a heap object",
        ));
    }
    Ok(Some(value))
}

fn unpack_boxed_option(heap: &Heap, value: Value) -> Result<Option<Value>, HostEnumMismatch> {
    let Some(Object::Enum(gc)) = heap.find_object_by_addr(value.bits()) else {
        return Err(HostEnumMismatch("boxed Option is not an ObjEnum"));
    };
    let e = gc.as_ref();
    match e.tag {
        0 => {
            if !e.payload.is_empty() {
                return Err(HostEnumMismatch("Option::None carries a payload"));
            }
            Ok(None)
        }
        1 => {
            if e.payload.len() != 1 {
                return Err(HostEnumMismatch("Option::Some arity is not 1"));
            }
            Ok(Some(e.payload[0]))
        }
        _ => Err(HostEnumMismatch("boxed Option tag is not None/Some")),
    }
}

fn pack_result_niche_ok(heap: &Heap, payload: Value) -> Result<Value, HostEnumMismatch> {
    let raw = payload.bits();
    if raw == 0 || raw & 1 != 0 {
        return Err(HostEnumMismatch(
            "ResultNiche Ok payload is not an aligned heap pointer",
        ));
    }
    if cfg!(debug_assertions) && heap.find_object_by_addr(raw).is_none() {
        return Err(HostEnumMismatch(
            "ResultNiche Ok payload is not a heap object",
        ));
    }
    Ok(payload)
}

fn pack_result_niche_err(heap: &Heap, payload: Value) -> Result<Value, HostEnumMismatch> {
    let raw = payload.bits();
    if raw == 0 || raw & 1 != 0 {
        return Err(HostEnumMismatch(
            "ResultNiche Err payload is not an aligned heap pointer",
        ));
    }
    if cfg!(debug_assertions) && heap.find_object_by_addr(raw).is_none() {
        return Err(HostEnumMismatch(
            "ResultNiche Err payload is not a heap object",
        ));
    }
    Ok(Value::from(raw | 1))
}

fn unpack_result_unit_niche(
    heap: &Heap,
    value: Value,
) -> Result<Result<Value, Value>, HostEnumMismatch> {
    match unpack_option_niche(heap, value)? {
        None => Ok(Ok(Value::default())),
        Some(payload) => Ok(Err(payload)),
    }
}

fn unpack_result_niche(
    heap: &Heap,
    value: Value,
) -> Result<Result<Value, Value>, HostEnumMismatch> {
    let raw = value.bits();
    let err = raw & 1 != 0;
    let addr = raw & !1;
    if addr == 0 {
        return Err(HostEnumMismatch("ResultNiche word is null"));
    }
    if heap.find_object_by_addr(addr).is_none() {
        return Err(HostEnumMismatch("ResultNiche payload is not a heap object"));
    }
    let payload = Value::from(addr);
    if err {
        Ok(Err(payload))
    } else {
        Ok(Ok(payload))
    }
}

fn unpack_boxed_result(
    heap: &Heap,
    value: Value,
) -> Result<Result<Value, Value>, HostEnumMismatch> {
    let Some(Object::Enum(gc)) = heap.find_object_by_addr(value.bits()) else {
        return Err(HostEnumMismatch("boxed Result is not an ObjEnum"));
    };
    let e = gc.as_ref();
    if e.payload.len() != 1 {
        return Err(HostEnumMismatch("boxed Result arity is not 1"));
    }
    let payload = e.payload[0];
    match e.tag {
        0 => Ok(Ok(payload)),
        1 => Ok(Err(payload)),
        _ => Err(HostEnumMismatch("boxed Result tag is not Ok/Err")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{EnumPayload, ObjEnum, Object};

    fn intern(heap: &mut Heap, s: &str) -> Value {
        let gc = heap.intern(s.to_string());
        Value::from(gc.as_ptr() as *mut u8 as u64)
    }

    #[test]
    fn pack_option_boxed_and_niche_construct_once() {
        let mut heap = Heap::default();
        let s = intern(&mut heap, "hi");
        let boxed = pack_option(&mut heap, HostEnumLayout::Boxed, Some(s)).unwrap();
        assert!(matches!(
            heap.find_object_by_addr(boxed.bits()),
            Some(Object::Enum(_))
        ));
        assert_eq!(
            unpack_option(&heap, HostEnumLayout::Boxed, boxed).unwrap(),
            Some(s)
        );

        let live = heap.live_object_count();
        let niche = pack_option(&mut heap, HostEnumLayout::OptionNiche, Some(s)).unwrap();
        assert_eq!(niche.bits(), s.bits());
        assert_eq!(heap.live_object_count(), live, "niche Some must not box");
        assert_eq!(
            unpack_option(&heap, HostEnumLayout::OptionNiche, niche).unwrap(),
            Some(s)
        );

        let none = pack_option(&mut heap, HostEnumLayout::OptionNiche, None).unwrap();
        assert_eq!(none.as_int(), 0);
        assert!(
            unpack_option(&heap, HostEnumLayout::OptionNiche, none)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn unpack_option_niche_refuses_immediate_and_err_bit() {
        let heap = Heap::default();
        assert!(unpack_option(&heap, HostEnumLayout::OptionNiche, Value::from(42i64)).is_err());
        assert!(unpack_option(&heap, HostEnumLayout::OptionNiche, Value::from(1i64)).is_err());
    }

    #[test]
    fn unpack_boxed_option_refuses_tag_payload_disagreement() {
        let mut heap = Heap::default();
        let (none_with_payload, _) = heap.alloc(
            ObjEnum::new(0, EnumPayload::one(Value::from(1i64))),
            Object::Enum,
        );
        assert!(
            unpack_option(
                &heap,
                HostEnumLayout::Boxed,
                Value::from(none_with_payload.addr())
            )
            .is_err()
        );
        let (bad_tag, _) = heap.alloc(ObjEnum::new(2, EnumPayload::empty()), Object::Enum);
        assert!(unpack_option(&heap, HostEnumLayout::Boxed, Value::from(bad_tag.addr())).is_err());
        assert!(unpack_option(&heap, HostEnumLayout::Boxed, Value::from(0i64)).is_err());
    }

    #[test]
    fn pack_option_niche_refuses_immediate() {
        let mut heap = Heap::default();
        assert!(
            pack_option(
                &mut heap,
                HostEnumLayout::OptionNiche,
                Some(Value::from(7i64))
            )
            .is_err()
        );
    }

    #[test]
    fn pack_result_niche_ok_err_and_refuse_box_as_wrong_layout() {
        let mut heap = Heap::default();
        let ok_s = intern(&mut heap, "ok");
        let err_s = intern(&mut heap, "err");
        let live = heap.live_object_count();
        let ok = pack_result(&mut heap, HostEnumLayout::ResultNiche, Ok(ok_s)).unwrap();
        let err = pack_result(&mut heap, HostEnumLayout::ResultNiche, Err(err_s)).unwrap();
        assert_eq!(ok.bits(), ok_s.bits());
        assert_eq!(err.bits(), err_s.bits() | 1);
        assert_eq!(heap.live_object_count(), live);
        assert_eq!(
            unpack_result(&heap, HostEnumLayout::ResultNiche, ok).unwrap(),
            Ok(ok_s)
        );
        assert_eq!(
            unpack_result(&heap, HostEnumLayout::ResultNiche, err).unwrap(),
            Err(err_s)
        );

        // Niche word at a boxed boundary is not an ObjEnum — fail closed.
        assert!(unpack_result(&heap, HostEnumLayout::Boxed, ok).is_err());
        assert!(pack_option(&mut heap, HostEnumLayout::ResultNiche, None).is_err());
    }

    #[test]
    fn pack_result_unit_option_niche_is_ok_zero_err_pointer() {
        let mut heap = Heap::default();
        let err_s = intern(&mut heap, "err");
        let live = heap.live_object_count();
        let ok = pack_result_unit(&mut heap, HostEnumLayout::OptionNiche, Ok(())).unwrap();
        let err = pack_result_unit(&mut heap, HostEnumLayout::OptionNiche, Err(err_s)).unwrap();
        assert_eq!(ok.as_int(), 0);
        assert_eq!(err.bits(), err_s.bits());
        assert_eq!(
            heap.live_object_count(),
            live,
            "unit Result niche must not box"
        );
        assert_eq!(
            unpack_result(&heap, HostEnumLayout::OptionNiche, ok).unwrap(),
            Ok(Value::default())
        );
        assert_eq!(
            unpack_result(&heap, HostEnumLayout::OptionNiche, err).unwrap(),
            Err(err_s)
        );
        assert!(pack_result(&mut heap, HostEnumLayout::OptionNiche, Ok(err_s)).is_err());
        assert!(pack_result_unit(&mut heap, HostEnumLayout::ResultNiche, Ok(())).is_err());
    }

    #[test]
    fn pair_layout_packs_payload_and_leaves_tag() {
        let mut heap = Heap::default();
        let live = heap.live_object_count();
        let some = pack_option(&mut heap, HostEnumLayout::Pair, Some(Value::from(7i64))).unwrap();
        assert_eq!(split_pair_result(&mut heap, some), Some((7, 1)));
        let none = pack_option(&mut heap, HostEnumLayout::Pair, None).unwrap();
        assert_eq!(split_pair_result(&mut heap, none), Some((0, 0)));
        let err = pack_result(&mut heap, HostEnumLayout::Pair, Err(Value::from(3i64))).unwrap();
        assert_eq!(split_pair_result(&mut heap, err), Some((3, 1)));
        assert_eq!(
            heap.live_object_count(),
            live,
            "a pair pack makes no object"
        );
        // A native that built its enum object anyway: read off the object.
        let boxed = alloc_option_some(&mut heap, Value::from(9i64));
        assert_eq!(split_pair_result(&mut heap, boxed), Some((9, 1)));
        assert_eq!(split_pair_result(&mut heap, Value::from(12i64)), None);
    }

    #[test]
    fn layout_3_decodes_as_pair() {
        assert_eq!(
            HostEnumLayout::from_u32(common::HOST_ENUM_LAYOUT_PAIR),
            HostEnumLayout::Pair
        );
        // The bits above the base are payload word kinds.
        assert_eq!(
            HostEnumLayout::from_u32(HOST_ENUM_LAYOUT_BOXED | 0b1100),
            HostEnumLayout::Boxed
        );
    }

    #[test]
    fn current_layout_follows_with_host_enum_layout() {
        assert_eq!(current_host_enum_layout(), HostEnumLayout::Boxed);
        with_host_enum_layout(HostEnumLayout::OptionNiche, || {
            assert_eq!(current_host_enum_layout(), HostEnumLayout::OptionNiche);
        });
        assert_eq!(current_host_enum_layout(), HostEnumLayout::Boxed);
    }
}

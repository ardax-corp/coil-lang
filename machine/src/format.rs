//! `STRINGIFY` text, for the interpreter and native code alike, and a
//! `Result`'s text for the reactor.
//!
//! `format` renders in Coil (`compiler/src/prelude/string/formatting.coil`,
//! `docs/internals/format-renderer.md`) and string `+` is `string_concat`
//! (`crate::str_bytes`): the runtime has no `FORMAT` renderer.

use common::{Value, ValueTag};

use crate::memory::{Heap, Object};

/// A value as `STRINGIFY` shows it, when its static type is not known: a
/// string's text, else the word as an `int`.
pub(crate) fn stringify_value(heap: &Heap, v: Value) -> String {
    if v.is_zero() {
        // `Value::default()` / unit / false-ish null pointer.
        return "0".into();
    }
    match heap.find_object_by_addr(v.bits()) {
        Some(Object::String(gc)) => gc.as_ref().data.to_string(),
        Some(_) | None => v.as_int().to_string(),
    }
}

/// A `Result::Err`'s payload as text (`None` for an `Ok` or a non-result).
pub(crate) fn result_err_text(heap: &Heap, value: Value) -> Option<String> {
    match heap.find_object_by_addr(value.bits()) {
        Some(Object::Enum(gc)) if gc.as_ref().tag == 1 => {
            let payload = gc.as_ref().payload.first().copied()?;
            Some(stringify_value(heap, payload))
        }
        _ => None,
    }
}

/// Whether `value` is a `Result::Ok`.
pub(crate) fn result_is_ok(heap: &Heap, value: Value) -> bool {
    matches!(heap.find_object_by_addr(value.bits()), Some(Object::Enum(gc)) if gc.as_ref().tag == 0)
}

/// `STRINGIFY` of a `float32`: the shortest text that reads back as the
/// same single.
pub(crate) fn stringify_float32(v: Value) -> String {
    format!("{:?}", v.as_float() as f32)
}

/// `STRINGIFY` of an immediate whose static type the compiler named.
pub(crate) fn stringify_immediate(tag: ValueTag, v: Value) -> String {
    match tag {
        ValueTag::Float => format!("{:?}", v.as_float()),
        ValueTag::Bool => if v.as_int() != 0 { "true" } else { "false" }.into(),
        ValueTag::Unit => "()".into(),
        _ => v.as_int().to_string(),
    }
}

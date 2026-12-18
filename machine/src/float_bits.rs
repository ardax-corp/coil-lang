//! `prelude::ffi::f32_bits` / `f32_from_bits` (archive 8.24): a `float`
//! as the 32 bits of a C `float`, and back. `ffi::types::Float32Buf`
//! (`compiler/src/prelude/ffi_buffers.coil`) stores its elements with them.

use common::Value;

use crate::memory::Heap;

/// `f32_bits(v) -> int`: `v` rounded to a C `float`, its bits as an
/// `int` in `0..2^32`.
pub fn host_f32_bits(_heap: &mut Heap, args: &[Value]) -> Value {
    let v = args.first().map_or(0.0, Value::as_float);
    Value::from(i64::from((v as f32).to_bits()))
}

/// `f32_from_bits(b) -> float`: the C `float` of `b`'s low 32 bits,
/// widened exactly.
pub fn host_f32_from_bits(_heap: &mut Heap, args: &[Value]) -> Value {
    let b = args.first().map_or(0, Value::as_int);
    Value::from(f64::from(f32::from_bits(b as u32)))
}

/// HostInvoke wiring for the two, after `thread_freeze`.
pub const FLOAT_BITS_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::FFI_F32_BITS_NATIVE, 1, host_f32_bits),
    (common::FFI_F32_FROM_BITS_NATIVE, 1, host_f32_from_bits),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bits_round_trip_through_a_c_float() {
        let mut heap = Heap::default();
        let bits = host_f32_bits(&mut heap, &[Value::from(1.5f64)]).as_int();
        assert_eq!(bits, i64::from(1.5f32.to_bits()));
        assert_eq!(
            host_f32_from_bits(&mut heap, &[Value::from(bits)]).as_float(),
            1.5
        );
        // Rounded to 32 bits, never negative as an int.
        let b = host_f32_bits(&mut heap, &[Value::from(-0.1f64)]).as_int();
        assert!(b > 0 && b < 1 << 32);
        assert_eq!(
            host_f32_from_bits(&mut heap, &[Value::from(b)]).as_float(),
            f64::from(-0.1f32)
        );
    }
}

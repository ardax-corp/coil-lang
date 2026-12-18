//! `prelude::num` (archive 8.54, #3275): the number operations
//! coil-stdlib's `math::sqrt` and `arith` build on. Native code and wasm
//! lower each to one or two instructions; these are the MIR interpreter's
//! (and any host caller's) forms, with the same results.

use common::Value;

use crate::memory::Heap;

fn int_arg(args: &[Value], i: usize) -> i64 {
    args.get(i).map_or(0, Value::as_int)
}

/// `sqrt(x) -> float`: the correctly rounded square root (NaN below 0,
/// `-0.0` of `-0.0`), as IEEE 754 and every target's instruction give it.
pub fn host_num_sqrt(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(args.first().map_or(0.0, Value::as_float).sqrt())
}

/// `wrapping_add(a, b) -> int`: `a + b` modulo 2^64.
pub fn host_num_wrapping_add(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(int_arg(args, 0).wrapping_add(int_arg(args, 1)))
}

/// `wrapping_sub(a, b) -> int`: `a - b` modulo 2^64.
pub fn host_num_wrapping_sub(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(int_arg(args, 0).wrapping_sub(int_arg(args, 1)))
}

/// `wrapping_mul(a, b) -> int`: `a * b` modulo 2^64.
pub fn host_num_wrapping_mul(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(int_arg(args, 0).wrapping_mul(int_arg(args, 1)))
}

/// `wrapping_neg(a) -> int`: `-a` modulo 2^64 (`INT_MIN` stays `INT_MIN`).
pub fn host_num_wrapping_neg(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(int_arg(args, 0).wrapping_neg())
}

/// `mul_fits(a, b) -> bool`: whether `a * b` is an `int`.
pub fn host_num_mul_fits(_heap: &mut Heap, args: &[Value]) -> Value {
    Value::from(int_arg(args, 0).checked_mul(int_arg(args, 1)).is_some())
}

/// HostInvoke wiring for `prelude::num`, after the number twins of the
/// thread value natives.
pub const NUM_WIRING: &[(&str, usize, crate::HostValueFn)] = &[
    (common::NUM_SQRT_NATIVE, 1, host_num_sqrt),
    (common::NUM_WRAPPING_ADD_NATIVE, 2, host_num_wrapping_add),
    (common::NUM_WRAPPING_SUB_NATIVE, 2, host_num_wrapping_sub),
    (common::NUM_WRAPPING_MUL_NATIVE, 2, host_num_wrapping_mul),
    (common::NUM_WRAPPING_NEG_NATIVE, 1, host_num_wrapping_neg),
    (common::NUM_MUL_FITS_NATIVE, 2, host_num_mul_fits),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn num_ops_match_rust() {
        let mut heap = Heap::default();
        let h = &mut heap;
        assert_eq!(
            host_num_sqrt(h, &[Value::from(2.0f64)]).as_float(),
            2.0f64.sqrt()
        );
        assert!(
            host_num_sqrt(h, &[Value::from(-1.0f64)])
                .as_float()
                .is_nan()
        );
        assert!(
            host_num_sqrt(h, &[Value::from(-0.0f64)])
                .as_float()
                .is_sign_negative()
        );
        let (min, max) = (Value::from(i64::MIN), Value::from(i64::MAX));
        assert_eq!(
            host_num_wrapping_add(h, &[max, Value::from(1i64)]).as_int(),
            i64::MIN
        );
        assert_eq!(
            host_num_wrapping_sub(h, &[min, Value::from(1i64)]).as_int(),
            i64::MAX
        );
        assert_eq!(
            host_num_wrapping_mul(h, &[max, Value::from(2i64)]).as_int(),
            -2
        );
        assert_eq!(host_num_wrapping_neg(h, &[min]).as_int(), i64::MIN);
        assert!(host_num_mul_fits(h, &[Value::from(3i64), Value::from(4i64)]).as_bool());
        assert!(!host_num_mul_fits(h, &[max, Value::from(2i64)]).as_bool());
        assert!(!host_num_mul_fits(h, &[min, Value::from(-1i64)]).as_bool());
    }
}

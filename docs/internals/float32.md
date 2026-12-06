# `float32`

`float32` is an IEEE single next to `float` (an IEEE double). `float` stays
the default: a float literal is a `float` unless a `float32` is expected.
Plan and later steps: packed `Vec<float32>`, FFI without widening, f32
registers and lanes in native code.

## Typing

- A builtin scalar ([`BUILTIN_SCALARS`](../../compiler/src/typechecking/ty.rs)):
  `Eq`, `Ord`, `Hash`, `Show`, `Default`, `Num` and the arithmetic traits;
  no bitwise traits. It is not a `#[repr]` backing type.
- No implicit conversions. `as` converts between `int`, `float` and
  `float32` both ways.
- A float literal types as `float32` where one is expected, as an `int`
  literal types as `byte`: a `let` or field of that type, an argument, a
  return, an operand next to a `float32` (`x * 0.5`), the value of
  `x += 0.5`. The literal (and a `-` in front of it) is retargeted to
  `float32` so HIR reads it as one and rounds it to the nearest single. A
  finite literal past the largest single is E0102.
- A `float32` range does not step (`for x in a..b` refuses it).
- `%f` in a format string takes a `float32`.
- Matrix and aggregate arithmetic (`~m`, `Vec` dot products) take `int`,
  `float` and `byte` elements, not `float32`.

## Representation

A `float32` is carried as the `f64` that holds its value exactly: an MIR
`F64` word, a `ValueTag::Float` when boxed. Nothing below HIR knows the
type apart from three places:

- **Rounding.** `hir::build` (`round_float32`) types a `float32`
  `+ - * / % **` as the `float` op and wraps it in a cast to `float32`, and
  the builtin trait thunks (`emit_builtin_dict_thunks`) do the same. A cast
  to `float32` from `float` lowers to `MirCastKind::RoundF32` (round to
  nearest single, widen back); from `int` to `IntToFloat` then `RoundF32`
  (exact for `|i| < 2^53`; above that the int is rounded twice). A cast from
  `float32` is the word itself (`float`) or `FloatToInt`.
- **Literals and constants.** Rounded when HIR is built
  (`f64::from(x as f32)`), and when a `const` is read at `float32`.
- **Printing.** `Show` for `float32` is `STRINGIFY` with tag
  `common::STRINGIFY_FLOAT32_TAG`, which prints the shortest text that reads
  back as the same single (`0.1`, not `0.10000000149011612`).

For `+ - * /` (and `sqrt`) the double result rounded once to a single is
the correctly rounded single result, because a double has more than
`2 * 24 + 2` significand bits. So a `float32` computes the same bits as C
`float` arithmetic, on every engine. `%` is exact in either width. `**`
calls the double `pow` and rounds, as most C `powf` do not promise either.

`RoundF32` is a new MIR cast: `fround32.f64.f64` in MIR text, the fourth
entry of the archive's cast table (archive 8.37). The native backend lowers
it to `fdemote` + `fpromote`, the MIR interpreter to `x as f32 as f64`,
and instcombine folds it on a constant.

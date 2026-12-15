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

## FFI

An `extern` `float32` parameter, result, callback parameter or result,
and `extern struct` field (or `[float32; N]` field element) is a Coil
`float32`: it crosses as it is, demoted from its exact `f64` on the way to
C and promoted on the way back, so nothing rounds. A `float32` passed to a
C variadic `...` goes as a `double`, as C promotes it. A record literal at
an `extern struct` type, and an array literal at `[float32; N]` or
`Vec<float32>`, take their float literals as `float32`
(`float32_literal_retarget`), so `v2f_scale({ x: 1.5, y: -2.0 }, 3.0)`
needs no casts. `ffi::types::Float32Buf` stores and returns `float32`.
`%f` prints the exact value of the single (`0.10000000149011612`); `show()`
prints the shortest form (`0.1`).

## Packed `Vec<float32>`

A `Vec<float32>` (an array literal, `Vec::new`, `Vec::with_capacity` at
`float32`) is stamped with element kind `common::WORD_F32` (5, archive
8.39): `array_elem_stamp` gives it, the `Vec::new$singles` and
`with_capacity$singles` twins carry it, and `Alloc`'s `kinds` word passes
it to the runtime's `ALLOC_ARRAY` (which reads three bits of it). The
runtime then keeps the elements as `ArrayData::Singles(Vec<f32>)`, 4 bytes
each instead of 8.

The storage is lossless the way packed bytes are: it only ever holds a
word whose double is exactly an `f32`'s value, bit for bit
(`single_of`), and a read widens the single back to that same word. Every
`float32` fits. A store that does not fit (a `float` word a shared
generic body writes, a boxed value) moves the array to word storage
first, so packing never depends on the static type being right. A
two-bit `kinds` reader (an 8.38 runtime, a `vec_stamp` from a shared
body) sees `WORD_SCALAR` and keeps words.

An `extern` parameter typed `Vec<float32>` gets FFI tag 20
(`common::tag::FLOATS32`, above `tag::LAST` and never written by name):
C sees a `float *`. A non-empty array in `f32` storage is lent in place
under the byte buffers' rules (no callback can run, no other argument is
the same array); anything else is copied in as singles and written back
after the call (`singles_arg_from_value`, `Heap::update_array_singles`),
on the runtime's call and on native code's direct call
(`FFI_ARG_FLOATS32`). The `ffi::Type` word decoder reads the bare tag as
a tag, not an object address. So a vertex buffer built as a
`Vec<float32>` goes to `glBufferData`-style APIs with no conversion.

Native code reads and writes such an array in place through a singles
view (`machine::VIEW_SINGLES`, `-3`): `coil_native_view` and the inline
view (`ArraySlots::singles_*`) give its `f32` pointer and length. An
`Index` whose result is a number loads the single and widens it; a
`StoreIndex` of a number demotes it and stores it when it widens back to
the same bits, else takes the helper, after which every singles view is
taken again (the store may have moved the storage to words). A push
of a number onto `f32` storage with room stores the single in place
when it widens back to the same bits, as a byte push does on bytes
(`examples/perf/float32_vec_push.coil`, 50 × 1M pushes: 0.6 s with the
helper, 0.25 s in place); anything else takes the helper.
`examples/perf/float32_vec_scale.coil` is the hit bench (1M elements,
50 scale-and-sum passes: 0.54 s with the helpers, 0.35 s with the view).

## Single registers

The native backend runs `float32` arithmetic on singles
(`single_values`, `Lower::round_single`): a `RoundF32` of a `+ - * /`
whose operands are `RoundF32` results, single constants or φs of only
those is that operation on `F32` registers, and each such value keeps an
`F32` variable beside its double (a φ's moves along each edge). It gives
the same bits as the double operation rounded once, for the reason above,
so the MIR interpreter (which rounds the double) agrees. Such a value's
double is its single promoted where something reads it (`Lower::get`), so
a loop-carried `float32` φ carries one register, not a double copy nothing
in the loop reads. A `StoreIndex` of
such a value into a singles view stores the single without the fit check.
The double forms nothing reads are dead code. The hit bench goes from
0.35 s to 0.28 s (a `Vec<float>` runs it in 0.17 s; what is left is the
word-view check that runs before the singles view's), and the same loop
over word storage with `float32` math from 0.37 s to 0.18 s.

A `float32` value that does not come from arithmetic is rounded where it
enters the body, so it is a single too: lowering casts a `float32`
parameter (`RoundF32` before its local is defined), an `Index` of a
`Vec<float32>` element (a no-op on packed storage, exact on word storage),
and a `float32` field read or call result (`value_level`), so a loop value
seeded from a field (`let lp = voice.lp;`) is a φ of singles and its loop
runs on `F32` registers instead of converting each trip.
`instcombine` drops a `RoundF32` of a value that is already single (a
`RoundF32` result, a single constant, or a φ of only those), so arithmetic
on such values adds no casts. Native code then loads a `float32` element
from the singles view first (`Lower::single_index`), keeping the `F32`
register and producing the double only when something other than a
`RoundF32` reads it (`only_rounded`); a `StoreIndex` of a single
(`single_store_index`) stores through the singles view, then the word
view, then the helper. The singles view's store runs before that branch,
into the element when it is in view and into scratch otherwise, so the
single is computed once there: Cranelift computes a pure value where it is
first used, so one first used inside the in-view arm was computed again in
each later block that arm does not dominate (the next store, the loop's
back edge). The `float32_comb` hit bench (#3177) goes from 8.5
to about 2.8 ns a step, against 1.7 ns for C.

## Vector loops

A `RoundF32` cast in a loop the vectorizer takes is lane kind
`simd::ROUND32` (81, archive 8.40), so `v[j] = v[j] * 0.5 + w[j]` over
`float32` is a `VecLoop` like its `float` twin: the runtime's lanes round
each lane as `x as f32 as f64`, native code as `fvdemote` +
`fvpromote_low` (scalar `fdemote` + `fpromote`).

A `float32` accumulator, `s += v[j]` with `s: float32`, steps as
`acc' = RoundF32(acc + x)`. `match_reduce_on` takes the cast of the add
or multiply as fold `simd::REDUCE_ADD32` / `REDUCE_MUL32` (archive 8.41):
lane by lane in order, each step rounded to a single, so the result is
C `float`'s bit for bit. Native code folds with `fadd` / `fmul`, then
`fdemote` + `fpromote`; the terms still compute on vectors. A 1M-element
`float32` sum, 100 passes, goes from 1.19 s to 0.73 s; what is left is
the dependent add-and-round chain the order requires.

Native code runs a store or reduce `VecLoop` over `f32` storage in place:
where the word guard fails, a second loop (`singles_guard`) takes every
array the op only reads and stores `float` lanes of in its singles view
(`singles_arrays`, `Lower::lane_singles`), every other in its word view.
A vector load reads two singles (8 bytes) and widens them; a store
demotes the block's values and stores them once every lane widens back
to its own bits, else the block runs one lane at a time and a value no
single holds goes to the runtime at its lane. The runtime's lane code
reads `f32` storage directly too (`vload_lanes`, `VloopOp::Load`).
A loop that mixes `Vec<float32>` and `Vec<float>` arrays gets one singles
loop per mix (`singles_layouts`: every nonempty subset of the candidate
arrays, largest first, up to three arrays, else all of them), each behind
its own guard, so it runs natively whichever arrays hold singles
(`examples/perf/float32_vec_mixed.coil`: 0.9 s to 0.1–0.2 s).
`examples/perf/float32_vec_lanes.coil` is the hit bench (1M elements, 50
passes): the store loop goes from 0.34 s to 0.12 s, and the whole bench,
whose `float` sum took the runtime's per-element fallback, from 248 s to
0.17 s.

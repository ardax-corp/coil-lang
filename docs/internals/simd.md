# SIMD (`coil-simd`)

Stable-Rust helpers over [`std::arch`](https://doc.rust-lang.org/stable/std/arch/)
for dense numeric and byte kernels. Coil does **not** use nightly
`portable_simd`.

## Using SIMD from Coil

`use simd::{add, sub, mul, div};` imports elementwise arithmetic on
`Vec<float>`. The inputs must have equal lengths. Each function returns a
fresh vector, processes two elements at a time and handles an odd final
element with ordinary float arithmetic. Empty inputs produce an empty
vector. Unequal lengths panic.

For manual SIMD, `F64x2` is a pair of 64-bit floats in tuple order. Load
lanes with a tuple expression and destructure the result to store them.
For example, this function scales a pair and adds an offset.

```coil
use simd::{F64x2, add2, mul2};

fn transform(F64x2 x, float scale, F64x2 offset) -> F64x2 {
    return add2(mul2(x, (scale, scale)), offset);
}
```

The low-level spellings below are available only on the indicated build
target. Use `comptime if target::arch() == "x86_64"` or
`comptime if target::arch() == "aarch64"` around their imports.
All three columns take two `F64x2` arguments and return an `F64x2`.

| Portable | x86-64 SSE2 | AArch64 NEON |
| --- | --- | --- |
| `add2` | `mm_add_pd` | `vaddq_f64` |
| `sub2` | `mm_sub_pd` | `vsubq_f64` |
| `mul2` | `mm_mul_pd` | `vmulq_f64` |
| `div2` | `mm_div_pd` | `vdivq_f64` |

These names specify the operation and lane layout. Cranelift chooses
the instruction encoding for the target CPU. There is no runtime ISA
probe. Run [the example](../../examples/simd.coil) with
`coil --root ../coil-stdlib/src examples/simd.coil` to compare portable and
target-specific code.

### Wider vectors and integer lanes

A fixed-width value is a flat tuple. The suffix on a portable operation
gives its lane count. These operations preserve lane order.

| Logical width | Float type | Integer type | Cranelift groups |
| --- | --- | --- | --- |
| 128 bits | `F64x2` | `I64x2` | 1 |
| 256 bits | `F64x4` | `I64x4` | 2 |
| 512 bits | `F64x8` | `I64x8` | 4 |

For each width, append `2`, `4` or `8` to `add`, `sub`, `mul`, or `div`
for floats. Integer `iadd`, `isub`, and `imul` with the same suffixes
wrap each result modulo 2^64. The bitwise forms are `iand`, `ior` and
`ixor`. Ordinary Coil `int` operators keep their overflow checks.

```coil
use simd::{I64x4, iadd4, imul4};

fn double_product(I64x4 a, I64x4 b) -> I64x4 {
    return imul4(iadd4(a, a), b);
}
```

[The wide example](../../examples/simd_wide.coil) also shows how to select
platform spellings with `comptime if`. On x86-64, use `mm_`, `mm256_`, or
`mm512_` with the conventional operation suffix. For example,
`mm256_add_pd` takes two `F64x4` values and `mm512_mullo_epi64` takes two
`I64x8` values. Integer bitwise names include the width, as in
`mm256_xor_si256`. On AArch64 the integer pair operations include
`vaddq_s64`, `vsubq_s64`, `vandq_s64`, `vorrq_s64`, and `veorq_s64`.

`splat32(x)` (x86-64 `mm_set1_epi32`) copies the low 32 bits of `x` into
four packed 32-bit lanes. The result is an `I64x2` containing two copies
per word. For example, `splat32(1)` returns `(4294967297, 4294967297)`.

### Packed integer vectors

For 128 bits of data, choose a lane layout at the operation. The packed
types alias the same pair of words, so changing the layout just
reinterprets the bits. Lane 0 starts at the least significant bit of the
first word. There is no implicit lane conversion.

| Layout | Pack a tuple | Broadcast | Unpack to signed integers |
| --- | --- | --- | --- |
| `I8x16` | `pack8` | `splat8` | `unpack8` |
| `I16x8` | `pack16` | `splat16` | `unpack16` |
| `I32x4` | `pack32` | `splat32` | `unpack32` |
| `I64x2` | `(x, y)` | `(x, x)` | destructure the pair |

Packing and broadcasting truncate to the lane width. For example,
`unpack8(splat8(255))` yields sixteen copies of -1. Mask a sign-extended
lane with 255 to read it as an unsigned byte. Keep intermediate values
packed in hot code. A 16-element Coil tuple can allocate.

```coil
use simd::{I16x8, lt_i16x8, select_bits, splat16, sum_i16x8};

fn sum_positive(I16x8 values) -> int {
    let zero = splat16(0);
    let positive = lt_i16x8(zero, values);
    return sum_i16x8(select_bits(positive, values, zero));
}
```

| Operation | Example | Semantics |
| --- | --- | --- |
| Arithmetic | `add_i8x16`, `sub_i16x8`, `mul_i32x4` | Wrap independently. For 64-bit lanes use `iadd2`, `isub2`, `imul2`. |
| Compare | `eq_i32x4`, `lt_i32x4`, `ult_i32x4` | Equality, signed less than, unsigned less than. True sets every bit in that lane. |
| Mask | `any_bits`, `all_bits`, `select_bits(mask, yes, no)` | Test or select individual bits. Comparison masks select whole lanes. |
| Shuffle | `reverse_i8x16`, `zip_low_i8x16`, `zip_high_i8x16` | Reverse all lanes or interleave the low or high halves of two inputs, starting with the first input. |
| Reduce | `sum_i16x8` | Sum signed lanes as an `int`. Only `sum_i64x2` can overflow and wraps. |

The comparison, shuffle and sum suffixes also accept `i64x2`. For the
platform spelling, x86-64 offers e.g. `mm_add_epi8`, `mm_cmpgt_epi16`
and `mm_unpackhi_epi32`. AArch64 offers `vaddq_s8`, `vcltq_s16` and
`vzip2q_s32`. Reverse the arguments when translating greater than to
less than. All use the same packed layout.

### Contiguous access

| Storage | Load | Store | Elements touched |
| --- | --- | --- | --- |
| `Vec<byte>` | `load_bytes` | `store_bytes` | 16 bytes, least significant byte first |
| `Vec<int>` | `iload2` | `istore2` | 2 words, any packed layout |
| `Vec<float>` | `load2` | `store2` | 2 doubles |

Pass the vector and a zero-based element index, then the packed value
for a store. No 16-byte alignment is required. An invalid range panics.
The store functions in the table check the full range before writing.
Coil's copy-on-write rules still apply. The [byte example](../../examples/simd_packed.coil)
reverses and increments one block in place. Handle a short tail separately.

### Instruction selection

Cranelift 0.138's x64 arithmetic lowering uses 128-bit XMM registers.
The width in a name describes the value. Wider operations split into
independent groups and may require tuple packing at call boundaries.
The current backend does not emit YMM or ZMM arithmetic for these calls.

`coil package --target-cpu` controls the available instructions. Only run
the resulting binary on a compatible CPU. The JIT uses the host CPU.
On x86-64 the following operations illustrate the available encodings.

| CPU feature | Operation | Example instruction |
| --- | --- | --- |
| AVX | `add2` | `vaddpd` |
| AVX2 | `splat32` | `vpbroadcastd` |
| AVX-512DQ and VL | `imul2` | `vpmullq` |

After building the release compiler, run
`python3 scripts/check_simd_codegen.py` with an x86-64-capable `objdump`
on PATH. It compiles the same Coil program for `x86-64`, `sandybridge`,
`x86-64-v3`, and `x86-64-v4` and checks instruction selection without
executing the generated objects. Use `--objdump` to select a cross tool.

### Lowering

The embedded [simd module](../../compiler/src/prelude/simd.coil) implements
both APIs in Coil. The pair functions keep a separate MIR body with
`#[inline(never)]` so their two arithmetic expressions stay together.
The MIR interpreter and wasm can run these expressions as written.

The native backend recognizes a single-block function taking four
unboxed 64-bit floats or integers and returning exactly
`(a0 op b0, a1 op b1)`. The two operations and their operand order must
match. This also applies to
equivalent user-defined functions. Cranelift builds two `f64x2` or `i64x2` operands,
performs one packed operation and extracts both results into the normal
two-word ABI. Direct calls with unboxed arguments can emit the operation
at the call site. Other shapes retain normal Coil lowering. Constant
folding may eliminate the work entirely.

For narrow lanes, [the packed matcher](../../coil-native/src/packed.rs)
checks the shifts, masks, operand order and complete set of instructions
in the body. Cranelift lowers recognized expressions to packed arithmetic,
comparisons or a constant byte shuffle. The byte product uses two
halfword products to keep adjacent bytes independent. Signed reductions
widen before adding. On x86-64 without SSSE3 the shuffle uses its Coil
definition to avoid a helper call. The same applies to 64-bit comparisons
without SSE4.2. The checked-in unrolled definitions can be regenerated with
`python3 scripts/gen_simd_lanes.py` after building `coil-fmt`.

Contiguous accesses test the array representation and both endpoints.
The fast path emits one unaligned Cranelift vector load or store. The
original checked operations handle a missed guard, including a different
storage representation. Byte stores use this fast path only in builds
that allow direct access to array storage.

Direct calls to recognized loads and stores reuse the caller's array
view. Within a basic block, the backend tracks the Cranelift vector for
each exact pair of MIR values. Chained operations can consume the vector
directly. A floating-point accumulator updated as a pair can carry its
vector across the loop back edge while retaining scalar uses at exit.
The compiler also records both words of an immediate integer
tuple result as scalars before inserting reference counting.

For a simple loop over array parameters with `i + 1 < n` and `i += 2`
(or offset 15 and stride 16 for bytes), the backend can emit two copies.
The fast copy requires a nonnegative start, a bounded limit, and compatible
views covering the entire range through `n - 1`. Its body may only advance
the index, define constants and run recognized block operations. Other
calls could invalidate the views. A failed guard runs the original loop,
so an unused partial block can still be shorter than the limit. The
caller handles the scalar tail. See the [bulk benchmarks](../../scripts/bench_simd/README.md).

The interpreter uses the existing scalar `prelude::num` wrapping
primitives. Native code lowers these primitives directly and uses
Cranelift splats for broadcasts. This API introduces no new
runtime calls or vector type. The Rust kernels below serve existing
compiler and runtime paths independently of this module.

## Why a workspace crate

HostInvoke packed linear algebra (`machine/src/packed_la.rs`) batches matrix
work into one host call. Contiguous `f64` / `i64` loops are the right place
for SIMD.

`coil-simd` keeps the unsafe ISA details out of the runtime and exposes a
small safe API:

| API | Role |
|-----|------|
| `detect()` / `SimdLevel` | Cached runtime probe (`SSE2` / `AVX2` / `AVX-512` / `NEON` / scalar) |
| `dot_f64` / `dot_i64` | Dot products |
| `matmul_f64` / `matmul_i64` | Row-major GEMM (`C = A·B`) |
| `zip_{add,sub,mul,neg}_{f64,i64}` | Element-wise zip / negate (`zip_div_f64` too) |
| `scale_f64` / `scale_i64` | Broadcast multiply (`out[i] = a[i] * s`) |
| `axpy_reduce_f64` | Counted `s = (s + a*x) + y; x += dx` (the `simd_axpy_reduce` native) |
| `lanes::fold_add_*` / `fmadd_*` | V1 horizontal left-fold add; conservative mul-then-add FMA |
| `bytes::eq` / `bytes::xor` | Byte equality and XOR |
| `zip_i64_op` / `zip_i64_not` / `zip_f64_mask` | Matrix cell compares, bitwise ops, intersect, and diff |

## Dispatch

- **x86_64:** SSE2 is ABI baseline; AVX2 (+FMA when present) and AVX-512
  (`avx512f` + `avx512dq` + `avx512bw`) are selected at runtime via
  `is_x86_feature_detected!` — no `RUSTFLAGS=-C target-cpu=…` required for
  correctness. Partial AVX-512 (missing DQ/BW) falls back to AVX2.
- **aarch64:** NEON.
- Tiny inputs fall back to scalar to avoid call overhead.

`i64` multiply stays scalar on SSE2/AVX2 (no general 64-bit `mullo`); AVX-512DQ
enables vectorized `i64` dot / matmul. Zip add/sub/neg vectorize on all levels.

## Measuring SIMD vs scalar

```bash
cargo run -p coil-simd --release --example simd_report
cargo bench -p coil-simd --bench simd_vs_scalar
```

`simd_report` compares public runtime-dispatched kernels against `coil_simd::scalar`
on the host ISA (`SimdLevel`). Release builds often auto-vectorize the scalar
loops; for a stricter non-SIMD baseline:

```bash
RUSTFLAGS="-C llvm-args=-vectorize-loops=false -C llvm-args=-vectorize-slp=false" \
  cargo run -p coil-simd --release --example simd_report
```

On an AVX-512 host (Ryzen 7 7700), representative speedups with auto-vec
**disabled** were roughly: `dot_f64` **~4–8×**, `matmul_f64` **~1.6–3.7×**,
`matmul_i64` **~2.4–3.8×**, `zip_add_f64` **~1.5–3.4×**. `bytes::eq` does not
beat Rust/`memcmp` slice equality.

## Callers today

The MIR rewrites below run on the runtime's lane code (`machine/src/lanes.rs`)
or call a host native. Their timings were taken on the bytecode VM, since
deleted.

- `machine::packed_la` — `packed_dot` / `packed_matmul` / `packed_matrix_zip` /
  `packed_matrix_neg` / **`packed_vec_arith`** (1-D aggregate `+ - * /` zip,
  broadcast, and unary `-` when static length ≥ 8; smaller shapes still unroll)
- `simd_axpy_reduce` host native (**136**). No MIR pass emits it now.
- MIR `vec_loops` (`compiler/src/mir/vec_loop.rs`) — a
  counted stride-1 store loop (`a[i + k] = value(i)`) or add / mul
  reduction (`s = s ⊕ term(i)`) over `i64` / `f64`, anywhere in a
  function, becomes one `VecLoop` MIR instruction.
  Native code compiles a reduce (`native_reduce`, with or without
  stores), a
  store map (`native_store`) and a push (`native_push`) over word arrays
  or packed bytes to loops of their own, on 128-bit vectors
  ([native.md](native.md#vector-loops)); every other `VecLoop` goes
  through `coil_native_vector` to
  `machine::lanes::vloop`, as it does on the MIR interpreter. `vectorize.rs` matches the loop and reads its body as a
  tree: loads `a[i + k]`, splats of invariants, the index, `+ - * /`,
  negation, casts between int and float lanes (`VBin` `I2F` / `F2I`,
  archive 6.11; a cast of an invariant is done once in front), selects
  (`VBin` `SELECT`, archive 6.11, below), and `VFma`
  (mul-then-add, two IEEE roundings). A guard in front of the loop checks
  every read and write of lanes `i0 .. n` is in range; `vloop` runs the
  8-lane blocks with its body words (`VLoad` / `VStore` / `VBin` /
  `VFma` / `VReduce`) decoded once, and the last lanes too (a block cut
  short at `n`). A body of
  lane-wise words only (no `VFma` / `VReduce`) runs up to 64 lanes per
  block (`machine::lanes::VloopWide`, `simd::eval_vbin_wide`), so each body
  word is decoded once per 64 lanes instead of per 8; a
  wide block that traps stores nothing and runs again 8 lanes at a time.
  Word count's `to_lower` (lines of ~42 bytes): 20.2k → 12.3k
  instructions per line on top of reading the lines. A failed guard runs the loop as
  written. `VReduce` folds left (float sums keep their order; an int
  fold traps on the first partial that overflows). A loop may store and
  fold in one body (`feature/locality` step 2): the stores run before the
  fold. A block stores only once its other words ran; a block that traps
  runs again lane by lane, so a panic leaves the scalar loop's stores.
  Lane by lane, a lane's stores wait until its other words ran and its
  fold goes back when one traps, so the trapping lane runs nothing. The
  loop does not panic there: it stops (`VecLoop::stop`, archive 8.35,
  #2860), returns that lane, and the scalar loop `vec_loops` kept after it
  starts from it with the fold so far. The scalar body traps at the op
  that does, in the frame that holds it: an inlined callee's op in the
  callee's frame, the caller's `acc + f(i)` in the caller's, as at `-O 0`.
  A `VecLoop` without `stop` (an archive before 8.35) still panics at the
  op's location, `vec_loop::trap_loc`'s outermost op that can trap.
  Store loops keep the
  scalar order however the arrays alias: every read before the first
  store, one store offset `S`, no read at an offset below `S`. Runtime glue
  in `machine/src/simd.rs` calls `coil_simd::lanes` only.
  `examples/perf/vec_reduce.coil`, 8192 elements, release, ns per call
  (main `435021f` → after): `sum` (the function is only the loop, which
  the old whole-function vectoriser took) 22 300 → 5 150, the same sum
  after an early return 66 900 → 5 150, `dot` 36 300 → 23 900, a
  scaled store 99 300 → 32 300.
- Archive 6.3 adds the reductions through one `if`
  (`vectorize::match_cond_reduce_on`): a select `if x > m { m = x; }`
  (`<`, `<=`, `>=`, either operand order, int or float) folds with
  `REDUCE_TAKE + pred`, lane by lane in order, so ties, NaN and signed
  zeros come out as the scalar loop's; a conditional add
  `if c { n = n + t; }` on `int` adds `c ? t : 0`, the compare as `0` /
  `1` lanes (`VBin` `ICMP` / `FCMP + pred`) times `t`. Every lane runs
  the vector body, so the value a select takes is the one the body
  compared (an arm may compute it again), a conditional term cannot trap
  (a load, an invariant or the index), and a float compare is used only
  as written (taken on its false side it would differ at a NaN). Bit
  folds `REDUCE_AND` / `OR` / `XOR` and bit lanes (`VBin` `IAND64` /
  `IOR64` / `IXOR64`) cover `h = h ^ x[i]` and `out[i] = a[i] & m`.
  Same probe: max 68 000 → 5 900, count of one value 69 000 → 19 600,
  xor 63 000 → 7 500.
- Archive 6.11 if-converts a store loop through one `if`
  (`vectorize::match_if_store_on`): a φ at the join
  (`if x < 0.0 { x = -x; } out[i] = x;`) is `cond ? from_then :
  from_else`, a store in each arm to the same element is one store of a
  select, and a store in one arm alone keeps the element on the other
  side. Every lane runs both arms, so an arm may only compute what
  cannot trap (float arithmetic, bit ops, compares, casts, loads the
  guard covers, and `int` `+ - *` whose operand ranges keep it in
  range, like `(c as int) + 32` on a byte); any other `int` add in an
  arm keeps the loop scalar. The mask
  is the compare as written (`0` / `1` lanes, `&&` of compares as
  `IAND64`), so a NaN takes the side the scalar branch takes. A body
  word computes each distinct node once (`vector_body::vec_loop_body`) and
  reuses a register after its last reader, falling back to the tree
  when that still needs more than the eight registers.
  `examples/perf/vec_lanes.coil`, 8192 elements: abs 170 → 76 µs, clamp
  with a store per arm 178 → 72 µs.
- Archive 6.11 also runs a counted loop whose body is one
  `out.push(value(i))`, or a push in each arm of an `if` (a select of the
  two values), as a lane append (`vectorize::match_push_on`, `VStore`
  flag `STORE_PUSH`): each block appends its 8 lanes once its other words
  ran, and a block that traps runs again lane by lane, so a panic leaves
  the pushes before it. The guard also checks `out` is none of the
  arrays the body reads nor the bound's array, and the invariant ranges
  an arm's ranged add rests on (`(c as int) + delta` with `delta` in
  range). `vec_lanes.coil`: `out.push(a[i] * 3 + 1)` 284 → 69 µs, the
  `shift_ascii` shape on `Vec<byte>` 504 → 127 µs.
- Archive 6.13 lets a map-push or store map read a `string`
  (`vectorize::string_reads`, #2150): each `s[i + k]` is a block of its
  own (`string_byte_at` and the branch to its panic) at the head of the
  body, and is read as an int lane (`VLoad` of the string's bytes). The
  guard puts every lane in `0 ..= s.len()`, so no read in those lanes
  takes its panic branch; each read must be one of the loads the guard
  checks. Covers `text::shift_ascii` and `ascii::to_lower` / `to_upper`.
  `vec_lanes.coil`, 8192 bytes: `shift_str` about 530 → 120 µs,
  `lower_str` (a store per arm) about 390 → 115 µs; `shift_ascii` over
  1 MiB about 80 → 15 ms.
- String intern table lookup (`Heap` hash map) uses `bytes::eq` for key
  compares.
- `packed_matrix_zip` / `packed_matrix_neg` also lower matrix compares
  (`==` `!=` `<` `<=` `>` `>=`), bitwise `&` `|` `^` `<<` `>>` `~`, and
  `intersect` / `diff`. Compare, intersect, and diff return a `byte` mask of
  `0`/`1`. Integer kinds other than arithmetic `>>` use AVX2 (4-wide) on
  AVX2 and AVX-512 hosts; `>>` and float masks stay scalar and match IEEE
  / arithmetic shift. Shift counts use the low 6 bits.

- MIR `bulk_push` (`compiler/src/mir/bulk.rs`) — a counted
  loop whose whole body is `out.push(src[i])` or `out.push(k)` becomes
  one HostInvoke, `vec_extend_range` (**174**) or `vec_fill` (**175**),
  archive 6.1. A guard in front of the loop checks
  `0 <= i0 < n <= src.len()` (`n < src.len()` for `<=`); the call leaves
  `i` at the bound and the loop is entered there, so it exits at once
  with its values. A failed guard runs the loop as written (its
  out-of-range panic included). `vec_extend_range` appends nothing when
  `out` is `src`, so a loop that grows what it reads stays scalar. A
  packed byte range is one `memcpy`. `examples/perf/vec_bulk.coil`,
  release, ns per call (main `435021f` → after): copy 1 MiB of bytes
  17 400 000 → 280 000, fill 1 MiB 7 500 000 → 208 000, copy 128 Ki ints
  2 156 000 → 267 000.
  `src` may also be a `string` (`out.push(s[i])`, or `s[i] as int`):
  its read is a block of its own (`string_byte_at` and the branch to its
  panic), and the call appends the bytes. Copy 1 MiB of a string 32 000 000 → about
  150 000 (`feature/simd-lanes` step 5).
- MIR `copy_until` (`compiler/src/mir/copy_until.rs`, before
  `byte_scan`) — a loop that pushes each byte it reads until a
  byte stops it (`if c == "," || c == "\n" { break; } out.push(c);`)
  gets a guarded scan and copy in front of it: the test's blocks cloned
  into a loop that changes nothing but its index (so `byte_scan` takes
  it), then one `vec_extend_range` of the run, and the loop entered at
  the stop, where it leaves through its own `break`. The test may only
  read `src[i]`, compare and mask, and the guard keeps the reads in
  range (`0 <= i0 < n <= src.len()`). `vec_bulk.coil`: copy 1 MiB up to a
  quote 41 000 000 → about 300 000 (`feature/simd-lanes` step 6).

Matrix `*` remains matmul; Hadamard `*` on bare tuples/arrays uses
`packed_vec_arith`.

## Extending

Add ISA-specific modules under `coil-simd/src/{x86_64,aarch64}/`, keep a scalar
reference in `scalar.rs`, and dispatch from `kernels.rs` / `bytes.rs`. Prefer
runtime feature checks over forcing wider ISAs at compile time.

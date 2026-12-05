# Q6 — MIR-friendly iterator protocol (near-term)

> **Status: historical.** Written while stack-lowered (fuse-IL) bodies were the default. The tiers it discusses (fuse-IL, dense, LIR) and the bytecode VM that ran them have been deleted: every body now lowers from HIR to MIR and runs as native code or on the MIR interpreter. Today's pipeline: [pipeline.md](pipeline.md).

Linear: COI-328.
Not a permanent fuse-IL ceiling. Not a full `Iterator` trait rewrite.

## Choice

**Counted desugar** for the majority surface. Tip investigation (post Q5
`34c7a311`):

| Shape | Tip before this cut | Why |
|-------|---------------------|-----|
| `for x in arr` / `Vec` / `[T; N]` helper | Already dense (`DenseIndex` / `DenseArrayLen`) | Codegen was already `i`, `n`, `arr[i]`, `i+1` |
| Same helper, `continue`-split latch | No `VReduce` (body ≠ latch) | Extra continue label split the counted loop |
| `for x in 0..n` helper | Fuse-IL (`MakeDict` / `STRING` / `GetField`) | Pratt wraps `0..n`; the no-heap `Range` arm missed |
| `for` inside `main` + format / `push` | Fuse-IL | I4 + grow — not the iterator protocol |
| User `Iterator` / coro / first-class range value | Fuse-IL | `CALL` + `Option` match, `ResumeCoro`, heap fields |

A full `Iterator` interface would keep `next` → `Option` in the hot loop
(JumpIfMatch / CALL). That is Q8 / I2 / I6 work, not the majority of
`for_in_sum`. Counted desugar unblocks array / slice / literal range first.

## Protocol

Language `for x in expr` is unchanged (`IntoIterator` / `Iterator` at the
type level). Runtime lowering:

1. **Array / Vec / `[T; N]`** — counted index loop (`idx < len`, load,
   `idx + 1`). Length-stable sites still pin. No `continue` in the body →
   while-shaped latch so MIR vectorize / dense match `while i < len`.
2. **Literal `start..end` / `..=`** — peel `Expr`/`Group` wrappers; two
   locals (`cur`, `end`); unit step. Same latch rule. No heap dict.
   Read-only `x` aliases the IV (while-shaped) so dense DestProp cannot
   drop the increment. Assignment to `x` keeps a per-trip copy.
3. **First-class range value** (`let r = 0..n; for x in r`) — unboxed
   `[start, end]` locals (inclusive lives in `Range` vs `RangeInclusive`).
   Same counted latch as (2). Escape (`to_vec`, pass as a value, method
   `self`) still boxes a slotted `{start,end}` object (`InitTyped`;
   inclusive lives in the type).
4. **Parameter / returned numeric Range** (C2) — free-fn params and
   direct `CALL`/`RETURN` use the same `[start, end]` pair. A local bind
   (`let iter = r`) then uses the B5 counted latch. `for x in make(n)`
   and `let r = make(n)` stay counted. Escaped fn values and method `self`
   still box. Heap-field / array-held Range (C2b rung 1) unpacks
   `LoadField` 0/1 and uses the same counted latch. Bare `for x in r` on
   a live-in param pair can DestProp-peel back onto entry slots.
5. **Tuple** — temp array, then (1).
6. **Record** — not iterable: a record is a fixed set of named fields
   (a checker error, E0119, that points to `collections::map::HashMap`).
7. **User `Iterator::next`** (C2b rung 2) keeps
   `into_iter` then `next` → `Option` (Q8 two-slot / niche match + B3
   CALL) when `IntoIter` is not a counted builtin. If `IntoIter` is
   array / homogeneous tuple / numeric Range, `into_iter` then the
   matching Q6 counted latch (no `Iterator` instance required).
8. **Coro** — existing protocol (`ResumeCoro` / `DoneCoro`, skip
   completion). MIR dense or LIR when cost ≤ fuse (C2b rung 4).

No new opcode. No env toggle. Keep/refuse is checksum + cost gate.
Counted const `for` / range with an associative int reduce may also
**loop-IPA** (COI-362 E4) when trip count beats `DEFAULT_LOOP_GRAIN` (20);
dynamic `0..n` stays sequential. See [auto-par.md](auto-par.md).

## Prove

- `examples/perf/for_in_sum.coil` — `sum` helper is the island (`VReduce` /
  dense Index). `main` stays format + fill (I4).
- `examples/perf/for_in_range.coil` — literal range helper is dense counted
  i64.
- `examples/perf/for_in_range_value.coil` — first-class `let r = 0..n`
  helper is the same dense counted i64 (B5).
- `examples/perf/for_in_range_param.coil` — `Range<int>` parameter helper
  is the same dense counted i64 (C2).
- `examples/perf/for_in_range_ret.coil` — returned `Range<int>` bind is
  the same dense counted i64 (C2).
- `examples/perf/for_in_range_field.coil` — class-field Range helper is
  the same dense counted i64 (C2b rung 1).
- `examples/perf/for_in_range_array.coil` — array-held Range helper is
  the same dense counted i64 (C2b rung 1).

- `examples/perf/for_in_iter.coil` — user `Iterator::next` helper is two-slot
  Option tag JMP + CALL (dense when cost ≤ fuse; C2b rung 2).
- `examples/perf/for_in_iter_range.coil` — `into_iter` → `Range<int>` helper
  is the same dense counted i64 (C2b rung 2).
- `examples/perf/for_in_coro.coil` — coro for-in helper is `ResumeCoro` /
  `DoneCoro` (dense or LIR when cost ≤ fuse; C2b rung 4).

Flagships do not need this island.

## Later rungs

Ranked as **B5** in [opt-generalization.md](opt-generalization.md) B0
(after B1 entry hygiene and B3 two-slot CALL):

- First-class range unpack without I4 `STRING` / heap `GetField` — **landed**
  for unboxed locals (`let r = 0..n`). **C2** lands free-fn param /
  returned numeric Range as two-slot `[start, end]`. **C2b rung 1** lands
  heap-field / array-held Range (`LoadField` 0/1, no `GetField` /
  `STRING` / `MakeDict` in the helper). Escaped fn values and method
  `self` still box. **C2b rung 2** lands user `Iterator::next` on MIR
  (Q8 dense+match or LIR + CALL) and counted `into_iter` when `IntoIter`
  is array / tuple / numeric Range. **C2b rung 3** (dict for-in) is gone with record
  iteration. **C2b rung 4** maps `MakeCoro` / `ResumeCoro` / `DoneCoro` so
  coro for-in may dense or LIR.

## `next` spliced into the loop (string-slices step 4)

A `for` over an `Iterator` of a non-generic class that is not
`IntoIterator` (`ForInKind::Custom` with no `into_iter`) is desugared in
HIR build as a `for` over a bound does (`bound_for_in`): `let for$it =
<iterable>; loop { let for$next = next(for$it); match for$next { Some(x)
=> body, _ => break } }`. The `next` call is a `Callee::Named` of the impl
method's key, flagged `HirFlags::FOR_NEXT`; its item is bound by a `let`
because the inliner does not hoist a nested call with a heap result. The
inliner (`hir_inline_round`) finds the body in `module.instance_fns`,
weighs it as `#[inline]`, folds its guard returns and lets it splice its
loop, so a `new Iter(..)` iterable's fields become locals and the loop
makes no call per item. A generic iterator class keeps the loop's own
lowering, whose call plans the instance. Tests:
`tests/control_flow/for_in_iterator_next_spliced.coil`; hit bench
`examples/perf/for_in_next.coil`.

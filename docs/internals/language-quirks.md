# Language quirks (Q1–Q9)

The original decisions (COI-323 through COI-332) predate copy-on-write,
scoped tasks and the current handling of `main` errors. This page separates
observable behavior from compiler optimizations. See the [limitations
inventory](limitations.md) for restrictions and [coil-language](../../.claude/skills/coil-language/SKILL.md)
for writing programs.

## Current behavior

| Id | Issue | Title | Locked |
|----|-------|-------|--------|
| Q1 | COI-323 | Fixed arrays | Assignment copies the value. The compiler can keep a local in slots until it escapes. |
| Q2 | COI-324 | Named class locals | Ordinary instances copy on write. Use a borrow to mutate the original or a `shared class` for shared identity. |
| Q3 | COI-325 | `[T; N]` cannot grow | `ArrayPush` / grow on a fixed array is a **type error**. Use `Vec`. |
| Q4 | COI-326 | Remainder indexing | A positive literal modulus in the supported range gets Euclidean correction in index position. Ordinary indices still need bounds checks unless proven safe. |
| Q5 | COI-327 | Failure | `raise` returns `Err`. An `Err` escaping `main` becomes a panic. A child task panic fails its scope. |
| Q6 | COI-328 | MIR-friendly `for` / iterator | **Done.** Every `for` lowers to MIR. |
| Q7 | COI-329 | Recursion on MIR | **Done.** Recursive callees lower to MIR as any body. |
| Q8 | COI-330 | Match on niche / two-slot | **Done.** `match` on niche and two-slot values lowers to MIR. |
| Q9 | COI-332 | Full format / string on MIR | **Done.** Format and string ops are MIR instructions. |

## Q1 — Fixed arrays are values

After `let b = a;`, writing `b[0]` leaves `a[0]` unchanged. This holds
when an array has already escaped through a call, return or field.
See [fixed array copies](../../tests/collections/fixed_array_copy_value.coil)
and [writes after escape](../../tests/memory/fixed_array_escape.coil).

The compiler can keep elements of a local array in frame slots. A first
escape can materialize one box for subsequent uses. Reusing the box must
preserve independent writes to copies.

## Q2 — Class copies and borrows

For an ordinary class, `let b = a;` initially shares storage. A write to
`b.x` leaves `a.x` alone. With `let b = mut a;`, the same write updates
`a.x`. Passing `a` directly to a parameter the callee mutates can also
update the caller's object. See [class identity](../../tests/data/class_identity_eq.coil)
and [writes through calls](cow-calls.md).

Field-only locals can remain unboxed. An identity-sensitive use may
materialize the object. If a local escapes inside a loop, repeatedly boxing
stale field slots would lose updates. See [escape depth](../../tests/memory/escape_box_depth.coil)
and [scalar replacement](limitations.md#optimizations-low).

## Q3 — `[T; N]` cannot grow

Fixed arrays do not grow. `ArrayPush` (or any grow) on `[T; N]` is a
**type error**, not a silent specialize refuse and not a runtime no-op.
Growable storage is `Vec`. Length-changing Vec methods (`push`, `insert`,
`pop`, `remove`, `clear`, `reserve`) on a static array are refused in
the typechecker (call site and method-as-value access), not later as a
MIR / escape refuse.

Compiler (COI-325):
`FixedArrayGrow` (E0412) with help `use Vec<T> for growable storage`.

## Q4 — Indexing `i % N` maps into `0..N`

For `xs[i % 3]`, the index is 2 when `i` is −1 and 1 when `i` is −2.
Outside index position `(-2) % 3` remains −2. A plain negative index panics.
The correction alone cannot establish bounds if the modulus exceeds the
array length.

[`index_euclid`](../../compiler/src/hir/query.rs) recognizes an integer
remainder with a positive literal modulus up to `i32::MAX` in HIR. For a
dividend that may be negative, [`index_word`](../../compiler/src/mir/from_hir.rs)
adds the modulus to a negative remainder. Avoid assuming that a separately
computed remainder or a dynamic divisor gets the same treatment.
See [index reads and writes](../../tests/collections/index_mod_euclid.coil).

## Q5 — Error propagation and panic

| Boundary | Behavior |
|---|---|
| A function calls `raise e` | It returns `Result::Err(e)`. The caller can match the result or propagate with `?`. Ignoring the result can discard the failure. |
| `main` ends in `Err` | The compiler emits a panic with `main returned Err(…)`. The program exits nonzero. This covers `raise`, `?` and an explicitly returned error. |
| Root task panics | Pending `defer` blocks run and the program fails. Use `panic` for an invariant violation such as a bad benchmark checksum. |
| A child task panics | Its join and scope report the failure through `TaskError`. The caller can handle it. |
| A test case returns `Err` or panics | The harness fails the case. A helper's `assert!` failure must reach the case, for example via `helper()?;`. |

The distinction matters for optimization. Replacing `raise` with `panic`
would bypass a caller's error handling. Compare the [main exit tests](../../tests/main_result_err_cli.rs),
[child panic tests](../../tests/tasks/task_panic_scope.coil) and
[assertion helper tests](../../tests/testing/helper_assert_propagation.coil).
Runnable examples include [panic](../../examples/panic.coil) and
[recoverable errors](../../examples/raise_try.coil).

## Q6–Q9 — Delivered

These four were delivery commitments. All are met: every body lowers from
HIR to MIR. The notes below say what each covers.

| Quirk | Implementation | Notes |
|-------|----------------|-------|
| Q6 | Counted desugar for array / Vec / `[T; N]` / literal range (`for_in_sum` / `for_in_range`). First-class `let r = 0..n` locals unbox (B5 / `for_in_range_value`). Free-fn param / returned numeric Range unbox (C2 / `for_in_range_param` / `for_in_range_ret`). Heap-field / array-held Range counted (C2b rung 1 / `for_in_range_field` / `for_in_range_array`). User `Iterator::next` on MIR (C2b rung 2 / `for_in_iter`); counted `into_iter` Range (`for_in_iter_range`). Records are not iterable (C2b rung 3, dict for-in, was removed). Coro for-in on MIR (C2b rung 4 / `for_in_coro`; `ResumeCoro` / `DoneCoro`) | History: [q6-iterator-protocol.md](q6-iterator-protocol.md). |
| Q7 | Self, sibling and mutual calls are MIR `Call`s, one- or two-word | A planned tail call is marked in `MirFunc::tail_targets`. |
| Q8 | Niche, two-slot and boxed `match` all lower to MIR branches | Layouts: [AGENTS.md](../../AGENTS.md) language facts. |
| Q9 | String ops are MIR instructions (`Print`, `Stringify`); `format` renders in Coil (`string::formatting`), string `+` is `string_concat`; `from_bytes` / `to_bytes` are `HostInvoke`s | No second format lowering. History: [q9-format-string.md](q9-format-string.md). |

Island history: [mir-islands.md](mir-islands.md),
[opt-generalization.md](opt-generalization.md).

Related opt notes: [opt-generalization.md](opt-generalization.md) (A0 doctrine),
[optimization-roadmap.md](optimization-roadmap.md),
[limitations.md](limitations.md) (COI-84 / S2j).

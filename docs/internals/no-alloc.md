# No-allocation functions: `#[no_alloc]`

A memory strategy's fast paths (`docs/internals/memory-strategy.md`) are
Coil functions that implement allocation and counting; they must not reach
those events themselves. Code with a deadline (`#[realtime]`) and, later,
GPU kernels want the same guarantee. `#[no_alloc]` makes it a compile-time
check:

```coil
use mem::raw::{load64, store64};

#[no_alloc]
fn bump(int top, int n) -> int {
    let at = load64(top);
    store64(top, at + n);
    return at;
}
```

The attribute takes no arguments and applies to a function or a method, not
to a generator (E0119), as `#[realtime]` does; the two combine.

## What it refuses

Each of these in the function's code is an error, E0415, at the place it
happens (code that inlining spliced in names the function it came from):

| Event | MIR |
|-------|-----|
| An allocation: array, object, enum value, function value, coroutine | `Alloc`, `AllocAt` |
| A string built at run time (formatting, `show`) | `Format`, `Stringify` |
| An array that may grow, or boxes its elements | `ArrayPush`, `LanePush`, a pushing `VecLoop`, `LanesToWords` |
| A copy on write | `Cow`, `CowIndex`, `CowPin` |
| A count, a release, a reuse, a free | `RcInc`, `RcDec`, `RcReuse`, `FreeEarly` |
| A call it cannot see into | `CallIndirect`, dynamic `Ffi` |
| Printing; switching coroutines | `Print`, `ResumeCoro`, `Yield` |
| A host native that reaches the runtime, returns an object or grows an array | `HostInvoke` (except `mem::raw` and the realtime watch) |
| A call of a function with any of the above, however deep | `Call` |

Counting a string-table constant is not an event (it is never freed), and a
call of an `extern` C function is allowed: memory from C is the strategy's
own business. A function that only works on numbers and addresses passes.
Which counts there are depends on the strategy: under `--memory none` no
count operations are emitted, so a function that only returns an object
it was given passes there and fails under `rc`.

The loops of a `#[no_alloc]` function never go parallel (auto-par), since
a fork allocates its tasks; a callee's loop may, and is then refused.

## How it is built

- `attrs.rs` validates the attribute, `hir/build.rs` sets
  `HirBody::no_alloc`, and lowering files the function's location with its
  body (`bodies::Body::no_alloc`).
- `codegen/no_alloc.rs` runs in `finalize_bodies`, before dead bodies are
  dropped, so a function inlined at every call is still checked. It takes
  the `#[no_alloc]` bodies and every body they call, finishes them as a
  native capture does for the build's strategy (count insertion, reuse,
  pair returns; `mir::finish_for_check`) but without the MIR passes, so the
  answer does not change with `-O`. A body's verdict is its first event or
  a call of a body that has one, iterated to a fixed point (a cycle of
  calls with no event passes). The pipeline reports what it found after
  linking (`Pipeline::check_no_alloc`).

## Limits

- The check reads code before the MIR passes: an allocation those passes
  would remove (scalar replacement of a temporary) is still refused. HIR
  already removes the common ones (a literal array only indexed stays on
  the stack).
- A host native that is a leaf, returns no object and grows nothing is
  allowed; the table has no finer "allocates" bit (`EffectFlags::ALLOC`
  marks only some of them).

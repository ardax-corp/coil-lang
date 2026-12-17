# Generator and task ownership during suspension

## Compatibility contract

The caller receives an independent owner of an ordinary managed yield.
MIR insertion still emits that increment before the yield. A last source
use cannot turn into a move here. The caller can discard its result while
the generator is still parked, and the source's release belongs to resume
or cleanup. Final returns keep the ordinary frame transfer contract.

The generator owns a single continuation while stopped. The continuation
is the identity of this suspension, even on a second yield from the same
instruction. A counted slot is identified by that continuation, its home
base and the home index. Equal payload addresses in different slots are
separate owners. The home mask identifies occurrences, never new counts.

- A fiber yields the word and the current home's descriptor together.
- A heap-parked call takes that descriptor from its own context before
  returning to the driver. The descriptor follows that call's state.
- The shared publication step consumes the descriptor and continuation
  together. The coroutine holds the continuation and publishes the
  borrowed view of its homes without copying the slots.
- Resume and close withdraw the view and take the continuation before
  executing it. A refusal to wake a waiting call keeps it parked. The
  frame can own the same counts across any number of suspensions.

Coil selects whether the collector can see a counted frame and whether
the suspension adds a close obligation. The machine build checks every
combination of yield, complete map, cleanup, registration and task wait.
A known empty frame can be published. Missing maps, including counted
homes beyond the mask, and forwarded waits stay opaque. Cleanup registration
is independent of map availability and happens at most once.

On abandonment the existing close path unwinds armed pads. Their order
and ownership of count decrements stay unchanged. Direct completion and
panic clear the view. The host remains responsible for map provenance,
continuation storage, stack switching, wake or cancel delivery, locks
and the finalizer queue. Task waits and nested wait forwarding do not
grant permission to scan a generator's homes.

No change is needed to the program archive, MIR operations, NativeCtx
layout or spill representation. Extending visibility to further waits
or larger masks requires a complete stable map for every participating
frame and a synchronized detach before a wake or cancellation.

## Capture and retirement

The compiler's `MirFunc::counted_homes_of` maps cleanup pad loads and
decrements to a 64-bit mask. Native `note_gen_frame` and interpreter
`yield_word` provide the base and mask in the active `NativeCtx`.
`coil_native_yield` takes both on a fiber. When the interpreter parks
the activation instead, `run_call` takes both from the exiting context
into the parked call. Neither route needs a thread-local map to associate
a yield with the correct resumer.

The cycle collector's `suspended_frame` reads only a published view.
An unreachable cycle containing such a generator goes through close so
the frame's cleanup releases its owners. When a task parks in a nested
call, wake delivery instead follows the existing wait chain. Cancellation
uses the existing unwind path. Neither waiting nor cancellation infers a
counted frame from a previously published yield.

## Waiting task completeness

A task record retains its coroutine from spawn through scope removal.
A blocked task can still be signalled or cancelled. Counting already
sees frame counts as external owners while the task waits. A generator
view would also grant `cycle_closes` permission to close the coroutine,
but the task continuation belongs to the driver. Keep the existing
`YIELDED` gate even if a wait happens to have a nonzero home base.

A generator map alone cannot prove a complete wait, even for one frame.

- Native `note_gen_frame` runs at yield and forwarded yield. A task wait
  switches fibers through `Driver::suspend` and swaps the native and
  argument roots. These do not identify each counted occurrence on
  suspended caller and generator stacks. Root tasks and waits in cleanup
  can also run the scheduler on the current stack.
- MIR `yield_word` supplies the yielding frame only. In heap parking
  mode `PARK_WAIT` preserves the activation including its callers.
  `PARK_BELOW` can span additional generator continuations. An
  `Activation` can also own an opaque compiled `Callee`. A single
  `ParkedCall` therefore does not imply a single frame.
- `counted_homes_of` reads cleanup decrements. A missing pad yields
  `Some(0)` even when unwind homes were disabled or omitted for a tail
  twin. `unwind_roots` filters representations and stops at the home
  index limit. An empty mask alone cannot certify an owner-free wait.

### Conditions for allowing a view

1. Require positive compiler evidence at the stopped operation and
   each caller's precise return site. Account for every owned occurrence,
   including arguments kept for retry, with a stable home or a separately
   identified existing owner. Require explicit evidence for empty frames.
   Old archives without this evidence keep the existing behavior.
2. The engine must attest to the entire parked chain and storage lifetime.
   Reject the whole view on any unsupported frame, foreign transition,
   unknown callee, active cleanup, missing site or unrepresented owner.
   Start with a direct MIR wait with no opaque callee. Bind each home to
   this task, this suspension, the activation and frame, and the slot.
3. Only after the continuation is installed and still blocked may the
   scheduler lend a view as task roots. Keep generator close eligibility
   separate. The scheduler must withdraw the view before leaving blocked
   state, including `make_ready`, cancellation and the forced wake path
   in `task_wait_events`. Waiting for `run_parked_task` to remove the
   call is too late. A collection can occur between signal and dispatch.
   A cancellation that waits for children can block again without
   executing the activation. It must stay opaque unless recertified.
   Withdraw before teardown as well.

`tests/memory/rc_wait_owners.coil` collects while blocked and again
after signal or cancellation, before join. The caller and callee own
distinct guards. Both must survive until cleanup, run their defers in
stack order and finalize exactly once.

### Direct condition waits

Fresh MIR may prove a condition wait in a task body or at the end
of a chain of direct calls in one activation. Each frame is straight-line
and has only the scalar condition key as a parameter. Each call passes
that key unchanged and awaits one scalar word, held separately from
every live owner. The host returns a scalar status into a separate register.

The compiler starts at condition waits and walks direct calls backwards
to find candidate helpers. A recursive component with no such wait
cannot seed this walk. Reachability grants no permission. The count
pass distinguishes the task entry from its helpers and certifies each
frame independently.

The count pass lists the locally allocated objects in definition order.
Only initialization with scalar fields is allowed before the wait.
The set must be nonempty and equal to the SSA owners live across the
return edge. Each owner must have a distinct home representable in the
existing 64-bit mask, a normal decrement after the wait and a decrement
in the cancellation pad. The pad may cover later acquisitions too. If
its own mask cannot be represented, the entire wait stays opaque.

At interpreter exit the activation must start at the task entry. Every
caller must be stopped at its certified call and the label must resolve
to the actual next body. The leaf must be stopped at its certified wait.
All frames must occupy contiguous, disjoint ranges in the same register
buffer. No retries, external homes or compiled
callees are allowed. The interpreter validates every index, cleanup bit
and nonzero home against its own frame before publishing anything.
The borrowed mask covers only the wait's owners. For example, three
locals in homes 0 through 2 produce mask 7
even if the returned value will later occupy home 3. The register
buffer stays fixed until the parked call is consumed.

Bit zero refers to the first frame's home base. For each later frame,
advance by the previous frame's home count and the current frame's
register count. The mask skips intervening SSA words. Each frame must
contribute at least one bit, so more than 64 frames always fail. Even
a shorter chain fails if any home lies beyond index 63. Check each
index before shifting. Discard the whole view if any frame fails.

The three-frame case in `tests/memory/rc_direct_wait.coil` keeps two
objects in the task entry and one in each helper. All four owners
survive the wait. Cancellation releases them without executing the
pending additions. In the compiler test an extra call in the middle
prevents certification of that frame even when both neighbors qualify.

The interpreter uses the otherwise empty yielded word of a wait to
identify the exact boxed activation attesting to the set. The machine
checks this against the final parked state and clears the word. A
wrapper cannot reuse its callee's proof.

The folded Coil policy grants one task permission for the whole set.
The single-threaded scheduler owns that flag. A Counting root walk
visits the marked slots as pinned host roots only while the task is
blocked with permission. Withdrawal clears the flag before any
continuation or cleanup runs. The task owns its counts throughout.
There are no copied root words, per-slot policy calls or changes to
generator close eligibility.

The direct cases in `tests/memory/rc_direct_wait.coil` use the scheduler
primitives that implement task conditions. They exercise fresh MIR with
`COIL_NO_FIBERS=1`. Add `COIL_MIR_ARCHIVE_CHECK=1` to run the same
lifecycle without a certificate. The multi-owner cases collect between
signal and dispatch, cancel a second task, and test sibling failure
during scope teardown.

### Extending coverage

- **Native code** needs a map keyed to the actual stop or return address
  after register allocation. Each owner must be in a stable stack slot
  or an explicitly saved register with known stack bounds. A whole
  fiber chain must be accounted for before lending any view. Cached
  code images without compatible maps must continue to refuse it.
- **MIR archives** currently omit this compiler-local evidence. A future
  encoding must bind the wait site, owner definitions and home indices
  to the exact body, validate the complete set against normal and unwind
  edges, and version the section with an explicit old-reader policy.
  A cleanup mask by itself cannot distinguish older uncertified bodies.
  This implementation keeps the archive and MIR formats unchanged.
- **Scope::spawn** passes a task handle and a function value to
  `__task_body` in `compiler/src/prelude/task.coil`. That wrapper calls
  the function and stores its result in the task. `CallIndirect` uses
  `apply_value` to resolve the target and arguments at runtime. A direct
  label alone cannot prove ownership of the task handle, closure,
  possibly aliased captures and pending result. This needs a specialized
  wrapper or a verified target and capture map covering unwind as well
  as return, including any arguments retained for retry.
  The engine must bind every map to the stopped chain and distinguish
  a proven empty frame from a missing map. Publish and withdraw the
  chain together. An uncovered caller, mixed-engine callee or foreign
  transition keeps the whole chain opaque.

### Proposed archive extension for single-frame waits

This is a design only. The current `CNMIR` reader accepts exactly format
32 and rejects extra bytes after the bodies. The outer archive has a
fixed layout. Appending an optional table to format 32 would break its
readers. The integrated #3412 series already uses archive 8.84.
Allocate an unused archive minor and a new MIR format together at
integration. The new reader must accept format 32 unchanged with no
wait evidence. Require the allocated outer minor or later for the new
format and reject a newer minor on older readers. Check this pairing
in the loader, cache and package paths before using the section.

For the new format retain the existing body encoding. Append a
little-endian `u32` extension byte count. Zero means no evidence.
Otherwise require exactly that many bytes, with this layout.

| Field | Encoding | Rule |
| --- | --- | --- |
| Tag and schema | four bytes `WAIT`, `u16` 1, `u16` flags 0 | Unknown schema or flags leave waits opaque |
| Record count | `u32` | At most the body count |
| Body and position | four `u32` values per record | Body ordinal, block ordinal, op ordinal, destination SSA id |
| Live homes | `u64` per record | Nonzero, distinct from the cleanup mask in meaning |
| Owners | One `u32` SSA id per set bit | Increasing home index, exactly the population count |

Require strictly increasing body ordinals and one wait per listed body.
Check sizes against remaining bytes before allocation, consume the
entire section and reject structural errors. Never install a prefix.
Bind records to the actual decoded bodies before any relabeling or
pad extraction. Do not persist pointers, register offsets or task ids.

For schema 1 run SSA and dominance checks unconditionally. Independently
derive the supported single-frame shape from the decoded body and entry
metadata. Require a scalar key and status, direct task entry, one block,
the exact condition host operation and no transfers, hidden owners or
external homes. Replay the allowed allocation, scalar initialization,
barrier alias and home-store prefix. Reconstruct the full set of live
owned definitions across the wait and compare the exact owner-to-home
mapping. Check a unique release on normal continuation and the matching
armed home load and decrement on unwind. A cleanup mask alone does
not establish either edge. Where erased source facts prevent proof,
discard the evidence. Keep all runtime identity and slot checks.

Before enabling writes, test a legacy section, a new empty section,
one and several owners, missing and duplicate records, out-of-range
homes, mismatched sites, omitted owners and missing exit coverage.
Exercise the reader version matrix, round trips, cache and package
execution, and wake and cancellation with real collector observations.
Caller chains require a later schema that binds every pending call.

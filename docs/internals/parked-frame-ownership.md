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

Fresh MIR may prove one direct condition wait in a single straight-line
task body. Its only parameter is the scalar condition key. The host
returns a scalar status into a separate register. There is no caller
frame in the activation.

The count pass lists the locally allocated objects in definition order.
Only initialization with scalar fields is allowed before the wait.
The set must be nonempty and equal to the SSA owners live across the
return edge. Each owner must have a distinct home representable in the
existing 64-bit mask, a normal decrement after the wait and a decrement
in the cancellation pad. The pad may cover later acquisitions too. If
its own mask cannot be represented, the entire wait stays opaque.

At interpreter exit the call must have one frame, no caller or compiled
callee, and the exact entry and wait operation. The interpreter validates
every index, cleanup bit and nonzero home against its object register
before publishing anything. The borrowed mask covers only the wait's
owners. For example, three locals in homes 0 through 2 produce mask 7
even if the returned value will later occupy home 3. The register
buffer stays fixed until the parked call is consumed.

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
- **Scope::spawn** adds a wrapper and closure call. Each caller needs
  ownership facts for the precise pending return, including captures,
  arguments retained for retry and any result still awaiting publication.
  The engine must bind every map to the stopped chain and distinguish
  a proven empty frame from a missing map. Publish and withdraw the
  chain together. An uncovered caller, mixed-engine callee or foreign
  transition keeps the whole chain opaque.

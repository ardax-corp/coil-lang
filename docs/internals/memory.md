# Memory: strategies, reference counts and the collectors

The compiler selects a program's strategy from `#[allocator(Name)]` on the
entry module's `fn main` or `--memory`. Both must agree when used together.
`#[memory(Name)]` remains valid. The archive records the qualified type,
the ownership policy and the heap options. Ownership operations in existing
code therefore keep the same meaning when a program is loaded.
See [memory-strategy.md](memory-strategy.md) for the original decisions.

| Strategy | `--memory` | What is counted | What frees the rest | Collector |
|----------|------------|-----------------|---------------------|-----------|
| `Counting` (default) | `rc` | every object | its count reaching zero, early frees, reuse in place | cycle collector, for the classes that can close a cycle |
| `Arena` | `arena` | resource objects only | its heap's end (a thread, a fork), or a region's end | none |
| `MarkSweep` | `gc` | resource objects only | the tracing collector's sweep, or its heap's end | mark and sweep, conservative stacks |
| `NoFree` | `none` | nothing | its heap's end | none (experimental) |

A *resource object* is an instance of a class with a `drop`, a coroutine, a stream or a handle:
it keeps its count under Counting, Arena and MarkSweep, so its `drop` runs when its last counted
owner goes, at the end of its scope as under `Counting`.

For Arena and MarkSweep, the machine build folds the private Coil rule
`resource_birth.coil` into the fixed allocation headers and the per-instance
choice. The host observes object kind and current class registration. It
applies the count and trace bits before publication. Late enum registration
still restores a count before first ownership. Handle closure and callback
execution stay with the runtime.

## Choosing and configuring a user strategy

[The Batch example](../../examples/memory_policy.coil) registers a class with
`#[memory_strategy(batch)]` and implements `mem::Strategy`. The compiler
checks the five public static `#[no_alloc]` methods below. Each must return a
compile-time boolean. A combination must match a supported policy.
Registration alone does not replace the runtime's object layout or release code.

Run `coil --allow-memory --memory batch examples/memory_policy.coil` with
the standard library on the module path. It prints `two`. With only the flag
and no entry-point attribute it prints `one` from the field's default.

- A loaded module registers its key program-wide. `--memory policy::Batch`
  can select the class by its qualified name. Use `--allow-memory=policy`
  to limit access to the defining module and its children. This grant
  allows raw pointer operations, so review the module first.
- `#[allocator(Batch, size = 2)]` replaces the initializer of the static
  field `Batch::size` before type checking. The key must match a field
  of the same literal type (`int`, `float`, `string` or `bool`). Runtime
  expressions, duplicate settings and unknown keys fail compilation.
- Unbound names configure the heap. `capacity` limits bytes per heap at
  safepoints, subject to any stricter host limit. Arena also accepts
  `arena_size` for that limit. Collectors support `gc_threshold` in bytes
  and `growth_factor` of at least two. Counting accepts `max_depth` for
  trial deletion. It preserves objects beyond that depth. All these
  settings take positive integers.
- In Spool, `[memory]` with `strategy = "policy::Batch"` and
  `allow = ["policy"]` passes the selection and grant separately.
  At a debugger stop, `info memory` reports the class, key and policy.

### Optional low-level hooks

In an inherent `impl Batch`, define a method as
`#[no_alloc] pub static fn`. All arguments and results are `int` words
except the result of `free_stack`, which returns unit. The selected
class replaces the corresponding built-in entry before MIR capture.
Unspecified entries keep the built-in implementation. Only a trusted
module granted memory access may supply these methods.

| Method and arguments | Contract |
| --- | --- |
| `alloc(class, slot, size, type_id)` | Inline allocation. Return a counted slot or zero for the runtime path. Preserve the accounting and finalizer checks in `mem_rc.coil`. |
| `take_young(cursor, slot)` | Take an uncounted slot from a nursery cursor. The caller accounts for it. Zero requests a refill. |
| `refill(class, slot)` | Move a spare chunk into use and return its first slot. |
| `free_young(head, addr)` | Link a poisoned nursery slot to its class. Return zero. |
| `alloc_old(table, unused)`, `free(table, addr)` | Pop or link a slot of one size class. A zero allocation requests a new page. Release returns zero. |
| `next_slot(record, out)`, `scan(segment, request)` | Start a chunk walk or classify empty pages within the supplied budgets. Preserve the output layouts in `mem/slab.coil`. |
| `alloc_bytes(size, align)`, `realloc_bytes(addr, sizes)`, `free_bytes(addr, size)` | Implement all three. Sizes include the ownership prefix. Resize receives the old and new sizes in adjacent words. Return zero on allocation failure and keep the original live on failed resize. Release returns zero. |
| `stack(size)`, `free_stack(addr, size)` | Implement both for native stacks. Include the low guard page, keep it inaccessible, and release the entire mapping. |

A custom `take_young` owns the nursery cursor. Without an explicit
`alloc`, both generated code and the runtime request a slot through
`take_young` before refill. If you also supply `alloc`, it gets the first
attempt. Return zero to delegate to the runtime. In the runtime call
`size` is zero and `type_id` is -1 because the caller handles byte
accounting and type checks. A successful `alloc` still counts one live
object. A successful `take_young` leaves all accounting to the caller.

With a custom `free_young`, Counting routes last-owner release through
the runtime so the inline string and tree paths cannot bypass the method.
These hooks apply to physical slot operations. A refill supplies its first
slot directly. In-place reuse, region allocation, and bulk reclamation
do not imply individual nursery hook calls.

Use raw loads, stores, bit operations, comparisons and wrapping arithmetic.
The compiler folds references to the selected class's literal integer and
boolean fields in these methods. Hooks run outside the ordinary call frame.
They cannot access runtime statics, allocate managed objects or call
arbitrary functions. Byte hooks may use `mem::host` or the buffer mapping
provider. Stack hooks use `mem::os`. See the
[host buffer example](../../tests/mem/custom_bytes.coil).

Cursor, table and scratch addresses are borrowed only during a call.
Never keep them in a field. A returned slot must belong to the requested
class and be writable for its entire size. Keep the header and free-link
layout compatible with the other hooks. Buffers and stacks can outlive
the allocating thread. Their release methods must work on another thread.
Raw hook implementations can corrupt the heap if they violate these
contracts. The compiler checks signatures and operations, and cannot
prove pointer validity.

## Where each operation runs

| Operation | Coil | Runtime and platform |
| --- | --- | --- |
| Allocation | Embedded strategies bump young and region cursors. Slab hooks refill, carve and reuse slots. | Rust maintains heap ownership, object layouts, headers, limits and safepoints. The OS or host supplies mappings. |
| Release | Counting handles ordinary count operations. Coil selects zero-count actions and outgoing counts to return. | The runtime applies atomic decrements, clears weak handles and destroys typed payloads. |
| Finalization | Coil retains the batch, schedules callbacks and releases temporary owners in order. | The engine pins callback arguments, claims finalizers and executes user code. |
| Slabs | Embedded hooks update chunk directories, stock, free lists, region cursors, remote queues and span walks. | Rust coordinates mapping lifetime, synchronization and heap transfer. Bootstrap uses the same Coil slab compiled at build time. |
| Buffers | Coil hooks decide when to grow, copy and release storage. | Rust retains the owner, supplies size classes and mappings, and manages scratch data. |
| Stacks | Native Coil hooks request guard pages and release mappings. | Rust switches stacks via corosensei and handles platform protection and fallback stacks. |
| Counting cycles | Coil selects cyclic seeds, subtracts internal edges, traces live candidates and schedules drops. | The runtime lends typed spans and supplies atomic counts and host roots. |
| MarkSweep | Coil scans pinned native stacks, resolves exact and interior roots, traces local edges and selects unreachable slots. | The runtime captures registers, holds fibers still, validates addresses and releases resources. |

Native execution compiles the hooks. Native MIR execution and debugging
use JIT entries for the strategy. Interpreter-only native hosts run the
same restricted methods, including stack hooks, from program-owned MIR.
WASI runs those methods on the interpreter even in compiled packages.
It parks frames without requesting native stacks. Compiled WASI bodies
use the runtime allocation helper for custom strategies so even fixed-size
objects reach the selected hooks. Compile-time evaluation interprets its
own embedded strategy with independent grants. The allocator cannot re-enter
the driver while a slot is being allocated.

## The contract

**Capabilities.** `common::MemoryStrategy` answers what the passes ask; nothing else in the
compiler names a strategy:

| Capability | True for | What reads it |
|------------|----------|---------------|
| `counts` | `Counting`, `Arena`, `MarkSweep` | count insertion (`rc_insert`), the runtime's count ops |
| `counts_all` | `Counting` | reuse in place (`RcReuse`), copy-on-write's count test |
| `frees` | `Counting` | early frees free (else they run only `drop`s); a finished job's heap is absorbed |
| `collects` | `Counting`, `MarkSweep` | allocation pressure and `gc::collect` run the collector (`Heap::cycles_due`) |
| `traces` | `MarkSweep` | objects are born with the traced mark; `collect.rs` runs the tracing collector |

**Events.** The compiler lowers ownership to MIR ops every engine runs: `Alloc` / `AllocAt`,
`RcInc` / `RcDec`, `FreeEarly`, `Cow*`, the heap stores, `RcReuse`, safepoints. Which of them a
body carries depends on the capabilities above.

**Hooks.** A strategy's fast paths are Coil: the embedded modules `mem_rc`, `mem_arena`, `mem_gc`
and `mem_region` (`compiler/src/prelude/mem_*.coil`), `#[no_alloc]` ([no-alloc.md](no-alloc.md)),
over `mem::raw` (loads, stores, `layout(which)` for the runtime's offsets, which native code folds
to a constant) and the strategy's slow paths (`mem::counting::count_shared` / `release_last`,
`counters`, `bumps`). Native code emits a hook's MIR in place of each count op and allocation it
lowers (`Lower::emit_hook`), so the analyses keep reading the MIR ops. The MIR interpreter and wasm
call the runtime for the same events.

**Born header.** An object's first header word comes from its heap (`counting.born_header` per
kind, `Plan::born_count` / `Plan::born_traced` in native images): a count of one under `Counting`;
under `Arena` and `MarkSweep` the immortal count for every kind but a resource, so no count op
touches it, and under `MarkSweep` the `TRACED` byte too, which tells the sweep it is the
collector's to free.

**Runtime.** The slab (`memory/slab/mod.rs`, "The allocator" below) is shared by every strategy. The
counting strategy is `memory/counting/` (`rc.rs` counts, `cycles.rs` and `collector.rs` the cycle
collector); the arena's regions are `memory/region.rs`; the tracing collector is
`memory/tracing.rs` over `conservative.rs`. `collect.rs` runs the program's collector
(`strategy_collect`) and walks the precise roots (`for_each_root`).

## Regions

`#[memory(Arena)] region { … }` in a `Counting` program (or a bare `region { }`, which names the
program's strategy) places the region's objects in chunks of its own. The compiler picks them at
compile time from the escape facts (`HirFlags::REGION`: an allocation whose value reaches no
escaping or returned sink and no local read after the region; `MirFunc::region_allocs`); native
code bumps them through the `mem_region` hook with the immortal count. `Heap::region_exit` releases
what they hold of the heap's counted objects, drops their payloads, poisons their slots and gives
the chunks back. Control may not leave a region past its end (`return`, `raise`, `?`, `yield`,
`defer`, `break`: E0416). A region outside the entry module that names a strategy needs
`--allow-memory=MODULE` (E0414). The MIR interpreter and wasm allocate region objects counted.

## The tracing collector

Under `MarkSweep`, `gc::collect` and allocation pressure mark from the precise roots, from every
object the collector never frees (a counted resource, a constant, an object shared with another
heap or pinned for C), and from conservative words, then sweep the traced objects left unmarked:
what they hold of counted objects is given back first, so a resource only garbage held is dropped
right after (`memory/tracing.rs`). Each heap collects its own chunks only.

The runtime assigns each local object an index. It snapshots its traced,
shared and pinned flags and a range of child indices. Edges into
other heaps stay outside this table. The runtime sorts live slot ranges
by address. `mem::slab::discover_roots` searches these half-open ranges
for each candidate word. A tagged exact root must resolve to a slot
start after clearing the low bit. A stack word may name any byte of
a live slot. Gaps and end addresses outside the next slot are ignored. `mem::slab::trace_pass` marks roots
before enqueueing them, follows each marked row once, then reuses the
queue to return unreachable indices in slab order. The snapshot requires
scratch space linear in local objects and edges. The runtime discards
the graph before running resource drops. Debug builds compare the marks
to an independent walk before freeing any slot.

The conservative words (`machine/src/conservative.rs`, decision 6) are the callee-saved registers
spilled where the host call that collects was entered (`from_here`), every word of the running
thread's stacks from there up (its own, then each fiber it switched into), the stack of each
suspended fiber (a generator at a `yield`; a task that waits, with every generator fiber it waits
inside), and the interpreter's register buffers of those stacks. A word that lies in or inside a
live slot keeps that object. A dead local of a frame that still runs can keep what it named
until the frame returns. Where stacks cannot all be read, the collector retains everything
unless the engine can publish every live word at that call.

On wasm32 WASI, a direct zero-argument `gc_collect` in the sole interpreted frame of a
standalone `main` can publish its full register and home buffer. The interpreter checks the
call chain, empty scratch, pad and resume state, and absence of compiled bodies. The driver
checks the context and entry against the running main, excluding other owners such as tasks,
unpublished coroutines, foreign callbacks and registered finalizers. This single-use copy supplies the
conservative words to `discover_roots`. The explicit root snapshot must still succeed. The
snapshot limit applies separately to both buffers. Missing or partial publication retains
everything.

A fully compiled WASI package can make the same publication in a parameterless
`main` for built-in MarkSweep. The package compiler verifies the optional runner
export `coil_wasi_collect_main_v1` and reserves up to 512 words per eligible site
in package data. At this zero-argument instruction boundary no operand or phi
temporary is live. The emitter checks the remaining Wasm stack budget and empty
caller chain before copying every MIR local followed by the homes. The runner
checks the linked site, entry identity, word count and unwind state before using
the same driver gate. A compiled trace line counts words offered to that gate.
Acceptance still requires the complete runtime snapshot and the driver checks.

For direct calls from a parameterless `main`, the interpreter checks
each suspended instruction against the next frame's body and verifies
contiguous register ranges. It copies the entire active register file,
including arguments and homes, into fallibly reserved host storage before
the poll or explicit collection. The runtime snapshot word limit applies.
Overflow or failed reservation leaves no publication. A census with
parked owners still needs the combined frame and word budgets.

A frame over 512 words on a compiled direct chain uses the optional
`coil_wasi_wide_spill_v1` runner helper. The runner checks the body and
its exact register and home count before lending a separate host buffer.
Only the immediate spill may write there. Before reading it the runner
consumes the loan and matches the context, body, address and length.
Reservation failure skips all stores. The existing package scratch and
generation word never move. Older runners keep the 512-word limit.
Mixed calls and parked snapshots retain their own bounds.

On a compiled active chain the runner can copy multiple spills up to the runtime snapshot
word limit. It checks the total and reserves space for the caller link
and words before issuing a generation. The current spill joins the saved
callers in a single fallible copy before collection. Overflow, insufficient
budget or failed reservation prevents publication. A missing link cannot
start a new chain below main. The stack budget, mixed calls and parked
census limits remain independent of this storage.

The package traces direct calls that can reach an explicit collection. At each
such call it spills every local and home into shared package scratch. Outgoing
argument operands are copies of those locals. The current frame spills again
at its own zero-argument collection. Cached views are invalidated on return.

The optional runner exports `coil_wasi_roots_enter_v1`, `coil_wasi_roots_leave_v1`
and `coil_wasi_collect_chain_v1` are used as a group. Enter copies scratch before
the callee can overwrite it. Each link must name the same context and entry,
the actual previous site and the expected direct callee. Only outermost main
may start a chain. Leave withdraws the matching generation before any unlink,
bail or park handling. A mismatch discards all links. The driver can consume
only a fresh copy made at the explicit host call. Caller links alone never
enable collection. The existing `coil_wasi_collect_pair_v1` path remains for
older runners supporting just a direct `return gc_collect()` leaf.

A runner exporting `coil_wasi_collect_chain_v2` also accepts explicit
collection on a wholly compiled active stack in a package containing
interpreted bodies. The same linked records and spills must reach the
outermost compiled main. A returned interpreted call cannot disqualify
that stack. A live interpreted caller or callee breaks the compiled proof
and needs its own checked handoff. Sites with a dedicated interpreted
caller token still use that single-use protocol. The driver withdraws
the active snapshot before cleanup and refuses parked owners. Pressure
polls retain the full-package requirement. Older runners keep their
existing package checks.

With the optional `coil_wasi_call_mir_v1` export, a compiled main can
lend a single spill to a direct interpreted child taking one heap reference
and returning one integer. Only the first explicit collection in a checked
entry-block prefix can consume it. The runner checks the argument, call
record and generation against the suspended main, then copies both frames
within the compiled word budget. The handoff cannot authorize a parked
census or a pressure poll. Older runners retain the previous behavior.

In the other direction, an interpreted main can lend its registers,
homes and scratch to one direct compiled child with the same signature.
The runner needs all three optional exports `coil_wasi_mir_enter_v1`,
`coil_wasi_mir_collect_v1` and `coil_wasi_mir_cancel_v1`. The child
consumes its generation at the first collection. A second collection
cannot reuse that snapshot. Return or cancellation withdraws any
outstanding loan.

With both `coil_wasi_call_mir_v2` and `coil_wasi_mir_enter_v2`, these
direct calls can pass a list containing at least one heap reference
within the same 512-word combined budget. Each position must match the
source register, argument word and child parameter, even when two positions
alias. The runner excludes only proven scalar positions from its copy.
An integer needs a known numeric definition in the MIR. An incomplete
list or ambiguous scalar copy cannot authorize collection. The v1 helpers
still handle one managed argument.

After compiled helpers return, a mixed package can collect in its sole
interpreted main. This requires a complete active frame within 512 words,
empty scratch, no pending caller loan and no outstanding compiled links.
The driver still checks the original main identity. This explicit
publication cannot authorize a pressure poll or a parked census.

For a direct zero-argument call from compiled main into MIR, the optional
`coil_wasi_call_mir_empty_v1` accepts a single-word outer result. The runner
checks forward control flow to one explicit collection with no active
nested call. A wide return within MIR must come from a checked direct leaf.
Each return word must match the declared type and its distinct destination.
The interpreter copies all words into registers before continuing, so neither
the lane buffer nor the return buffer holds a live result at collection.
The snapshot includes every register and home, requires empty scratch,
and consumes the caller generation once. Unwind or cleanup revokes it.
There is no wide return across the package boundary.

An interpreted program can also have multiple generators parked at direct
yields. Each must own its sole frame's homes. At park the interpreter copies
registers, homes and scratch into the call that owns the continuation.
The driver walks every coroutine in the heap. Each handle must appear in
the active words before adding any parked words. Each suspended generator
must match the entry, invocation generation, parked state and home view.
Duplicate generations or state addresses reject the entire pass. Shared
objects in distinct continuations are allowed. Active and parked frames
together must fit eight frames and 512 words. Each snapshot expires before
resume, close or abandonment. A finished generator must have no continuation
or home view.
The runtime flags past cleanup registrations even after the generator has
been released. The interpreter may then use a verified empty coroutine census.

A standalone interpreted root can collect while all its children are
directly blocked in `task_cond_wait` on scalar keys. The scheduler uses
the same Coil loan decision as Counting. Each task needs a fresh
publication on every wait, even when several children share a key.
The ordinary root snapshot keeps each scheduler coroutine. A copy of
each complete parked frame supplies its tracing words, even for an
archive without counted home certificates. The sole scope, task records,
condition queues, parked calls, invocation generations and heap coroutine
census must account for the same distinct children within the frame and
word budgets. Notification, cancellation, retry, nested waits and a mix
of generators and tasks prevent collection.

With exactly two children, one may instead be blocked directly in
`task_join` on its condition-blocked sibling. The parked argument and
scheduler operation must match, including the kind of wait. The sibling
must list exactly that joiner. An already delivered status or a stale
join list prevents collection. This tracing proof does not grant
Counting ownership of the suspended frame.

A fully compiled application can publish a direct yield, condition
wait or supported sibling join for explicit collection in the outermost main. The emitter
calls the optional `coil_wasi_offer_park_v1` only after writing the completed
park record. The runtime checks the current call, site, record size and
kind before copying the words. A wait requires the single integer parameter
as its key. The same generation, scheduler and census checks still apply.
For a fully compiled direct caller chain, the verified depth can also
authorize a parked census at an explicit collection. The driver checks
the parked owners separately and rejects pending cleanup, an invalid
generation or a partial chain. Mixed packages cannot use this authority.

Allocation pressure uses a single-use snapshot at the existing loop poll
in a standalone, fully interpreted MarkSweep program. A bounded direct
chain must account for every frame back to main. An allocation sets
`gc_due`. On the back edge, after all parallel moves have committed and
before starting the header, the interpreter copies registers, homes and
scratch within the runtime snapshot limit. No host argument buffer is in use. The copy
has no borrow into the activation and expires when the poll returns.
Only the threshold branch of `safepoint` may consume it. Explicit collection
and cap enforcement cannot use it. The pressure trace reports the count
returned by the sweep. Entry and return polls have no automatic publication.

A fully compiled WASI package can also poll on a back edge of the
parameterless MarkSweep main. The compiler checks the optional export
`coil_wasi_poll_main_v1` and spills after all phi assignments, only with
`gc_due` set, the outermost stack budget, no previous caller and no
restored park record. All main sites use the same checked spill protocol.
The runner requires an empty direct-call chain and validates the entry,
word count and pressure before calling `coil_native_collect`. It skips
pending drops and heaps over their cap. A compiled poll
trace records an attempt. Only a pressure trace after sweep reports
reclamation. This path relies on allocations that set `gc_due`. An
inline bump alone does not request a poll. Older runners or emitters
retain their existing return poll without the new back-edge publication.

For a direct compiled call chain, the optional `coil_wasi_poll_chain_v1`
helper checks the generation captured at callee entry against the active
caller links. It combines the caller copies and the current back-edge spill
only after validating the chain and the combined word limit. A missing
generation cannot authorize a sole-main poll. The driver can include a
complete set of suspended generator records or directly blocked
waiters under the same condition and sibling-join rules. It checks the same generations and word bounds as for
explicit collection. A notified waiter, a missing owner or a heap edge
that could schedule a coroutine close prevents this pressure sweep.
Pending task releases and other cleanup that could reenter the driver
invalidate the snapshot before cleanup runs.

Mixed packages, unaccounted caller links, recursive re-entry to main, excessive
depth or word count, and missing publications retain everything.
No archive metadata or standalone browser imports change.

Stack coverage also requires a supported register spill and a known OS
stack base. A failed base query retains everything for that thread's
collections. The base used to identify its register buffers must stay
stable across fiber switches. With `COIL_ROOT_PARITY=report`, an incomplete
execution stack reports `source=stack-base`, `registers`, `parked-frames`, `active-generator`
or `wasm` and `retain-all` before taking a dense snapshot.

With `COIL_NO_FIBERS=1`, native MIR can trace a single active interpreter
entry and suspended generators. The active register and scratch buffers
must both belong to the current stack, which can be the driver's deep
stack. At yield, MIR unlinks those buffers and publishes an immutable
copy of the generator's registers, inline homes, scratch and pending send.
The parked box owns the publication until resume or abandonment. The
host visits all suspended generators, including those whose reachability
has yet to be decided. Their words go through the existing conservative
interior lookup and Coil trace. Stale words can keep objects alive longer.

While the root runs, a child may wait directly on a condition, be ready
from direct notification, or be blocked joining a task in one of those
two states. Each must appear once across condition queues, the run
queue and task joiner lists, with a distinct live coroutine and a
driver-owned parked call. At suspension the scheduler receipt binds
the task, wait target and coroutine to a fresh publication generation.
The driver checks the entire set under exclusive
scheduler access. It validates every box and generation under one
registry lock before copying any wait words. Missing, duplicate or
stale records inhibit collection. Generations never wrap.

The scheduler roots coroutines and saved arguments. A blocked waiter
has no wake word. Direct notification checks the original condition and
transfers the receipt to the run queue under exclusive access. The only
new value is a scalar success status. The parked activation stays
immutable. A generic wake with the same status has no such receipt.
Cancellation and dispatch revoke the receipt. Only the driver can
resume a call. It removes the call before the interpreter withdraws
its publication and changes the activation. A later wait publishes a fresh copy even
when its box reuses an address. Abandonment drops the publication.
The counted wait mask alone cannot cover temporary values.

A joiner has no result until the target finishes. Its id must appear
on that target's list and its own block record must name that target.
Cancellation can leave a stale list entry, so the list alone never
authorizes collection. Completion withdraws the blocked receipt.

Parked siblings joining the same successful target can be traced between
wake and dispatch. The managed result belongs to `Task<R>.__value`.
The scheduler keeps the finished coroutine rooted with an empty saved
stack and sends only a scalar status. The driver checks the blocked
relation for each distinct waiter before completion and the ready states
afterwards. No task can dispatch in between. It renews each immutable
activation's generation under the registry lock. The census requires
exactly one finished target and a matching receipt from every parked
child naming that target. Cancellation, unrelated
finished tasks, failed targets and join chains inhibit collection.

Native parked MIR can also trace a sole task stopped in a generator
resume when the generator itself waits directly on a channel condition.
The scheduler owns the task coroutine. The driver owns the task call.
The resume operand names the generator whose continuation owns the
second call. The interpreter checks each complete caller chain and
copies registers, inline homes and scratch into two immutable records.
An external home, an outstanding send or an opaque caller prevents
this paired proof. The inner publication precedes the outer one.

The driver matches both generations and operands to the blocked
condition, the two heap slots and the one close registration. A counted
edge that might schedule a close during sweeping inhibits collection.
A direct condition signal withdraws the blocked receipt. The scheduler
delivers only a scalar success status. The channel stores the value in
its typed buffer before the signal. Neither parked activation can move
during this transition. The driver checks the sole waiter and its two
original generations, then renews both under one lock. Collection now
requires the new receipt, both current generations and the sole ready
queue entry. Cancellation and dispatch revoke the receipt. A new wait
needs two fresh publications. Other wakes, unrelated generators and
deeper waiting-generator chains remain unsupported.

A separate native MIR path covers explicit collection in a running
generator after a yield, including a chain of `yield from` calls. A
running generator has already withdrawn its parked box. Each synchronous
resume without a send lends the identity of its context, target handle,
register vector and scratch vector until that call returns. The collecting
operation lends the last context. Each activation must contain one
fully resident frame with inline homes. The driver matches the ordered
handles, entry points, active contexts and close registrations. Every
buffer must appear exactly once on the collecting stack. The ordinary
stack scan visits these buffers and the Coil snapshot includes the
running generator handles.

An independent suspended generator may coexist with that chain. Every
remaining coroutine must own a parked MIR yield with matching entry,
home view and publication generation. The driver checks all close
registrations and rules out counted edges that could schedule a close.
It then borrows the complete set of parked copies under one lock. Each
suspended handle and its copied words share the active buffers' word
budget. A missing or stale publication rejects the whole collection.

Other live scheduler shapes, mixed execution, debugger frames, external
homes and missing publications inhibit collection. The active generator
path also excludes unaccounted coroutine owners, outstanding sends, automatic
polls and callbacks that lack their own active publication.

Run `scripts/check_parked_trace.sh <stdlib-root>` for native MIR and
`scripts/check_trace_roots.sh <stdlib-root>` to include a WASI caller with a
parked generator, a one-word-short census and a compiled caller with a parked generator. The report counts suspended activations. Only a
complete census and a complete dense root snapshot permit a sweep.

# The counting strategy

The rest of this page is the default strategy: every object counted, and the cycle collector. It
replaced an earlier tracing collector on `feature/native` in coil-lang#2889; the slab and the
checks at the end serve every strategy.

## The count

Every heap object starts with a `GcHeader` (`machine/src/memory/heap.rs`): kind, flags,
generation, the tracing collector's `traced` mark and a 32-bit `count`. The count is the number of
places that own the object:

- heap words the runtime and native code store (fields, elements, captures, enum payloads, a
  coroutine's arguments before it starts, task records, FFI roots, statics);
- frames' words, which the compiler counts with `RcInc` / `RcDec` (`Heap::rc_retain` /
  `Heap::rc_drop` at run time).

`COUNT_IMMORTAL` (the saturated value) marks an object that never dies: interned strings, unit
variants, `()`, the comptime snapshot's objects and statics' constant data. Increments saturate
below it, so a count can stick but never wrap.

An object is freed when its count reaches zero (`machine/src/memory/counting/rc.rs`): its children are
decremented in turn by the same rules (`rc_dec_children`, which reads each word's kind; a scalar
word or a leaf object is skipped), its weak handles clear, and its slot goes back to its size
class. A class with `fn drop()` or a suspended closeable generator is not freed on the spot: it goes
on `rc_due` and the next safepoint runs the `drop` (or the close) and then frees it. In a program
with a `drop`, an op that may let go of a last owner (`MirInst::may_release`: `RcDec`, `RcReuse`, a
store of a reference over the word it replaces, a host native that is neither pure nor a leaf, such
as `vec_clear`) polls right after it, and a body holding one also polls before it returns
(`drop_polls` and `release_poll` in `coil-native`; the MIR interpreter's step loop and `Return`). The
helpers flag a due `drop` in the context's `gc_due` (`note_drops` in `machine/src/native.rs`; owners a
native let go of through `&Heap` and left pending go at that poll, once the counts after the op are
settled), so a replaced element's or a cleared vector's `drop` runs at that op, not at whatever
safepoint comes next (#3209, #3524, #3536). The poll waits past the count bookkeeping right after
the op (`MirInst::defers_release_poll`), so a word a host call returned has its owner first. Those
bodies count as moving arrays and collecting; a strategy's hooks never poll, and a program without
a `drop` polls nowhere.

## Who owns what: the insertion pass

`compiler/src/mir/rc_insert.rs` runs on MIR after the optimizer, so every engine (native, the MIR
interpreter, wasm) runs the same counted bodies. Its module doc is the reference; in short:

- each value that may hold an object is a *root* or an *alias* of one (a cast, the untagging of a
  niche word, a store's destination);
- a parameter is *borrowed*: the caller keeps it alive across the call;
- a call's result is *owned* (a body returns its result owned), a φ is owned, and any other root (an
  allocation, a load, a host call's result) is incremented where it is defined;
- an owned root is decremented after its last use, or on the edge where it dies, and on every way
  out including panics (unwind homes) and `break` / `continue`; a `return` moves it to the caller.
- a tail call leaves the caller nothing to release after it, so it enters a twin of its callee,
  `name$own` (`owning_tail_twins`), that owns its parameters: an argument that dies at the call
  moves in, one that lives on is incremented. The twin keeps no unwind homes, so the engines still
  reuse the frame. Coroutine bodies own their parameters the same way.
- a direct call whose argument dies at the call enters the twin too, when the callee *consumes*
  that parameter (matches it or reads its payload, and allocates an enum or an object): the
  argument moves in instead of living on in the caller until after the call. Runtime entries,
  call folding and indirect calls keep the borrowed body.
- a host call to a *leaf* native (`LEAF` in its `common/src/host.rs` row, `common::HostReach`)
  cannot panic, collect, run code or overwrite or release a reference it can reach: it needs no
  unwind homes for what the frame owns, ends no borrow of a load and splits no inc / dec pair. Any
  other host call is treated as one that may do all of that. The runtime takes no count snapshot of
  a leaf's arguments either (`host_writes_words`): a leaf that appends copies (`vec_extend_range`,
  `vec_fill`) counts them itself (`Heap::rc_count_appended`).

Owned stores (`rc_reuse::take_stored`, after the insertion pass): a push, field store or element
store of a word the frame decrements right after it, with nothing between that reads the word,
hands the container the frame's owner (`owned` on `ArrayPush`, `HeapFieldStore`, `StoreIndex`).
The store counts nothing for the word and the decrement goes. Only a word counted by its type
moves (a heap word or a niche word), which every store counts; the runtime helpers still count
it, so the backend's slow paths release the frame's owner after them. The word's home is cleared
after the store as before, so a store that panics leaves the word to the cleanup pad.

Reuse in place (`compiler/src/mir/rc_reuse.rs`, after the insertion pass): a decrement of an enum
the body matched on, or of an instance whose fields it read, and an enum or object allocation after
it (in its block, or on every way out of it) become `RcReuse` and `AllocAt`. An enum's and an
instance's slots are one layout, so either takes the other's. When the decrement takes the last
owner of a young enum with a payload or a young instance (no `drop`, no weak handle, no pin),
`Heap::rc_take_slot` releases its words and leaves a placeholder in the slot (`Heap::hold_slot`: an
instance of no class with no fields, count one, counted live), and the allocation writes the new
object over it; otherwise it is the plain decrement and the allocation takes a fresh slot. Payload
words or fields incremented on their way out just before the decrement (`moved`) keep the old
object's owner when the slot is kept, so a rebuilt node changes no count of the children it carries
over. A slot kept across an op that may unwind (a call, a panic, an allocation) waits in a frame
home, cleared at its allocation, and the cleanup pad releases the placeholder, so an unwound frame
leaves nothing behind (a body with a tail call keeps no homes and leaks it, as it leaks its other
words). Native code reads the count first: an object someone else still owns loses this owner in
place, and a last owner goes to `coil_native_rc_take`, which reads the typed word by its header
with no slot search. `COIL_RC_REUSE=0` turns the pass off.

The same pass lets an enum allocation take the frame's owner of a payload word the frame
decrements right after it (a call's result built into a node, `Cons(v, f(rest))`): `AllocAt`'s
`owned` mask, with or without a slot. The allocation does not count that word and the decrement
goes, when nothing between the two reads the word or may release the new object.

Elision: numbers are never counted (constants, arithmetic, φs of them, a word a number store
writes, scalar array elements), and an inc / dec pair of one word in a block cancels when nothing
between them can release an object. `hir/early_free.rs` frees whole fresh graphs before MIR
exists, so many objects never reach a count operation at all. A local's free goes right after the
last statement that names it, unless its type may hold a `drop` class or enum, a `Stream`, a
coroutine or a function value: those keep their free at the end of the scope, so a `drop` runs, a
descriptor closes and a generator's `defer`s run where the scope ends.

Host natives follow the same convention: they take borrowed arguments and return owned results.
Runtime stores (`set_field`, `Vec` / `HashMap` natives, the key index, string builders) increment
the word they store and decrement the word they overwrite.

## Why frames are no roots

Every word a frame uses is owned by a count, the frame's own or that of a holder that outlives the
use. So the cycle collector needs nothing from frames: an object a frame names already has an
owner outside the heap in its count. This is what let stack maps, root records, the native
`for_each_frame_root` walk and ambiguous-word pinning go. Native code still compares
`NativeCtx::gc_epoch` around calls that may run code and reloads array views when it moved
(`epoch_mark` / `epoch_check` in `coil-native`).

## Copy-on-write from the count

Value types (structs, `Vec`, `HashMap`, strings) copy on write. A share still sets the header's
`shared` flag, but the count ends its stickiness: a write copies only when the object is marked
shared *and* its count is above one (`Heap::cow_is_shared`). The count alone is not enough: a
`use (mut b)` capture holds a count without sharing a value. Pins (`CowPin`) stay a flag. See [cow-calls.md](cow-calls.md) and [view-classes.md](view-classes.md).

## Identity handles and finalizers

- `gc::Weak` is cleared when its target's last owner goes (the heap's weak list).
- `gc::Root` is a strong handle (one count) until `unroot`.
- `fn drop()` runs when the count reaches zero, or at the end of the owning scope; it runs once
  (`claim_finalizer`).
- `gc::collect()` runs the due drops and then the cycle collector.

At shutdown the driver walks live slots in slab order for every strategy.
It lends the trusted Coil `mem::slab::cycle_drops` shutdown pass up to 64
rows of copied header and registry facts at a time. Coil selects pending
drops and suspended generator closes by row index. The driver builds the
whole queue before invoking user code, then checks claims and runs callbacks.
Slab order is an implementation detail. Independent callbacks have no
language-level ordering guarantee.

## Coroutines and tasks

An unstarted coroutine owns its arguments. Once started, its saved words belong to its frame, so
`rc_dec_children` skips them. Never-started generators and tasks are freed by counts (task records
own a count; the scheduler's released list is drained at safepoints).

## Auto-par and threads

Every thread runs on a heap of its own: a user `thread::spawn`, and since B2.4 each auto-par
loop chunk and call-fork arm (`thread_spawn_shared` is `thread_spawn` with the job marked
speculative). A value crosses between them by pointer, not as a copy
([send-sync.md](send-sync.md), "Thread heaps that share objects"):

- The marking walk (`share_root` in `machine/src/thread.rs`) sets `FLAG_SHARED` and `FLAG_XHEAP`
  on every object the value reaches and stops at one marked before. A marked object is counted
  atomically by every thread, its owner's too, and is never written in place while another
  thread may name it.
- The word carries one owner across; the receiving heap takes it over at its next release point
  (`Heap::rc_owe`).
- The last owner of another heap's object hands it to that heap (`remote_free`), which frees it
  at its next safepoint, so a `drop` runs on the thread that owns the object.
- A job's result is taken over with the job's whole heap when it can be (#2927): once the job is
  done, its young objects are made old and, if no other heap names any of its objects and it
  keeps no weak handles or objects due a `drop`, and its live objects fill at least a quarter of
  its chunks (a small kept result would pin a chunk per size class), its chunks join the joiner's heap
  (`Heap::absorb`, `Slab::absorb`) and the result crosses as `PortableValue::Adopted`. Nothing is
  walked or marked: the result is the joiner's own, counted and freed as any of its objects. A
  heap that took over job heaps hands as many of its empty chunks back to the stock
  (`Slab::give_back_empty_chunks`), so new jobs do not map fresh ones. Otherwise the result is
  shared by the marking walk above.
- A heap whose thread ends while others still name its objects stays alive as an orphan until
  they are gone (`memory/orphans.rs`). `join` copies a shared result into the joiner's heap and
  gives the shared word up (`own_joined_result`), so a kept result does not keep its thread's heap.
- A marked object of a heap's own whose one owner is back on that heap loses `FLAG_XHEAP` on its
  next write (`Heap::cow_reclaim`) and is written in place again.

A fork's body only reads what it is handed, so its arguments and the spawner's statics are taken
as they came, with no copy of their top (`SpawnArg::Read`). Native code of a program that starts
a thread or forks (`Plan::shares` in `coil-native`) tests the header's `FLAG_XHEAP` in every
inline count op and sends a marked object to the runtime; a program that does neither emits the
plain header update.

The steal epoch, in which a fork's jobs shared the spawner's heap, is gone (B3.1). Debug and
`rc-check` builds check that a job writes no object another thread's heap owns
([shared-heap-guard.md](shared-heap-guard.md)).

## Cycles

A write to a shared value copies it, so only an identity object can close a cycle: a `shared` or
`drop` class whose type graph reaches back to itself, or one holding a function or a coroutine. The
compiler registers those classes (`Heap::register_cyclic_type`).

Counting uses synchronous trial deletion (Bacon and Rajan). At a safepoint
the runtime reads live instance types and atomic counts in batches of up
to 256. `mem::slab::cycle_seeds` checks the compiler's cyclic type bitmap
and selects mortal, nonzero candidates in slab order. The runtime lends the word storage for each
object to `mem::slab::owned_slots`. Coil reads class rows and packed kinds,
checks discriminants against tag masks and walks array lanes, closure
captures and saved generator words. The result preserves the slot order
and distinguishes precise pointers from ambiguous words. The runtime
validates each reference and reads only the initialized homes of suspended
frames. Debug builds compare these edges to the independent slot visitor.

The runtime gives the strategy a row per candidate
and one child index per counted word, including repeated edges. Rows hold
the trial count, a half-open edge range and a live flag. The runtime
seeds explicit roots, objects that cannot be freed, and the depth limit's
frontier. A root outside the table can still keep a candidate child alive.

A selected class with Counting's capabilities may supply
`#[no_alloc] pub static fn cycle_keep(int owners, int incoming) -> bool`.
See [FanIn](../../examples/collector/policy.coil) and its
[entry point](../../examples/collector/main.coil). The usual defining-module
memory grant still applies. The compiler folds literal class settings and
checks the installed MIR for an acyclic scalar computation. It refuses
raw loads, stores, host services and calls other than wrapping arithmetic.
This is a retention policy for Counting. It cannot change ownership
lowering, run finalizers, force reclamation or request a tracing pass.

When the optional predicate is present, `mem::slab::cycle_incoming`
initializes a counter per candidate in the borrowed mark queue and counts
every edge, including duplicates. The host supplies the exact edge length
because a depth-first walk may emit the last row's edges before other
rows. For each row the predicate sees its original strong count and
incoming count. True seeds liveness. False preserves all existing seeds.
There are no addresses, heap contexts or writable metadata in this call.
The stock entry returns the reserved word -1 for a (0, 0) probe. A user
predicate returns a boolean even for that input. Both stock programs and
older archives without the entries skip the prepass. Scratch allocation
and lifetime stay with the host. Coil initializes and reuses the same
linear queue for propagation, with no second edge list or per-node allocation.

Counting can additionally run a strategy-authored depth-first walk.
See [LongCycles](../../examples/graph_collector/policy.coil) and its
[driver](../../examples/graph_collector/main.coil). The compiler applies
the same acyclic scalar restrictions to
`#[no_alloc] pub static fn cycle_walk(int previous, int reply) -> int`.
Starting with (0, 0), each call returns zero to stop or a command. The
next call sees that command verbatim and the cursor's scalar reply.
Only the low three command bits reach the trusted `mem::slab::cycle_cursor`.
The other bits are private strategy state.

| Low bits | Cursor operation |
| --- | --- |
| 1 | Next unseen start at depth zero, otherwise next outgoing target. Reply 0 for unseen, positive active depth, -1 finished, -2 exhausted. |
| 2 | Enter the selected unseen vertex. Reply with the new one-based depth. |
| 3 | Leave the top vertex, pruning any remaining edges. Reply with the new depth. |
| 4 | Add the selected vertex to the live seeds. Reply with the current depth. |
| 5 | Roots at depth zero selects the next unseen seed. Reply 0 for a selection or -2 when exhausted. |

Only a successful Next or Roots leaves a selection. Every Enter consumes one
unseen vertex, so the stack fits in two words per candidate (index and
edge cursor). Once the last root has been resolved, the host releases the address index
and child buffer. The drained discovery stack becomes one flat word buffer.
Its first V words serve as incoming counts, then zeroed depth labels, then
the propagation queue. An active walk alone reserves another 2V words in
the same buffer. The trusted cursor initializes both words on every push
before publishing the depth. No stack frame is read before that push.
No scratch pointers survive a collection or cross a finalizer callback.
The cursor derives all indices from validated rows and edges. User code
cannot rewrite a label, cursor, count or existing mark. A full walk needs
at most V + E successful advances, V + 1 exhausted advances, V pops and
V + E selections acted on. The host enforces that bound (4V + 2E + 1)
even for a policy that repeatedly asks for the end of a list. A protocol
error (private reply -3) or budget exhaustion retains the whole batch.
The stock first command is zero and older archives omit the entry, so
neither path allocates a traversal stack. A new snapshot after callbacks
starts a fresh walk.

### Closed live sets

A first command of exactly 5 selects classification for this snapshot.
Other walks continue to add retention seeds before the usual Counting
pass. Only a classifier can issue Roots. See [RootDfs](../../examples/closed_collector/policy.coil)
and its [driver](../../examples/closed_collector/main.coil). The driver
keeps one ring reachable through a live owner and discards two others.

Before classification the trusted incoming pass counts every internal
edge, including repeats. The host adds every row whose strong count
differs from that total to the required seeds. This includes outside
owners. Explicit roots, depth frontiers, protected objects and predicate
marks remain required. Roots shares the start cursor with Next and skips
unseeded rows without visiting them. A skipped row may be reached later
through an outgoing edge. The strategy follows Next from entered rows,
finishes vertices with Leave and submits the set of finished vertices
by returning zero.

The host rejects a proposal with an open frame, an omitted seed or an
edge from the proposed live set to its complement. Rejection retains the
whole batch. The closure check proves by induction that every descendant
of every required seed is live. A valid proposal may retain additional
closed components. It replaces queue propagation for this snapshot only.
The check takes linear time and borrows the depth labels. No host address
or mutable metadata is passed to the strategy. Counting ownership,
safepoints, callbacks and physical reclamation are unchanged.

### Default propagation

`mem::slab::cycle_pass` subtracts each internal edge. A remaining positive
count means an outside owner. The hook traces from these owners and the
seeded rows using a queue bounded by the candidate count. The live walk
has no depth cutoff. An unmarked row is garbage. The pass uses scratch
space linear in candidates and counted edges. No object header changes.

The stock pass uses the folded Coil release key for registered, unclaimed
drops. The host independently validates each disposition and carries the
selected addresses through sorting. It resolves callback entries for that
subset and keeps zero actions for other garbage. Boolean classifiers omit
the disposition and use the same folded key plus suspended-frame facts.
`mem::slab::cycle_drops` compacts pending actions in address order.
Outside the Linux AOT path below, `mem::slab::cleanup_step`
directs a batch through retain, enter callback scope, invoke, leave
scope and release. A separate cursor for each invocation lets callbacks
release more objects. The driver invokes Coil drops and generator closes
through the current execution engine. It takes
a fresh snapshot after user code runs so a resurrected cycle survives.
If more actions are due on this second pass, Coil defers reclamation
until the next collection. Otherwise `mem::slab::release_edges` selects
every outgoing count to return before any dead slot is destroyed.
`mem::slab::release_action` selects keep, release or defer for zero-count
work. For bit zero, the machine build folds the private Coil adapter
`memory/counting/release_pending.coil` over registration and claim
facts and verifies all four inputs against the existing flag contract.
Each release matches the resulting pair against current heap facts
before calling the original program hook or its bootstrap equivalent.
No program entry or archive data is added.
`mem::slab::cleanup_due` checks the pending queue before adding
a deferred callback, preserving first-in order across temporary retains.
At Counting scope exit the host validates the root count and follows
single-owner edges breadth first. The private Coil rule `scope_candidate.coil`
selects registered, unclaimed callbacks from those visits. Skipping a parent
leaves the walk intact. Each callback still needs a fresh claim at invocation.
`mem::slab::cleanup_due` checks deferred entries against
the parent-first scope batch. An object in both gets its turn in the
scope batch only. Other deferred entries keep their relative order.
This check finishes before any callback can collect. Storing a new
owner during a callback keeps the object alive, and releasing that
owner later cannot run an already claimed finalizer again.
The runtime applies atomic decrements, clears weak handles and
destroys typed payloads. Coil links the recycled
slots into nursery (`free_young`) or old-space (`free`) lists. Heaps
without program hooks use the build-time Coil entries. Debug builds compare trial deletion
and live propagation with the reference pass row by row.

Counting uses explicit roots and frame ownership information.
`mem::slab::root_slots` selects static slots and in-flight FFI arguments,
skipping scalars and nulls. The runtime validates heap membership and
supplies scheduler, library and engine roots from its own data structures.

### Linux AOT lifetime driver

The compiler and runtime use the same output triple check for
`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`,
`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.
Both sides use 64-bit words and the
target C calling convention for the synchronous cleanup callback.
This check is independent of the byte and page provider selection.
Run `scripts/check_aot_lifetime.sh TRIPLE COIL STDLIB_ROOT [RUNNER]`
with a matching musl link kit or the target’s own GNU CLI to check that a
packaged program does not collect what a parked task or generator holds.

Cranelift allocates the registers and lays out the explicit stack slots.
The backend uses `stack_addr` for the home array in `push_record`,
`wait_record` and `note_gen_frame`. The offsets within that array are
Coil home indices. No target-specific register list or stack-pointer
offset enters the lifetime driver. Cranelift's user stack maps describe
references marked live across a safepoint. Coil does not emit those maps
here. A call's liveness alone cannot establish a parked task's ownership
or show that a generator's stop generation is still valid.

For packaged programs the runtime links the private Coil unit
`machine/src/lifetime.coil`. It can borrow addresses synchronously.
No user module or strategy can replace its entries. A JIT or interpreter
in the same build keeps its original path.

* The native compiler adds an active tag to linked call records in
  executables without exports. After the usual next and site words
  come a zero-initialized home array's address and a 64-bit mask.
  `exact_counted_homes` intersects the cleanup pad's counted slots with
  slots written exclusively with typed heap or niche words and clears.
  A return unlinks the record before the frame disappears. Coil follows
  this chain and reads only selected homes. The low site bits still
  identify the call for backtraces. Unmapped owners remain protected
  by their counts. This is supplementary evidence for Counting. It
  does not replace MarkSweep's conservative native stack scan.
* The existing condition-wait proof checks the direct task or its
  single helper against SSA values and stack bounds. For native fibers,
  `wait_access` reads scalar scheduler facts to decide whether a started,
  unshielded child can publish or lend its condition wait as pinned roots.
  A pending wake or cancellation prevents publication. A stale generation
  rejects capture and terminal retirement. Waking or cancelling withdraws
  the loan before reuse. Only after main panics can a single successful
  notification authorize a fresh check of the stopped activation. The
  receipt alone never supplies roots. Rust checks the live context, stack
  depth, private counts, finalized leaves and external aliases before
  consuming the child.
* A yielded generator lends counted edges to its coroutine so
  an unreachable cycle can still be closed. Coil's `generator_view`
  checks the started and suspended state, matching live generation,
  and map shape for both edge enumeration and cycle close. An empty
  map is valid only with a zero mask. Missing or inconsistent evidence
  keeps the coroutine out of cycle reclamation. Rust supplies the live
  continuation and revokes its generation before resume or close.
* Coil captures contiguous Value spans including static kinds, running
  generators, task arguments and temporary callback owners. Rust still
  supplies context heads, task and library handles, the pending queue,
  heap membership checks and snapshot-local ids. `COIL_ROOT_PARITY=report`
  reports active and blocked words and checks the selected homes against
  a separate Rust walk.
* For each scope or zero-count callback, `pending_cleanup` in Coil
  reads fresh kind, type, claim, registration, started and suspended
  facts. A preceding callback can claim a later child. Only a registered,
  tagged and unclaimed instance or enum gets a drop. Only a zero-count
  turn can close a started, suspended generator, even without a user
  defer. Shutdown uses its own closeable flag. Rust still forms the
  candidate batches, resolves live slots and holds the registered PC.
  Cycles and shutdown keep their precomputed callback lists.
* `drive_cleanup` orders retains, scope entry, calls, scope exit and
  releases. Each invocation has its own cursor. Shutdown runs its
  precomputed calls without extra owners. A failed scope callback
  stops calls and still releases the full batch. `claim_drop` tests
  and sets the live header's once bit before invocation, including
  explicit drop. Shared untagged enum variants keep their special
  explicit-drop behavior. The host resolves the registered PC,
  executes calls and closes, handles panics, and delegates decrements
  and physical release to the existing heap. Counting takes a new
  snapshot before reclaiming cycles after callbacks.

### Root snapshots

A root snapshot (`machine/src/roots.rs`) separates capturing the roots
from enumerating them. The host reads every source `for_each_root` reads
(the engine's running generators and waiting tasks' arguments, statics,
scheduled task coroutines, loaded libraries, in-flight FFI arguments and
objects a cleanup batch holds across its callbacks, objects waiting for
their `drop`) at one stopped safepoint. It resolves each non-null candidate to
an opaque id, a dense index into its own table of live objects, or -1
for a word that names no object of this heap. Scalar statics always get
-1, even when their bits match a live address. A record holds the source,
a detail byte (a static's word kind, a host root's kind) and the id.
Only opaque ids reach `root_set`. The snapshot holds at most 2^20 records
(`COIL_ROOT_SNAPSHOT_MAX` for tests); past that it is incomplete.

`mem::slab::root_set` classifies each record (a scalar static is no root;
a pointer static and a task coroutine are precise; a library and an FFI
argument are pinned; the rest ambiguous), skips unresolved ids and
returns each root once in first-seen order with its merged kind bits. An
incomplete snapshot returns -2 and Counting keeps every object; an
unknown source or kind returns -1, which the host treats the same way.
The host requires every assigned id exactly once in dense first-seen
order, with a nonzero kind mask matching the mask table. The trusted
entry is compiled into the runtime at
build time only (`common::BOOTSTRAP_HOOKS`, Cranelift or wasm32 object),
so no strategy overrides it, no program carries or compiles it and the
archive format is unchanged.

The snapshot drives Counting's cycle collector. Each of its passes
captures a snapshot (`roots::cycle_roots`), enumerates it and hands the
objects behind the returned ids to `Heap::cycle_garbage` as its roots.
An incomplete snapshot keeps every object: the pass finds no garbage and
the collection ends, so no cycle is ever freed on a partial root set (the
next collection tries again). A protocol error is a runtime bug: it panics
in a debug build and whenever parity is checked; a release build without
the check keeps every object the same way. MarkSweep uses the same validated
snapshot for explicit roots. It passes their canonical addresses to
`discover_roots` alongside the separate conservative word buffer.
An incomplete snapshot retains everything and rearms the collection
threshold without tracing, sweeping or running sweep callbacks.

`for_each_root` is the oracle. With parity checking on, the collector's
snapshot set and the oracle's set are compared as ids with kind bits at
the same safepoint, and a difference panics; the oracle is walked only
then. Debug builds compare by default; `COIL_ROOT_PARITY=1` compares in a
release build, `=report` also prints a line per collection with the
records per source and where the collector took its roots from
(`source=snapshot` for both collectors), and `=0`
turns it off. `tests/root_snapshot_cli.rs` runs
`tests/mem/root_snapshot.coil` on native code, the MIR interpreter, a code
image and under `MarkSweep`, and with a one-record limit, and
`tests/mem/cycle_roots.coil` (a ring a waiting task's generator holds
survives; lost rings go) with no record allowed, where no ring's drops
run. Frames stay out of the snapshot: under Counting they own counts, and
MarkSweep's conservative words go through `stack_words` and
`discover_roots` as before.

MarkSweep additionally scans registers and stacks. Rust spills registers,
locates stack bounds and holds suspended fibers still while the native
`mem::slab::stack_words` hook copies complete aligned words outside the
runtime's own address range. The host appends register snapshots and
registered word buffers. Without a program hook the Cranelift bootstrap
entry performs the same scan. If it cannot account for every stack, including on WASI, MarkSweep skips collection.
These operations require cooperation from the execution engine and OS.
A foreign calling convention alone cannot guarantee a stable snapshot.

A generator suspended at a `yield` holds words on its own stack. Before each yield the body names
its frame's homes and a mask of the ones that own a count (`MirFunc::counted_homes`: the homes its
cleanup pad loads and releases) in `NativeCtx::gen_homes` / `gen_mask`; `coil_native_yield` hands
them to the resumer, which keeps them on the coroutine (`ObjCoroutine::frame`) until the next
resume or close. The collector reads those words as the generator's children. A garbage cycle
through such a generator is not freed directly: the generator is closed, as a `drop` is run,
which releases its frame's words, and the counts free the rest. A frame with a counted home past
the 64th names nothing, and its generator stays live with what it reaches.

It runs from a safepoint when the live bytes pass a threshold (`Heap::cycles_due`, "Collection
threshold" below), and on `gc::collect`. A program with no cyclic class pays nothing.

### Collection threshold

After either collector runs (the cycle pass here, the tracing collector's mark and sweep), the
next one waits until the live bytes pass a threshold: the live bytes times the growth factor (the
`growth_factor` option, at least two; 2 by default), saturating at the largest word, at least the
floor (the `gc_threshold` option; 1 MiB by default), at most the heap's byte cap, so a cap below
the floor wins. `mem::slab::next_threshold` computes it in Coil from five scalar words and the live
bytes (`Heap::next_threshold`, called by `Heap::cycles_ran`). It is a build-time-only entry
(`common::BOOTSTRAP_HOOKS`): the runtime runs it from the object `machine/build.rs` compiles, never
from a program's strategy table, so no program or archive carries it and a user strategy cannot
override it. The words are unsigned host `usize`s; Coil's comparisons are signed, so the hook
compares words of different signs the other way round and multiplies by 32-bit halves to detect
the overflow. Rust keeps the starting threshold (`set_memory_options`, `set_byte_cap`), the one
compare each safepoint makes against it (`Heap::cycles_due`), safepoint scheduling, the hard cap
(`over_cap`), and the `rc-check` build's fixed retrace step. The parity tests hold the hook to the
Rust formula it replaced (`machine/src/memory/heap.rs`, `the_coil_threshold_*`; both collectors
through `machine/src/collect.rs`).

## The allocator

The first heap can exist before a program is loaded. `machine/build.rs`
compiles the embedded `mem/slab.coil` using the host compiler.
`machine/bootstrap_native.rs` lowers restricted MIR directly to a
Cranelift object for x86-64 and AArch64. `machine/bootstrap_wasm.rs`
uses the WebAssembly encoder to produce a relocatable wasm32 object.
Both expose the same hook symbols. The compiler runs before the heap
exists, so this path needs neither a runtime JIT nor a loaded archive.
The runtime uses these entries for bootstrap and for individual entries
missing from an older program. The build fails if a required body is
absent or uses unsupported instructions. Both this code and the embedded
interpreter share the raw memory and page service interface.

`machine/src/memory/slab/mod.rs` holds the host-side records for 64 KiB chunks per `(slot size, align)` class, free lists per class,
and a 4096-entry recent-chunk cache for address lookups (`find_object_by_addr`). Most objects are
bump-allocated in *young* chunks (instances, payload enums, tuples, arrays, closures); native code
allocates and frees there inline (`memory/inline.rs` describes the layout native code reads). A
freed young slot goes on its class's intrusive free list. `promote_young` (`memory/nursery.rs`)
moves the young chunks to the old space where nothing may allocate young (the frozen arena of
`thread::Shared`). The name is historical: nothing is collected young.

A young class's chunks in use and its spare chunks are lists linked through the chunk table's
records, headed in the class's cursor (`Bump::used`, `Bump::spare`). When a class's chunk and freed
slots are spent, the runtime calls the slab's `refill`, written in Coil (`mem/slab.coil`, compiled
as the strategy entry `coil_strategy_refill`): it moves the next spare chunk to the used list and
points the cursor at it. With none spare the runtime adds one first. Compile-time evaluation
and WASI can interpret the reserved Coil body. If an entry is missing, the runtime uses
the build-time version of that body.

A dropped heap (a finished job's, or an orphan once it is reaped) gives its chunks and its chunk
directory's levels back to a bounded process-wide stock (256 chunks and
32 levels, set by `mem::slab::stock_limits`), which the next heap takes from before it maps new ones. A heap that took job heaps
over gives its empty chunks to the same stock (a retired chunk leaves its table's directories and
slot walk for good). A job's heap lives only as
long as the job, and an unmap stops every thread to flush its TLB.

Chunks stay mapped. Freed slots are reused. `mem::slab::release_due` checks current
and previous resident and live sizes. Once the slab's resident bytes run more than
`RELEASE_SLACK` (32 MiB) past twice the live bytes, `Heap::release_chunks_if_due` gives the pages
of every empty chunk back to the OS (`Slab::release_empty_chunks`, `madvise(MADV_DONTNEED)`, unix
only). It runs after a release or an early free of at least 4096 objects and after a cycle pass,
and only once the heap moved by the slack since the last one, so a steady program never rescans.
A chunk is empty when its free slots (free lists, a nursery class's freed slots and the rest of
its bump chunk) are all of its slots. A released chunk reads as zeros, so its headers are
poisoned, and it is carved again before a new chunk is mapped.

A free never looks its chunk up: `Heap::dealloc` takes the slot's class from the object's kind
(`Layout::new::<GcData<T>>()`, the class every allocation path takes a slot of) and pushes the slot
on that class's list (`Slab::free_in_class`). Small 8-aligned classes find their list through a
direct index (`Slab::small`), on alloc too. The release scan's per-slot chunk lookup reuses the
last chunk it found, since a free list runs through a few chunks in order. A nursery class's
freed slots form a list linked through the slots, in the order they were freed, so walking it
misses the cache on most slots after scattered frees: the scan walks each such list once,
keeping each slot and its chunk, and takes the slots of the chunks that go off the list by
rewriting only the links next to them (#3291).

Releasing an array frees its leaf elements in place (`rc_release_elements`) instead of queuing
one worklist entry per element, so a large array of plain objects frees without a transient
buffer the size of the array. A string at count zero that no weak handle names and the intern
table never took is freed in one test (`rc_free_plain_string`), there and in `rc_release`: no
leaf, releasable or weak-list checks of the general path. A pointer-word array's young inline
strings at count one free with one header-word test (kind, nursery bit, no weak handle, count)
and one tag test (`rc_free_young_string`), the same tests native code makes.

Strings are young too (`ObjString::NURSERY`; an interned one is old, `intern_ref`), in a size
class fixed for every heap (`make_inline_classes`). Native code's inline decrement that takes a
typed word's last owner calls the module's generated `coil_rc_last`, which frees a string in place when the heap's free gate (`Heap::free_gate`: inline
allocation open, counts kept and freeing, no host-side zero pending) is open: a young inline
string, or a view of a shared buffer some other string still holds (its decrement of the
buffer's count does not reach zero), has its header poisoned, leaves `alloc_bytes` and
`live_count`, and goes on the string class's nursery free list, which the runtime's young
allocation pops (`StringFree`, `machine::native::string_free`, probed from real strings and
covered by `layout_fingerprint`). Anything else, and a view that held its buffer's last
reference (the decrement is undone), calls the runtime with flag 3 (`coil_native_rc`), which takes
the word as a slot start without a slot search. Nursery classes find their cursor through a direct
index (`Slab::young_small`), as old ones do.

The host natives `gc_region_enter` / `gc_region_exit` (ids 177/178) enter and leave a region on the
interpreter (see "Regions" above).

### Heap buffers

Arrays and map cells use [Coil vector storage](vector-runtime.md).
Enum spills and owned strings use `RawBuf<T>` in
`machine/src/memory/rawbuf.rs`. Shared string blocks use the same allocator.
Native array access uses the explicit three-word descriptor offsets.
The word immediately before the data keeps the allocating pool alive, so a
receiver can grow or release a buffer even after its original driver exits.

The built-in strategies share `mem::slab::alloc_bytes`, `realloc_bytes` and
`free_bytes`. An embedding can provide
[host allocation, resize and free callbacks](embedding.md#supplying-byte-storage-from-c)
for these hooks. Otherwise the driver supplies a private, locked slab for requests up to
32 KiB including the owner word. If only the owner word takes a request
past that limit, the pool can keep one 32,776-byte mapping for
reuse. The next borrower receives zeroed storage. Larger payloads and
embeddings with a custom chunk allocator still get dedicated mappings
for requests above the slab limit.
A resize within one small size class keeps the address. Other resizes copy
the common prefix and release the old storage only after allocation succeeds.
Unbound buffers use Coil's linked system byte operations when available.
They bypass provider selection so layout probes cannot preempt a later
embedding registration. Alignments above eight bytes and unbound buffers
on other builds use the Rust global allocator. The owner word and padded
alignment determine the release path even after another strategy binds.
Runtime scratch space and the string intern table remain separate.

## Checks

- **rc-check build** (`coil-test` built with `--features rc-check`, CI's opt-in `harness rc-check` cell
  (label `ci:extended`, or nightly), `--cell rc-check`): the program's collector runs at every
  safepoint, and `Heap::rc_check` verifies that no pointer word names a freed slot and that each
  counted object's count is at least the number of heap words that own it: before each cycle
  collection, after each tracing sweep and at each region's exit. A failure names the object and its
  holders. The `rc-check-gc` and `rc-check-arena` cells run the corpus under those strategies (the
  tracing collector after every 64 KiB allocated there).
- **`COIL_RC_LEAKS=1`**: at exit the heap prints what is still allocated that no static reaches
  (`coil rc-leaks: N objects, B bytes (kinds)`; under another strategy than `Counting` the line names
  it, `coil rc-leaks (gc): …`, and only counted objects can be left); `tests/rc_leaks_cli.rs`.
- **`coil debug`**: `info memory` shows the strategy, the live objects by kind and by what frees
  them, the collections run and the regions open ([debugger.md](debugger.md)).
- Debug builds and `COIL_MIR_VERIFY=1` check the count ops like any other MIR op.
- The `memory-arena` and `memory-gc` cells of opt-in CI run every corpus under those strategies; a
  file about counting says why it is left out on its `// @skip memory-arena|memory-gc <why>` line.

## Known gaps

- A cycle through a suspended generator whose frame has a counted home past the 64th leaks.
- A frame that unwinds through a panic past code without unwind homes, and a coroutine abandoned
  before it finishes, can leave objects to the leak report.
- Under `Arena`, a resource held by an uncounted object drops at its heap's end, not at its
  owner's scope end.
- Under `MarkSweep`, a resource in a cycle through traced objects stays until its heap ends (the
  collector never frees a counted object nor what it holds), and a weak handle clears only when a
  collection frees its target.

# Ownership transitions and barriers

## Compatibility gate

Keep the existing archive, strategy selection and counting conventions. A
strategy requesting independent liveness needs a versioned capability
agreement between compiler, archive reader and every execution engine.
Until that agreement covers all operations below, no strategy can opt out
of Rust's lifetime checks. A partial event stream never authorizes reuse,
changes a root set or suppresses a destructor. Reject an unsupported
capability before running a body. Existing strategies keep their present
lowerings and Rust fallback.

## Contract

An owner is one initialized reference lane in a frame, root or container.
An event identifies the owning location and the lane representation.
Object identity comes from a runtime-validated heap and allocation
generation. A reusable address alone is insufficient.

* Acquire a fresh owner before exposing a copy. A borrow ends by the
  owner's last use. A move transfers an initialized owner and invalidates
  its source as one transition. Phi transfers are parallel on the selected
  incoming edge, including duplicates. A false guard does nothing even if
  the bits resemble an address. Preserve niche tags in transit.
* For a store, validate the holder, lane and incoming value, reserve any
  bookkeeping, and run a pre-write barrier with the old edge still
  visible. Acquire the incoming owner or transfer it, publish the write,
  record the new edge and then release the old owner. A self-store and
  two equal edges retain the same multiplicity. A failed store leaves
  ownership unchanged. No safepoint between reservation and commit.
  Bulk, indexed and copy-on-write operations owe the same sequence per
  initialized lane. Do not equate an allocation poll with a store barrier.
* Calls declare borrowed and transferred parameters and owned result
  lanes. Tail calls transfer before discarding the frame. Unwind,
  cancellation and abandoned coroutine frames release initialized owners
  once. Parking transfers the live map to the continuation and resuming
  consumes it. Host roots, FFI callbacks, finalizer resurrection and
  foreign heap publication require explicit entry and exit transitions.
  Rust validates remote identities and performs atomic handoff.
* Only complete root snapshots at a safepoint can inform tracing. Rust
  accepts the root set and validates immutable layout plans, pending
  resources, weak clearing and generation before consumption. Finish
  disposal before slot reuse. Raw mappings and atomics stay in Rust.

## Initial boundary

The first axis is the **explicit frame acquire and release** still present
in final MIR. Decode RcInc and RcDec into one typed transition in the
verifier and the two executors. The guard selects execution before any
heap effect. Unguarded proven heap words may use the selected native
inline hooks. Ambiguous words and guarded words stay on the checked
runtime path. The interpreter uses that path for both. The result remains
a unit token. Keep fused allocation counts and copy-on-write transfers
under their existing proofs.

This axis does not recover elided events, instrument stores, model
RcReuse or provide a custom ownership callback. A future complete stream
must originate before count cancellation and fusion, with verification
after each rewrite, archive round trips and engine parity including wasm.
Keep that work behind a separate design review and draft gate.

## Three-word tuple replacement

Both engines already route a managed wide LaneStore through
coil_native_lane_store_wide. The first store boundary covers only an
existing three-word element with a nonzero static pointer mask that
matches the array. The array and every non-null edge must be live local
Counting objects. Neither a scalar lane nor the low tag of a niche value
creates an extra owner. Ignore identical lanes, preserve the full stored
bits, and keep one owner per duplicate occurrence.

Prepare the old and new edges while the old tuple is visible. Reserve
pending releases before acquiring any new owner. Acquire all changed
incoming owners, publish the whole tuple and mark the array for rescanning
in set_lanes, then return displaced owners to the existing pending queue
in lane order. This prevents a permutation from briefly dropping a
carried object to zero. The frame keeps its inputs throughout. The
transition cannot suspend, invoke user code or authorize freeing a slot.

A failed bounds check has no effects. If the heap cannot prove local
eligibility, defer the entire operation to its existing implementation
before taking an owner. Keep boxed, two-word, scalar-only, foreign,
traced and other widths on their existing paths. There is no wire or
strategy ABI change. The barrier is internal to the host. Independent
ownership still needs durable identities, a verified policy interface
and coverage of all other store and lifetime operations above.

## Indexed owning words

Native helper calls, interpreted MIR and emitted Wasm share
`coil_native_store_index`. Direct native array views can count inline
and do not enter this helper.
For an existing word-backed pointer slot, the array owns the old edge
and the caller keeps the incoming edge live through the call. Counting
with reclamation enabled checks the array and both owners for local slab
membership, live counts with increment headroom, and absence of shared
or traced state. Unsupported cases take the existing store path before
any count changes.

The same Coil table as a two-word tagged store chooses whether to carry
the owner or acquire and retire. Compare identities without the niche
bit, but publish the exact new word. Reserve a pending slot for a last
release before acquiring. The checked word write cannot grow or convert
the array. A declined write reverses the acquisition. A successful write
retires only the displaced edge, leaving other aliases counted.

## Repeated fills in word storage

A counted loop that pushes one invariant word can become a single
`vec_fill` call. Native, MIR and Wasm use the same host operation. For
a nonempty fill, check for ordinary Counting, a local live word-backed
pointer vector, and a distinct local live incoming object. Check the
length sum for overflow and the entire increment against the saturation
boundary before changing either object.

Each new slot starts empty. The Coil transfer table selects acquisition
once for this run, even when the prefix already ends in the same object.
If the suffix does not fit, reserve its space in the existing word
buffer before acquiring the owners. This is the last fallible step.
The byte allocator may relocate the buffer, preserving the initialized
prefix and its owners. Its byte hooks have no managed heap callbacks or
safepoints. A refused reservation leaves the old allocation, capacity,
length, reference flag and counts intact.

After reservation, add the multiplicity in one local count update and
resize without allocation, conversion or a callback. The copied values
keep the original niche bits. The final length publishes the initialized
suffix and no existing edge is displaced. Skip the usual appended-edge
scan and keep the host's capacity accounting after publication.

A refused preparation returns to the original fill, including its normal
allocation and failure handling. Representation changes need a separate
conversion contract. Copying a range would also need validated source
lifetimes and headroom for each distinct owner.

## Fresh variants in boxed lane stores

A two-word lane store can target an existing vector of boxed values
after a generic read. A unit variant uses its shared address. Other
variants and tuples supply unallocated construction data. The only
freshness proof is allocation of that data inside the transition.
An existing pointer or a zero reference count cannot provide that proof.

The supported destination is an existing local Counting pointer slot.
Both the old and incoming variants must have one typed payload, no
finalizer key and either a scalar or a live local pointer with count
headroom. The caller keeps the incoming payload alive. Shared or immortal
values, unit payloads, tuples, unknown kinds, wide stores and changes of
backing stay on their existing paths. Pushes and whole-vector boxing
still use the ordinary allocator.

Keep the tag, word and kind together until the store chooses its path.
A borrowed constant can fail the incoming owner check before the old
box is inspected. Reuse a checked child only for identical pointer words.
Reserve pending release and rollback worklist space before allocation.
The fresh box takes one edge to the validated child without another slot
walk or an intervening poll. The Coil transfer table selects actions for
the distinct old and fresh identities, even if both contain the same
child. Acquire the new outer owner before publishing the word and retire
the old one only on success. If the write declines, reverse the outer
acquisition and dispose of the unpublished box through the ordinary
release worklist. This returns its child edge without draining unrelated
pending work. Only a refusal before allocation can use the legacy boxer.

# Archive version history

The current archive version is `ARCHIVE_MAJOR.ARCHIVE_MINOR` in
[`common/src/archive.rs`](../../common/src/archive.rs). Bump the minor there for an
additive change; any other change to the format bumps the major and resets the
minor. A runtime loads an archive of its own major and a minor it knows, and no
other: there are no legacy decoders. The format of the MIR section has a version of
its own, `FORMAT` in `compiler/src/mir/archive.rs` (35 today; a reader takes
35 only and refuses any other).

## Major 11

Minor 2 adds host native 304, `coro_refuse` (#3740): the panic of a resume
that a generator run in the body that reads it cannot answer.

Minor 1 adds host native 303, `mem_cyclic` (`mem::raw::cyclic()`, #3728),
and `HOLDS_CYCLIC_TYPE_FLAG` on the type ids `gc_register_finalizer` takes:
a class whose fields can reach one that closes a reference cycle. The cycle
collector looks into every class of an archive without it.

Minor 0 adds `externs` and `strategy_hooks` to the archive's record: the
library and symbol of each C function the program declares, and the hooks
its own memory strategy brings, with which `coil run` runs the archive on
the runtime written in Coil.

## Major 10

Minor 0 adds `host_code` to the archive's record: the code of a program
with `extern fn`s and of its runtime, which `coil_runtime_load` maps
([embedding.md](embedding.md), phase 4).

## Major 9

Minor 3 adds the MIR instruction `Select` (tag 70, MIR section format
35): `then` when a `bool` holds, else `els`, one `int`, `float` or
`bool` word. `form_selects` makes it of a small value-picking diamond.
A reader refuses format 34.

Minor 2 adds the yield area ops to the MIR section (`FORMAT` 34):
`YieldWord` (tag 68) and `ResumeWord` (tag 69), with which a local
generator yields a tuple as its words.

Minor 1 adds host native 302, `task_next_frame` (`task::next_frame()`,
#3516).

Minor 0 combines the memory branch with the Coil format renderer from
main. Rebuild archives from both 8.x lineages. They used 8.60 for
different layouts and section 32 for incompatible MIR bodies. In
particular, the memory branch retained instruction 23 and added region
allocations, while main removed instruction 23 without those allocations.

The combined MIR section uses format 33, includes region allocations
and reserves tag 23. The host table keeps main’s entire prefix through
`string_concat` at 269. The memory natives follow at 270 through 301.
Numbers in the memory branch history below refer to its pre-merge builds.

## Major 8

Major 8 minor 0 drops what no engine reads or makes any more. It is the one
format break of the 2026-11 cleanup: feature/native is not merged to `main`
(#2265), so no 8.x archive has shipped, and later PRs of the same wave that
change the format again stay on major 8 and list their change here: those that
only add something to the format raise the minor (minor 45, below, is the
current version, 8.45 with MIR section `FORMAT` 31). A runtime refuses a major
7 archive with its version error, as any other major.

- MIR section `FORMAT` 14: a body no longer writes `deopt_sites` (always
  empty since `Deopt` went, #2343) or `call_fields` / `slot_fields`
  (unread since `promote_fields` went). Instruction tags 41 / 42
  (`PanicStore` / `Deopt`) stay reserved.
- Heap object kind 8 (a boxed scalar, `ObjBoxed`) and snapshot object
  kind 6 (`SnapObject::Boxed`) are gone; no engine allocated one. Both
  numbers stay free, as heap kind 11 is.
- Host native `values_eq_shaped` (**161**) is a panic stub: the compiler
  stopped emitting it in #2330 (`==` on such a type calls compiler-made
  glue). Its id is kept.
- A tuple is an enum object of `PRODUCT_TAG` (`u32::MAX`): heap kind 5,
  `ALLOC_TUPLE` (1), MIR allocation kind 1, snapshot object kind 3
  (`SnapObject::Tuple`) and snapshot word tag 3 (`SnapWord::EmptyTuple`,
  now `UnitEnum` of `PRODUCT_TAG`) are free. An `Alloc`'s words are in
  declaration order for every kind; engines no longer reverse an enum's.
  MIR section `FORMAT` 15.
- `HeapFieldLoad` is `ProductLoad` (same tag, `I_FIELD`; text `productload`):
  slot `k` of any product object, a constant-index tuple read among them.
  Helpers `coil_native_field` (which read `0` from a wrong object) and
  `coil_native_enum_payload` are gone; `coil_native_product_load` bails.
  MIR section `FORMAT` 16.
- Host native `packed_vec_arith` (**91**): meta bit 28 says the elements
  are `byte`, and the kernel wraps each result modulo 256 (#2401). An
  archive made before this has the bit clear and keeps the int results.
- Byte cells in the linear-algebra kernels (#2403): `packed_dot` (**87**)
  meta bit 17 and `packed_matmul` (**88**) meta bit 27 say `byte`, and the
  result wraps modulo 256. The byte bits `packed_matrix_zip` and
  `packed_matrix_neg` already had (29 and 20) now wrap `+`, `-` and
  arithmetic negation too, not only the bitwise cells.
- A `Cow` takes and gives a heap word again: the `I64` share #2567 added
  (a shared generic body's type parameter word, which may be no object) is
  gone; the body tests its `kinds` word and shares the object instead
  (#2506). The op's encoding never changed: MIR section `FORMAT` stays 16.
- A shared generic free function or inherent method takes one more entry
  word after its dictionaries, its `kinds` mask (#2506, [cow-calls.md](cow-calls.md)):
  every call, a coroutine's `MakeCoro`, a partial application's filled
  words and a `PolyFn` value's captured words pass it. The calling
  convention changed, not the encoding: no new op, MIR section `FORMAT`
  stays 16.
- A trait dictionary holds a `kinds` word after its methods:
  `(methods.., kinds, context.., superclass dictionaries..)` (#2506). A
  trait method with type parameters of its own takes their `kinds` word
  after its own bounds' dictionaries. Layout and convention only: `FORMAT`
  stays 16.
- A call through a `PolyFn` passes, after its dictionaries, one bit per
  type variable of the type it sees, in order of first appearance, and
  their count at bit 56 (`common::KINDS_CALL_COUNT_SHIFT`). A
  `MakePolyFnCapture` word after the `kinds` word with bit 62 set and bit
  63 clear (`common::kinds_from_call`) sets one bit of that `kinds` word
  from the call's (the runtime's `apply`) and is no argument (#2506, #2621; it
  replaces #2602's word `1`, `KINDS_FROM_CALL`). A shared generic entry
  takes at most 63 type parameters, so its `kinds` word has bit 63 set.
  `FORMAT` stays 16.
- A call through a `PolyFn` passes its constraints' dictionaries in the
  order of the type it sees (`kinds::value_constraint_order`), and a
  `MakePolyFnCapture` dictionary word with bits 61 and 62 set, bit 63 clear
  (`common::dict_from_call(j)`) is the call's dictionary `j` (#2636). A `0`
  word still takes the call's dictionary at its own index. `FORMAT` stays
  16.
- A method's own bare type parameter (`fn m<U>(U x) -> U` on a plain
  class, unbounded, static or with `self`, and a trait instance method's
  own) takes and returns a niche `Option` / `Result` as its niche word, as
  a free generic function's does; the call no longer boxes it to the enum
  object (#2716). Convention only, inside one compilation: `FORMAT` stays
  16.

Minor 1 (#2578) adds inline scopes, additively: MIR section `FORMAT` 17 writes
the scope table (`common::write_inline_scopes`: per scope the callee's name, the
call's file, start, end and scope, and an `at_call` byte) right after the format
byte, and after each location map of a body the keys whose location is in a scope,
with the scope (`DebugLoc::scope`, see [debug-info.md](debug-info.md)). The reader
takes format 16 too (no scopes). `debug_locs` is stored as `SpanLoc`, the same
three words as before. Outside the archive, the code image (`FORMAT` 3) and an AOT
object's site table (five words per site) carry the scope as well.

Minor 2 (#2842 step 1) adds the copy-on-write pin, additively: MIR section
`FORMAT` 18 has two more instructions, `CowPin` (tag 49: dest, src; `dest` is
whether the object was pinned, and the op pins it) and `CowUnpin` (tag 50: dest,
src, saved; clears the pin when `saved` is `false`). Its layout is format 17's
otherwise, and the reader takes 17 and 16 too; a format 17 or 16 section that holds
tag 49 or 50 is refused. The pin is a byte of the heap header beside the shared flag
(`common::rt_layout`), in what was padding: no slot grows. A share of a
pinned object hands out a copy instead of setting the shared flag, and a copy's
pinned children are copied for it ([cow-calls.md](cow-calls.md), "Pinned objects").
The AOT layout fingerprint covers the pin's offset, so an object built against the
old header is refused. An 8.1 archive loads and runs unchanged (no op of it pins).

Minor 3 (direct extern calls, steps 1 and 2) adds `ExternCall`, additively: MIR
section `FORMAT` 19 has one more instruction (tag 51: dest, the C symbol, the
declared parameters' tags, the result's tag, a variadic byte and, when it is set, the
tags of the call's arguments, then the argument values: library, function id, the
function's C address and the arguments' words), and FFI op index 3 of an `Ffi`
instruction is `addr` (`common::FFI_OP_ADDR`, 4: a declared function's C address, as
a `Result`), which module setup stores in a static beside each function id. An `extern` block's call lowers to it instead of `Ffi` `invoke`
on an argument tuple with its `Result` unwrapped: the runtime's FFI op 3
(`common::FFI_OP_CALL`) takes the words as they are, returns the C function's word
and panics with a call's error. Format 18 is format 19 without tag 51 and FFI op 3, and the
reader takes it (and 17 and 16); an older section that holds tag 51 is refused. An 8.2
archive loads and runs unchanged: its extern calls are `invoke`s.

Minor 4 (direct extern calls, step 4) gives an `ExternCall` signature the C layout
of each `extern struct` it passes or returns by value, additively: in MIR section
`FORMAT` 20, tag 51 writes, after the variadic tags, a count and per struct its id
(the tag's aux), size, alignment and its scalar fields with nested structs flattened
(a count, then each field's byte offset and FFI tag), before the argument values.
Native code places such a struct in registers or memory by the platform's C calling
convention from that layout. Format 19 is format 20 without the layouts; the reader
takes it (and 18 to 16), and an extern call of it that passes a struct goes through
the runtime's call. An 8.3 archive loads and runs unchanged.

Minor 5 (reference counts, plan step 2) changes what words mean, so its MIR
section is a new `FORMAT`, 21, and the reader refuses 16 to 20: a shared generic
entry's `kinds` word holds two bits per type parameter `p`, bit `2p` for a
copy-on-write object and bit `2p + 1` for a heap reference (31 parameters, 16 for
a dictionary's word, 28 for a call through a function value), where older formats'
constant `kinds` words have one bit per parameter; and an `Alloc`'s construction
`kinds` is a `u32` (it was a byte): packed word kinds, two bits a word, of up to 16
words (`common::PackedKinds`, `PACKED_KIND_WORDS`); and a `HostInvoke`'s layout
byte, with `HOST_ENUM_LAYOUT_BOXED`, carries the word kinds of the boxed `Some` /
`Ok` payload at bits 2-3 and of the `Err` payload at bits 4-5
(`common::host_layout_with_kinds`). Its layout is format 20's
otherwise, so an 8.4 archive's code is compiled again. The snapshot additions are
additive: an enum object's header `aux` field holds the packed kinds of up to 12
payload words in its 24 bits (it held 4 words' kinds in its low byte) and its type id
word's high half the next 4 words' (an older reader ignores it); an instance's
`aux`, `0` before, holds the packed kinds of its first 12 own slots that its class row leaves
unknown (generic fields, `ObjInstance::own_kinds`); and an array's element kind may
be `WORD_SCALAR` as well as `WORD_POINTER`. An 8.4 snapshot reads as before.
Format 21 also holds the reference count ops of plan step 3, `RcInc` (tag 52) and
`RcDec` (tag 53): a dest, a source word and an optional `bool` guard, each a value
id (the guard as an optional one).

Minor 6 (reference counts, plan step 9) marks the classes whose objects can close
a reference cycle: the finalizer registry's `gc_register_finalizer` (**101**) call
for such a class sets `common::CYCLIC_TYPE_FLAG` (bit 16) on its type id, and one
for a class with no `drop` passes `0` as the entry. The cycle collector starts its
walks from those classes' objects. An 8.5 archive loads unchanged and marks none:
its cycles are left to the collector.

Minor 7 (reference counts, plan step 10) adds MIR tag 54 to format 21: a
`HeapFieldStore` of a field whose static type is a number (`scalar`), laid out
as tag 13's. Its old and new words are numbers, so native code stores it in place
in a run that keeps counts instead of calling the runtime. An 8.6 archive loads
unchanged: its field stores all take the counted path.

Minor 8 (reference counts, plan step 10) keeps counts by default: the compiler
inserts `RcInc` / `RcDec` in every body and the runtime frees at count zero with
no tracing collector (`COIL_RC_CHECK=0` is the old collector, until step 10 deletes
it). A body that counts nothing would have its words freed under it, so the MIR
section is a new `FORMAT`, 22, with format 21's layout, and the reader refuses 21:
an 8.7 archive's code is compiled again.

Minor 9 (reference counts, plan step 10) adds MIR tag 55 to format 22: a
`StoreIndex` of an element whose static type is a number (`scalar`), laid out
as tag 12's. Its old and new words are numbers, so native code stores it in place
with no count change and no test of either word. An 8.8 archive loads unchanged:
its index stores all take the counted path.

Minor 10 (reference counts, plan step 10) drops the live-root records: frames
are no longer collector roots, so nothing read them. A `GcBarrier` (tag 15)
writes its dest and then its object (the word of the allocating op before it)
where it wrote a counted list of live roots, and a body writes neither its
IL slot snapshots (`slot_env`) nor its live roots at each safepoint (`gc_roots`)
before its debug slots. The layout changes, so the MIR section is a new `FORMAT`,
23, and the reader refuses 22: an 8.9 archive's code is compiled again.

Minor 11 (reuse in place, #2889) adds MIR tags 56 and 57 to format 23:
`RcReuse` (dest, src, moved mask), a decrement that keeps a dead plain
enum's or instance's slot and returns its address (`0` when the object lives
on or cannot be reused), and `AllocAt` (owned mask, a `u8` that says whether a
slot follows, the slot, then tag 16's `Alloc` layout), an enum allocation into
that slot when there is one and it is not `0`, which takes the frame's owner
of the payload words in the owned mask. An 8.10 archive loads unchanged:
it holds neither op.

Minor 12 (auto-par scheduling) adds host native **216**, `thread_par_room`:
whether the worker pool has a worker free for another job. Auto-par's loop
fork-joins ask it before they spawn and run their range on the calling thread
when it says no. An 8.11 archive loads unchanged: it never calls it.

Minor 13 (wide direct returns) lets a direct call return up to four words:
a body writes the types of its result words 3.. (`MirFunc::ret_more_tys`, a
counted list of types) after its second result type, a `Call` (tag 8) its
further dests (`dest_more`, a counted list) after `dest_hi`, and a `Return`
terminator its further words (`more`, a counted list) after `hi`. Each list
is empty in a body that returns at most two words. The layout changes, so
the MIR section is a new `FORMAT`, 24
(`common::MIR_SECTION_WIDE_RETURN_FORMAT`), and the reader refuses 23: an
8.12 archive's code is compiled again.

Minor 14 (wide lane arrays) lets a lane array hold three or four number
words per element: a `LaneIndex` (tag 45) writes its further dests
(`dest_more`, a counted list) after `dest_hi`, a `LaneStore` / `LanePush`
(46 / 47) its further words (`more`, a counted list) after `hi`, and a lane
`Alloc` (kind 9) a byte of words per element past two after its tag mask. Each list is empty, and the byte 0, for a two-word
element. The runtime gains `ALLOC_WIDE_LANES` (9) and the helpers
`coil_native_lane_index_wide` / `_store_wide` / `_push_wide`. The layout
changes, so the MIR section is a new `FORMAT`, 25
(`common::MIR_SECTION_WIDE_LANES_FORMAT`), and the reader refuses 24: an
8.13 archive's code is compiled again.

Minor 15 (maybe-object words) gives MIR the type `maybe_obj`
(`MirTy::MaybeObj`, type 8): an `i64` word that may hold an object, the low
word of a pair whose payload may be one (a call's result, a parameter, a
host call's) and the element a `Vec` expansion holds across its loop. A body
no longer writes the value set that listed these words
(`MirFunc::heap_pair_words`, the first of its value sets after the tail
targets). The layout changes, so the MIR section is a new `FORMAT`, 26
(`common::MIR_SECTION_MAYBE_OBJ_FORMAT`), and the reader refuses 25: an
8.14 archive's code is compiled again.

Minor 16 (map tables) adds host natives **217**-**226**, `key_index::map_*`:
`map_table`, `map_find`, `map_upsert`, `map_probe`, `map_add`, `map_live`,
`map_len`, `map_remove`, `map_compact` and `map_clear`, one word array per
index of `{hash, slot}` cells and each slot's cell
([key-index.md](key-index.md), "Map tables"). Native code runs `map_find`,
`map_upsert`, `map_live` and `map_len` in place, and `hash_string` reads a
string's cached hash in place. An 8.15 archive loads unchanged: it never
calls them.

Minor 17 (element unique in place) adds the MIR op `CowIndex { dest,
array, index }`, tag 58 (`cow.unique_index`): `array[index] =
unique(array[index])` in one op, which writes the element back only when it
copied, as `Cow` with a field does for a field. The runtime gains the helper
`coil_native_cow_index`. The MIR section is a new `FORMAT`, 27
(`common::MIR_SECTION_COW_INDEX_FORMAT`), and the reader refuses 26: an
8.16 archive's code is compiled again.

Minor 18 (the element back from its unique) makes `CowIndex`'s dest the
element once unique, the copy when it copied, where 8.17's was the array's
word; `coil_native_cow_index` returns it. A write path reads the element
from the check instead of loading it again. The MIR section is a new
`FORMAT`, 28 (`common::MIR_SECTION_COW_ELEM_FORMAT`), and the reader refuses
27, whose dest means the array: an 8.17 archive's code is compiled again.

Minor 19 (map objects) adds host natives **227** `map_put` and **228**
`map_word_mode` (`key_index::map_put`, `key_index::word_mode`): one call
that finds or adds a key in a map object (an instance whose fields 0-2 are
its table, keys and values) and stores its value, and the value-shape fold
that gates it ([key-index.md](key-index.md), "Map objects"). Native code
runs `map_put` in place. An 8.18 archive loads unchanged: it never calls
them.

Minor 20 (heap and nested lanes) lets a wide lane element (three to sixteen
words, `MirAllocKind::Lanes` with `more` > 0) be the leaves of a tuple
nested at any depth, each a number or a heap word. Its `MirLaneShape` says
which: `tag_mask` bit `j` is set when word `j` is a heap word (also a wide
lane array's `ObjArray::tag_mask`, which the collector and the counts read
per lane), and `payload_mask` / `unit_mask` hold its nesting
(`common::lane_nest_pack`; both `0` for a flat tuple, 8.19's only shape).
`LaneIndex` carries a shape too, written after its index. `ALLOC_WIDE_LANES`
takes the heap lanes above the word count in `extra`, and the wide lane
helpers take a shape other than a flat tuple of numbers' as three words in
their buffer, flagged in `k` (`common::rt_layout::WIDE_SHAPED`), so a flat
element of numbers calls them as before. The MIR section is a new
`FORMAT`, 29 (`common::MIR_SECTION_NESTED_LANES_FORMAT`), and the reader
refuses 28, whose `LaneIndex` has no shape: an 8.19 archive's code is
compiled again. A snapshot's lane array keeps its mask as before.

Minor 21 (`thread::Shared`) adds host native **229** `thread_freeze`
(`prelude::thread::freeze`, behind `Shared::new`): it copies a `Sync` value
once into the process-wide frozen arena, whose objects are immortal and
shared, and returns its word there ([send-sync.md](send-sync.md), "Shared").
An 8.20 archive loads unchanged: it never calls it.

Minor 22 (32-bit C floats, #2997) adds FFI type tag **17**, `FLOAT32`
(`ffi::types::Float32`, written `float32` in an `extern` block or an
`extern struct` field): an `ExternCall` signature's parameter or result
tag, or a struct field's, may now be 17, which an 8.21 runtime would read
as an aux-carrying operand. `tag::LAST` is 17, so operands with an aux id
are unchanged. An 8.21 archive loads unchanged: it never names the tag.

Minor 23 (C array fields) adds FFI type tag **18**, `ARRAY`, for an
`extern struct` field written `[T; N]` (`float m[16]` is `m: [float32; 16]`).
It is only ever an operand with an aux, never bare: the aux holds the
element tag in its low 5 bits and the length above them
(`common::encode_array_aux`, at most 2047 elements), so `tag::LAST` stays
17. A struct layout's field may now carry it, which an 8.22 runtime would
read as a plain `int` field. An 8.22 archive loads unchanged.

Minor 50 (extern structs by pointer, #3272) adds FFI type tags **22**
`STRUCT_REF` (`readonly S s`: a `const S *` to a copy of the record in C
layout), **23** `STRUCT_MUT` (`mut S s`: an `S *` whose bytes go back into
the record's fields after the call) and **24** `CONST_STRUCTS` (`readonly
Vec<S>`: a packed `const S *`, nothing written back), each with the struct's
id in the aux. They were refused as FFI types before, so an 8.49 archive
loads unchanged.

Minor 51 (sized integer arrays, #3272) adds FFI type tag **25** `INTS`
(`Vec<int32>` and the other sized integer element types: a packed C array
of the element type, written back widened after the call; `readonly Vec<..>`
is a `const` array, nothing written back). The aux is the element's tag,
with bit 5 (`INTS_CONST`) for `readonly`. It was refused as an FFI type
before, so an 8.50 archive loads unchanged.

Minor 52 (struct fields that lend data, #3272) adds FFI type tag **26**
`STRINGS` (`readonly Vec<string>`: a `const char *const *`), and lets an
`extern struct` field carry `STRUCT_REF`, `CONST_STRUCTS`, `INTS` (with
`INTS_CONST`), `CONST_BYTES`, `FLOATS32` or `STRINGS`: a C pointer to data
the call lends for its duration, `NULL` for an empty `Vec`. Such fields were
refused before, so an 8.51 archive loads unchanged.

Minor 53 (C function pointers, #3272) lets an `ExternCall`'s signature have
an empty symbol: a call through an `extern fn(...)` value, whose words are
`0`, `0`, then the address, then the arguments. The runtime's call
(`FFI_OP_CALL` with operand bit `FFI_CALL_AT`) takes `0`, the address, the
arguments and the signature's tags, and caches a CIF per signature. Older
runtimes would read such a call as one into library `0`, hence the bump.

Minor 60 (`format` and string `+` in Coil) drops the MIR `Format`
instruction: `format` renders in the embedded `fmt_render` module
([format-renderer.md](format-renderer.md)) and string `+` is `string`'s
`Add`, host native **269** `string_concat` (`a + b`, appended in place
when `a` ends at its shared buffer's tail). Tag 23 stays reserved and the
helper `coil_native_format` is gone. The MIR section is a new `FORMAT`, 32
(`common::MIR_SECTION_NO_FORMAT_OP_FORMAT`), and the reader refuses 31: an
older archive is recompiled.

### Memory development branch before integration

Minor 84 appends the wide-instance release plan and spill layout indices.
Older Counting hooks still defer spills to the runtime.

Minor 83 adds the Roots command to the Counting graph cursor. Earlier
runtimes cannot verify closed-set proposals. The hook order, frame layout
and MIR format are unchanged. Older cursors reject Roots conservatively.

Minor 82 appends `cycle_walk` and `cycle_cursor`. Programs without these
entries keep the existing Counting and optional `cycle_keep` paths.

Minor 81 appends `cycle_incoming` and `cycle_keep` for optional Counting policies.
It also appends `release_due` and `cleanup_due`. Older archives continue to use
ordinary trial deletion and get the two scheduling decisions from bootstrap.

Minor 80 adds owned slot traversal, root discovery, cleanup sequencing and release hooks.

Minor 79 adds the MarkSweep mark and sweep selection entry.

Minor 78 adds nursery cursor allocation and chunk directory removal hooks.

Minor 77 adds the collector enumeration, drop scheduling and nursery release hooks.

Minor 76 adds the Counting cycle pass entry to the strategy table.

Minor 75 adds the gated `mem::host` byte allocator natives (297–300).

Minor 74 adds the byte buffer allocation, resize and release hooks.

Minor 73 adds the slab hooks for chunk insertion and lookup, old-space
free lists, stock, page release, region cursors, slot walks, publication
and remote frees. Layout entries 54 through 61 describe the table's
segments, length, bounds and directory, and the chunk record's size,
index and slot size.

Minor 72 (step 9a of `memory-in-coil.md`) adds the
embedded `mem_slab` module, whose `refill` a native MIR section carries
for native code to compile as the runtime's `coil_strategy_refill`, and
grows the layout entries `mem::raw::layout` answers to 54: a nursery
cursor's used and spare chunk lists and a chunk record's address, link,
first slot and end (48 to 53; 40 to 47 are step 8b's). A nursery cursor
grows by those two words.

Minor 71 (step 8b of `memory-in-coil.md`) grows the layout entries
`mem::raw::layout` answers from 40 to 48: a young instance's header word,
type word, nursery class and size, the heap's plain class table and its
length, and the record type ids' range. An 8.70 archive loads unchanged.

Minor 70 adds `ArchivedProgram::strategy_type`, the qualified Coil type
selected by the entry module. The runtime still reads the capability
profile from `memory` and heap settings from `memory_options`. The rkyv
layout changes, so rebuild older archives.

Minor 69 (step 8 of `memory-in-coil.md`) appends host natives **295** and
**296**, `mem::counting::release_word(word, typed)`, the runtime's release
of what a strategy's Coil release does not free itself, and
`release_tree(word)`, the strategy's release of a young enum tree. The layout entries
`mem::raw::layout` answers grow from 18 to 40 (a free's offsets in the heap,
a young string's and a young enum's). An 8.68 archive loads unchanged.

Minor 68 (step 7 of `memory-in-coil.md`) appends host natives **290** to
**294**, `mem::os::map(len)`, `unmap(addr, len)`, `release(addr, len)`,
`protect(addr, len, access)` and `page_size()`: the OS pages a memory
strategy written in Coil gets its memory from. An 8.67 archive loads
unchanged.

Minor 67 (step 5a of `memory-strategy.md`) adds memory strategy code `3`,
the tracing collector (`--memory gc`, `#[memory(MarkSweep)]`), to the
archive's memory byte. Objects of such a program carry the traced mark in
their header's fourth byte, which was always zero; nothing else changes.

Minor 66 (step 4c of `memory-strategy.md`) appends host natives **287** to
**289**, `mem::region::enter()`, `exit()` and `refill(class, size)`, and
layout entry 17, `HEAP_REGION_BUMPS`: the open region's cursors, which a
`#[memory(Arena)] region { }`'s allocations bump. MIR section `FORMAT` 32
writes each body's region allocations (`MirFunc::region_allocs`, a value
set after the prefetch loads); a reader refuses format 31.

Minor 65 (step 4a of `memory-strategy.md`) adds memory strategy code `2`,
the arena (`--memory arena`, `#[memory(Arena)]`), to the archive's memory
byte. Its archives carry the arena's hooks (`mem_arena::retain`, `release`,
`alloc`) in the MIR section; an older runtime refuses code `2`.

Minor 64 (step 3d of `memory-strategy.md`) appends host native **286**,
`mem::raw::layout(which)`: the running runtime's value of a layout entry
(`common::memory_layout`'s indices). The counting hooks read the header and
heap layout through it instead of numbers written into their source, so an
archive's hooks follow the layout of the runtime that runs them. An 8.63
archive loads unchanged (its hooks carry the numbers of the build that
compiled them).

Minor 63 (allocation hook, step 3c of `memory-strategy.md`) appends host
natives **284** and **285**: `mem::counting::counters` (the running heap's
allocation counters) and `mem::counting::bumps` (its nursery cursors),
which the counting strategy's `alloc` hook reads. An 8.62 archive loads
unchanged.

Minor 62 (count hooks, step 3a of `memory-strategy.md`) appends host
natives **280** to **283**: `mem::raw::heap` (the running heap's address)
and `mem::raw::shares` (whether objects cross heaps; a constant in native
code), and the counting strategy's slow paths `mem::counting::count_shared`
and `release_last`. An 8.61 archive loads unchanged.

Minor 61 (raw memory, step 1 of `memory-strategy.md`) appends host natives
**269** to **279**, the `mem::raw` module: `load8` / `load16` / `load32` /
`load64`, `store8` / `store16` / `store32` / `store64`, `cas64`,
`fetch_add64` and `copy`, each through an address held as an `int`. Native
code lowers each to its instruction; the MIR interpreter calls the host
forms. A module that names them needs `--allow-memory`. An 8.60 archive loads
unchanged.

Minor 60 (memory strategies, step 0 of `memory-strategy.md`) adds
`ArchivedProgram::memory`, the memory strategy the bodies were compiled for
(`common::MemoryStrategy::code`: **0** reference counts, **1** none, which
counts and frees nothing). The runtime runs the program under it, and refuses
an archive whose code it does not know. The rkyv layout of the program
changes, so an 8.59 archive no longer decodes: rebuild it.

### Shared history through 8.59

Minor 59 allows a receiving `yield from` to take a scalar completion
word. Older verifiers require a heap reference. The MIR section 31 byte
layout is unchanged.

Minor 58 adds MIR instruction tag 67 for a receiving yield with a scalar
payload and a separate missing-reply bit. Existing tags and MIR section
version 31 stay unchanged.

Minor 57 adds a receiving `yield from`. The existing MIR Yield fields now
allow both `from` and `receive` with a heap-reference destination for the
completion step. Older verifiers reject this combination. The byte layout
of MIR section 31 is unchanged.

Minor 56 (tag-compared map keys) adds key mode **3** (`KEY_EQ_TAG`) to
`map_find`, `map_upsert`, `map_put` and `key_index::find`: keys equal as
the same word or as enum objects of one tag, what `eq_mode` folds to for an
enum of unit variants with the derived `Eq`. An older runtime would find
nothing under mode 3, hence the bump. An 8.55 archive loads unchanged.

Minor 55 (raw handle waits, for event-based file watching) appends host
natives **267** (`io_wait_fd`) and **268** (`io_wait_handle`), the `io`
module's `wait_fd` and `wait_handle`: `wait_readable` for a descriptor or a
Windows waitable handle the program holds as a number (from `extern "c"`).
A task parks on it, a lone thread blocks, a `signal` stop ends the wait. An
8.54 archive loads unchanged.

Minor 54 (number operations, #3275) appends host natives **261–266**:
`num_sqrt`, `num_wrapping_add`, `num_wrapping_sub`, `num_wrapping_mul`,
`num_wrapping_neg` and `num_mul_fits`, the `prelude::num` module that
coil-stdlib's `math::sqrt` and `arith` call. Native code and wasm lower them
to their instruction; the MIR interpreter calls the host function. An 8.53
archive loads unchanged.

Minor 49 (arrays of extern structs, #3271) adds FFI type tag **21**,
`common::tag::STRUCTS`, for an `extern` parameter typed `Vec<S>` with `S` an
`extern struct`: the call passes a packed C array `S *` (each record in the
struct's C layout, the struct's id in the aux as for `STRUCT`) and writes the
elements C changed back into the `Vec`. Such a parameter was a `ptr` (tag 12)
before, which passed the records' addresses. An 8.48 archive loads unchanged
and keeps that behaviour.

Minor 48 (numbers cross threads as words, #3245) appends HostInvoke
natives **255** (`thread_send_word`), **256** (`thread_try_send_word`),
**257** (`thread_mutex_word`), **258** (`thread_rwlock_word`), **259**
(`lock_store_word`) and **260** (`rw_store_word`): the twins of `send`,
`try_send`, `mutex`, `rwlock`, `lock_store` and `rw_store` the compiler
calls when the value is an `int`, `float` or `bool`, so the runtime keeps
the word as it is instead of guessing from its address whether it names an
object. An 8.47 archive loads unchanged and keeps the generic natives.

Minor 47 (a `shared class` is an identity at run time) adds
`common::IDENTITY_TYPE_FLAG` (bit 17) to the `type_id` argument of
`gc_register_finalizer`: module setup registers each `shared class`, with
drop entry `0` when it has no `drop`, and copy-on-write never copies its
objects, as it never copies a class with a `drop`. A generic body makes a
value of its type parameter unique before a write without knowing the type,
so before this a write through a shared object there wrote a copy. An 8.46
archive loads unchanged and keeps that behaviour.

Minor 46 (`signal::ignore` / `reset`, [signals.md](signals.md)) appends
HostInvoke native **254** (`signal_disposition`). An 8.45 archive loads
unchanged: it never names it.

Minor 45 (signal handlers, [signals.md](signals.md)) appends HostInvoke
natives **250** (`signal_on`), **251** (`signal_remove`), **252**
(`signal_stopping`) and **253** (`signal_number`), which the embedded
`signal` module calls. An 8.44 archive loads unchanged: it never names them.

Minor 44 (range checks, [mir.md](mir.md)) adds unsigned `int` compares
to the MIR section: compare ops **6** to **9** (`ULt`, `ULe`, `UGt`, `UGe`,
text `icmp.ult` and so on), and MIR section `FORMAT` 31
(`common::MIR_SECTION_UNSIGNED_CMP_FORMAT`). `x < 0 || x >= n` with `n`
known non-negative lowers to one `x >=u n`. A reader of format 30 refuses
the section; an 8.43 archive's MIR section is format 30 and is refused
in turn, as every MIR format change is.

Minor 43 (`#[realtime]`, [realtime.md](realtime.md)) appends HostInvoke
natives **248** (`realtime_enter`) and **249** (`realtime_exit`), which the
compiler calls at the start and in a `defer` of a `#[realtime]` function. An
8.42 archive loads unchanged: it never names them.

Minor 42 (realtime callbacks, [native.md](native.md#host-calls))
appends HostInvoke native **247** (`gc_set_auto_collect`,
`gc::set_auto_collect`): whether allocation pressure runs the cycle
collector on the calling thread's heap. An 8.41 archive loads unchanged:
it never names it.

Minor 41 (`float32` folds, [float32.md](float32.md)) adds `VReduce`
folds **5** and **6**, `common::simd::REDUCE_ADD32` / `REDUCE_MUL32`: a
float add or multiply rounded to the nearest single after every step, so
a `float32` running sum or product vectorizes. An 8.40 runtime would
read either fold as unknown and leave the accumulator unchanged. An 8.40
archive loads unchanged: it never names them.

Minor 40 (`float32` vector loops, [float32.md](float32.md)) adds lane
`VBin` kind **81**, `common::simd::ROUND32`: a one-register op that rounds
each float lane to the nearest single and widens it back, as MIR's
`RoundF32` cast does, so `float32` arithmetic vectorizes. An 8.39 runtime
would read the kind as an unknown op (zero lanes). An 8.39 archive loads
unchanged: it never names it.

Minor 39 (packed `Vec<float32>`, [float32.md](float32.md)) adds array
element kind **5**, `common::WORD_F32`, in an array `Alloc`'s `kinds`
word (`MakeArrayK`) and as `vec_stamp`'s kind: every element is a
`float32`, so the runtime stores the array one `f32` per element. Its low
two bits are `WORD_SCALAR`, which is how an 8.38 runtime (that masks the
kind to two bits) reads it: the elements stay words. It also adds FFI tag
**20**, `common::tag::FLOATS32`, for an `extern` parameter typed
`Vec<float32>` (passed as `float *`; bare, above `tag::LAST`), which an
8.38 runtime would read as an `int`. An 8.38 archive loads unchanged: it
names neither.

Minor 38 (seeded hashing, #3119) appends HostInvoke native **246**
(`hash_combine`, `prelude::hash::combine`): the running hash of a tuple,
record, array, derived `Hash` or `Option` / `Result` with the next part's
hash mixed in under the process's hash seed.
Native code computes it in place from the seed in its context
(`NativeCtx::hash_seed`). An 8.37 archive loads unchanged: it never names
it, and its own bodies keep the old `((h & M) * 31) ^ x` combiner.

Minor 37 (`float32`, [float32.md](float32.md)) appends MIR cast kind 3,
`RoundF32` (an `f64` rounded to the nearest single and widened back), to
the cast table of format 30, and a `STRINGIFY` tag of its own for a
`float32` (`common::STRINGIFY_FLOAT32_TAG`, `0x100`): an 8.36 runtime
reads the cast as invalid and the tag as "inspect the word". An 8.36
archive loads unchanged: it names neither.

Minor 36 (kept slices, zero-copy plan step 2) appends HostInvoke native
**245** (`string_keep`): the compiler calls it on a string word before a
place keeps it (a push, an index, field or static store, a new object's
elements). It copies a view that would pin a buffer more than 8 times its
own length (`StrData::pins`) and returns anything else as it is. An 8.35
archive loads unchanged: it never names it.

Minor 35 (a vector loop stops at a lane that would trap, #2860) adds MIR
tag 66 to format 30: a `VecLoop` with a third dest, `stop`, laid out as tag
40 (`I_VEC_LOOP`) and then `stop`. The runtime's lane entry
(`coil_native_vector`) takes `kind` 3 for it (`simd::VECTOR_LOOP_STOP`):
a lane that would trap ends the loop instead of panicking, having run
none of its stores or its fold, and the entry returns that lane, where
`vec_loops`' scalar loop goes on and traps at the op that does. An 8.34
archive loads unchanged: its tag 40 loops still panic at their location.

Minor 34 (string `==`) sets bit 1 of a `StrEq`'s flag byte (MIR tag
`I_STR_EQ`, format 30) when both operands are of static type `string`
(`MirInst::StrEq::strings`): native code compares them as strings, with no
structural walk. Bit 0 stays `ne`. An 8.33 archive loads unchanged: it never
sets the bit.

Minor 33 (`thread::SharedBuffer`) appends HostInvoke natives **239** to
**244** (`thread_buffer_new`, `_get`, `_set`, `_fill`, `_to_vec` and
`_copy_from`, `prelude::thread::buffer_*`): `int`, `float` or `byte`
elements in a `Mutex<int>` handle's shared cells, each a relaxed atomic
load or store, the element kind passed last. An 8.32 archive loads
unchanged: it never names them.

Minor 32 (`thread::Atomic`) appends HostInvoke natives **233** to **238**
(`thread_atomic_new`, `_load`, `_store`, `_add`, `_swap` and `_cas`,
`prelude::thread::atomic_*`): an `int` cell in a `Mutex<int>` handle's
shared inner, read and written atomically by every thread holding the
handle. An 8.31 archive loads unchanged: it never names them.

Minor 31 (owned stores through a share) adds MIR tags 63, 64 and 65 to
format 30: an owned `ArrayPush`, `StoreIndex` and `HeapFieldStore` (tags 60
to 62) whose frame counted another name of the stored word, the word a
copy-on-write share made it from. Each is laid out as its tag 60 to 62
form, then that word. A share of a pinned object copies it, so the store
counts the value and releases that word when the two differ at run time.
An 8.30 archive loads unchanged: it holds none of them.

Minor 30 (owned stores) adds MIR tags 60, 61 and 62 to format 30: an
`ArrayPush`, `StoreIndex` and `HeapFieldStore` whose container takes the
frame's owner of the stored word (`owned`), laid out as tags 17, 12 and 13
(`I_ARRAY_PUSH`, `I_STORE_INDEX`, `I_SET_FIELD`). The store counts nothing
for the word and the frame releases nothing after it. An 8.29 archive loads
unchanged: it holds none of them.

Minor 29 (a compiler-made check's panic, #2859) adds MIR instruction tag
59: a `Panic` the compiler made for a runtime check (a failed `Vec<byte>`
to `[byte; N]` cast), which the runtime reports with its call stack as any
runtime error, where an explicit `panic` (tag 29) prints it only under
`COIL_BACKTRACE`. The MIR section is a new `FORMAT`, 30
(`common::MIR_SECTION_PANIC_CHECK_FORMAT`), and the reader refuses 29: an
8.28 archive's code is compiled again.

Minor 28 (native debuggers, embedding phase 6) adds `ArchivedProgram::fn_locals`:
each function's named locals (`common::FnDebugLocals`, `DebugLocal`: name, the
MIR local its values bind, type name, `common::var_kind`, whether it is a
parameter, and its source scope), so a program a host loads describes its
variables to a native debugger. Kept at `-g2` only. It is a new field of the
archived struct, so an 8.27 archive no longer decodes (rebuild it); no 8.x
archive has shipped.

Minor 27 (embedding, phase 4) adds `ArchivedProgram::exports`: each
`extern fn`'s C name, function key, `ExportSig` word and struct layout ids
(`ArchivedExport`), so a host that loads the archive (`coil-load`) can make
their C entries. It is a new field of the archived struct, so an 8.26
archive no longer decodes (rebuild it); no 8.x archive has shipped.

Minor 26 (callbacks of up to eight parameters, `float32` ones) adds a second
form of the `CALLBACK` tag's aux, above 2^16, and stores an aux's bits 16 to 26
in a tag word's bits 5 to 15 (`common::encode_tag_operand`). Every 8.25 word
and aux reads the same: an aux below 2^16 is the first form, and no tag is 32
or more. The second form's parameters include `tag::USERDATA` (19, never bare):
a closure callback's `void *`, where C passes back the closure the extern call
gave it.

Minor 25 (`#[owned]` extern results) appends HostInvoke native **232**
`ffi_take_c_string`: the call site of an `#[owned]` extern function copies
the C string it returned into a Coil string and frees it, with the
library's own function named by `#[owned(free = "…")]` or with `free`. An
8.24 archive loads unchanged: it never names it.

Minor 24 (`ffi::types::Float32Buf`) appends HostInvoke natives **230**
`ffi_f32_bits` and **231** `ffi_f32_from_bits` (`prelude::ffi::f32_bits` /
`f32_from_bits`): a `float` as the bits of a C `float` and back, which the
embedded `ffi_buffers` module stores a buffer's elements with. An 8.23
archive loads unchanged: it never names them.

## Major 7

Major 7 minor 0 came with the deletion of the bytecode VM. An archive holds MIR and data only:

- `version`, `static_slot_count`, `constants` (the snapshots startup restores) and
  `strings`.
- The debug tables: `source_files`, `debug_locs`, `debug_lines`, `fn_symbols`.
- `struct_layouts`, `class_word_kinds`, `static_word_kinds`.
- `startup` (a list of `common::StartupOp`) and `main`.
- `native_mir`, every body's typed MIR.

Bodies are named by `label.0 + 1`, not by bytecode entry PC. The bytecode, line and
span run tables, frame maps, stack maps, `cleanup_ranges` and
`operand_stack_slots` went, and with them every reader of an older archive.

MIR section `FORMAT` 11 (feature/native) adds `CallIndirect`'s two-word
form (opcode 44: second word and `unpair` body) and each body's
`pair_twin`; the code image `FORMAT` 2 adds `NativeEntry::twin`.

Minor 1 adds class slot kind `WORD_TAGGED` (4): the first word of a flat
two-word field whose payload is a pointer only under some tags. A row with
one has a trailer after its slot kinds, an entry per tagged slot (tag slot
`u16` LE, pointer-tag mask `u64` LE), and the collector resolves the word
by its tag (`common::class_slot_kinds`).

Minor 2 adds snapshot object kind 7, a lane array (`SnapObject::Lanes`): an
array of two-word elements kept in place (`k`, the pointer-tag mask of the
first word, then the words), as a `Vec` of a closed two-word type is
([layout.md](layout.md), "Lane arrays"). MIR section `FORMAT` 13 adds
`LaneIndex` / `LaneStore` / `LanePush` / `LanesToWords` (opcodes 45 to 48,
each store, push and conversion with its three shape masks) and the
`Lanes` allocation kind (9, with its mask).

Minor 3 appends host natives `vec_drain` (**212**: drop elements
`from..to`) and `vec_rotate_in` (**213**: move the last element to `i`),
compiler lowering only, in any array form. Lane code's `pop`, `remove`
and `insert` move a lane array's elements with them.

Minor 4 adds host native `startup_restore` (**214**, `HostOp::Restore`), which an AOT
executable's native `__start` calls where its startup restores a snapshot. Its
payload is data only: `startup` holds no `Init` or `Call`, and `main` names `__start`
(`docs/internals/native.md`, "Native start").

Majors 4 to 6 ran on the VM. The notes below are the record of what minors of
major 4 added; opcodes and frame maps in them no longer exist.

## Major 4, minors 5 to 37

- Minor 37 adds FFI type tag 16 (`ffi::types::ConstBytes`, a `string` or `Vec<byte>` passed as a read-only `const uint8_t *`; strings are lent in place).
- Minor 36 adds FFI type tag 15 (`ffi::types::Bytes`, a `Vec<byte>` passed as `uint8_t *`) and appends `ffi_read_ints` (**160**, `ffi::read_ints(lib, ptr, count)`).
- Minor 35 appends `contract_fail` (**159**, `HostOp::Task`: a failed `requires` panics naming the caller; see `docs/internals/contracts.md`).
- Minor 34 appends the wait-condition natives `task_cond_new` / `task_cond_wait` / `task_cond_notify` (**156–158**, `HostOp::Task`, behind `task::channel`).
- Minor 33 persists `cleanup_ranges` (per-function `defer` cleanup pads the VM unwinder runs on a panic or a task cancel; older archives load with none) and appends `unwind_resume` (**152**, `HostOp::Unwind`) and `task_cancel` / `task_shield_enter` / `task_shield_exit` (**153–155**, `HostOp::Task`).
- Minor 32 appends the task scheduler natives `task_scope_open` … `task_yield` (**144–151**, `HostOp::Task`, run by the VM; see `docs/internals/tasks.md`).
- Minor 31 appends byte-offset `string` natives (**139–143**).
- Minor 30 persists `debug_lines` (line/column per debug loc, resolved at compile time, so packaged binaries never read their sources; older archives fall back to the source files).
- Minor 29 persists `static_word_kinds` (per static slot word kind: scalar statics are no roots, pointer statics are precise roots evacuation rewrites).
- Minor 28 appends `MakeArrayK` (array literal with the pointer element kind).
- Minor 27 appends `TagArrayKind` (array element word kind stamped on an existing array).
- Minor 26 flags precise frame-map slots that definitely hold a pointer (`PRECISE_SLOT_MUST`, bit 15; strip with `precise_slot_index`).
- Minor 25 appends `MakeEnumK` / `MakeEnumReturnK` / `MakeTupleK` / `DenseMakeK` (construction-site payload / element word kinds, 2 bits × first four words).
- Minor 24 persists `ClassWordKinds` (per-class field word kinds: scalar / pointer / unknown; marking skips scalar fields, pointer fields are precise references).
- Minor 23 appends `TagEnumType` (enum `fn drop()`, COI-26).
- Minor 22 adds `PreciseFrameMap::frame_words` (frame extent for allocating dense bodies) and `DenseCast` kind `CAST_F2I`.
- Minor 21 persists precise frame maps (`PreciseFrameMap`; heap-free frames skip the conservative stack scan).
- Minor 20 appends HostInvoke `stream_fd` (**138**) for `Stream.fd()`.
- Minor 19 appends `MakeEnumReturn` (COI-388 X3).
- Minor 18 appends `DenseIndexJmpf` (COI-379 S4).
- Minor 17 appends `DenseBinJmpf` (COI-377 S1).
- Minor 16 appends `DenseBin2` (COI-381 S2).
- Minor 15 appends HostInvoke `thread_spawn_shared` (**137**, COI-365 E6).
- Minor 14 persists S2b stack maps (COI-359 E1).
- Minor 13 persists `operand_stack_slots` (COI-358 E0).
- Minor 12 appends `DenseFieldLoad` / `DenseFieldStore` / `DenseMakeObject` (COI-356 D2).
- Minor 11 appends `DenseArrayPush` (COI-344 B6).
- Minor 10 appends dense-native heap ops (`DenseIndex` / `DenseStoreIndex` / `DenseArrayLen` / `DenseMake` / `DensePush`).
- Minor 9 appends compiler-only `VReduce` / `VFma` (S5b V1).
- Minor 8 appends compiler-only SIMD opcodes (`VLoad` / `VStore` / `VBin` / `VMove`; eight numeric lanes via `coil-simd`).
- Minor 7 appends HostInvoke `simd_axpy_reduce` (**136**) for MIR saxpy-reduce packs.
- Minor 6 appends MIR dense numeric opcodes (`DenseBin` … `DenseCast`).
- Minor 5 appends M1 `prelude::math` after `result_unit_probe` (**124**): `math_atan` / `atan2` / `asin` / `acos` / `log10` / `log2` / `cbrt` / `rem` / `sinh` / `cosh` / `tanh` are **125–135**. Frozen `math_sin` … `math_pow` stay **102–110**. `PI` / `E` / `TAU` live in coil-stdlib `num`, not here.

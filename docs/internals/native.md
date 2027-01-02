# Native code

Coil runs programs as machine code that [Cranelift](https://cranelift.dev) makes
from their MIR: in process for `coil FILE`, `coil test` and `coil debug`, ahead of time
with `coil package`. Every one of them runs on the runtime written in Coil
([coil-runtime-aot.md](coil-runtime-aot.md)), which is compiled the same way. A second
backend, `coil-wasm`, compiles MIR to WebAssembly on the same ABI ([wasm.md](wasm.md),
"How a module is built"): packages for a wasm target, compile-time code, macros and
`--engine wasm` use it, the last three on an interpreter of the module
([wasm-interp.md](wasm-interp.md)).

## Using it

```
coil prog.coil                       # compile, JIT, run
coil prog.coil --engine wasm         # the same MIR as a wasm module, interpreted
COIL_NATIVE_STATS=1 coil prog.coil   # counts on stderr
COIL_NATIVE_STATS=2 coil prog.coil   # plus each body compiled or refused

coil compile prog.coil -o prog.ccoil # archive with the bodies' MIR
coil run prog.ccoil                  # JITs the section, then runs
```

`coil package` compiles ahead of time instead (see [AOT](#aot-coil-package)).
`coil FILE`, `coil compile`, `coil run`, `coil test` and packages all run native
code. When a body gets no native code (a refusal, or the JIT itself fails),
`coil FILE` / `coil run` stops with the reason (exit 1) and points at `--engine wasm`, in
release and debug builds alike, so a backend gap is an error instead of a slow
run. `coil test` and packages never fall back either.
`COIL_NATIVE_REFUSE=a,b` makes the JIT refuse the named bodies, for testing that
path. A wasm build of `coil` has no Cranelift: the page or Node host loads
`coil-wasm`'s module, or `coil` interprets it ([wasm.md](wasm.md)). Native code finds a panic's location
by span, so an archive or package that runs it keeps byte spans at `-g1`
(`Pipeline::set_runs_mir`), and so does a direct run.

A run takes its archive from the build cache as any other does, with the MIR
section in it. `--engine wasm` skips the cache, since the section holds only what native
code compiles.

## How long code lives

`NativeProgram::keep` owns a program's code, and it goes with its
last handle. `coil test` gives it to `NativeCode`, so each file's code leaves with
the file: a JIT reserves 64 MiB or more, and Windows charges all of it to the commit
limit. A run of one program forgets `keep`: the code stays for the process.

## Program start

A compiled program is its bodies, a list of `common::StartupOp` and `main`. A body's
identity is `label.0 + 1`; `0` names nothing. `StartupOp::Call` calls a body,
`Init` calls one and stores its word in a static, and `Restore` rebuilds a heap
snapshot from the constant pool. `Driver::run_startup` walks the list, and
`Driver::run_program` then calls `main` (an AOT executable has no list: its `main` is
its [native start](#native-start)). `Driver::covers` says whether the installed
code has every body the startup and `main` name.

Module setup is a function, `__module_setup`
(`compiler/src/codegen/module_setup.rs`): the stores of the statics computed at run
time and each `extern` library's load and declarations. The finalizer registry
(one `gc_register_finalizer` per class with a `drop`) is `__finalizer_setup`, called
first of all, since a collection during any initializer must find the `drop` of what
it made. Codegen records the steps (`SetupStep`) and builds each function's MIR from
them, so they compile like any body. A setup of more than 16 steps is split over
several bodies (`__module_setup`, `__module_setup_part1`, ...) that startup calls in
order: one body per program grew with every `extern` declared, and Cranelift's SSA
construction keeps a table of values by blocks per function, so a library of a few
hundred externs took gigabytes to compile (#3159).

Initializers computed while compiling (`const`s and pure `static let`s) are
`StartupOp::Init` steps of their own. `Pipeline::compute_consts` replaces them with
one `Restore`; one that cannot be computed keeps its step.

## The MIR section

`ArchivedProgram::native_mir` holds bytes in the MIR archive format
(`compiler/src/mir/archive.rs`): the magic `CNMIR`, a format byte, then each body
with its name, entry and entry label. A full body is stored whole, every field and
instruction, and comes back equal; every engine runs what it
reads from the format. A
reader refuses any other format byte, a truncated section or trailing bytes. The
section is compiled again on every run: the archive carries MIR, not machine code.

## Testing

```
coil test [PATH]
coil test --engine wasm [PATH]
```

Each file's MIR is captured and compiled, and its cases and the jobs they spawn run
it. A suite must pass on both engines. CI's `harness` cells run every corpus on
both, at more than one level.

A body native code refuses fails its file, with the reason.

## What a body holds

A body holds `int`, `float` and `bool` words (`MirTy::I64` / `F64` / `Bool`) and heap
words (`HeapRef`, `NicheOpt`, `NicheRes`). Native-to-native calls are direct
Cranelift calls with the values in registers. A tail call (`is_tail_call_inst`) takes
the frame with `return_call`, in a body with no `defer`s or `gc::root` handles
whose callee returns the same words. Those bodies and their callees are on the `tail`
calling convention; the others stay on the platform's, which keeps callee-saved
registers. An entry has the shape `extern "C"
fn(ctx, *const u64) -> u64`: the wrapper unpacks words (a `bool` word is true when
its low byte is `1`; a `float` word is its bits), calls the body and packs the
result. A body that returns two words returns two Cranelift values, and the entry
leaves the second in `NativeCtx::ret_hi` (`NativeEntry::ret_words`).

Bodies take no context parameter. The `NativeCtx` pointer lives in Cranelift's
pinned register (`r15` on x86-64, `x21` on aarch64), which no body allocates and
the platform ABI keeps across calls into the runtime. An entry saves the caller's
pinned register, sets it to its `ctx` argument for the call of the body and puts
it back after; a cleanup pad (whose signature is an entry's) does the same around
its own body.

Cranelift is patched for this (`third_party/cranelift-codegen`, see its README): a
load or store off the pinned register addresses it directly, so the stack check at
each entry is `mov 8(%r15), %rax; cmp %rax, %rsp` and the bail test after each call
`mov (%r15), %rax; test %rax, %rax`. Upstream Cranelift copies the register into a
temporary on every read of the context (#3345).

A loop keeps its values in registers only if nothing in it clobbers them, and a
call into the runtime clobbers every caller-saved register even on a path that
never runs. Each call to a runtime helper in a cold block of a loop (a free, a slow
push, a bounds or error path) therefore goes through a per-helper wrapper,
`coil_quiet_<helper>`, with `CallConv::PreserveAll`: the wrapper saves what the
helper clobbers, and only when the cold path runs; the helper's word comes back
through a stack slot (`quiet_cold_calls`). A stack slot's address is taken again in
each block (the patch's `remat.isle` rule) rather than held across the loop. A string parameter whose bytes
the body reads gets its byte view once on entry and keeps it, since a
string's bytes never move.

The program's entry table is data the object or JIT module holds. The context
(`NativeCtx`) is the state native code and the runtime share, read at fixed offsets;
those, the object layouts and the trap codes are constants in
`common/src/rt_layout.rs`, which `rt.coil` repeats and `coil-runtime/src/layout.rs`
checks against it.

Heap reads and writes (`Index`, `ArrayLen`, `StoreIndex`, `HeapFieldStore`) call
the runtime's helpers (`coil_native_index`, `_len`, `_store_index`,
`_set_field`) when they cannot work in place: see the views below and "Inline field
access". `ProductLoad` and a boxed `MatchPayload` never call one.

An array a body indexes gets a *view* where its value is defined (a parameter, a φ,
a load): `coil_native_view` hands back the pointer and length of its element words,
and `Index` / `StoreIndex` / `ArrayLen` in bounds of the view read and write in
place. Byte arrays, tuples and an index out of the view take the helpers. Storing
into a word array never moves its storage; a push may, and another value may name
the same array, so after an `ArrayPush` every view reads through the helpers until
its value is defined again. A vector loop drops the views too, and so does a host
call, except to a leaf native (`common::HostReach::Leaf`) that changes no array it
is handed (no `HEAP_MUT` effect, not `from_bytes_take`): it collects nothing and
moves no storage, so every view holds across it (`keeps_views`).

A view has a state word (`VIEW_PLAIN` = 1): a view stores and loads in
place when it is set (`ok != 0`).

Each view is five variables (`ViewVars`): the state, the pointer and one length per
kind (`words`, `bytes`, `singles`), of which only the length of the current kind is
nonzero. An access checks its index against its kind's length with one unsigned
compare, and dropping a view zeroes its lengths, so no access tests the state.

A view that a loop uses and that is defined outside it is refilled on the edge into
the loop (`loop_refills`, `edge_refills`) when something before the loop may have
dropped it (a call, a `Cow`, a push), so the refill and its helper call stay out of
the loop body. Inside a loop, the slow path of `Index` and `StoreIndex` calls
`coil_quiet_index` / `coil_quiet_store_index`: local wrappers of the helpers with
Cranelift's `PreserveAll` convention, which clobber no register, so a cold helper
call does not make the register allocator spill every value live across it (#3177).

A branch whose two arms are empty (or one is the join) and whose join φs are integers
or booleans is lowered as `select`s and a jump (`Lower::pick`). A `float` φ is
selected only for the min/max idiom, where its two values are the operands of the
compare that decides the branch: elsewhere a select would put a dependency on a
loop-carried float chain that the branch predictor hides (#3099).

`Cow`, `CowIndex`, `Alloc` and `ArrayPush` call `coil_native_cow`, `_cow_field`,
`_cow_index`, `_alloc` and `_array_push`. A unique check (`Cow` unique, with a
field or not, and `CowIndex`) tests the word inline first: the element is read
as `Index` reads it, and only an object whose header has the shared flag calls
the helper, on a cold path. `CowIndex` leaves the kind to the helper, which
copies only a class instance or an array and hands back the element, and
skips the heap range test: an element of a class or array type is `0` or an
object. More ops follow the same pattern:

| MIR | Helper | Note |
|---|---|---|
| Boxed enum match, `MatchPayload` | `coil_native_enum_tag`, `_enum_payload` | a niche word (`Option`: `0` is `None`; `Result`: low bit is `Err`) is tested inline and is its own payload |
| `String` | `coil_native_string` | the program's string table and cache travel in `NativeCtx` |
| `StrEq` | `coil_native_eq` | `value_eq::values_eq` |
| `Stringify` | `coil_native_stringify` | |
| `FreeEarly` | `coil_native_free_early` | a `drop` it runs may collect, so native code roots its words around it then |
| `Print` | `coil_native_print` | |
| `HostInvoke` | `coil_native_host` | below |
| `CallIndirect` | `coil_native_call_value` | below |
| `Probe` | `coil_native_probe` | coverage |

## Panics

A call never goes back and retries: it runs to its end or panics. Every exit that is
not a return goes through `coil_native_unwind(ctx, code, site)`. The first frame
records the trap (`TRAP_OVERFLOW`, `TRAP_DIV_ZERO`, `TRAP_NEGATIVE_EXPONENT`,
`TRAP_SHIFT`, `TRAP_OUT_OF_BOUNDS`, `TRAP_STACK`, `TRAP_MESSAGE`, `TRAP_EXPLICIT`,
...), and every frame on the way out appends its *site*: an index into
`NativeCode::sites`, the function's entry and the MIR op's source location
(`MirFunc::op_loc`). `Driver::native_panic` turns those into the message, its ` at
file:line:col` and the backtrace lines (`in f at …`, repeats folded), with locations
from `ProgramDebug::line_of`. A panic in a body under a host call unwinds as
`TRAP_PANICKED`: the panic is already reported, so the frames above only leave.

A host native whose first argument is a `Stream` keeps its unsent-stream check:
native code makes it and raises the message with `TRAP_MESSAGE`.

## Stack depth

Native recursion runs on the machine stack. A native call made on a thread's own
stack switches to that thread's deep stack (256 MiB reserved on 64-bit, 32 MiB
otherwise). A task fiber has
the same size, and a generator that needs a stack of its own 8 MiB. `NativeCtx::stack_limit` sits
`NATIVE_STACK_GUARD` (128 KiB) above the stack's end; past it native code panics with
`TRAP_STACK` and the stack overflow message. Every function
entry makes the compare, which is how a speculative auto-par job is cancelled at no
cost: the canceller stores the highest address into the limit of each
native call the job is in, and its next call traps
([auto-par](auto-par.md#cancelling-a-failed-attempt)). In a body a speculative job
may run (`speculative_reach`), the header of a loop that may run forever with no call
in it (`mir::spin_headers`: no counter ends it) makes the compare too, with an atomic
load of the limit.

## Calls and collections

A safepoint is the entry of a body that may allocate and the headers of its loops
that hold an op that may allocate or call (only an allocation makes work due, so a
loop without one, such as a byte scan or a `SharedBuffer` / `Atomic` op run in place
on the cells, polls nowhere; a call to a function that never returns ends its block
in `unreachable` and so is not on the loop), taken when
an allocation found work due (`NativeCtx::gc_due`: a `drop` counts left due, or the
cycle collector on allocation pressure), and inside helpers that may run code. Nothing
moves, so native code keeps its words in registers across them; only array views are
re-read when `gc_epoch` moved (`epoch_mark` / `epoch_check` around such calls).

Frames are no roots. The count operations the compiler inserts (`RcInc` / `RcDec`,
inline in native code) make every word a frame uses owned by a count, the frame's own
or a holder's that outlives the use, so the cycle collector needs nothing from frames
([memory.md](memory.md#why-frames-are-no-roots)). There are no stack maps, root
records or helper trampolines. Code is still compiled with frame pointers, for
profilers and backtraces. A word dies at its last use (its owned count is dropped
there); a `gc::root` handle keeps its value until `unroot`. A weak reference or a
finalizer can therefore see an object die at its last use, not at the end of its
scope.

`compiler/src/mir/frame_words.rs` holds the word-kind analyses the count insertion uses.

## Host calls

Host natives keep frozen ids: the `*_ID` consts in `common/src/host.rs`. The runtime
has one body per family (`host_fs(ctx, id, how, args, n)`), and
`common/src/memory.rs` (`RUNTIME_HOST_FAMILIES`) says which ids each serves. Retired
ids keep their names, so later ids do not move. A `HostInvoke` carries a layout for `Option` / `Result` results (`0` boxed
`ObjEnum`, `1` `Option` pointer niche or `Result<(), E>` with heap `E`, `2` heap-heap
`Result`, `3` two words), and a native builds that layout at once. A boxed layout's higher bits give the word kinds of the
`Some` / `Ok` and `Err` payloads, from the call's type in a ground body
(`common::host_layout_with_kinds`).
Archived calls to `vec_pop` and `vec_remove` take their payload kinds from
the array. New code constructs these results before draining the slot.

Ids are frozen, so native code calls the family's body straight from the call site; one
that is known at compile time to be small (`string` length, hashing, bit casts) is code in
place. A failure comes back as a trap: a message to panic with (`TRAP_MESSAGE`) or an
unwind already reported (`TRAP_PANICKED`). `gc_epoch` moves so native code reloads its
words.

- Waits (thread park, io retry, pending io) suspend the task the call runs on. With
  no scheduler the thread blocks. A clock sleep inside a scope adds a timer and
  parks.
- `task_*` ops go to `Driver::task_op`. A failed `requires` (`contract_fail`) names
  the caller.
- FFI ops (`Load`, `Declare`, `Invoke`, `Addr`) run through `coil_native_ffi`.
- An `extern` block's call is an `ExternCall` with the declared signature. When its
  parameters are `int`, `float`, `float32`, `bool`, `string`, `constbytes`, `bytes` or `ptr` and
  its result is `int`, `float`, `float32`, `bool`, `ptr`, `string` or `void`, native code calls
  the C function directly at the address module setup stored (`FFI_OP_ADDR`), with
  the platform's C calling convention, placed by `common::c_abi::classify`
  (docs/internals/c-abi-layer.md): no runtime call. A `bool` goes
  as its byte and comes back as `true` for any nonzero byte. Each pointer argument
  comes from `coil_native_ffi_arg`: a `string` as a NUL-terminated copy for the call
  (dropped by `coil_native_ffi_done` once the result is read), a byte view or a
  `Vec<byte>` buffer lent in place (C's writes land in it), a `Vec<int>` or
  `Vec<float>` given to a `ptr` lent in place as its words (an `int64_t[]` or
  `double[]`, one scalar word per element), a `Vec<S>` of an `extern struct`
  `S` (tag `STRUCTS`, #3271) as a packed C array `S *` the runtime makes of the
  records in the struct's C layout (`ffi::StructArray`, the struct's id and size
  in the kind word), whose elements C changed `coil_native_ffi_done` makes new
  records of and stores back into the `Vec`, one record by pointer (#3272:
  `readonly S` is tag `STRUCT_REF`, a `const S *`; `mut S` is `STRUCT_MUT`, an
  `S *` whose bytes `coil_native_ffi_done` writes into the record's fields,
  nested records in place and a C array field as a new array, through the host's
  `ffi_struct` mode `FFI_STRUCT_INTO`) and `readonly Vec<S>` (`CONST_STRUCTS`,
  nothing written back) the same way with the kind's `FFI_STRUCTS_ONE` /
  `FFI_STRUCTS_CONST` flags, a `Vec` of a sized integer type (`Vec<int32>`,
  tag `INTS`, #3272) as a packed array of the C type (`ffi::SizedInts`, the
  element tag and `INTS_CONST` for `readonly` in the kind word) whose elements
  `coil_native_ffi_done` widens back into the `Vec` when C changed any, any
  other `ptr` word as it is. The runtime packs a struct argument for a
  direct call only when every field is a number or bool; one with a pointer,
  string or lending field (`readonly S`, `readonly Vec<..>`, #3272: data the
  call makes and keeps in `ffi::Lends` until it returns) goes through the
  runtime's call. A call through an `extern fn(...)` value (#3272) is an
  `ExternCall` whose signature has no symbol and whose address word is the
  value: native code calls it directly by the same rules, and the runtime's
  call (`FFI_CALL_AT`) makes a CIF per signature. When
  the runtime's call must make one instead (an interior NUL, an empty buffer, a
  buffer that is also another argument, an array that may hold references or
  a tuple, which a `ptr` copies), the call goes there (`FFI_OP_CALL`), which also reports the error. A
  returned C string becomes a coil string (`coil_native_ffi_str`); an `#[owned]`
  extern's is declared `ptr` instead, and its call site copies and frees it with
  HostInvoke `ffi_take_c_string` (the free function's `__ext_addr_*` word, or `0`
  for `free`), the same in every engine. Nothing collects
  during native code, so a lent buffer stays put. An `extern struct` argument or
  result (a record) goes direct too when its fields are numbers and bools: the
  signature carries each struct's C layout (`MirExternSig::structs`, MIR format 20),
  `coil_native_ffi_struct_in` writes a record's C bytes into a stack buffer (a field
  the runtime must make, such as a string, sends the call there) and
  `coil_native_ffi_struct_out` makes a record of a result's bytes. Where the bytes
  travel follows the platform: x86-64 System V passes a struct of up to 16 bytes as
  its eightbytes in general-purpose or SSE registers (all of them, or the whole
  struct on the stack, a Cranelift `StructArgument`) and a larger one on the stack;
  AArch64 passes a homogeneous float aggregate in `d` registers, others up to 16
  bytes in `x` registers and larger ones as a pointer to a copy; Windows x64 passes
  a struct of 1, 2, 4 or 8 bytes in a register and any other as a pointer to a copy.
  A result too large for registers comes back through a hidden pointer
  (`StructReturn`: `rdi` on x86-64 System V, `rcx` on Windows x64, `x8` on
  AArch64; an AArch64 struct that would be split between registers and the stack
  goes through the runtime). A variadic function's arguments after the declared ones (`...`) go
  direct as C's default promotions make them (a `bool` as an `int`; no struct): as
  declared ones on AArch64 Linux; on Windows x64 a `double` in the integer register
  of its position, which is where the callee's `va_arg` reads it; on Apple arm64
  each in an 8-byte stack slot, after zero words that use up the registers the
  declared arguments leave; on x86-64 System V through `coil_native_va_call`, which
  sets `al` (an upper bound of the vector registers used, which Cranelift does not
  set) and jumps to the C function, whose address is the call's last integer
  argument after zero words, in `r9`, or, when the arguments take all six integer
  registers, through `coil_native_va_call_f` with the address as the last `double`
  after zero ones, in `xmm7` (a call that takes every integer and vector register
  goes through `coil_native_va_call_p`, the address in the pinned register;
  docs/internals/c-abi-layer.md). A call of more than 512 words (library, function
  id, arguments and a variadic call's tags) keeps its argument tuple and goes
  through the runtime. A sized integer (`int32`, `uint8`, …) is an `int` in coil: an
  argument is narrowed to its C type and sign or zero extended to a whole register
  (what C callers do), a result sign or zero extended back, as the runtime's call
  does. A `float32` (C `float`, #2997) is a `float` in coil: an argument is rounded
  to 32 bits (`fdemote`), a result widened exactly (`fpromote`); through `...` it goes
  as the `double` C's promotion makes. In a struct, C `float` fields count as
  floating-point for x86-64 System V's classification (an eightbyte of two of them, or
  of one and padding, is one vector register loaded as its 8 bytes), and four or fewer
  of them are an AArch64 homogeneous aggregate of `s` registers, four bytes apart.
  A struct field `[T; N]` is a C array of numbers or bools (`float
  m[16]` is `m: [float32; 16]`, FFI tag `ARRAY` with the element and length in its aux):
  its value is a coil `[T; N]`, laid out in place as `N` elements, and classified as
  `N` fields of the element type (`flat_c_struct_fields`), which is what both ABIs
  do with an array member. A C callback (an extern parameter of function type, `fn(int x) ->
  int cb`, whose argument names a top-level function) goes direct as the address of
  a thunk the backend emits per callback function and signature,
  `coil_cb_thunk_<body>_<aux>`: a C-convention entry that stores its arguments as
  words and calls `coil_native_callback`, which runs the body on the program through
  `Driver::callback` (a C string becomes a coil string) and returns the result word.
  The signature (up to eight `int`, `float`, `float32`, `bool`, `ptr` or `string`
  parameters; an `int`, `float`, `float32`, `bool`, `ptr` or no result) is in the
  `CALLBACK` tag's aux (`common::encode_callback_sig`): a 16-bit form for up to five
  parameters without `float32`, and above 2^16 a wider one (archive 8.26), whose
  bits 16 to 26 sit in the tag word's bits 5 to 15 (`encode_tag_operand`; every tag
  is below 32). A C `float` parameter is widened to the `float` coil takes, and a
  `float32` result rounded, in the thunk (`thunk_body`), which the runtime's
  callbacks use too (`coil-native/src/stub.rs`). A closure callback is one whose signature has a `userdata`
  parameter (`tag::USERDATA`): the extern declaration has one `userdata`
  parameter too, which coil code does not pass. The call passes the closure given
  for the callback parameter there (as an `int` word) and the signature's thunk
  for the callback (`thunk_key`: one per signature, `CLOSURE_THUNK`), and
  `Driver::callback` calls the closure C passes back with `call_value`. The
  closure lives as long as coil holds it: C that keeps the callback needs the
  program to keep the closure too. In a program that may
  make a C callback into coil (an extern function that takes one: a library may keep
  a callback and run it during a later call, `may_call_back`), every direct extern call goes through a trampoline
  per call shape, `coil_cb_call_<k>`: it calls `coil_native_cb_enter` (which makes
  this thread's context the one a callback runs on), calls C, and then
  `coil_native_cb_leave`, which reports a panic in a callback as the call's. An extern
  call the runtime makes (one that is not direct: a struct with a lent field, say)
  sets the same context around it in `coil_native_ffi`, so a callback's native thunk
  runs on the caller's driver there too (#3312), not on the foreign runtime below. The
  shape carries the special parameters (a struct copied onto the stack,
  `StructArgument`, and a struct result's hidden pointer, `StructReturn`), which the
  trampoline forwards as they are. A buffer argument there is a copy
  (`FFI_ARG_SHARED`), written back after the call, as the runtime's call makes it:
  coil code may grow or drop the buffer while C holds the pointer. A callback runs
  with copies of its own (`own_ffi_copies`), so its extern calls leave the outer
  call's in place (#3021). C may also call a callback on a thread it started
  itself (a library's worker pool, an audio thread), outside any extern call on
  that thread: `coil_native_callback` finds no context there. The
  callback then runs on that thread's own runtime (`RT_FOREIGN` in `rt.coil`):
  made on its first callback and kept, with its own heap, the program's code
  and copies of the program's statics as they were when the first C call that
  can call back began (`foreign::register`, from `CB_ENTER` and the runtime's
  `call`/`invoke`; copied as a spawned thread copies them). Such a callback
  cannot be a closure from the main heap; a panic in it ends the program
  (exit 101), as no coil call is under it. A call into `sum` costs about 3.5 ns direct against 270 ns through
  `invoke` on a tuple, and about 10 ns against 125 ns through the trampoline in a
  program that may call back; one passing a 12-byte string about 40 ns against
  315 ns; one passing a 16-byte struct about 18 ns against 400 ns through the
  runtime's call, and one that also returns one (a new record) about 60 ns against
  760 ns. A call to `apply_cb(doubler, i)` (C calls the coil function once) costs
  about 60 ns; through `invoke` with a `Callback` about 400 ns (these runtime
  figures were taken with libffi, before the Cranelift stubs; the runtime keeps
  one thunk per function and signature).

`CallIndirect` runs through `coil_native_call_value` and `Driver::call_value`, which
handles exact calls, partial and over-application and dictionaries. A function value
a host native calls (a closure passed to it, a finalizer, a callback) runs the same
way. `Alloc` of a function value (`Fn`, `PolyFn`, `PolyFnCapture`) builds the `ObjFn`
in `coil_native_alloc`; the body it names counts as a callee. `ObjFn` keeps a function
value's arity in 8 bits, so calling a function value of 256 or more parameters panics.

Before that, a function value carries the code its calls enter (#3723, as in Go). The
allocation in native code writes it to the object at `FN_CODE_OFFSET`, and beside the
arity, at `FN_DIRECT_OFFSET`, what a call must look like to enter it: how many arguments
it gives, whether its result is two words (`FN_DIRECT_PAIR`) and whether it gives
dictionaries (`FN_DIRECT_DICTS`). The call compares that one half word with its own shape
and calls the code on its words in registers, with the value itself last: about 15
instructions on top of a direct call. Any other call goes through the module's
`coil_value_call` (`define_value_call`), which tries `coil_native_fn_entry` and then
`coil_native_call_value`.

The code is a `ValueCode`, one function per shape (`coil_value_N`), which calls the body
on the words the value holds (captures, then the parameters a partial application
filled, at any place) and the words given. A value that holds nothing and whose body
takes integer words alone needs none: the body itself is the code, as it does not read
the value passed last. A body with a two-word twin gives the twin's code. A generic
function's value (`PolyFn`, `PolyFnCapture`) has one when each of its words is known where
it is made: its own dictionary, one the call gives (`common::dict_from_call`, or 0) or
`kinds` bits from the call (`common::kinds_from_call`). A call that gives dictionaries
passes the value first, then its last dictionary (the word those bits come from), the
arguments and every dictionary, since the value does not know how many it gives.

A value with none (`FN_DIRECT_OFFSET` 0) is one with a rest parameter, one the runtime made
by filling more parameters (`f(1)` through a value), a generic one with a word known only
at run time, and one whose body reads more words than the call gives. A one-word call of
a two-word body's value, or the other way round, does not match either. In a wasm module
no value has code.

A trait method's slot in a dictionary is a code offset, no function value (its MIR type is
`i64`). Such a call reads `NATIVE_CTX_FAST`, which holds, by entry id, the entry and arity
of each body that may be entered on the words as given (no generator, no engine data, at
most `FN_ENTRY_WORDS` words). The runtime written in Coil fills it when a context starts
(`fast_word`; not in a wasm module, whose code calls through the runtime). The call gives
the dictionary after the arguments, and a body that does not take it is entered all the
same: it reads its own words only (#3724).

A `gen fn`'s body runs only on its coroutine, so a value of one never names the body
(#2747): the call through it must make the coroutine as a direct call's `MakeCoro`
does. A ground generator's value (its name, a partial application, a static method's
value) targets its `name$value` adapter (`Compiler::fn_value_target`), a function
calling it, whose call is the `MakeCoro`. A generic one read at ground types targets
`name$value<T>` (`generic_value_target`, the adapter any generic function's value at a
ground type whose shared body holds other words gets, #2755), which calls it at those
types and so takes its per-type clone; the mono plan clones a generator for each such read
(`candidate_for_value`, past the clone budget, as a call through an alias). Its
`PolyFn` (a `forall` argument) targets `name$coro` (`coro_trampoline_target`), MIR that
takes the shared body's words as they are (parameters, dictionaries, `kinds` word) and
returns `Alloc Coro` of them; that shared body has the limits of "A value nobody
produced" below, so a generator whose receive type is open is refused there (E0127,
#2748).

### Vector movement

Insert and remove are operations of `rt.coil` ("Arrays"). A single overlap-safe move shifts the suffix without a
safepoint or temporary element owners. The host ABI preserves the insert
panic. Lane insert moves a whole group after push. The compiler builds
the Option in its caller's layout and roots it before draining the group.

## Drops

A direct call of a body that may be a `drop` (`Plan::drops`) claims the finalizer
first (`coil_native_claim`) and skips a `drop` that ran.

## `defer`

A body with `defer`s compiles with its cleanup pad (`MirFunc::cleanup`, a separate
function `(ctx, *const u64 homes) -> u64`). Its homes live in a zeroed stack slot;
a heap home owns a count of its word. The normal exits run the defers
inline, as in MIR. After a panic, each unwound frame's exit path hands its pad and a
copy of its homes to `coil_native_defer`, and `Driver::run_pads` runs them once the
panic is reported, innermost first: panic and backtrace, then the defers inside out.
A panic inside a `defer` body stops that frame's other defers, on a normal exit as
well as while a panic unwinds: the exit reads and clears every armed flag before the
first body runs, so the pad finds none armed (#2855).

## Tasks

Child tasks run on fibers of their own (`TaskFiber`, `corosensei` stacks, reused). The
root task, the program's own call, never leaves its stack: where it waits the driver
runs the scheduler there (`Driver::run_tasks`) until the root is ready again. A child
that waits suspends its fiber back to that loop.

- A task that never resumes (its scope torn down after a root panic) drops its fiber
  with `force_reset`: native frames have no unwind tables, so what they own leaks.
- wasm has no fibers: compiled wasm code parks its calls through park records
  ([wasm.md](wasm.md), "Parking, compiled"). Native code cannot park.

[tasks.md](tasks.md) has the scheduler and the semantics.

## Generators

A generator runs in one of three ways, the first that fits (#3740):

1. **In place.** The body that makes it is the only one that reads it: no object, no
   call. MIR, for every engine; below, "Generators in place".
2. **As a state machine.** Its body returns at each `yield` and goes on from there when
   it is entered again (`coil-native/src/steps.rs`).
3. **On a stack of its own** (8 MiB reserved): a body a debugger steps through, one that
   keeps more than 1012 words past its `yield`s, and every body under
   `COIL_GEN_STEPS=0`, which a test of this way sets.

Native code makes the object (`Alloc` of `MirAllocKind::Coro`: `ALLOC_CORO`) and asks
whether it is done (`coil_native_coro_done`). `AotEntry`'s byte `generator` says how its
body runs: 0 for no generator, 1 for a stack of its own, more for the size of a state
machine's record. No call enters the body. The first resume is the runtime's
(`coil_native_resume`): it makes the record (`gen_record` in `common/src/rt_layout.rs`),
which takes over the generator's arguments; until then the object owns them.

A state machine keeps in its record what lives past its `yield`s, each value in one word
(`Frame`): the words after the arguments, and the homes its cleanup pad reads. `Yield`
stores what is live there and the number of the `yield` (`gen_record::AT`), and returns
the word. The entry takes the number, 0 for the start, and branches to the block behind
that `yield`, which loads the words again. A constant is made again and takes no word. A
later resume is native code's own: it checks that the generator waits, sets the phase,
stores the word sent and calls `gen_record::CODE`. Everything else, such as the panic of a
resume of a finished or invalid handle, is the runtime's. A step costs about 115
instructions, against 308 on a stack.

On a stack of its own, `Yield` calls `coil_native_yield`, which switches back to the
resumer's stack with the word.

`yield from h` in a native body is a loop of resume, done check and yield, the sends
passed through.

### Generators in place

```coil
gen fn upto(int n) {
    let i = 0;
    while i < n {
        yield i;
        i = i + 1;
    }
}

fn main() {
    let sum = 0;
    for x in upto(10) {
        sum = sum + x;
    }
}
```

is one loop, as if `main` counted. `mir/generator_inline.rs` puts a copy of the
generator's body at each resume, after `generator_protocol` chose the words that cross
and before counts are inserted: a `yield` is a jump to what follows the resume, and the
next resume jumps behind that `yield`. The reading body then goes through the MIR passes
once more. A state word says which `yield` it waits at, tested only where several can be:
the pass follows the states over the flow and copies small blocks, so that a `for` over a
generator with one `yield` has no state word left.

The handle must stay in the body that makes it. Not in place: a generator with
`yield from`, a `defer` or a value with a `drop` (a loop left early would run those at
another time), one that would give a loop two entries (WebAssembly has no such loop), one
that makes another of itself, and one of more than 160 instructions with a second reader. Panics
report the same frames as a call, through an inline scope. A resume past the end calls
`coro_refuse`, which raises the runtime's message. `COIL_GEN_INLINE=0` turns the pass off.

### Generator steps

A handle has type `coroutine<Y, S, R>`. HIR wraps yields and returns in
`GeneratorStep<Y, R>` after checking their payloads. A bare return or
fallthrough produces `Returned(())`. Matching the step tells the caller
whether to stop. No separate `done` query is required.

Before count insertion, `mir/generator_protocol.rs` checks all references
to each generator entry. If every handle stays local and its steps are
only inspected or discarded, the producer can transfer an integer,
boolean or float in the resume word. A unit completion needs only the
tag. Word casts preserve the payload bits, including zero. The consumer
snapshots the tag immediately at resume, so a saved step remains valid
across later resumes. Native code reads the validated handle's state
byte directly for an adjacent resume and tag read.

When all payloads are heap references, the resume word can instead
carry the payload's existing reference. The caller takes one owner.
This removes the step wrapper around a class, string or boxed tuple.
The underlying object still exists, including a tuple used to transport
a multiword value. A `for` checks completion before extracting an item.

A tuple goes as its items instead (no tuple object) when every yield of
the group builds a fresh tuple of the same shape (2 to 16 items:
numbers, booleans and at most one reference) and every resumer only
reads the step's items, also through the word casts and phis a `match`
lowers to. A `yield from` forwards the area with the word: the
delegate's resume fills it and the delegator's own yield passes it on. The reference, or else the first
item, travels in the resume word. Each other item goes into the
context's yield area with `YieldWord` (`NativeCtx::yield_more`), and the
resumer reads it back with `ResumeWord` right after its resume, leaving
zero. The area holds numbers only, so it is no root and needs no counts.
A generator and its resumer run on one context. See [`gen_yield_tuples.coil`](../../tests/tasks/gen_yield_tuples.coil).

A `yield from` forwards each yielded word unchanged. The pass groups
producers connected by delegation and checks every use before choosing
a common representation for the group. A handle may be shared, closed
by a `break`, passed to a function or returned from one: the pass
follows it into a callee's parameter when every call of that function
passes this generator's handles there, and out to the callers of a
function whose every return is one of them. An unknown child or a
handle that escapes otherwise (stored, passed to a function that also
takes another generator, or called through a function value) keeps
the general convention. Mixing scalar and reference
payloads also keeps the step wrapper. A delegated completion transfers
one owner when it carries an object. Even an ignored completion gets
a destination so count insertion can release it.

The two directions specialize independently. A step needed as an object
can still have an unboxed reply. Delegators forward the presence flag
with the reply word, including through parked frames. See
[`coro_delegate.coil`](../../examples/perf/coro_delegate.coil) and
[`coro_objects.coil`](../../examples/perf/coro_objects.coil).

The first resume starts the body without sending a value. Later resumes
deliver `Some(value)` for an explicit send and `None` for a plain resume.
When every sender supplies a fresh scalar `Some` or no reply, and each
receiving yield only tests the tag or projects the scalar, MIR removes
both the sender's allocation and the receiver's `None` construction.
A two-result `yield.recv` receives the raw word and a missing-reply bit.
The record of a suspended generator holds the word and the bit, so sending zero, false or a zero float is unambiguous.

When the option itself escapes or contains an object, the general path
still uses the option layout and fills in `None` for a missing reply.
A sent `None` remains distinct from an absent reply. See
[`coro_send.coil`](../../examples/perf/coro_send.coil) for a loop alternating
explicit and absent replies.
Open generic generators still use per-type clones at ground calls, including
method calls and calls past the clone budget (#2738, #2748).

A generator body with `defer`s compiles (`NativeEntry::cleanup`, `AotEntry` byte
`cleanup`). A close resumes the body with the context already bailing with `TRAP_CLOSE`:
it unwinds from its `yield`, the frames hand their pads over as for a panic, and
the pads run once the coroutine is finished, inside out. A generator collected while
suspended drops its frame unwound.

## Vector loops

A `ByteScan` or `VecLoop` ([mir.md](mir.md#loop-rewrites)) that native code cannot
reduce to lane code runs the runtime's lane loop in `rt.coil`, through
`coil_native_vector`. `compiler::native_mir::vector_op` encodes the op's body over a
frame of word slots (slot 0 the loop's `dest`, which a reduce's or push's start value
fills first, slot 1 its block position, then each operand); native code stores the
words in a stack slot and the helper runs the body and copies the slots back. A trap
panics at native code's own site. `COIL_NATIVE_STATS` counts these ops.

A forward `ByteScan` over string and byte-array streams whose scalars are bytes runs in
place to its end (`scan_in_place`): one group of 16 byte lanes a trip at first, which is
where a short scan (a field, a word) ends, and from its first miss four groups a trip
(64 bytes, one branch on the or of their masks) while they fit before the bound and in
every stream, a limit found once at that miss. Fewer than 16 lanes left are tested one
at a time. Only a scan whose scalar is no byte or whose stream is neither takes the
runtime kernel, which costs a call and a lane frame (about 600 instructions) before its
first byte.

A reduce (with or without stores into word arrays), a store map and a push compile to
native loops (`native_reduce`, `native_store`, `native_push` in `coil-native/src/lib.rs`) over two
layouts: `int` / `float` word arrays, and packed bytes, where a map or push stores
`int` lanes into a byte array from strings and byte arrays (an ASCII lower case). A
guard in front checks every lane's element is in its array's view (word arrays) or
bytes (`bytes_guard`, `bytes_store_guard`); then blocks of 8 lanes run
on 128-bit vectors (`i64x2` / `f64x2`, four per block, `vlane`), and the last lanes, and
any block with a lane that would trap, one lane at a time (`lane`), which traps where the
scalar loop does or hands the rest to the runtime's lane code. In a block:

- Every value is read and computed before any is stored, the order `vec_loop` already
  requires of the runtime's 8-lane blocks. A reduce that stores also checks its fold
  for a trap first, so a block run again one lane at a time reads what the scalar loop
  does; one lane at a time, a trap leaves its lane untouched and the runtime's lane
  code goes on from there with the fold so far (`vector_lanes_from`). It stops at
  that lane and returns it (`VecLoop::stop`), the op's `stop` value, where the scalar
  loop goes on and traps (#2860); a loop that runs every lane leaves `stop` at `to`.
- `int` `+` / `-` check overflow by the sign bits of the result and operands; `*`, `/`
  and float-to-int casts have no vector form and run per lane inside the vector (a zero
  divisor divides by `1` and flags its lane); a product with a `0` / `1` compare is a
  mask.
- Folds whose `int` result is the same in any order keep an accumulator per lane:
  and / or / xor, a min or max (ties are one value), and an add while every term is in
  `-2^52 .. 2^52` and the sum before the lane sums below `2^61` in size, for 64 blocks
  at a time (then no partial of the scalar loop's left fold can overflow, so it is the
  sum that loop gets). Past those, a block folds one lane at a time. Float folds and
  `int` products fold the block's terms in lane order.

Over bytes, a block reads 8 bytes of a source in one load and widens them to four
`i64x2`; its values go back as one 8-byte store (`vec_pack_bytes`, a `pshufb` per
vector: a two-operand shuffle may lower to AVX-512, which valgrind cannot run). A
value that is no byte (`> 255`) leaves the block to one lane at a time, where it goes
to the runtime's lane code from that lane.

A push appends a block in place while `out` has room, its length in a register and
stored when the run ends. With less room than a block, `out` grows first
(`coil_native_array_reserve`, by the lanes left but at most its length, or 64, so a loop
that traps early does not take room for every lane). A block that would trap, and the
last lanes, push one at a time through `coil_native_array_push`, which grows `out` (and
turns bytes into words for a value that is no byte; the next run checks the layout
again). A push of the same value in every lane stays with the runtime: MIR fills that
in one `vec_fill` and keeps the loop only for where the fill did not apply. Every way
out of a native loop to the runtime's lane code (a trap from its lane on, or an access
the guard could not show in place) shares one call (`vector_lanes_at`), which copies
the op's body into the frame.

A rough per-lane cost (`lane_cost`, `vectors_pay`) picks the vector loop only when it
beats one lane at a time: a body mostly of per-lane ops (`spectral_norm`'s `/` and `*`)
stays scalar.

`optimize_mir` gives native code the same bulk rewrites (`copy_until`, `bulk_push`) and
runtime kernels (`vec_extend_range` / `vec_fill`).

## Loops checked once

A counted loop gets its element checks once, on the way in (`guard_loops`,
`guard_check`). It qualifies when it is innermost with one back edge; its header
branches on `iv < n`, with `n` defined outside the loop, and leaves on the other edge;
`iv` is a header φ stepped by one; and its blocks hold only ops that move or resize no
array (scalar ops, loads and stores in place, cells ops, `byte_at`, refcounts). Every
`Index` / `StoreIndex` on an array defined outside the loop, at an index
`c * iv + k + m1 * v1 + ...` (`1 <= c <= 2^16`, `|k| <= 2^20`, at most four values `v`
from outside the loop with `|m| <= 2^16`), is covered: `g[r * w + j]`, `o[n + i]`,
`o[2 * n + i]` (`affine_walk`: adds, subtracts and multiplies by a constant, also ones
the loop computes itself, on a path it may not take). All of an array's accesses
must use one view kind (words, packed bytes or float32 singles). A packed byte
read qualifies only when the loop has no element stores. Even a store through
another name could widen the byte array to words and invalidate its pointer.

A dispatch block in front of the header tests `start >= 0 && n > start && n <= 2^40`,
`|v| <= 2^40` for each value `v` an index reads from outside,
and for each covered access `c * start + k + ... >= 0 && c * (n - 1) + k + ... < len`, with `len`
the length of the selected view (zero for a different storage kind). When
the test passes, a copy of the loop runs with direct byte loads
and constant-true word and singles view checks. It computes
the index without overflow checks (`GuardLoop::no_overflow`: with the counter and every
value read within `2^40`, no step of it passes `2^61`). Otherwise the
loop runs as written, checking each access and panicking where the program would. Code
outside the loop that jumps to the header goes to the dispatch block instead; the
loop's own back edge stays in its copy. The dispatch block takes a view again only
when the loop's entry may have dropped it; a definition of the view's variables there
would make them φs of every loop around this one, and cost those loops registers. A
loop that starts where a vector loop stopped runs its last few lanes and gets no
guard.

The guard also decides a range check of the body (`GuardLoop::checks`): a block
ending in a branch on `c * iv + k < x` or `>= x` (signed or unsigned, `x` from
outside the loop) whose out-of-range arm never returns, as a `SharedBuffer`'s
`get` and `set` check their index before the panic. The dispatch block tests
`c * start + k >= 0 && c * (n - 1) + k < x`, and in the copy the block jumps to
its in-range arm (`known_arms`). A check whose arm does return is the
program's own logic and stays.

## Element updates checked once

`o[i] = o[i] + x` outside a guarded loop reads `o[i]` and then stores to it: one
`Index` and, later in the same block, a `StoreIndex` of the same array and index
value and the same view kind (words, or float32 singles), with only ops between
that move no array and touch no other element of it (`rmw_segments`, the
whitelist of `guard_step`, shared with [loops checked once](#loops-checked-once)).
The element is checked once, in front of the read (#3222): in view, a copy of the
ops from the read to the store runs with neither access checked; otherwise the
copy as written runs, the slow path (cold) checking, refilling a view and
panicking as each op would. Both copies join after the store.

Cranelift's egraph places a pure value where it is used, so math from outside
the segment (a `Bin`, `Cmp`, `Unary` or `Cast` result) that the segment reads
and something outside it reads too would be computed in the copy that ran and
again after the join (a float32 mixer's `lp` and `lp * g`, three times a trip).
`segment_shared_math` finds that math, other than the update's own index, which
the test already computes in front of the copies, and a float32 rounding of
something that is not math. `Lower::anchor` stores each value, in front of the
test, to a stack slot of its own that nothing reads: a store stays where it is,
so Cranelift computes the value there, once, and the copies and what follows
them reuse it. An update later in the same block that reads the same value
needs no second store. Each value gets its own slot because Cranelift drops a
store to a slot that is stored to again before any load.

## Constant branches and one-value parameters

Before Cranelift's own pipeline, `compile_job` folds every `brif` on a
constant into a `jump` (`fold_constant_branches`) and then drops each block
parameter that every reachable edge passes one value, or itself
(`remove_trivial_params`, to a fixed point, after removing unreachable blocks).
Lowering's variables (a view's pointer and lengths, a float32 value) get
parameters at every merge with a path that defined them again: a guarded access
emits a branch on a constant true whose other edge refills the view. Left alone,
the variables stay parameters of the loop header after the egraph folds the
branch, and the register allocator stores a loop invariant to its stack slot on
every trip. Cranelift's `remove_constant_phis` runs before the egraph, and keeps
a parameter whose one value is itself a parameter.

## Loop rotation

After those two, `rotate_loops` moves a loop's test to its bottom: when a header
holds only ops that neither trap, load, store nor call (at most 12) and ends in a
`brif`, has one back edge (a `jump` from a block it dominates) and an in-loop target
that only it enters, the back edge runs a copy of the header's ops and branches to the
loop's target or out itself. Each header value the loop reads becomes a parameter of
the in-loop target. Code past the exit may read the header's parameters (a loop
variable's final value) when the exit has no other way in and the loop is not in a
nest; they become the exit's parameters. In a nest, regalloc2 shuffled the registers
of the inner loop's carried values on every trip to meet those moves
(`licm_nested_chains` +39%), so such a loop is left alone, as is one whose exit reads
a value the header computes. An exit with other ways in (a back edge
`thread_loop_exits` sent there) is fine when it reads nothing. The hot loop is then its blocks with one
compare and branch at the bottom. A separate test block is where regalloc2 splits a
loop-carried live range: it kept invariants in a stack slot in the header and in
registers in the body, and stored each back on every trip.

## Starting a program

`coil-host/src/native.rs` runs a program in this process: `coil_native`'s JIT compiles
its bodies and the runtime's into one module (or takes both from the code cache), and
the runtime's start function walks the startup and calls the entry. The runtime
answers everything the code asks for: calls of function values, host natives,
finalizers, tasks, generators, threads, auto-par workers and FFI callbacks. When the
code does not cover the program, `coil` stops with the bodies that are missing: no
second engine takes over. An AOT object holds the same, and the link passes
`--gc-sections` (`-dead_strip` on macOS), so code nothing references is left out of the
executable. A thread or an auto-par worker starts in `rt.coil` too, on a context and heap
of its own.

## Inline allocation

An `Alloc` of a fixed-size bump-allocated object (an enum variant or tuple, an enum object of
`PRODUCT_TAG`, of 1 to 4 words, an
instance of a class with 1 to 8 fields) does not call `coil_native_alloc` on its fast
path. A class of 5 to 8 fields (`INSTANCE_WIDE_FIELDS`) is *wide*: its words sit in
the tail of a slot of its own size class (`ObjInstance::wide_layout`), and its store
is a spill whose pointer names that tail (written as the image is: `self_ptr`) and
whose capacity is `0`, so field access takes the spill path and nothing is
`malloc`ed or freed beside the slot. The runtime's allocation moves such an
instance's words there too, so every wide instance takes a wide slot; a slot
`RcReuse` kept (a narrow one) is never taken for one, nor a wide one kept. Native code loads the heap's gate, and for an instance tests its type's bit in the
finalizer types (a type with a `drop` stays old). It then bumps its size class's cursor
(`Bump`, boxed in the slab, indexed by a class fixed for every heap), writes the slot's
image with the payload words in place, and adds the object to `alloc_bytes` and
`live_count`. A full chunk, a closed gate or a `drop` type falls back to the helper,
which refills the chunk and sets `gc_due` when the cycle collector is due, so it still
runs at a safepoint on time. A free pushes the slot on its class's free list inline.
The last owner of a young string (inline, or a view of a buffer another string still
holds) is freed in place the same way, by `coil_rc_last`, a function each module defines
once and every decrement site calls ([memory.md](memory.md), "The allocator").

`string_slice_bytes` of a string whose bytes are in view (`str_views`) makes a result of
up to 30 bytes in place (`slice_in_place`): when
`0 <= a <= e <= len` and both ends are on character boundaries, it bumps or pops a
string-class slot, writes a young empty inline string's image, the length byte and the
bytes, and counts it. Anything else (an end the host clamps or reports, a longer result,
a closed gate, a spent chunk) takes the host call.
`from_bytes` and `from_bytes_take` of a byte-storage array of up to 30 bytes, all
below 0x80, make their string the same way (`string_from_bytes_in_place`, sharing
`inline_string` with the slice): ASCII is UTF-8 with no further check, and the
string's word is the result's `Ok` niche. A longer, non-ASCII or word-stored buffer
takes the host call.

The images come from `common::rt_layout::inline_object`, the same constants
the runtime reads the object by. `COIL_NATIVE_INLINE_ALLOC=0` at compile time turns
the fast path off, for A/B runs. Arrays, closures, generators and `drop` enums always
take the helper.

## Inline field access

`ProductLoad`, `MatchPayload` of a boxed enum (a `JumpIfMatch`'s payloads too) and
`HeapFieldStore` work in place. An instance's fields and an enum's payload (a
tuple's items) are one store at one offset (`EnumPayload`, at 8), so one read
serves every product. The offsets come from `common::rt_layout`: where the header keeps the kind and generation
bytes, where the store sits, its `Inline` and `Spill` tags, the inline length byte
and slots, and the `Vec` pointer and length words of a spilled store. Native code
checks, in order, that the object is not null, that its kind is an instance or an
enum (one test: the two kinds differ in one bit; a store takes instances only), for
that the store is inline or spilled, and that the slot is under
the length. It then loads or stores the slot word. A failed load check is a
compiler bug and bails, a panic, with no helper call. A failed store check calls
`_set_field`, which panics as before.

## Map table ops

`HostInvoke`s of `map_find`, `map_upsert`, `map_put`, `map_live` and `map_len`
(`key_index::map_*`, [key-index.md](key-index.md), "Map tables") and of
`hash_string` run in place (`lower_map_op`), with the host call as the cold
path. A find or upsert runs in place only when its key mode is a constant
(after `eq_mode` folds) that the probe compares itself: `1`, words, or `2`,
strings. An upsert runs in place only where pushes may be written in place
(`ArraySlots::inline_push`: not in debug or `rc-check` builds).

- The table and the keys are read at the `array_slots` offsets (kind byte,
  words tag, pointer, length, capacity), as the inline `ArrayPush` reads
  them. A table must be well formed (`mask + 1` a power of two, the words
  long enough for the cells) and a candidate slot under the keys' length,
  or the op takes the host call. So a hand-made `Vec<int>` can never make
  native code read outside its storage.
- The probe loads one word per cell: `0` ends it, the high half is compared
  with the key's tag (`map_table::tag`, from the mixed hash), and the low
  half less one is the candidate slot. A find skips the tombstone test: a
  tombstone's slot is past any keys `Vec`. Then the key word. A string key
  whose word differs calls `coil_native_map_str_eq`, a leaf helper with no
  context, on a hash match.
- An upsert of an absent key writes the cell, the two counts and the slot's
  word, and bumps the table's length, as `map_table::add` does, when the
  cells stay at most half full and the storage has room. Otherwise
  (growth, a full `Vec`) it leaves everything to the native. The table's
  views are dropped after an upsert.
- A `map_put` (constant key mode, constant value mode `1` or `2`,
  constant `replace`) reads the map object's three fields with
  `product_slot_view`, checks each is an array (tag only), and takes the
  host call when any field's header has `FLAG_SHARED`: the native makes it
  unique. A hit with `replace` checks the slot against the values' length,
  stores the value and, for object values, counts the new one up and the
  old one down. A miss also checks that the keys and values are one per
  slot and have room, then writes the cell and appends both, counting
  object words. Growth takes the host call. The views are dropped after.
- `hash_string` reads the hash cached in the string's header
  (the kind byte, the hash word and its "set" bit). When it is not cached yet (a string just built, lowered or split)
  it reads the bytes in place (`inline_str_view`, below), hashes them in place under the seed in `NativeCtx::hash_seed`,
  8 bytes per folded multiply (`inline_hash_bytes`, as the runtime's
  `hash_bytes`), and caches `HASH_SET | h` in the header. Only a word that
  is not a string object itself calls the native.
- The probe's string key compare (on a hash match between two different
  words) reads two inline strings' 32 content bytes (tag, length, bytes,
  zero past the length) as four words in place (`str_eq`); a longer string
  calls `coil_native_map_str_eq`.
- `hash_combine` (a tuple's, record's or derived `Hash`'s parts) is two
  xors, a rotate, `imul` / `umulhi` and a shift in place, with the seed
  from `NativeCtx::hash_seed` (as the runtime's `hash_combine`).

A string's length and bytes are read in place too (`inline_str_len`,
`inline_str_view`): the content's tag byte says where its pointer and length
sit (inline: the length
byte and the bytes in the object; owned: the `String`'s words; shared: the
buffer pointer plus its header size and `start`, a 32-bit length). All three
are loaded and the right one chosen with `select`, no branch. `ArrayLen` of a
`heapref` that holds no array view, a `ByteScan` stream's view and
`hash_string` use them; a word of another kind calls `coil_native_len` / `coil_native_str_view`. Filling an array
view of a `heapref` that is not an array (a string, an instance) records
"no view" without calling `coil_native_view`. Not at the definition of a
value the body takes an element of (`Index`, `StoreIndex`, a `VecLoop` or lane
array): an array whose view is taken before a loop gets the plain call, as the
test's blocks there cost the loop registers (#3290, like #3115). Where the test
stays, its two ways meet in the state word only; the pointer and length are
read from the view slot after.

## Inline share

A copy-on-write share of a word (`Cow` with `unique` false and no field) sets
the object's shared flag in place, with no call (#2506): the word with its low
tag bit cleared, nothing for null, then the header's kind byte, and for a class
instance or an array (`KIND_INSTANCE`, `KIND_ARRAY`) an or of `FLAG_SHARED`
into the flags byte at `HEADER_FLAGS_OFFSET`. Any other word is left as it is. A share allocates nothing (`OpProps` of a share
`Cow`: no `allocates`, no `gc_edge`), so a body whose only copy-on-write op on
a type parameter is a share behind its `kinds` test stays without a GC poll
and with no helper call. `--cow-report` counts copies; inline shares are not in its summary line.

The reference count ops `RcInc` / `RcDec` change the count in place
([memory.md](memory.md), "The allocator"), behind a branch on the op's guard when it has
one. The last owner's decrement calls the release: what the object names loses an owner
in turn, and it is freed.

A pinned object (archive 8.2, [cow-calls.md](cow-calls.md), "Pinned objects") is
never marked: after the kind byte the share tests `FLAG_PINNED` in the flags byte
and, when it is set, branches to a cold block that calls `coil_native_cow`, whose
copy is the share's result. That helper allocates and never collects, so the share
stays no GC edge and allocates nothing as far as the body's `OpProps` go: a copy
it makes is counted, and the next safepoint collects. `CowPin` and `CowUnpin`
are inline or / and operations on the same flags byte, for a class instance or an
array only (null and other kinds: `CowPin` gives `0`, `CowUnpin` does nothing).
The pin test and its cold call are emitted only in the bodies that may run
while an object is pinned (`Plan::pins`, `pin_reach`): the bodies with a
`CowPin` and what they run. That is their calls and the function values and code
pointers they make. Once one of them calls a value, the host, a generator or
foreign code, it is also every body whose code is taken, and the `drop`s
when one allocates or frees. A pin is set and cleared by one body, on an object
that body writes in place and its caller made unique, so no other body can name
the object while the pin is set. A pin left set at an exit is stale: no in-place
writer of it is live, so a share that ignores it is right. Every body tests the
pin when the reach yields or calls a native that needs the runtime (the task
may park, and any task may run), and in a program that starts a thread. Elsewhere
the share is the one above. The call alone made each body with a share a non-leaf:
a stand-in `bbox` +14.5%, and `bint` at `--clone-budget 0` +2.2%. With one
`split` (which pins) in a `bbox` program, testing every body cost +14.2%. With
the reach it costs +0.15%.

In-place stores are compiled only into release builds without `rc-check`
(`ProductSlots::inline_stores`): debug and `rc-check` builds check epoch writes in
`GcData::as_mut`, which native code would skip. Loads are in place in every build.

## Operation semantics

| Operation | Native |
|---|---|
| int `+ - *` | `sadd/ssub/smul_overflow`, panic on overflow; a plain `iadd` / `isub` for a step `in_range_steps` keeps in range |
| int `/` | panic on `b == 0` and `MIN / -1`; `sdiv` |
| int `%` | panic on `b == 0`; `x % -1` is `0`; `srem` |
| `<< >>` | panic unless `0 <= b < 64`; `ishl` / `sshr` |
| float `% **` | Rust `%` / `powf` through a helper |
| float `!=` | true when unordered (Rust `!=`), `==` / `<` ordered |
| `float as int` | `fcvt_to_sint_sat` (Rust `as`: saturating, NaN is 0) |

`mir::in_range_steps` (`compiler/src/mir/int_range.rs`) lists the int steps
that cannot overflow: `x + c` or `x - c`, with `c` a constant, where a branch
edge bounds `x` on the side the step moves toward. `x < y` bounds `x` by
`y - 1`, or by `int` max - 1 when `y` is not a constant. `x <= y` bounds it
by `y`, or by `int` max. A step by `c` is safe when the bound plus `c` is
still an `int`, so `i + 1` under `while i < n` never needs the check. The
fact holds in the blocks the edge's target dominates, where the target has
that edge as its only way in. Native code adds these steps with no
`sadd_overflow` and no bail branch (#2127).

## AOT `coil package`

`coil package` links a native executable by default (`--no-aot` or `--runner` package
the [runner](#runner) instead):

This is a build for the host. `--target TRIPLE` builds for another one: the ISA from the
triple, and a link with lld and that target's kit instead of `cc`
([cross-targets.md](cross-targets.md)).

1. The build captures MIR; `coil_native::aot()` lowers it with `cranelift-object` (PIC)
   into `program.o`, for the host's target and the CPUs `--target-cpu` names
   (`common::TargetCpu`, `coil_native::aot_isa_builder`): `baseline` by default
   (x86-64-v3, Haswell and later; Armv8.0 on aarch64, on macOS with what every Apple
   silicon CPU has), so an executable runs on a machine other than the one that packaged
   it (#3156); `x86-64-v2` or `x86-64` reach older and Atom-class x86 CPUs; `native` the packaging CPU's every feature (what the JIT and code images
   always take); or a Cranelift CPU or level such as `x86-64-v3`, with the features it
   implies that Cranelift's presets leave out (AVX under AVX2, which VEX encodings and FMA
    need). The object defines `coil_aot_package` / `coil_aot_package_len` (the program's
   data, below).
2. The runtime is the one written in Coil, compiled into `program.o` itself
   ([coil-runtime-aot.md](coil-runtime-aot.md)); `cc` links that object with the C
   library alone. A release's `coil` also carries that runtime as MIR
   (`scripts/embed_runtime.py`), which its first run would compile otherwise.
   `--strip-symbols` (`debug` by default, `none`, `all`) sets what the linker strips:
   the program's DWARF (which `none` keeps for a native debugger: embedding.md, phase 6),
   then the symbol table. Coil's backtraces read the program's own line table (`-g`), so
   stripping keeps them. The object defines `main` when the program has one. The
   executable does not read its own file.

`coil_aot_package` is `common::linked_package`: the archive, the native lock and a
trailer with `PACKAGE_FLAG_LINKED`, whose `archive_offset` counts back from the trailer.
The symbol is 16-byte aligned and the archive comes first, so rkyv reads it in place.
`common::find_linked_package` finds it from outside the program, for `coil natives dump`.

### Native start

An AOT executable starts in its own code. `coil package` adds a body, `__start`
(`coil_native::start_body`, `common::NATIVE_START_NAME`), that runs the program's
startup in order (each `Init` a call and a `StoreStatic`, each `Call` a call, each
`Restore` a call of host native `startup_restore`, `HostOp::Restore`, which the driver
runs) and then calls `main`. Its id is past every body's. The payload is then data only:
its `startup` is empty and its `main` is `__start`, so the driver calls one body and walks
nothing. A panic's backtrace leaves `__start`'s frame out (`Locator::native_site_line`).
The JIT runner and `coil FILE` keep the startup list.

`--emit` stops before the link. `--emit obj` writes the object: `cc app.o` makes the program, with your own objects beside it. `--emit lib`
puts the object in an archive with `ar` (`AR`):
one input for the link. A program with a `main`
makes a Coil program, as before. One without is a library for a host application whose own
`main` starts the runtime (`coil_runtime_new`) and calls the program's `extern fn`s; each
is a C symbol of its name, a thunk like a callback's that calls `coil_native_export`
([embedding.md](embedding.md)). Either way `--emit` also writes a C header beside the
output (`libgame.a` and `game.o` get `game.h`): the runtime's embedding API and a
prototype per `extern fn`. `extern` blocks named with `--link-static` stay undefined
symbols for that link. `coil package` prints the link line.

A body native code refuses is an error naming it and why, at package time on both kinds
of executable. No source program reaches one today: parameters, captures, generator
arguments and live words have no limit in native code, and the corpus reports no
refusal. If the object or the link fails (no `cc`) the package fails
and says so: the runner is several times larger, so it is packaged only with `--no-aot`.
On Windows `cc` is a mingw toolchain's. On Linux and Windows the link uses lld when `cc -fuse-ld=lld` works, else
the default linker; a `--link-arg` naming `-fuse-ld` picks it instead. On Linux lld is
about 40 KB smaller. On windows-gnu it is what drops unreached code at all: GNU ld's PE
script keeps every `.pdata` entry, each names a function, so `--gc-sections` keeps every
function. MSYS2 has lld as `mingw-w64-ucrt-x86_64-lld`.
`.github/workflows/native-platforms.yml` runs every way a program starts on macOS and
Windows, for a pull request into a feature branch that changes more than `self-hosted/`,
documentation or the corpus.

## Compiling in parallel

`define_all` lowers bodies in order (it declares what they call in the module, and site
numbers come from that order) and hands each function to `compile_while`, whose threads
compile it as soon as it is lowered. Functions do not depend on each other, and results
go back in submission order, so the code is the same on any number of threads:
`COIL_NATIVE_THREADS` sets the most, and `the_code_is_the_same_on_any_number_of_threads`
holds it to that. A program of under 32 functions stays on one thread, and more than
8 threads only contend, as lowering is what compiling then waits for. `coil package`
compiles the same way.

## Code cache

Compiling is nearly all of a program's start: for `spool` (574 bodies), 335 ms in
Cranelift and 110 ms lowering, against 5 ms decoding the MIR and 3 ms planning. So `coil
FILE` and `coil run` keep the code in `~/.cache/coil/code` (`src/code_cache.rs`) and a
repeat run loads it: 482 ms becomes 9 ms there. `--no-build-cache` skips it. Neither
`coil test` nor a JIT runner uses it.

- **Key:** sha256 of the MIR section, the build id, the host's target and CPU features
  (`coil_native::image_fingerprint`) and every `COIL_*` variable. A hit skips decoding.
- **Entry:** a code image (`coil-native/src/coil_jit.rs`, `image.rs`): each function's bytes and
  relocations, and the module's data objects. `load_coil` declares the same
  functions in the same order, so `FuncId`s match, and hands the bytes to
  `define_function_bytes`, which relocates them for this process. Code holds no
  addresses of its own: the AOT object relocates the same lowering.
- **Damage:** the image carries a sha256 of itself. One that does not load warns, goes,
  and the run compiles. Machine code is not checked otherwise, so the directory is
  `0700` and a hit trusts its owner, as running their own binaries does.
- **Size:** at most 256 entries, least recently used first, as the build cache.
- **Functions:** a program with no entry (new, or edited) still finds single functions in
  one file beside them (`coil_native::FuncCache`), on the runtime written in Coil. A
  function's key is a digest of its Cranelift IR and the target's flags, with the names it
  calls left out, so the runtime's few hundred functions are compiled once per build of coil,
  and an edit compiles what it changed. The front end and lowering still run. The file keeps
  what the last runs used, up to 24 MB. `COIL_NATIVE_STATS=1` says how many were found.

`coil test` runs every case of a file but the first from an image, so the corpus
covers the path.

### Runner

`coil-embed` maps code and runs it. `coil package --no-aot` compiles the program with
the runtime written in Coil, as `coil FILE` does but for the target and the CPUs of
`--target-cpu`, and appends the module (`coil_native::coil_image`) after the runner's
image. At start the runner maps it (`coil_cli::embedded_image`, `coil_native::load_coil`),
opens the libraries the package's native lock names, and calls its `main`; nothing is
compiled. Nothing about it needs `cc`, so it is what a host that cannot link gets. A body
that does not compile fails the package. An AOT package has its code in the executable.

### Code alignment

Every native function, AOT or JIT, starts on a 64-byte cache line (`aligned_isa`:
Cranelift's `log2_min_function_alignment`, the larger of `TEXT_LINE` and the ISA's
preferred function alignment), and the AOT object's code section starts on one and is
rounded up to one (`pad_text`). Before #3182 functions took the least alignment their
code needed (one byte on x64), so a change that resized one function moved the loops of
every function after it within the cache lines and fetch blocks, and the runtime linked
after the program's code moved with the program's size. Benches then swung 10-30% with
the same instructions.

Measured on main c5e153b (2026-12-08, 4-core Xeon, x86_64 Linux): 86 `examples/perf`
benches of 40 ms to 1.5 s, each packaged with 0, 8, 24, 40 and 56 bytes of dead code
before the program's functions and run 7 times. The spread of the fastest run between
those builds fell from a median of 7.2% to 2.1%; 33 benches spread over 10% before,
and the ones over 10% after were those with a run-to-run spread as large.
`result_try_churn`: 25% -> 0.9%; `inherent_pair_param`: 17% -> 2.5%;
`generic_field_pair_store`: 44% -> 11%. Cranelift's preferred 32 bytes took the median
to 4.2% only: on x86 a hot loop's time still changed with its function's place modulo
64. The padding is about 32 bytes a function: a program's code grew 0.2% (median); 63 of the
86 executables kept their size and 23 grew by one 4 KB page.

What alignment does not fix: a loop's place inside its own function. Cranelift aligns
no block, so a change inside a function, or one that inlines into it, still moves its
loops, and one function can sit in a slow place for good. Compare instruction counts
(callgrind) when a change moves the function being measured.

### Static `extern` libraries

`coil package --link-static [STEM=]PATH` (repeatable) links a static archive for the
`extern` block that names `STEM` (from the file name when omitted: `libsum.a` is
`sum`); `--link-arg ARG` passes linker arguments after the libraries. Both need the AOT
executable (an error with `--no-aot` / `--runner`, or when linking fails). Preparing the
archive is the build tool's job (spool); the compiler takes paths only.

- The compiler lists each `extern` function as `(library, symbol)`
  (`Pipeline::extern_symbols`); `link_aot_executable` keeps those whose library stem is
  linked and hands them to `coil_native::aot`.
- The object imports each symbol and calls it directly; `cc` links `program.o`, the
  archives, then the link arguments. There is no file to open, pin or grant at run time
  (compiling the `extern` block took `--allow-dload`).
- The native lock and `--check-native` skip linked stems.

### Shared `extern` libraries

Where `Target::links_shared_libraries` says so, an AOT executable links each shared
library an `extern` block names that has an `--ffi-native` row (not a system library,
not `--link-static`) at link time:
`package_app::shared_links` picks them and checks each file's sha256
(the native lock's) against its `--dload-pin`, failing the package on a mismatch.
Their functions are
imports like a static archive's, so at start the loader binds them, nothing checks a pin
for them (trusted by name), and the natives cache is not searched. The
lock keeps their rows, for `coil natives dump` and the tools that ship the files.

- **ELF** (not musl): `cc` gets `-L DIR -l:FILE` (so `DT_NEEDED` is the soname, or the
  file name when there is none) and the run path `$ORIGIN:$ORIGIN/lib`.
- **macOS**: the link takes a text stub (`macos_stub`) in the
  library's place, which names it `@rpath/FILE`, and the run paths `@executable_path` and
  `@executable_path/lib`. A dylib names itself with the path it was built for, and the
  linker would copy that. The stub needs no Apple tool, so cross links work the same way.
- **Windows**: the linker makes the imports from the DLL itself.
  The loader looks beside the executable and on `PATH`, not in `lib/`.

## Where the pieces are

| Piece | Place |
|---|---|
| MIR capture for a backend | `compiler/src/mir/native_capture.rs`; exported as `compiler::native_mir` |
| Lowering MIR to Cranelift, JIT | `coil-native/src/lib.rs` |
| `NativeCtx`, object layouts, trap codes | `common/src/rt_layout.rs` |
| Helpers, host natives, start | `compiler/src/prelude/rt.coil`; compiled by `coil-runtime` |
| Engine choice | `--engine` in `coil-args`, `coil-host` |
| Archive section | `coil-native/src/section.rs`, `compiler/src/mir/archive.rs`, `ArchivedProgram::native_mir` |
| AOT object | `coil_native::aot` (`coil-native/src/lib.rs`), `src/package_app.rs` `link_aot_executable` |
| AOT runtime | `compiler/src/prelude/rt.coil`, `src/package_app/coil_runtime.rs` |
| Module setup | `compiler/src/codegen/module_setup.rs` |
| Running in process | `coil-host/src/native.rs`, `coil-native/src/coil_jit.rs` |
| Count ops, safepoints | `compiler/src/mir/rc_insert.rs`, `coil-native` (`emit_hook` over `mem_rc`, `epoch_mark` / `epoch_check`) |
| Static and shared `extern` libraries | `--link-static` in `src/cli.rs`, `src/package_app.rs` (`LinkInputs`, `shared_links`) |
| Tests | `tests/native_jit_cli.rs`, `tests/package_cli.rs` (`aot_package_links_extern_libraries_statically`) |

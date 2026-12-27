# C ABI layer: extern calls without libffi

Status: **done** (steps 0-5). `common::c_abi` places every argument;
compiled code calls C directly for every shape (structs with pointer and
lending fields, also by `mut`; string lists; calls of up to 512 words);
the runtime's calls and callbacks go through Cranelift stubs and thunks;
no binary we ship links libffi.
Decided 2026-12-15: **Cranelift everywhere**. Compiled code lowers every
call shape directly, and the MIR interpreter JIT-compiles a small call stub
per signature (and a thunk per callback) with the same lowering. No
hand-written call trampoline, no libffi.

Goal: every call an `extern` block (or an `extern fn(...)` value) makes, in
every engine that can make one, goes through Coil's own C calling-convention
code, so `machine` no longer depends on
libffi. The `coil-ffi` package (its own `coilffi.c` shim with libffi and
`dlopen`, for signatures built at run time) stays as it is: it is a separate
library a program opts into, not part of the runtime.

## Where extern calls go now

| Engine | Path |
|--------|------|
| Native (JIT `coil run`, AOT `coil package`) | `direct_extern` places every shape by `common::c_abi::classify`; Cranelift calls the C function at the address module setup stored |
| Native, an argument tuple (`MirFfiOp::Invoke`: past 512 words, or an arity `hir_mir_ffi` cannot check) or a signature `direct_extern` cannot place | `coil_native_ffi` → `Runtime::ffi_call` / `ffi_invoke` → `invoke_extern` → the Cranelift stub for the signature. An AOT executable has no code generator for stubs: `coil package` refuses such a program and points at `--no-aot` |
| MIR interpreter (`--engine mir`, `coil debug`, `coil test --engine mir`) and comptime in `coil` | every `ExternCall` → `invoke_extern` → the stub |
| No native engine (comptime in a bare compiler, `coil-mir-interp` alone) | "extern calls need the native engine" |
| wasm | `machine/src/ffi/nolib.rs`: `FfiError::Unsupported` |

Callbacks the runtime's call passes are the engine's thunks
(`make_callback`); compiled code passes the thunks it compiled with the
program, or one `coil_native_cb_fn` makes at run time.

## Typed pointers (`ptr<T>`)

`ptr<T>` is a `Ty::Con` named by its pointee (`ptr<int32>`,
`ptr<geom::Node>`, `ptr<ptr<uint8>>`; `typechecking::ty::PTR_TO_PREFIX`),
classified `Opaque` like `ptr`, and passed with `tag::PTR`: the pointee is
the type checker's alone, so no FFI tag or archive format carries it. An
`extern struct`'s `ptr<T>` field keeps its type in `CStructDef::typed_pointers`.

`p.read()`, `p.write(v)`, `p.at(i)` and `p.is_null()` are rewritten by HIR
build (`ptr_method`) into `mem::raw` load and store natives at the address
(bound once through a `match`, whose value a field read can take apart),
with the target's C layout (`HostGrants::target_ptr_bytes`), so every engine
lowers them as it lowers `mem::raw`. The address converts between the
pointer and an `int` word only there (`HirKind::Cast` between a C pointer
word and `int`). `ptr::null()` is the cast of `0`.

`ffi::out()` takes its `ptr<T>` from the type its place expects (the
checker's `expected_here`; with none it is an error, E0119) and needs the C
grant `read` takes. HIR build (`out_cell`) gives each call site a hidden
`int` local, the cell's address: the site allocates `C size of T` rounded up
to whole words from `mem::host` the first time it runs in a call of the
function, zeroes it with `mem_store64` each time, and hands it out cast to
the `ptr<T>`. `free_out_cells` sets the locals to 0 on entry and adds a
`defer` that frees each one handed out, so a cell lives as a C local does:
one per call site and call, the same one each time round a loop, freed on
every way out of the function (lambdas, tests, static initializers and
top-level code too).

`extern struct` layouts take the target's pointer width
(`common::compute_c_struct_layouts_for`): 4 bytes on wasm32.

## Where extern calls went before this work

`MirInst::ExternCall` carries the declared signature (`MirExternSig`: tags,
struct layouts, variadic tags). What runs it depends on the engine:

| Engine | Path | libffi? |
|--------|------|---------|
| Native (JIT `coil run`, AOT `coil package`) | `coil-native` `direct_extern` classifies the signature (`CAbi`: SysV64, Win64, Arm64 / Apple) and Cranelift calls the C function at the address module setup stored | no |
| Native, shapes `direct_extern` refuses | `Lower::runtime_extern_call` → `coil_native_ffi` (`FFI_OP_CALL`) → `Runtime::ffi_call` → `invoke_via_libffi` | **yes** |
| Native, `MirFfiOp::Invoke` (a call of more than `EXTERN_CALL_MAX_WORDS` words, or one `hir_mir_ffi` cannot flatten) | `coil_native_ffi` → `Runtime::ffi_invoke` | **yes** |
| MIR interpreter (`--engine mir`, `coil debug`, `coil test --engine mir`) | every `ExternCall` → `coil_native_ffi(FFI_OP_CALL)` → `invoke_via_libffi` | **yes** |
| Comptime | runs on the MIR interpreter: an extern call it reaches takes the row above | (as above) |
| wasm | `machine/src/ffi/nolib.rs`: `FfiError::Unsupported` | — |

The shapes the native path still sends to the runtime (checked against
`direct_extern` and `cb_call_ok` on main 5bfa22d):

1. A struct argument or result with a field that is not a number or bool
   (`ptr`, `string`, a lending `readonly` field, `Vec<..>`): the runtime packs
   it (`ffi::Lends`).
2. `Vec<S>` / `readonly S` / `mut S` of such a struct.
3. AArch64: a struct that does not fit in the registers left (the direct path
   does not lay structs out on the stack).
4. x86-64 System V: a variadic call that uses every integer and vector register.
5. A struct after `...` (variadic tail).
6. A call of more than 64 words, or an arity the flattening refuses (`Invoke`
   on a tuple).
7. In a program that may call back (`may_call_back`), a call whose shape has no
   `coil_cb_call_<k>` trampoline or whose callback has no thunk.
8. `CAbi::Other` (no current target).

libffi itself is reached from five places in `machine`:

- `ffi/call.rs`: `prepare_cif` / `prepare_variadic_cif` (`Cif` per declared
  function, per `extern fn` signature in `at_calls`), `invoke_via_libffi`
  (`cif.call`, `ffi_call` for struct results).
- `ffi/mod.rs` `register_on_library`: **every** `FfiDeclare` prepares a CIF,
  also when native code will only ever call the function directly. So any
  program with an `extern` block links libffi, unless `coil package` takes the
  `coil_ffi_link_linked` path (all libraries linked, no runtime call, no
  `Invoke`).
- `ffi/closure.rs` `make_callback`: a libffi closure per (function,
  signature) for callbacks the runtime's call passes (interpreter, and native
  calls of shapes 1-7 above). The foreign-thread fallback
  (`foreign.rs`, `driver_bound_here`) runs through these closures.
- `ffi/runtime.rs` `probe_system_libffi` (diagnostic only).
- The AOT link: `coil_native::libffi_imports` / `AotEntryPoints::libffi_stubs`
  define the `ffi_*` symbols as traps so an executable that needs no runtime
  FFI pulls no libffi member (#2907, windows-gnu).

libffi comes from `libffi-sys` built from its bundled C sources by `cc`: every
host and target build of `machine` compiles C, which is the one C build step
the runtime has (besides the link itself).

## Why

- **One ABI implementation.** Today native code has its own classifier
  (`direct_extern`) and the runtime has libffi's. They must agree (callbacks
  cross between them; the interpreter and native code must print the same
  thing), and the native one refuses shapes 1-8, which then take libffi
  through the runtime, 7x-40x slower (`native.md`: 18 ns direct against 400 ns
  through the runtime for a 16-byte struct). With one classifier and one
  Cranelift lowering, the interpreter makes exactly the call native code makes.
- **AOT executables without libffi, always.** Today only
  `coil_ffi_link_linked` programs drop it (`examples/ffi_sum.coil`: 1,045 KB
  against 905 KB on that path, libffi part of the difference). The windows-gnu
  trap-stub machinery (#2907) goes too.
- **Build and cross targets.** `libffi-sys` compiles C with the target's C
  compiler for every build of `coil` we ship. Without it the runtime builds with `cargo build --target` alone.
- **No libffi closures.** Callbacks become Cranelift thunks, as compiled code
  already has them.

Syscalls are no substitute here: extern calls go to C libraries (SQLite, SDL,
Vulkan), not the kernel, and only Linux keeps its syscall numbers stable.

## Design

### 1. The classifier: `common::c_abi` (step 0, done)

`classify(abi, params, variadic, ret) -> CallPlan` places every argument and
the result: `ArgPlan::Direct` pieces (bytes of the value into a register or a
stack offset, with how a wider slot is filled), `ArgPlan::Indirect` (the
address of a caller-made copy) and `RetPlan::{Void, Direct, Indirect}`, plus
the stack size and the vector registers used (System V's `al`). It covers
x86-64 System V (eightbyte classes, all-or-nothing registers), Windows x64
(positions, 1/2/4/8-byte structs in a register, others by reference, the
shadow space, a variadic `double` in both its XMM and GPR), AAPCS64 (HFAs,
structs up to 16 bytes in `x` registers, larger by reference, `x8` for
indirect results, no back-filling after a value goes to the stack) and Apple
arm64 (named stack arguments at their natural size and alignment, variadic
ones in 8-byte stack slots). A struct is described by its flattened scalar
fields; C arrays inside structs flatten the same way (`flat_c_struct_fields`).

Checked by `common/tests/c_abi_cc.rs` against the C compiler itself: a
generated C program calls an assembly probe that records every argument
register and the stack, with 700 random signatures (0-13 parameters, structs
of 1-7 fields, HFAs, variadic tails) and 250 results through a second probe.
Locally it passes with gcc and clang on x86-64 and with
`aarch64-linux-gnu-gcc` under `qemu-aarch64` (`COIL_ABI_TARGET=arm64`,
several seeds). Windows x64 and Apple arm64 have unit tests only; step 1
puts them under the Windows CI jobs and the macOS opt-in jobs.

### 2. Compiled code covers every shape

`direct_extern` is rebuilt on the plan (which Cranelift `AbiParam`s, which
`StructArgument` / `StructReturn`, which variadic thunk), then each shape
that falls back today is lowered directly:

| Shape (above) | Direct lowering |
|---------------|-----------------|
| 1-2: struct with a `ptr`, `string` or lending field; `Vec<S>` / `readonly S` / `mut S` of one | done (step 3): the runtime still builds the C bytes and the lends (the host's `FFI_STRUCT_PACK` falls back to `ffi::pack_struct_lending`, its `Lends` kept in `DirectCopies` until `coil_native_ffi_done`); native code passes the bytes per the plan. `mut S` of such a struct is direct too (step 4b): its write-back (`FFI_STRUCT_INTO`, `unpack_struct_into`) is the runtime call's, which keeps a lending field's data |
| 3: AArch64 struct that does not fit the registers left | an *image* call (done, step 2): every argument register is a parameter (zero where the plan leaves it free), then the stack arguments as 8-byte words copied from a buffer laid out at the plan's offsets, which Cranelift passes in that order. Apple arm64's packed stack arguments (sized integers at their own size) go the same way |
| 4: SysV variadic call using every integer and vector register | an image call through `coil_native_va_call_p` (done, step 2): the caller puts the C function's address in the pinned register (`r15`, callee-saved in C) for the call alone; the thunk sets `al` to 8 and jumps |
| 5: struct after `...` | none needed: the checker tags a record after `...` as `int` (`ffi_tag_from_ty_static`), so no struct reaches a variadic tail. Sized integers and `uint64` after `...` (refused before) are promoted to a word (step 2) |
| 6: more than 64 words | done (step 4b): `FFI_CALL_MAX_WORDS` (and with it `EXTERN_CALL_MAX_WORDS`) is 512, room for the 127 parameters C promises with a variadic call's tags; a direct call passes any number of stack words. `Invoke` on a tuple stays only past that and for an arity `hir_mir_ffi` cannot check, and goes through the runtime's call, on the stub (below) |
| 7: program that may call back | done (step 4b): every shape the program's compiled bodies use already has a trampoline; a callback argument whose function is not a `CodePtr` of the calling body gets its C pointer from `coil_native_cb_fn` at run time (`make_callback`: step 4's thunk where the stubs are installed), one per body and signature, kept for the process, and runs through `coil_native_callback` like a compiled thunk. The checker takes only a top-level function's name as a callback argument (E0403), so source code does not reach this today |
| 8: `CAbi::Other` | no current target; `coil package` refuses it |

### 3. The interpreter: call stubs and callback thunks JIT-compiled

Done in step 4, as below with these differences: the hook is
`machine::ffi::install_call_stubs(stub_maker, thunk_maker)`, which `coil`,
`coil-test` and `coil-embed` call at start (`coil_native::install_call_stubs`).
A stub is `extern "C" fn(addr, args: *const *const u8, ret: *mut u8)`: one
pointer per argument to its bytes (the runtime's packing is unchanged:
`invoke_via_libffi` builds the same storage and calls the stub instead of
`ffi_call`), made from the plan the same way as an image call
(`coil-native/src/stub.rs`), cached per `StubSig`. A thunk calls
`coil_ffi_thunk_entry` with a `ThunkState` (program, body, signature), one
per (program, body, signature), kept for the process. Without the hook
(`coil-debug`, `machine`'s own tests) libffi still runs until step 5.

`--engine mir`, `coil debug` and `coil test --engine mir` already carry
Cranelift (the memory strategy JITs its hooks there, `coil_native::strategy_entry`).
They install an **extern hook** in `machine`, as they install the FFI hook:

- `stub(sig) -> extern "C" fn(addr, words: *const u64, ret: *mut u64)`: a
  Cranelift function per signature, cached by its tags, that loads each
  argument word (struct arguments as pointers to the bytes the runtime packed),
  calls `addr` by the plan with the same lowering as compiled code
  (`direct_extern_call`'s body, factored out), and stores the result words.
  `Runtime::ffi_call` / `ffi_call_at` keep their argument packing (strings,
  lends, struct arrays, copy-back) and call the stub instead of
  `invoke_via_libffi`.
- `thunk(fn_offset, aux) -> code address`: the callback thunk compiled code
  emits (`thunk_body`), so a callback the interpreter passes runs through
  `coil_native_callback` and `Driver::callback` like a native one, also on a
  foreign thread (`foreign.rs`). Kept per (function, signature), as the libffi
  closures are now.

The stubs live in the JIT's executable memory, made once per signature
(Cranelift compiles one in tens of microseconds). An engine with no hook
installed (comptime in the compiler, which cannot depend on `coil-native`; an
embedder running `coil-mir-interp` alone) gets a clear error from an extern
call: "extern calls need the native engine".

### 4. libffi out (step 5, done)

`ffi::call` keeps only argument packing: a declared function is its address
(`PreparedCall`, checked by `prepare_call` for a C convention), and
`invoke_extern` calls the stub. `ffi/closure.rs` makes only thunks.
`prepare_cif`, the libffi closures, `register_on_library`'s CIF,
`probe_system_libffi` with the packaged-app startup check,
`coil_native::libffi_imports` and `AotEntryPoints::libffi_stubs` are gone,
with the `libffi` dependency (left only as a dev-dependency of `machine`,
whose own tests stand in for the engine's stubs with it). `coil-debug`
installs the stubs. `coil_ffi_link_linked` stays (it still drops
`libloading`, the registry and the `dload` gate when every library is
linked).

An AOT executable has no code generator, so it cannot make a stub at run
time. After step 4b and the string lists, compiled code makes every extern
call a program can write itself; what is left for the runtime is an argument
tuple past 512 words or of an arity the compiler cannot check, and a
signature `direct_extern` cannot place (none today on the targets we
support). `coil package` refuses those (`coil_native::aot`) and points at
`--no-aot`, whose JIT runner has the stubs. `CAbi::Other` is refused the same
way: no target `coil package` builds for has it.

## Steps

Each step is one PR into `main`, with `.coil` tests (`tests/host`, `@needs
ffi`) per shape run on both engines.

| # | Step | Effort |
|---|------|--------|
| 0 | `common::c_abi` + the C-compiler check (this PR) | done |
| 1 | `direct_extern` rebuilt on the classifier; no behaviour change | done |
| 2 | Compiled code: shapes 3-5 (image calls for stack structs and Apple stack packing, the pinned-register variadic thunk, sized integers after `...`) | done |
| 3 | Compiled code: shapes 1-2 (lend-field structs packed by the runtime, called directly) | done |
| 4 | Interpreter: the extern hook, call stubs and callback thunks; `ffi_call`, `ffi_call_at` and `Invoke` on them | done |
| 4b | Compiled code: run-time callback thunks (shape 7), `mut S` of a lending struct, the 64-word limit (shape 6), all through the stubs. **Done** | 1-2 d |
| 5 | libffi removed; `coil package` refuses `CAbi::Other`; docs (`native.md`, `wasm.md`, `mir-interp.md`, `README.md`, `float32.md`, website FFI page); size and ns/call measured. **Done** | 2 d |

About **13-16 agent-days** for steps 1-5. Measure on each step:
`examples/ffi_sum.coil` and a `dload` example packaged size (`--strip-symbols
all`), ns per call for the micro benches in `native.md`, and `--engine mir`
extern call cost.

## Risks

- **ABI mistakes are silent.** A wrong register gives wrong numbers, not a
  crash. Mitigation: `c_abi_cc` against the C compiler, and every `.coil`
  extern test on both engines.
- **Platforms without a local check.** Windows x64 and Apple arm64 rely on
  unit tests until step 1 runs them in CI (Windows on every PR, macOS on
  `ci:macos`). AArch64 Linux has no runner; the classifier check runs under qemu (decision 1).
- **The interpreter needs executable memory** for stubs. It already has it
  for the strategy JIT (and `MAP_JIT` on macOS through the JIT).
- **Comptime and bare `coil-mir-interp` lose extern calls** they could
  make through libffi. Neither is known to make any; the error says why.
- **coil-ffi** is unaffected: a program using it still has libffi, from that
  package.

## Out of scope

- The `coil-ffi` package and its run-time signatures (Dimitar: stays as is).
- wasm: no dynamic libraries there.
- Capturing closures as plain C function pointers (without `userdata`).

## Decisions

Answered 2026-12-15: **Cranelift everywhere** (compiled code direct, the
interpreter on JIT-compiled stubs and thunks), no asm trampoline, no libffi.

1. **AArch64 Linux in CI.** *Answered 2026-12-15:* a CI job (`c abi
   (aarch64-linux, qemu)`, part of `ci ok`) runs `c_abi_cc` with
   `aarch64-linux-gnu-gcc` under `qemu-aarch64` from this PR on; later steps
   add the FFI tests from an `aarch64-unknown-linux-musl` cross build under
   qemu. (Intel Mac is x86-64 System V, the Linux x86-64 run; Apple Silicon is
   `ci:macos`.)
2. **Classifier home.** *Answered 2026-12-15:* `common::c_abi`, shared by
   `machine` and `coil-native`.

# Strict compiler handoff for #3488

These four small programs have no scheduler or task imports. They reproduce
the compiler-side requirements separately from the acceptance fixtures.
First observed with the strict compiler at 140aeefa; #3490 on `codex/runtime-free-aot` resolves them.
The task pass is off. No context library is needed.

From this directory, set `COIL` to the absolute path to the strict CLI and
`STDLIB` to the absolute path to coil-stdlib/src. Run each case separately.
For example, to inspect the typed error case:

```sh
case_name=typed_error
dir=$(mktemp -d)
cp "$case_name.coil.in" "$dir/$case_name.coil"
(
    cd "$dir" || exit 1
    unset COIL_EXPERIMENTAL_SCOPES
    "$COIL" --root "$STDLIB" --allow-write --allow-exit "$case_name.coil"
    COIL_RT_LIB="$dir/missing.a" "$COIL" package --runtime-free --no-build-cache \
        --strip-symbols none --fold-calls off --allow-write --allow-exit \
        --root "$STDLIB" "$case_name.coil" -o app && ./app
)
```

| Case | Hosted output | Strict observation | Compiler contract |
| --- | --- | --- | --- |
| show_only | 42 | Show__int__show block 0, unsupported return HeapRef, tag None, prior None | Return the managed string from an ordinary Show call and transfer or release its ownership at the consumer. |
| typed_error | failed | complete block 1, unsupported return I64, tag Some(1), prior None | Carry an enum with unit variants and a managed string through an outer Result. Match the active variant and release the payload exactly once. |
| outer_only | cleanup then done on separate lines | main block 0, Call to outer | Retain the integer return across the deferred println and run cleanup once. No Show call is involved. |
| static_owner | released | At 140aeefa, update reported a potentially unwinding operation in an owning frame; later #3488 heads classify the word accessors as non-unwinding and the app prints released once. | Classify only the fixed-slot word getter and setter as non-unwinding while they remain direct or relaxed atomic accesses. |

The typed error case deliberately uses a local enum. A complete task join
also needs the task pass to preserve Result<T, TaskError> as a value, and
scope must distinguish returning that value from its own failure. The
present projection rejects the tail `t.join()` before native code generation.
The local enum isolates one necessary compiler capability. Passing it alone
would not prove task parity. The same distinction applies to returning an
error from main and writing it to stderr.

Keep the existing typed entry, paired cleanup-chain exchange and shared
Cranelift FFI patches as documented in the parent README. No additional
runtime_free.c or FFI change is requested for sibling failure.

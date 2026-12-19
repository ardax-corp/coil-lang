# Experimental scalar thread package

From a checkout with the standard library available, use a native Linux
x86-64 GNU toolchain and run the following commands.

```sh
cargo build --locked -p coil
cp tests/runtime_free.coil.in /tmp/thread.coil
COIL_RT_LIB=/missing.a target/debug/coil package --allow-libc --runtime-free /tmp/thread.coil -o /tmp/thread
python3 - <<'PY'
import subprocess, tempfile
data = bytes(range(256)) * 4
with tempfile.TemporaryDirectory() as cwd:
    out = subprocess.check_output(['/tmp/thread'], input=data, cwd=cwd, env={}, timeout=30)
assert out == bytes((b ^ 37) & 127 for b in data)
PY
nm -u /tmp/thread
readelf -d /tmp/thread
strace -f -e trace=clone,clone3,futex,exit,exit_group /tmp/thread </dev/null >/dev/null
```

The executable uses the platform C startup, standard I/O and OS threads.
The compiler uses Rust and the existing Cranelift target ISA and calling
convention. To capture a GNU link map, set `CC` to an executable wrapper
that runs `exec cc "$@" -Wl,-Map,/tmp/thread.map`. There should be no
runtime archive, Rust startup, Coil driver or bootstrap service in this
link. Omitting `--runtime-free` selects the usual package path.

## Accepted program

The compiler checks unoptimized typed MIR, so even equivalent rewrites
can be refused. In a parameterless main, match a direct
`spawn(named_worker, scalar_expression)`. The worker takes and returns
an int. It can use constants, bitwise AND, OR, XOR and wrapping add,
subtract and multiply in a single block. Main can use those operations,
scalar comparisons, branches and loops. The only optional imports are
C getchar and putchar (with `--allow-libc`). C stream conventions apply.

Each successful spawn introduces an independent handle. Exactly one
join must consume it on each path before return or a loop back edge.
All incoming edges at a merge must agree on the set of live handles.
In particular, if a second spawn fails, the first handle still needs a
join. See `tests/runtime_free_handles.coil.in` for two workers joined in
both orders. Match results without inspecting error payloads.

Each adapter record has a worker and a caller reference. Creation failure
releases the unshared record immediately. Successful join publishes the
full result to the caller. A wait failure skips the read and releases
only the caller reference. The worker can finish safely. Win32 closes the
handle once after the wait attempt. A genuine invalid OS handle or failed
POSIX join may leave OS resources unrecoverable. No detached fallback is
attempted. Linux fault tests hold a worker through an injected wait error
and explicitly reap that test thread after checking the remaining reference.

There is no managed heap, panic handling, dynamic FFI, handle aliasing,
closure capture, shared spawn, detach, pool, embedding or worker-count
control. Unsupported MIR and additional link inputs fail before the SDK
driver runs. No hosted fallback exists.

## SDK selection

Host builds use `CC` or `cc`. A driver named by `CC_<triple>` (replace
hyphens with underscores) takes precedence and is required for cross
builds. Set it to an executable path, with any SDK flags inside a wrapper.
A runtime link kit alone lacks the target C headers for this adapter.

* Linux x86-64 GNU uses pthreads with `-pthread`.
* Intel and Apple Silicon macOS use pthreads from libSystem.
* Windows x86-64 GNU uses CreateThread, WaitForSingleObject and CloseHandle.
  Use a MinGW driver without an implicit winpthreads dependency.
* MSVC, Windows ARM64, Linux ARM64, musl and WASI are outside this profile.

Cross-linking alone does not establish native thread behavior.

## Native smoke check

From the checkout root, run the same test as the draft PR with the
directory containing the host CLI and your matching standard library.

```sh
python3 scripts/runtime_free_smoke.py target/release .deps/coil-stdlib/src
```

This packages the three fixtures with an absent runtime archive, audits
symbols and dependencies and executes each program with an empty
environment. The wide fixture compares all 64 bits after join, including
the signed extremes and 0x100000103. Its low DWORD is the Windows
STILL_ACTIVE value. The Win32 callback stores the result separately and
returns zero. DEF must produce YYY and rotated EFD must produce NNN.

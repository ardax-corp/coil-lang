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

The fixture is ordinary source. The compiler checks unoptimized typed MIR,
so even equivalent rewrites can be refused. Use exactly the two C
declarations shown, in order, and no other static initialization or exports.
The profile accepts one direct `spawn(worker, getchar())` site and an
immediate `join` on success. Match the results, ignoring error payloads,
and send the scalar answer to one `putchar` site. A scalar loop can repeat
this sequence. C stream conventions apply, including Windows text mode.
Use printable inputs such as repeated A through P for a portable test.

The named worker takes and returns an int. It can use constants, bitwise
AND, OR, XOR and wrapping add, subtract and multiply in a single block.
There is no heap, panic handling, dynamic FFI, closure capture, shared
spawn, detach, pool, embedding or worker-count control. Unsupported MIR
and additional link inputs fail before the SDK driver runs. No hosted
fallback exists. Frontend optimization is disabled for this profile.

The compiler replaces the allocation of the function reference and
thread handle with direct calls. The original worker, control flow,
result matches and arithmetic compile from the source. Only the success
edge can enter the join block. One adapter slot holds the input, handle
and result. Thread creation publishes the input and successful join
publishes the result. A failed wait prevents slot reuse. Windows closes
the handle even on wait failure. The C callback bridges the SDK thread
signature to a pure scalar Coil function and invokes no hosted services.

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

This packages both fixtures with an absent runtime archive, audits
symbols and dependencies and executes each program with an empty
environment. The wide fixture compares all 64 bits after join, including
the signed extremes and 0x100000103. Its low DWORD is the Windows
STILL_ACTIVE value. The Win32 callback stores the result separately and
returns zero. DEF must produce YYY and rotated EFD must produce NNN.

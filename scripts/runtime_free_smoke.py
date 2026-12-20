"""Exercise native scalar joins without building or supplying coil-rt."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def audit(app, threaded=True):
    symbols = subprocess.check_output(["nm", app], text=True)
    if sys.platform == "win32":
        deps = ["objdump", "-p"]
        required = ("CreateThread", "WaitForSingleObject", "CloseHandle")
    else:
        deps = ["otool", "-L"] if sys.platform == "darwin" else ["readelf", "-d"]
        required = ("pthread_create", "pthread_join")
    report = symbols + subprocess.check_output([*deps, app], text=True)
    workers = (*required, "coil_bootstrap_rf_worker") if threaded else ()
    for symbol in (*workers, "coil_bootstrap_rf_main"):
        if symbol not in report:
            raise RuntimeError(f"missing {symbol}")
    forbidden = r"libcoil|coil_rt_|coil_bootstrap_primitive|rust_eh_personality|__rust_|rust_begin_unwind"
    if sys.platform == "win32":
        forbidden += r"|pthread|GetExitCodeThread"
    match = re.search(forbidden, report, re.I)
    if match:
        raise RuntimeError(f"unexpected symbol or dependency {match[0]}")
    print(app.name, app.stat().st_size, "bytes, native imports and runtime audit passed")


def main():
    suffix = ".exe" if os.name == "nt" else ""
    cli = Path(sys.argv[1]).resolve() / ("coil" + suffix)
    data = b"ABCDEFGHIJKLMNOP" * 64
    cases = {
        "runtime_free": [(data, bytes(x ^ 37 for x in data))],
        "runtime_free_handles": [(b"", b"AB")],
        "runtime_free_wide": [(b"DEF", b"YYY"), (b"EFD", b"NNN")],
    }
    with tempfile.TemporaryDirectory() as tmp:
        for name, pairs in cases.items():
            source = Path(tmp) / (name + ".coil")
            source.write_bytes(Path("tests", name + ".coil.in").read_bytes())
            app = source.with_suffix(suffix)
            cmd = [cli, "package", "--runtime-free", "--allow-libc", "--no-build-cache",
                   "--root", sys.argv[2]]
            subprocess.run(
                [*cmd, source, "-o", app],
                env=dict(os.environ, COIL_RT_LIB=str(Path(tmp) / "missing.a")), check=True,
            )
            audit(app)
            for inputs, expected in pairs:
                actual = subprocess.check_output([app], input=inputs, env={}, cwd=tmp, timeout=90)
                if actual != expected:
                    raise RuntimeError(f"{name} unexpected output {actual[:40]!r}")
                print(name, "passed", actual[:16])
            if name == "runtime_free_handles" and sys.platform == "linux":
                inject_faults(cmd, source, app)


def inject_faults(cmd, source, app):
    # Compile only the test copy with deterministic OS failures.
    wrapper = source.with_suffix(".sh")
    wrapper.write_text('#!/bin/sh\nexec cc -include "$RF_HEADER" "$@"\n')
    wrapper.chmod(0o700)
    env = dict(os.environ, CC=str(wrapper), RF_HEADER=str(Path("tests/runtime_free_faults.h").resolve()))
    env["CC_x86_64_unknown_linux_gnu"] = str(wrapper)
    subprocess.run([*cmd, source, "-o", app], env=env, check=True)
    for fault, expected in enumerate((b"1B", b"1B", b"0B", b"?B"), start=1):
        out = subprocess.check_output([app], env={"RF_TEST": str(fault)}, timeout=15)
        if out != expected:
            raise RuntimeError(f"fault {fault}: {out!r}")
    print("allocation, second start, first start and delayed wait failures passed")


if __name__ == "__main__":
    main()

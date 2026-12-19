"""Exercise native scalar joins without building or supplying coil-rt."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def audit(app):
    symbols = subprocess.check_output(["nm", app], text=True)
    if sys.platform == "win32":
        deps = ["objdump", "-p"]
        required = ("CreateThread", "WaitForSingleObject", "CloseHandle")
    else:
        deps = ["otool", "-L"] if sys.platform == "darwin" else ["readelf", "-d"]
        required = ("pthread_create", "pthread_join")
    report = symbols + subprocess.check_output([*deps, app], text=True)
    for symbol in (*required, "coil_bootstrap_rf_worker", "coil_bootstrap_rf_main"):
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
        "runtime_free_wide": [(b"DEF", b"YYY"), (b"EFD", b"NNN")],
    }
    with tempfile.TemporaryDirectory() as tmp:
        for name, pairs in cases.items():
            source = Path(tmp) / (name + ".coil")
            source.write_bytes(Path("tests", name + ".coil.in").read_bytes())
            app = source.with_suffix(suffix)
            subprocess.run(
                [cli, "package", "--runtime-free", "--allow-libc", "--no-build-cache",
                 "--root", sys.argv[2], source, "-o", app],
                env=dict(os.environ, COIL_RT_LIB=str(Path(tmp) / "missing.a")), check=True,
            )
            audit(app)
            for inputs, expected in pairs:
                actual = subprocess.check_output([app], input=inputs, env={}, cwd=tmp, timeout=90)
                if actual != expected:
                    raise RuntimeError(f"{name} unexpected output {actual[:40]!r}")
                print(name, len(inputs), "joins passed", actual[:16])


if __name__ == "__main__":
    main()

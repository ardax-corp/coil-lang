"""Run at repository root on x86-64 GNU Linux with BUILD and Spool DEPS."""
from pathlib import Path
import os
import subprocess
import sys
import tempfile

from runtime_free_discovery import check_allocations
from runtime_free_smoke import audit


def discard_error(base, build, deps, case):
    src = base / "discard.coil"
    src.write_bytes(Path(f"tests/runtime_free_{case}.coil.in").read_bytes())
    command = [build / "coil", "package", "--allow-env", "--allow-exit",
               "--no-build-cache", "--root", deps / "stdlib/src", src]
    for strict in (False, True):
        exe = base / ("strict" if strict else "host")
        env = dict(os.environ, COIL_RT_LIB=str(base / "missing.a" if strict else build / "libcoil.a"))
        subprocess.run([*command, "-o", exe, *(["--runtime-free"] if strict else [])],
                       check=True, env=env)
        if strict:
            audit(exe, threaded=False)
        for value, code in ((None, 7), ("", 7), ("bad", 7), ("42", 42), ("0", 0)):
            result = subprocess.run([exe], env={} if value is None else {"RF_VALUE": value},
                                    cwd=base, capture_output=True, timeout=10)
            assert (result.returncode, result.stdout, result.stderr) == (code, b"", b""), result
    print(f"{case} passed hosted and strict on five environment inputs")



def main(build, deps):
    with tempfile.TemporaryDirectory() as folder:
        base = Path(folder)
        for case in ("discard_error", "project_ok"):
            discard_error(base, build, deps, case)
        for name, count in (("loop_error", 4), ("option_forward", 0),
                            ("parse_forward", 4), ("float_text", 8),
                            ("nested_update", 1), ("unit_bridge", 2)):
            src = base / f"{name}.coil"
            src.write_bytes(Path(f"tests/runtime_free_{name}.coil.in").read_bytes())
            check_allocations(base, build, deps, src, count)


if __name__ == "__main__":
    main(*(Path(arg).resolve() for arg in sys.argv[1:]))

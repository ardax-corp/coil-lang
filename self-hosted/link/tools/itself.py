#!/usr/bin/env python3
"""Check that the compiler written in Coil makes itself.

The Rust compiler compiles `tools/build.coil`; that program compiles its own
source; and what comes out compiles the source once more. The last two archives
must be the same byte for byte, without the optimizer and with it.

Needs `cargo build --release -p coil`.
"""

import resource
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
COIL = REPO / "target/release/coil"
PARTS = ("link", "opt", "compiler", "syntax", "mir")
SOURCE = PACKAGE / "tools/build.coil"


def main():
    if not COIL.exists():
        sys.exit("no coil: cargo build --release -p coil")
    stdlib = next((p for p in (REPO / ".deps/coil-stdlib/src", REPO.parent / "coil-stdlib/src") if p.is_dir()), None)
    if stdlib is None:
        sys.exit("no coil-stdlib in .deps or beside the repository")
    roots = [x for root in [*(REPO / f"self-hosted/{p}/src" for p in PARTS), stdlib] for x in ("--root", str(root))]
    prelude = ["--prelude", str(REPO / "compiler/src/prelude")]
    differ = False
    with tempfile.TemporaryDirectory() as temp:
        temp = Path(temp)

        def run(what, *cmd):
            before = time.time()
            done = subprocess.run([str(c) for c in cmd], capture_output=True, text=True)
            if done.returncode:
                sys.exit(f"{what}: {done.stdout[-2000:]}{done.stderr[-2000:]}")
            print(f"{what}: {time.time() - before:.1f} s", flush=True)

        def build(what, by, out, *flags):
            run(what, COIL, "run", "-A", by, "--", "-A", *roots, *prelude, *flags, SOURCE, out)

        first = temp / "first.ccoil"
        run("the Rust compiler", COIL, "compile", "-A", *roots, SOURCE, "-o", first)
        for flags in ([], ["--opt"]):
            name = " ".join(["itself", *flags])
            second, third = temp / "second.ccoil", temp / "third.ccoil"
            build(f"{name}, by the Rust compiler's", first, second, *flags)
            build(f"{name}, by its own", second, third, *flags)
            same = second.read_bytes() == third.read_bytes()
            differ |= not same
            print("  the same" if same else "  DIFFERENT")
    print(f"most memory: {resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss // 1024} MiB")
    sys.exit(differ)


if __name__ == "__main__":
    main()

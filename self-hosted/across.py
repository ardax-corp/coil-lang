#!/usr/bin/env python3
"""Make `coil` on one machine for another, which then links it and runs it.

    self-hosted/across.py make aarch64-apple-darwin   # where bootstrap.py made a coil
    self-hosted/across.py link aarch64-apple-darwin   # on the other machine, with that folder

The first puts the program in `target/across/TRIPLE`, as an object that is not
linked yet. The second makes `target/self-hosted/coil` of it with the C
compiler there (`cc`, or what CC names), and puts beside it what it needs to
run. It is then what `bootstrap.py` makes on x86-64 Linux, and `check.py` tests
it.
"""

import argparse
import json
import os
import platform
import shlex
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

from bootstrap import ARMATURE, DOCS, GRANTS, HERE, PARTS, PRELUDE, REPO, STDLIB, checkout, claim, run

# In place of a C compiler: of `-o PROGRAM OBJECT LIBRARY...` it keeps the object and the libraries in KEPT.
KEEP = """#!/usr/bin/env python3
import json, os, shutil, sys
kept = os.environ["KEPT"]
shutil.copyfile(sys.argv[3], os.path.join(kept, "coil.o"))
with open(os.path.join(kept, "libraries.json"), "w") as file:
    json.dump(sys.argv[4:], file)
"""


def make(target, out, coil, armature, stdlib):
    """The object of the compiler for `target`, and what to link it with."""
    shutil.rmtree(out, ignore_errors=True)
    out.mkdir(parents=True)
    roots = [*(HERE / p / "src" for p in PARTS), armature / "src", stdlib / "src"]
    with tempfile.TemporaryDirectory() as tmp:
        keep = Path(tmp) / "keep"
        keep.write_text(KEEP)
        keep.chmod(0o755)
        run(coil, "package", *GRANTS, "--opt", "--target", target, *(x for root in roots for x in ("--root", root)),
            HERE / "native/tools/coil.coil", "-o", Path(tmp) / "coil", cwd=REPO, env={**os.environ, "CC": str(keep), "KEPT": str(out)})
    print(f"made {out}")


def link(made, out):
    """`coil` of the object in `made`, in `out` with what it runs with."""
    claim(out)
    program = out / ("coil.exe" if platform.system() == "Windows" else "coil")
    cc = shlex.split(os.environ.get("CC", "gcc" if platform.system() == "Windows" else "cc"))
    run(*cc, "-o", program, made / "coil.o", *json.loads((made / "libraries.json").read_text()))
    for name in ("prelude", "builtin_docs", "runtime"):
        shutil.rmtree(out / name, ignore_errors=True)
    shutil.copytree(PRELUDE, out / "prelude")
    shutil.copytree(DOCS, out / "builtin_docs")
    (out / "runtime").mkdir()
    print(f"made {program}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("what", choices=("make", "link"))
    ap.add_argument("target", help="aarch64-unknown-linux-gnu, aarch64-apple-darwin, x86_64-pc-windows-gnu, …")
    ap.add_argument("--folder", type=Path, default=REPO / "target/across", metavar="DIR", help="where the objects are")
    ap.add_argument("--out", type=Path, default=REPO / "target/self-hosted", metavar="DIR", help="where `link` puts the result")
    ap.add_argument("--coil", type=Path, default=REPO / "target/self-hosted/coil")
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    args = ap.parse_args()
    if args.what == "link":
        link(args.folder.resolve() / args.target, args.out.resolve())
        return
    armature = (args.armature or checkout("armature", ARMATURE)).resolve()
    stdlib = (args.stdlib or checkout("coil-stdlib", STDLIB)).resolve()
    make(args.target, args.folder.resolve() / args.target, args.coil.resolve(), armature, stdlib)


if __name__ == "__main__":
    main()

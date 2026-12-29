#!/usr/bin/env python3
"""Compare the MIR package in Coil with the compiler in Rust.

Compiles every .coil program under the given folders (`tests` and `examples`
by default) with the Rust compiler, then checks that this package reads the
MIR section of each and

- writes back the same bytes,
- prints the same text,
- verifies the bodies the Rust verifier takes.

`-O 0` compares the MIR before the passes. Needs `cargo build --release -p
coil` and `cargo build --release -p compiler --example mir_section`.
"""

import argparse
import collections
import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
RELEASE = REPO / "target/release"
GRANTS = ["-A", "--allow-libc", "--allow-memory", "--allow-ffi-exec"]


def compile_all(files, folder, stdlib, opt):
    """The archives of the files that compile, by file."""
    def one(job):
        i, f = job
        out = folder / f"{i}.ccoil"
        cmd = [RELEASE / "coil", "compile", "--no-build-cache", "--include-tests", *GRANTS, *opt,
               "--root", stdlib, "--root", REPO / "examples/src", "--root", f.parent, f, "-o", out]
        done = subprocess.run(cmd, cwd=f.parent, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=120)
        return f, out if done.returncode == 0 and out.exists() else None
    with concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        return [(f, out) for f, out in pool.map(one, enumerate(files)) if out]


def text(path):
    # The two verifiers name a mistake in their own words.
    return re.sub(r"^refused: .*", "refused", path.read_text(), flags=re.M)


def differ(want, got):
    for n, (a, b) in enumerate(zip(want.split("\n"), got.split("\n")), 1):
        if a != b:
            return f"line {n}\n  Rust: {a[:200]}\n  Coil: {b[:200]}"
    return "one ends before the other"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO / "tests", REPO / "examples"])
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("-O", dest="opt", metavar="LEVEL", help="the optimization level to compile at")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    args = ap.parse_args()
    files = sorted(
        f for d in args.folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
        if "compile_fail" not in f.parts
    )[::args.every]
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        for d in ("archives", "rust", "coil"):
            (tmp / d).mkdir()
        built = compile_all(files, tmp / "archives", args.stdlib.resolve(), ["-O", args.opt] if args.opt else [])
        subprocess.run([RELEASE / "examples/mir_section", "read", tmp / "rust"], input="".join(f"{a}\n" for _, a in built), text=True, check=True)
        listing = tmp / "list"
        listing.write_text("".join(f"{tmp}/rust/{i}.cnmir\n" for i in range(len(built))))
        subprocess.run([RELEASE / "coil", "--allow-read", "--allow-write", "--allow-env", "--root", "src", "--root", args.stdlib.resolve(),
                        "tools/check.coil", "--", tmp / "coil", listing], cwd=PACKAGE, check=True)
        counts, size = collections.Counter(), 0
        for i, (f, _) in enumerate(built):
            want = (tmp / f"rust/{i}.cnmir").read_bytes()
            size += len(want)
            err = tmp / f"coil/{i}.err"
            if err.exists():
                verdict, why = "not read", err.read_text()
            elif want != (tmp / f"coil/{i}.cnmir").read_bytes():
                verdict, why = "other bytes", ""
            else:
                a, b = text(tmp / f"rust/{i}.txt"), text(tmp / f"coil/{i}.txt")
                verdict, why = ("same", "") if a == b else ("other text", differ(a, b))
            counts[verdict] += 1
            if verdict != "same" and counts[verdict] <= 10:
                print(f"{verdict}: {f}: {why}")
        print(f"{len(files)} files, {len(built)} compile, {size >> 10} KiB of MIR:", ", ".join(f"{n} {v}" for v, n in counts.most_common()))
    sys.exit(set(counts) != {"same"})


if __name__ == "__main__":
    main()

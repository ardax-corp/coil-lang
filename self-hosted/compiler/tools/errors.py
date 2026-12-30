#!/usr/bin/env python3
"""Compare the errors of the compiler in Coil with those of the one in Rust.

Gives every file of the `compile_fail` folders, or those named, to both and compares the code,
message and position of each error. A file where the one in Coil leaves
something out (`none, left something out`) says nothing against it; the kinds
to look at are `none` and `other`, which are printed.

Needs `cargo build --release -p coil`.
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
COIL = REPO / "target/release/coil"
EXAMPLES = REPO / "examples/src"


def errors(text):
    return [m.groups() for m in re.finditer(r"^Error: \[(E\d+)\] (.*)\n.*?\.coil:(\d+:\d+)", text, re.M)]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="*", type=Path)
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    args = ap.parse_args()
    stdlib = args.stdlib.resolve()
    files = [f.resolve() for x in args.files for f in (sorted(x.rglob("*.coil")) if x.is_dir() else [x])]
    files = files or sorted(f for d in ("tests", "examples") for f in (REPO / d).rglob("*.coil") if "compile_fail" in f.parts)

    def flags(f):
        """What a test's `// @flags` line gives compile-time code."""
        line = re.search(r"^// @flags (.*)$", f.read_text(errors="replace"), re.M)
        words = line[1].split() if line else []
        return [x for a, b in zip(words, words[1:]) if a == "--define" or a.startswith("--comptime-") for x in (a, b)]

    def rust(f):
        # No function has the name: only the errors are printed.
        done = subprocess.run([COIL, "dissect", "--tests", "-A", *flags(f), "--root", stdlib, "--root", EXAMPLES, "--root", f.parent, "--fn", "no such function", f], capture_output=True, text=True, cwd=REPO)
        return errors(done.stdout + done.stderr)

    counts = collections.Counter()
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(os.cpu_count()) as pool:
        tmp = Path(tmp)
        (tmp / "list").write_text("".join(f"{f}\n" for f in files))
        subprocess.run([COIL, "-A", *(x for r in ("src", "../syntax/src", "../mir/src") for x in ("--root", PACKAGE / r)), "--root", stdlib,
                        PACKAGE / "tools/compile.coil", "--", "--root", stdlib, "--root", EXAMPLES, tmp, tmp / "none", tmp / "list"], cwd=REPO, check=True)
        for i, (f, want) in enumerate(zip(files, pool.map(rust, files))):
            got = errors((tmp / f"{i}.err").read_text())
            left = (tmp / f"{i}.no").read_text()
            if got == want:
                kind = "same"
            elif not got:
                kind = "none, left something out" if left else "none"
            elif got == want[:len(got)]:
                kind = "the first ones"
            elif left and all(x in want for x in got):
                kind = "some, left something out"
            else:
                kind = "other"
            counts[kind] += 1
            if kind in ("none", "other"):
                print(f"{kind}: {f.relative_to(REPO) if f.is_relative_to(REPO) else f}\n  Rust: {want[:3]}\n  Coil: {got[:3]}")
    print(f"{len(files)} files:", ", ".join(f"{n} {k}" for k, n in counts.most_common()))


if __name__ == "__main__":
    sys.exit(main())

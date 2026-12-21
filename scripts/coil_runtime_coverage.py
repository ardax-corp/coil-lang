#!/usr/bin/env python3
"""How far `coil package --runtime coil` gets over a set of programs.

Usage: coil_runtime_coverage.py <coil> <stdlib src> [files or dirs...]
(default: examples/). Packages each program with `--runtime coil`, which
fails naming every runtime entry the program still needs from Rust, and
prints how many programs need each entry and how many need none
(docs/internals/coil-runtime-aot.md, step 0).
"""
import collections
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ENTRY = re.compile(r"^  (coil_\w+) \(in ")
HOST = re.compile(r"^  host native `(\w+)` \(in ")
REFUSED = re.compile(r"^  (?!coil_|host native)(\S+): ")


def programs(paths):
    for p in paths:
        p = Path(p)
        if p.is_dir():
            yield from sorted(f for f in p.glob("*.coil") if "fn main" in f.read_text(errors="replace"))
        else:
            yield p


def main():
    coil, stdlib, *paths = sys.argv[1:]
    need = collections.Counter()
    clean, failed, total = [], [], 0
    with tempfile.TemporaryDirectory() as tmp:
        for src in programs(paths or ["examples"]):
            total += 1
            p = subprocess.run(
                [coil, "package", "--runtime", "coil", "--no-build-cache", "-A", "--root", stdlib,
                 src, "-o", Path(tmp) / "app"],
                capture_output=True, text=True, timeout=600)
            lines = p.stderr.splitlines()
            if p.returncode == 0:
                clean.append(src.name)
                continue
            if not any(l.startswith("error: --runtime coil:") for l in lines):
                failed.append(src.name)
                continue
            seen = {m[1] for l in lines if (m := ENTRY.match(l))}
            seen |= {f"host {m[1]}" for l in lines if (m := HOST.match(l))}
            if any(REFUSED.match(l) for l in lines):
                seen.add("<refused function>")
            need.update(seen)
    print(f"{len(clean)} of {total} programs need nothing from the Rust runtime")
    if failed:
        print(f"{len(failed)} did not compile: {', '.join(failed)}")
    for name, count in need.most_common():
        print(f"{count:5} {name}")


if __name__ == "__main__":
    main()

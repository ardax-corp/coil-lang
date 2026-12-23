#!/usr/bin/env python3
"""How far `coil package --runtime coil` gets over a set of programs.

Usage: coil_runtime_coverage.py <coil> <stdlib src> [files or dirs...]
(default: examples/). Packages each program with `--runtime coil`, which
fails naming every runtime entry the program still needs from Rust, and
prints how many programs need each entry and how many need none
(docs/internals/coil-runtime-aot.md, step 0).
"""
import collections
import concurrent.futures
import os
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


def check(coil, stdlib, src, tmp):
    """What packaging `src` with `--runtime coil` still needs: a set of
    names, None when nothing, or "failed" when it did not compile."""
    out = Path(tmp) / src.stem / "app"
    out.parent.mkdir(parents=True, exist_ok=True)
    p = subprocess.run(
        [coil, "package", "--runtime", "coil", "--no-build-cache", "-A", "--root", stdlib, src, "-o", out],
        capture_output=True, text=True, timeout=600)
    lines = p.stderr.splitlines()
    if p.returncode == 0:
        return None
    if not any(l.startswith("error: the program needs ") for l in lines):
        return "failed"
    seen = {m[1] for l in lines if (m := ENTRY.match(l))}
    seen |= {f"host {m[1]}" for l in lines if (m := HOST.match(l))}
    if any(REFUSED.match(l) for l in lines):
        seen.add("<refused function>")
    return seen


def main():
    coil, stdlib, *paths = sys.argv[1:]
    need = collections.Counter()
    clean, failed = [], []
    srcs = list(programs(paths or ["examples"]))
    jobs = int(os.environ.get("JOBS", os.cpu_count() or 1))
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(jobs) as pool:
        for src, seen in zip(srcs, pool.map(lambda s: check(coil, stdlib, s, tmp), srcs)):
            if seen is None:
                clean.append(src.name)
            elif seen == "failed":
                failed.append(src.name)
            else:
                need.update(seen)
            print(f"{src.name}: {'ok' if seen is None else seen}", file=sys.stderr, flush=True)
    print(f"{len(clean)} of {len(srcs)} programs need nothing from the Rust runtime")
    if failed:
        print(f"{len(failed)} did not compile: {', '.join(failed)}")
    for name, count in need.most_common():
        print(f"{count:5} {name}")


if __name__ == "__main__":
    main()

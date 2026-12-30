#!/usr/bin/env python3
"""Compare programs before and after this package optimized them.

Compiles every .coil program under the given folders (`tests` and `examples`
by default) with the Rust compiler at `-O 0`, optimizes the MIR of each here
and

- verifies what comes out,
- runs the program with both, and compares the output and what objects are
  left behind.

`--cost` instead counts the instructions a run takes, with callgrind: as it
came, optimized here, and by the Rust optimizer.

Needs `cargo build --release -p coil` and `cargo build --release -p compiler
--example mir_section`.
"""

import argparse
import collections
import concurrent.futures
import hashlib
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
RELEASE = REPO / "target/release"
SECTION = RELEASE / "examples/mir_section"
GRANTS = ["-A", "--allow-libc", "--allow-memory", "--allow-ffi-exec"]


def quiet(cmd, **kw):
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=120, **kw)
    except subprocess.TimeoutExpired:
        return None


def without_places(errors):
    """A check of the runtime that was called for a line names the line too
    once its caller has the call itself."""
    return re.sub(rb"(?m)^(panic: .*?) at \S+:\d+:\d+$", rb"\1", errors)


def instructions(archive, seen):
    """What a run of the archive takes, its machine code taken from the cache.
    `seen` holds the counts of earlier runs."""
    known = seen / hashlib.sha256(archive.read_bytes()).hexdigest()
    if known.exists():
        return int(known.read_text())
    for _ in range(2):
        done = quiet(["valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null", RELEASE / "coil", "run", *GRANTS, archive])
    found = done and re.search(rb"Collected : (\d+)", done.stderr)
    if found:
        known.write_text(found[1].decode())
    return int(found[1]) if found else None


def check_hosts():
    """Whether `opt::host` is what the Rust side says."""
    want = subprocess.run([SECTION, "effects"], capture_output=True, text=True, check=True).stdout.split()
    table = (PACKAGE / "src/opt/host.coil").read_text().split("= [", 1)[1].split("]")[0]
    if re.findall(r"\d+", table) != want:
        sys.exit("src/opt/host.coil is out of date")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO / "tests", REPO / "examples"])
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    ap.add_argument("--show", type=int, default=10, metavar="N", help="print N cases of each kind")
    ap.add_argument("--cost", action="store_true", help="count instructions")
    ap.add_argument("--keep", type=Path, help="work in this folder, and leave it for the next run with the same files")
    args = ap.parse_args()
    check_hosts()
    files = sorted(
        f for d in args.folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
        if "compile_fail" not in f.parts
    )[::args.every]
    stdlib = args.stdlib.resolve()
    pool = concurrent.futures.ThreadPoolExecutor(os.cpu_count())
    counts = collections.Counter()

    def report(kind, f, why):
        counts[kind] += 1
        if counts[kind] <= args.show:
            print(f"{kind}: {f}: {why}", flush=True)

    with tempfile.TemporaryDirectory() as tmp:
        tmp = args.keep.resolve() if args.keep else Path(tmp)
        for d in ("raw", "opt", "seen"):
            (tmp / d).mkdir(parents=True, exist_ok=True)
        if subprocess.run([RELEASE / "coil", "compile", "-A", "--root", "src", "--root", "../mir/src", "--root", stdlib,
                           "tools/opt.coil", "-o", tmp / "opt.ccoil"], cwd=PACKAGE).returncode:
            sys.exit("no optimizer")

        def build(job, level=("-O", "0"), end="ccoil"):
            i, f = job
            made = tmp / f"{i}.{end}"
            if args.keep and made.exists() and made.stat().st_mtime > max(f.stat().st_mtime, (RELEASE / "coil").stat().st_mtime):
                return i
            tests = [] if args.cost else ["--include-tests"]
            done = quiet([RELEASE / "coil", "compile", *level, "--fold-calls", "off" if args.cost else "on", "--no-build-cache", *tests, *GRANTS,
                          "--root", stdlib, "--root", REPO / "examples/src", "--root", f.parent, f, "-o", made], cwd=f.parent)
            return i if done and done.returncode == 0 else None

        built = [i for i in pool.map(build, enumerate(files)) if i is not None]
        subprocess.run([SECTION, "read", tmp / "raw"], input="".join(f"{tmp}/{i}.ccoil\n" for i in built), text=True, check=True)

        def optimize(part):
            listing = tmp / f"list{part}"
            listing.write_text("".join(f"{tmp}/raw/{n}.cnmir\n" for n in range(part, len(built), os.cpu_count())))
            if subprocess.run([RELEASE / "coil", "run", "-A", tmp / "opt.ccoil", "--", tmp / "opt", listing]).returncode:
                return files[built[int(Path(Path(f"{listing}.last").read_text()).stem)]]

        if stopped := [f for f in pool.map(optimize, range(os.cpu_count())) if f]:
            sys.exit(f"stopped at {', '.join(map(str, stopped))}")

        def check(job):
            n, i = job
            f, out = files[i], []
            if bad := (tmp / f"opt/{n}.bad").read_text():
                return i, [("refused MIR", bad[:3000])]
            new = tmp / f"{i}.new.ccoil"
            packed = subprocess.run([SECTION, "pack", tmp / f"{i}.ccoil", tmp / f"opt/{n}.cnmir", new], capture_output=True, text=True)
            if packed.returncode:
                return i, [("not packed", packed.stderr[-400:])]
            if args.cost:
                build((i, f), (), "rust.ccoil")
                return i, [("cost", [instructions(tmp / f"{i}.{end}", tmp / "seen") for end in ("ccoil", "new.ccoil", "rust.ccoil")])]
            leaks = dict(os.environ, COIL_RC_LEAKS="1")
            a, b, again = (quiet([RELEASE / "coil", "run", *GRANTS, x], cwd=f.parent, env=leaks) for x in (tmp / f"{i}.ccoil", new, tmp / f"{i}.ccoil"))
            if a is None or again is None or (a.stdout, a.returncode, a.stderr) != (again.stdout, again.returncode, again.stderr):
                if a and b and again and a.returncode == again.returncode and a.returncode != b.returncode:
                    return i, [("other end", (b.stdout + b.stderr).decode(errors="replace")[-600:])]
                return i, [("run differs each time", None)]
            if b is None or (a.stdout, a.returncode) != (b.stdout, b.returncode):
                return i, [("other run", "no end" if b is None else (b.stdout + b.stderr).decode(errors="replace")[-600:])]
            if without_places(a.stderr) != without_places(b.stderr):
                return i, [("other errors", f"\n{a.stderr.decode(errors='replace')[-700:]}\n----\n{b.stderr.decode(errors='replace')[-700:]}")]
            return i, [("same run", None)]

        rows = []
        for i, results in pool.map(check, enumerate(built)):
            for kind, why in results:
                if kind == "cost":
                    rows.append((files[i].stem, *why))
                elif why is None:
                    counts[kind] += 1
                else:
                    report(kind, files[i], why)
        if args.cost:
            empty = tmp / "empty.coil"
            empty.write_text("fn main() {}\n")
            build(("empty", empty), ())
            start = instructions(tmp / "empty.ccoil", tmp / "seen")
            print(f"starting takes {start:,}, left out below")
            print(f"{'program':28}{'as it came':>14}{'here':>14}{'Rust':>14}   here  Rust")
            for name, raw, new, rust in rows:
                if raw and new and rust:
                    raw, new, rust = raw - start, new - start, rust - start
                    print(f"{name:28}{raw:14,}{new:14,}{rust:14,}{new / raw:7.2f}{rust / raw:6.2f}")
                else:
                    print(f"{name:28}", raw, new, rust)
        print(f"{len(files)} files, {len(built)} compile:", ", ".join(f"{n} {v}" for v, n in counts.most_common()))
    sys.exit(not set(counts) <= {"same run", "run differs each time"})


if __name__ == "__main__":
    main()

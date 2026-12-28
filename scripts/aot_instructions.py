#!/usr/bin/env python3
"""Instructions per iteration of packaged programs, as a record others can repeat.

    scripts/aot_instructions.py --root ../coil-stdlib/src \\
        --sizes 200 400 --per 1000 examples/perf/vec_map_fold.coil

Each program takes its iteration count as its last argument. It is packaged
twice: `shipping` is what `coil package --release` gives, `symbols` keeps the
symbols (`--strip-symbols none`), which a profile needs. The second one is
another build: its code may differ from the first's (#3742). Quote shipping
numbers, and use the symbols build only to say where they are spent.

Both run under callgrind at two sizes. The difference divided by the extra
iterations leaves out what starting costs. `--per N` divides by N once more, for
a program that handles N inputs per iteration. Callgrind counts guest
instructions: no time, no cycles, no memory. `--time RUNS` measures those on
their own: the shipping build run at the larger size without valgrind.

`--coil` may be given several times to compare compilers; every build is
packaged with `--no-build-cache`. The runs of one size must print the same, and
`--expect SIZE=TEXT` says what. The output is Markdown: the versions, flags and
hashes, then the numbers. `--keep DIR` keeps the programs and profiles.
"""

import argparse
import hashlib
import os
import platform
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

BUILDS = {"shipping": [], "symbols": ["--strip-symbols", "none"]}


def output(cmd, **kw):
    done = subprocess.run(cmd, capture_output=True, text=True, **kw)
    if done.returncode != 0:
        sys.exit(f"{' '.join(map(str, cmd))} exited {done.returncode}\n{done.stdout}{done.stderr}")
    return done


def sha(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def commit(path):
    """The commit of the checkout `path` is in, `+` when it has changes."""
    at = Path(path).resolve()
    at = at if at.is_dir() else at.parent
    head = subprocess.run(["git", "-C", at, "rev-parse", "HEAD"], capture_output=True, text=True)
    if head.returncode != 0:
        return "no checkout"
    dirty = subprocess.run(["git", "-C", at, "status", "--porcelain", "-uno"], capture_output=True, text=True).stdout
    return head.stdout.strip() + ("+" if dirty.strip() else "")


def cpu():
    try:
        return re.search(r"model name\s*:\s*(.+)", Path("/proc/cpuinfo").read_text()).group(1)
    except (OSError, AttributeError):
        return platform.machine()


def instructions(program, size, profile):
    """What `program size` prints, and the instructions it ran."""
    done = output(["valgrind", "--tool=callgrind", f"--callgrind-out-file={profile}", program, str(size)])
    found = re.search(r"Collected : (\d+)", done.stderr)
    if not found:
        sys.exit(f"no callgrind count in:\n{done.stderr}")
    return done.stdout, int(found.group(1))


def timed(program, size, runs):
    """The least and the median wall time in ms, and the most memory in KiB."""
    ms, peak = [], 0
    for _ in range(runs):
        start = time.perf_counter()
        child = subprocess.Popen([program, str(size)], stdout=subprocess.DEVNULL)
        _, status, used = os.wait4(child.pid, 0)
        ms.append((time.perf_counter() - start) * 1000)
        child.returncode = os.waitstatus_to_exitcode(status)
        if child.returncode != 0:
            sys.exit(f"{program} {size} exited {child.returncode}")
        peak = max(peak, used.ru_maxrss)
    return min(ms), statistics.median(ms), peak


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="+", type=Path)
    ap.add_argument("--coil", action="append", help="a compiler (default: target/release/coil); repeat to compare")
    ap.add_argument("--root", action="append", default=[], help="a module root, as `coil package --root`")
    ap.add_argument("--sizes", nargs=2, type=int, default=[200_000, 400_000], metavar=("LOW", "HIGH"))
    ap.add_argument("--per", type=int, default=1, help="inputs handled per iteration")
    ap.add_argument("--expect", action="append", default=[], metavar="SIZE=TEXT", help="what a run of SIZE prints")
    ap.add_argument("--flag", action="append", default=[], help="another `coil package` flag, such as --flag=--memory=gc")
    ap.add_argument("--time", type=int, default=0, metavar="RUNS", help="also time the shipping build at the larger size")
    ap.add_argument("--keep", type=Path, help="write the programs and profiles here")
    args = ap.parse_args()
    low, high = args.sizes
    if low >= high:
        ap.error("--sizes takes the smaller size first")
    if not shutil.which("valgrind"):
        sys.exit("valgrind is not installed")
    expect = dict(e.split("=", 1) for e in args.expect)
    coils = args.coil or ["target/release/coil"]
    flags = ["--no-build-cache", "--release", "--auto-par", "off", *args.flag]
    roots = [w for r in args.root for w in ("--root", r)]

    print(f"- host: {platform.system()} {platform.machine()}, {cpu()}")
    print(f"- {output(['valgrind', '--version']).stdout.strip()}")
    for i, coil in enumerate(coils):
        print(f"- coil {i}: {output([coil, '--version']).stdout.strip()}, sha256 {sha(coil)[:16]}, checkout {commit(coil)}")
    for r in args.root:
        print(f"- root {r}: {commit(r)}")
    print(f"- flags: `coil package {' '.join(flags)}`, and `{' '.join(BUILDS['symbols'])}` for symbols")
    print(f"- instructions per input: (Ir at {high} - Ir at {low}) / {(high - low) * args.per}")
    print(f"\n| program | coil | build | sha256 | Ir at {low} | Ir at {high} | per input |\n| --- | --- | --- | --- | ---: | ---: | ---: |")
    with tempfile.TemporaryDirectory() as tmp:
        out = args.keep or Path(tmp)
        out.mkdir(parents=True, exist_ok=True)
        times = []
        for file in args.files:
            printed = {}
            for i, coil in enumerate(coils):
                for build, more in BUILDS.items():
                    program = out / f"{file.stem}-{i}-{build}"
                    output([coil, "package", *flags, *roots, *more, file, "-o", program], env={**os.environ, "NO_COLOR": "1"})
                    ran = []
                    for size in (low, high):
                        text, ir = instructions(program.resolve(), size, f"{program}-{size}.cg")
                        want = printed.setdefault(size, expect.get(str(size), text.strip()))
                        if text.strip() != want:
                            sys.exit(f"{program} {size} printed {text.strip()!r}, not {want!r}")
                        ran.append(ir)
                    each = (ran[1] - ran[0]) / ((high - low) * args.per)
                    print(f"| {file.stem} | {i} | {build} | {sha(program)[:16]} | {ran[0]:,} | {ran[1]:,} | {each:.2f} |", flush=True)
                    if args.time and build == "shipping":
                        times.append((file.stem, i, *timed(program.resolve(), high, args.time)))
        if times:
            print(f"\n{args.time} runs at {high}, shipping build:\n\n| program | coil | least ms | median ms | peak KiB |\n| --- | --- | ---: | ---: | ---: |")
            for name, i, least, middle, peak in times:
                print(f"| {name} | {i} | {least:.2f} | {middle:.2f} | {peak:,} |")


if __name__ == "__main__":
    main()

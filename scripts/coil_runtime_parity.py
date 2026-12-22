#!/usr/bin/env python3
"""Compare `coil package --runtime coil` with the ordinary runtime.

Each program is packaged twice (with its `test`s, when it has no `main`) and
both executables run: stdout, stderr and the exit status must match. A
program the Coil runtime refuses for a missing body is counted, with what it
needs. Give the roots and grants the programs need after `--`:

    scripts/coil_runtime_parity.py target/release/coil tests examples -- \\
        -A --root examples/src --root ../coil-stdlib/src
"""

import argparse
import collections
import concurrent.futures
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

MISSING = re.compile(r"^\s+(?:host native `(\w+)`|(coil_\w+)) \(in ", re.M)
SKIP = re.compile(r"^// @skip\b", re.M)


def sources(paths):
    for path in map(Path, paths):
        if path.is_file():
            yield path
            continue
        for file in sorted(path.rglob("*.coil")):
            if "compile_fail" not in file.parts and not SKIP.search(file.read_text()[:2000]):
                yield file


def run(cmd, timeout, cwd=None):
    try:
        return subprocess.run(cmd, capture_output=True, timeout=timeout, cwd=cwd, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return None


def compare(coil, file, extra, timeout):
    """`(verdict, detail)` of one program."""
    text = file.read_text()
    head = re.search(r"^// @flags(.*)$", text, re.M)
    flags = head[1].split() if head else []
    if memory := re.search(r"^// @memory (\S+)", text, re.M):
        flags += ["--memory", memory[1]]
    with tempfile.TemporaryDirectory(prefix="coil-parity-") as tmp:
        base = [coil, "package", str(file), "--include-tests", "--contracts", "all", *flags, *extra]
        apps = []
        for name, mode in (("hosted", []), ("coil", ["--runtime", "coil"])):
            app = os.path.join(tmp, name)
            out = run([*base, *mode, "-o", app], 600)
            if out is None or out.returncode or not os.path.exists(app):
                text = out.stderr.decode(errors="replace") if out else "packaging timed out"
                if mode and (needs := MISSING.findall(text)):
                    return "refused", sorted({a or b for a, b in needs})
                return ("failed" if mode else "skipped"), text.strip()[-600:]
            apps.append(app)
        ends = [run([app], timeout) for app in apps]
        if ends[0] is None:
            return "skipped", "the hosted executable timed out"
        if ends[1] is None:
            return "differs", "timed out"
        for what in ("returncode", "stdout", "stderr"):
            a, b = (getattr(e, what) for e in ends)
            if a != b:
                return "differs", f"{what}: hosted {a!r:.300}, coil {b!r:.300}"
        return "same", ""


def main():
    argv = sys.argv[1:]
    extra = argv[argv.index("--") + 1:] if "--" in argv else []
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("coil", type=lambda p: str(Path(p).resolve()))
    parser.add_argument("paths", nargs="+")
    parser.add_argument("-j", "--jobs", type=int, default=os.cpu_count())
    parser.add_argument("--timeout", type=float, default=30, help="seconds an executable may run")
    parser.add_argument("--max-refused", type=int, help="fail when more programs are refused")
    args = parser.parse_args(argv[: argv.index("--")] if "--" in argv else argv)

    counts, needs, alone = collections.Counter(), collections.Counter(), collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        jobs = {pool.submit(compare, args.coil, f, extra, args.timeout): f for f in sources(args.paths)}
        for job in concurrent.futures.as_completed(jobs):
            verdict, detail = job.result()
            counts[verdict] += 1
            if verdict == "refused":
                needs.update(detail)
                if len(detail) == 1:
                    alone.update(detail)
                detail = " ".join(detail)
            if verdict != "same":
                print(f"{verdict} {jobs[job]}: {detail}", flush=True)
    print("\n" + ", ".join(f"{n} {v}" for v, n in counts.most_common()))
    for name, n in needs.most_common():
        print(f"  {n:4} programs need {name} ({alone[name]} only that)")
    bad = counts["differs"] + counts["failed"]
    if args.max_refused is not None and counts["refused"] > args.max_refused:
        bad += 1
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

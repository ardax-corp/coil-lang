#!/usr/bin/env python3
"""Compare `coil package --runtime coil` with the ordinary runtime.

Each program is packaged twice (with its `test`s, when it has no `main`) and
both executables run: stdout, stderr and the exit status must match. A
program the Coil runtime refuses for a missing body is counted, with what it
needs. Give the roots and grants the programs need after `--`:

    scripts/coil_runtime_parity.py target/release/coil tests examples -- \\
        -A --root examples/src --root ../coil-stdlib/src

`--target` builds the Coil side for another target, linked by `--cc` and run
by `--runner`; the ordinary side stays the host's:

    scripts/coil_runtime_parity.py target/release/coil tests \\
        --target aarch64-unknown-linux-gnu --cc aarch64-linux-gnu-gcc \\
        --runner 'qemu-aarch64 -L /usr/aarch64-linux-gnu' -- -A
"""

import argparse
import collections
import concurrent.futures
import os
from pathlib import Path
import re
import shlex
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


def run(cmd, timeout, env=None):
    try:
        return subprocess.run(cmd, capture_output=True, timeout=timeout, env=env, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return None


def same_panic(hosted, coil):
    """Whether two stderrs differ only in backtrace frames the ordinary
    runtime leaves out: a call that was inlined into its caller."""
    (a, frames), (b, more) = map(split_frames, (hosted, coil))
    more = iter(more)
    return a == b and all(f in more for f in frames)


def split_frames(err):
    """The lines that are no backtrace frame, and the frames' functions."""
    lines = err.splitlines()
    frames = [x.split(b" at ")[0] for x in lines if x.startswith(b"  in ")]
    return [x for x in lines if not x.startswith(b"  in ")], frames


class Cross:
    """How the Coil side is built and run."""

    def __init__(self, target, cc, runner):
        self.flags = ["--target", target] if target else []
        self.env = {**os.environ, "CC": cc} if cc else None
        self.runner = shlex.split(runner)


def compare(coil, file, extra, timeout, cross):
    """`(verdict, detail)` of one program."""
    text = file.read_text()
    head = re.search(r"^// @flags(.*)$", text, re.M)
    flags = head[1].split() if head else []
    # A grant given for every program is given once.
    flags = [f for f in flags if f not in extra or f not in ("-A", "--allow-libc", "--allow-memory")]
    if memory := re.search(r"^// @memory (\S+)", text, re.M):
        flags += ["--memory", memory[1]]
    with tempfile.TemporaryDirectory(prefix="coil-parity-") as tmp:
        base = [coil, "package", str(file), "--include-tests", "--contracts", "all", *flags, *extra]
        apps = []
        for name, mode, env in (("hosted", [], None), ("coil", ["--runtime", "coil", *cross.flags], cross.env)):
            app = os.path.join(tmp, name)
            out = run([*base, *mode, "-o", app], 600, env)
            if out is None or out.returncode or not os.path.exists(app):
                text = out.stderr.decode(errors="replace") if out else "packaging timed out"
                if mode and (needs := MISSING.findall(text)):
                    return "refused", sorted({a or b for a, b in needs})
                return ("failed" if mode else "skipped"), text.strip()[-600:]
            apps.append(app)
        ends = [run([apps[0]], timeout), run([*cross.runner, apps[1]], timeout)]
        if ends[0] is None:
            return "skipped", "the hosted executable timed out"
        if ends[1] is None:
            return "differs", "timed out"
        for what in ("returncode", "stdout", "stderr"):
            a, b = (getattr(e, what) for e in ends)
            if a != b and not (what == "stderr" and same_panic(a, b)):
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
    parser.add_argument("--target", help="the target of the Coil side (default: the host)")
    parser.add_argument("--cc", help="the C compiler that links for --target")
    parser.add_argument("--runner", default="", help="the command that runs its executables")
    args = parser.parse_args(argv[: argv.index("--")] if "--" in argv else argv)

    cross = Cross(args.target, args.cc, args.runner)
    counts, needs, alone = collections.Counter(), collections.Counter(), collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        jobs = {pool.submit(compare, args.coil, f, extra, args.timeout, cross): f for f in sources(args.paths)}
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

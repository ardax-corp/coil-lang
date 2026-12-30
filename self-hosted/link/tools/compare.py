#!/usr/bin/env python3
"""Compare programs built here with those of the Rust compiler.

Builds every .coil program under the given folders (`tests` and `examples` by
default) with both, runs it, and compares the output and what objects are left
behind. Nothing of the Rust compiler is in the ones built here. What a program
needs that the compiler here does not take is counted by reason, most programs
first; `--opt` optimizes them with `self-hosted/opt`. Each archive must be byte for byte what
rkyv makes of what it reads there. With `--cases`, each test of a
file whose tests all pass is also run alone, as `coil test` does.

Needs `cargo build --release -p coil` and `cargo build --release -p compiler
--example mir_section`.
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
PARTS = ("link", "opt", "compiler", "syntax", "mir")


def quiet(cmd, **kw):
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=120, **kw)
    except subprocess.TimeoutExpired:
        return None


def check_tables():
    """Whether the version and the layout's names are what the Rust side has."""
    version, *names = subprocess.run([RELEASE / "examples/mir_section", "archive"], capture_output=True, text=True, check=True).stdout.split()
    archive = (PACKAGE / "src/link/archive.coil").read_text()
    layout = (PACKAGE / "src/link/runtime.coil").read_text().split("LAYOUT: Vec<string> = [", 1)[1].split("]")[0]
    if f"VERSION: int = {version};" not in archive or re.findall(r'"(\w+)"', layout) != names:
        sys.exit("src/link/archive.coil or src/link/runtime.coil is out of date")


def defines(file):
    """What the `// @flags` line of a test gives compile-time code."""
    line = re.search(r"^// @flags (.*)$", file.read_text(errors="replace"), re.M)
    words = line[1].split() if line else []
    return [x for a, b in zip(words, words[1:]) if a == "--define" or a.startswith("--comptime-") for x in (a, b)]


def memory(file, given):
    """The memory strategy of a program: its `// @memory` line's, or the one of the run."""
    line = re.search(r"^// @memory (\w+)", file.read_text(errors="replace"), re.M)
    return line[1] if line else given


def skipped(file, given):
    """Whether a test says it is not for programs under the strategy of the run."""
    return given and re.search(rf"^// @skip memory-{given}\b", file.read_text(errors="replace"), re.M)


def without_frames(errors):
    """The text without the frames of a backtrace: calls and the places in them
    are named in another way."""
    return re.sub(rb"(?m)^( +(in|at) .*|panic: .*? at \S+:\d+:\d+)$", lambda m: re.sub(rb" at \S+:\d+:\d+$", b"", m[0]) if m[0].startswith(b"panic") else b"", errors)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO / "tests", REPO / "examples"])
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    ap.add_argument("--show", type=int, default=10, metavar="N", help="print N cases of each kind")
    ap.add_argument("--opt", action="store_true", help="optimize the programs built here")
    ap.add_argument("--cases", action="store_true", help="also run each test alone")
    ap.add_argument("--memory", default="", metavar="NAME", help="the strategy of the programs that name none, as `coil --memory` takes it")
    ap.add_argument("--keep", type=Path, help="work in this folder, and leave it for the next run with the same files")
    ap.add_argument("--jobs", type=int, default=os.cpu_count(), metavar="N", help="run N processes at a time")
    args = ap.parse_args()
    check_tables()
    files = sorted(
        f for d in args.folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
        if "compile_fail" not in f.parts and not skipped(f, args.memory)
    )[::args.every]
    stdlib = args.stdlib.resolve()
    pool = concurrent.futures.ThreadPoolExecutor(args.jobs)
    counts, reasons = collections.Counter(), collections.Counter()
    example, alone = {}, []

    def report(kind, f, why):
        counts[kind] += 1
        if counts[kind] <= args.show:
            print(f"{kind}: {f}: {why}", flush=True)

    with tempfile.TemporaryDirectory() as tmp:
        tmp = args.keep.resolve() if args.keep else Path(tmp)
        for d in ("rust", "here"):
            (tmp / d).mkdir(parents=True, exist_ok=True)
        roots = [x for p in PARTS for x in ("--root", REPO / "self-hosted" / p / "src")]
        if quiet([RELEASE / "coil", "compile", "-A", *roots, "--root", stdlib, PACKAGE / "tools/build.coil", "-o", tmp / "build.ccoil"]).returncode:
            sys.exit("no compiler")

        def theirs(job):
            i, f = job
            made = tmp / f"rust/{i}.ccoil"
            if args.keep and made.exists() and made.stat().st_mtime > max(f.stat().st_mtime, (RELEASE / "coil").stat().st_mtime):
                return i
            done = quiet([RELEASE / "coil", "compile", "-O", "0", "--no-build-cache", "--include-tests", *GRANTS, *defines(f),
                          *(["--memory", m] if (m := memory(f, args.memory)) else []),
                          "--root", stdlib, "--root", REPO / "examples/src", "--root", f.parent, f, "-o", made], cwd=REPO)
            return i if done and done.returncode == 0 else None

        built = [i for i in pool.map(theirs, enumerate(files)) if i is not None]

        def ours(part):
            """The files whose build stopped the compiler."""
            left, stopped = [i for i in built if i % args.jobs == part], []
            while left:
                listing = tmp / f"list{part}"
                wanted = set(left)
                listing.write_text("".join(f"{f}\n" if i in wanted else "\n" for i, f in enumerate(files)))
                done = subprocess.run([RELEASE / "coil", "run", "-A", tmp / "build.ccoil", "--", *GRANTS, "--file-flags", "--root", stdlib, "--root", REPO / "examples/src",
                                       *(["--opt"] if args.opt else []), *(["--cases"] if args.cases else []), *(["--memory", args.memory] if args.memory else []), "--prelude", REPO / "compiler/src/prelude", listing, tmp / "here"], cwd=REPO, capture_output=True)
                if done.returncode == 0:
                    break
                at = files.index(Path(Path(f"{listing}.last").read_text()))
                stopped.append((at, done.stderr[-300:].decode()))
                left = [i for i in left if i > at]
            return stopped

        for i in built:
            for end in ("ccoil", "no"):
                (tmp / f"here/{i}.{end}").unlink(missing_ok=True)
        stopped = dict(x for part in pool.map(ours, range(args.jobs)) for x in part)

        def check(i):
            f = files[i]
            if i in stopped:
                return i, "stopped the compiler", stopped[i]
            if (no := tmp / f"here/{i}.no").exists():
                why = no.read_text()
                return i, "refused" if why.startswith("`") else "wrong", why
            if b"as rkyv writes it: true" not in quiet([RELEASE / "examples/mir_section", "header", tmp / f"here/{i}.ccoil"]).stdout:
                return i, "another form", "than rkyv gives the archive"
            leaks = dict(os.environ, COIL_RC_LEAKS="1")
            a, b, again = (quiet([RELEASE / "coil", "run", *GRANTS, x], cwd=f.parent, env=leaks)
                           for x in (tmp / f"rust/{i}.ccoil", tmp / f"here/{i}.ccoil", tmp / f"rust/{i}.ccoil"))
            if not a or not again or (a.stdout, a.returncode) != (again.stdout, again.returncode):
                return i, "run differs each time", ""
            if not b:
                return i, "takes too long", ""
            if "fn drop(" in f.read_text(errors="replace"):
                # When it runs in a function is a matter of the compiler.
                for x in (a, b):
                    x.stdout = b"\n".join(sorted(x.stdout.split(b"\n")))
            if (a.stdout, a.returncode) != (b.stdout, b.returncode):
                return i, "other run", b.stdout[-300:].decode(errors="replace") + b.stderr[-600:].decode(errors="replace")
            if without_frames(a.stderr) != without_frames(b.stderr):
                return i, "other errors", b.stderr[-600:].decode(errors="replace")
            if args.cases and a.returncode == 0:
                n = 0
                while (c := quiet([RELEASE / "coil", "run", *GRANTS, "--test-case", str(n), tmp / f"here/{i}.ccoil"], cwd=f.parent)) is None or b"no test case" not in c.stderr:
                    if c is None or c.returncode or not c.stdout.endswith(b"\x01coil-test-ok\n"):
                        return i, "a test fails alone", f"test {n}: " + (c.stdout[-300:] + c.stderr[-600:]).decode(errors="replace") if c else "takes too long"
                    n += 1
                alone.append(n)
            return i, "same run", ""

        for i, kind, why in pool.map(check, built):
            if kind == "refused":
                reason = re.sub(r"\(perhaps .*?: ", "(", why.split("`: ", 1)[-1].split(": `")[0]).strip()
                reasons[reason] += 1
                example.setdefault(reason, (files[i], why))
                counts[kind] += 1
            elif kind == "same run":
                counts[kind] += 1
            else:
                report(kind, files[i], why)
    for reason, n in reasons.most_common(60):
        f, why = example[reason]
        print(f"{n:5} {reason}   ({why.split(':')[0]} of {f.relative_to(REPO) if f.is_relative_to(REPO) else f})")
    print(f"{len(files)} files, {len(built)} compile: " + ", ".join(f"{n} {k}" for k, n in counts.most_common()))
    if args.cases:
        print(f"{sum(alone)} tests pass alone")
    sys.exit(any(counts[k] for k in ("other run", "another form", "a test fails alone", "wrong", "stopped the compiler")))


if __name__ == "__main__":
    main()

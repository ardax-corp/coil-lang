#!/usr/bin/env python3
"""Compare programs made with Armature with the same programs run by `coil`.

Builds every .coil program under the given folders (`tests` and `examples` by
default) twice with the compiler written in Coil: as an archive, which `coil
run` runs, and as an object, which `cc` links. Runs both and compares what
they print and how they end. `--opt` optimizes both.

With `--jit COIL`, `tools/coil.coil` as a program, its `run` runs each program
from memory in place of the object.

Needs `cargo build --release -p coil`, and `--armature DIR` where it is not
beside this repository.
"""

import argparse
import collections
import concurrent.futures
import os
import re
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
COIL = Path(os.environ.get("COIL", REPO / "target/release/coil"))
GRANTS = ["-A", "--allow-libc", "--allow-memory", "--allow-ffi-exec"]
PARTS = ("native", "link", "opt", "compiler", "syntax", "mir")


def run(cmd, timeout=60, **kw):
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=timeout, **kw)
    except subprocess.TimeoutExpired as e:
        return subprocess.CompletedProcess(cmd, "no end", e.stdout or b"", e.stderr or b"")


def guard():
    """Ends a program that takes threads or memory without end, before others get none."""
    me = str(os.getpid())
    while True:
        time.sleep(0.2)
        for d in Path("/proc").glob("[0-9]*"):
            try:
                said = dict(line.split(":", 1) for line in (d / "status").read_text().splitlines())
                if said["PPid"].strip() == me and (
                        int(said["Threads"]) > 2000 or int(said.get("VmRSS", "0 kB").split()[0]) > 2_000_000):
                    os.kill(int(d.name), signal.SIGKILL)
            except (OSError, KeyError, ValueError):
                pass


def plain(errors):
    """The text without the frames of a backtrace."""
    return re.sub(rb"(?m)^ +(in|at) .*\n?", b"", errors)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO / "tests", REPO / "examples"])
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--armature", type=Path, default=REPO.parent / "armature/src")
    ap.add_argument("--build", type=Path, help="`tools/build.coil` as a program; made if not given")
    ap.add_argument("--archives", type=Path, help="`../link/tools/build.coil` as a program; made if not given")
    ap.add_argument("--jit", type=Path, metavar="COIL", help="run the programs from memory with this one")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    ap.add_argument("--from", type=int, default=0, dest="first", metavar="N", help="and begin with the N-th")
    ap.add_argument("--show", type=int, default=10, metavar="N", help="print N cases of each kind")
    ap.add_argument("--opt", action="store_true")
    ap.add_argument("--memory", default="")
    ap.add_argument("--keep", type=Path, help="work in this folder, and leave it")
    ap.add_argument("--jobs", type=int, default=os.cpu_count(), metavar="N")
    args = ap.parse_args()
    files = sorted(f for d in args.folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
                   if "compile_fail" not in f.parts)[args.first::args.every]
    threading.Thread(target=guard, daemon=True).start()
    pool = concurrent.futures.ThreadPoolExecutor(args.jobs)
    counts, shown = collections.Counter(), collections.Counter()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = args.keep.resolve() if args.keep else Path(tmp)
        tmp.mkdir(parents=True, exist_ok=True)
        roots = [x for p in PARTS for x in ("--root", REPO / "self-hosted" / p / "src")]
        tools = {}
        for name, given, source in (("o", args.build, PACKAGE), ("ccoil", args.archives, PACKAGE.parent / "link")):
            if name == "o" and args.jit:
                continue
            tools[name] = given or tmp / f"build-{name}"
            if not given and run([COIL, "package", "-A", *roots, "--root", args.armature, "--root", args.stdlib, "-o", tools[name], source / "tools/build.coil"], 600).returncode:
                sys.exit(f"cannot make {source}/tools/build.coil")
        for old in tmp.glob("[0-9]*.*"):
            old.unlink()

        # What an earlier run left would pass for the programs of this one.
        for end in ("o", "ccoil"):
            (tmp / end).mkdir(exist_ok=True)
            for old in (tmp / end).iterdir():
                if old.is_file():
                    old.unlink()

        def built(job):
            """The files whose build stopped the compiler."""
            end, part = job
            left, stopped = [i for i in range(len(files)) if i % args.jobs == part], {}
            out = tmp / end
            while left:
                listing = tmp / f"list-{end}-{part}"
                wanted = set(left)
                listing.write_text("".join(f"{f}\n" if i in wanted else "\n" for i, f in enumerate(files)))
                done = subprocess.run([tools[end], *(["--jobs", "1"] if end == "o" else []), *GRANTS, "--file-flags", "--root", args.stdlib, "--root", REPO / "examples/src",
                                       *(["--opt"] if args.opt else []), *(["--memory", args.memory] if args.memory else []),
                                       "--prelude", REPO / "compiler/src/prelude", listing, out], cwd=REPO, capture_output=True)
                if done.returncode == 0:
                    break
                at = files.index(Path(Path(f"{listing}.last").read_text()))
                stopped[at] = done.stderr[-400:].decode(errors="replace")
                left = [i for i in left if i > at]
            return end, stopped

        stopped = {"o": {}, "ccoil": {}}
        for end in ("ccoil",) if args.jit else ("ccoil", "o"):
            for _, s in pool.map(built, [(end, p) for p in range(args.jobs)]):
                stopped[end].update(s)

        def check(i):
            f = files[i]
            archive, obj, program = tmp / f"ccoil/{i}.ccoil", tmp / f"o/{i}.o", tmp / f"o/{i}"
            if not archive.exists():
                return i, "no program", ""
            if args.jit:
                program = [args.jit.resolve(), "run", "--runtime", tmp / "o", "--jobs", "1", *GRANTS, "--file-flags", "--root", args.stdlib, "--root", REPO / "examples/src",
                           *(["--opt"] if args.opt else []), *(["--memory", args.memory] if args.memory else []), "--prelude", REPO / "compiler/src/prelude", f]
                told = judged(i, f, archive, program)
                # Its flag names a folder from where the archives are made.
                if told[1] != "same run" and "--comptime-read" in f.read_text(errors="replace"):
                    return i, "reads files while compiling", ""
                return told
            if i in stopped["o"]:
                return i, "stopped the compiler", stopped["o"][i]
            if not obj.exists():
                why = (tmp / f"o/{i}.no").read_text()
                return i, "no program" if why == "a program without `main`" else "refused", why
            cc = run(["cc", "-o", program, obj, "-lm"])
            if cc.returncode:
                return i, "does not link", "\n".join(sorted(set(re.findall(r"undefined reference.*|multiple.*", cc.stderr.decode()))))
            told = judged(i, f, archive, [program])
            if not args.keep:
                program.unlink()
            return told

        def judged(i, f, archive, program):
            """What the program does against what its archive does."""
            a = run([COIL, "run", *GRANTS, archive], cwd=f.parent)
            b = run(program, cwd=f.parent)
            if args.jit and b"panic: a program without `main`" in b.stderr:
                return i, "no program", ""
            if "fn drop(" in f.read_text(errors="replace"):
                for x in (a, b):
                    x.stdout = b"\n".join(sorted(x.stdout.split(b"\n")))
            if (a.stdout, a.returncode) != (b.stdout, b.returncode):
                if a.stdout != run([COIL, "run", *GRANTS, archive], cwd=f.parent).stdout:
                    return i, "differs each time", ""
                kind = "crashes" if isinstance(b.returncode, int) and b.returncode < 0 else "takes too long" if b.returncode == "no end" else "other run"
                return i, kind, (b.stdout[-200:] + b.stderr[-300:]).decode(errors="replace") + f" (ends {b.returncode}, not {a.returncode})"
            if plain(a.stderr) != plain(b.stderr):
                return i, "other errors", b.stderr[-300:].decode(errors="replace")
            return i, "same run", ""

        for i, kind, why in pool.map(check, range(len(files))):
            counts[kind] += 1
            if kind not in ("same run", "no program", "differs each time"):
                key = (kind, re.sub(r"\d+", "", why[:60]) if kind == "refused" else "")
                shown[key] += 1
                if shown[key] <= args.show:
                    print(f"{kind}: {i} {files[i]}: {why}", flush=True)
    print(f"{len(files)} files: " + ", ".join(f"{n} {k}" for k, n in counts.most_common()))
    sys.exit(any(k not in ("same run", "no program", "differs each time") for k in counts))


if __name__ == "__main__":
    main()

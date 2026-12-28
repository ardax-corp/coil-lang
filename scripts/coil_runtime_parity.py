#!/usr/bin/env python3
"""Compare a packaged program with the wasm engine's run of it.

Each program is packaged (`coil package`, with its `test`s, when it has no
`main`) and run, and `coil --engine wasm FILE` runs it too: stdout, stderr and
the exit status must match. A program that needs what the wasm engine lacks
(a `// @needs` line), or that takes that engine too long or more stack than it
has, is compared with `coil FILE`. A program the runtime refuses for a missing
body is counted, with what it needs. Give the roots and grants the programs
need after `--`:

    scripts/coil_runtime_parity.py target/release/coil tests examples -- \\
        -A --root examples/src --root ../coil-stdlib/src

`--target` packages for another target, linked by `--cc` and run by
`--runner`; the wasm engine stays the host's.

`--jit` compares `coil FILE` against the executable: the same counts, with
the packaged executable on the first side. Its cell is `coil-runtime-jit`, whose
`@skip` and `@xfail` lines it reads (and the `coil-runtime` `@skip` lines).

Two header lines name this cell (`coil-runtime`), beside `coil test`'s own
`// @flags`, `// @memory` and `// @needs`:

    // @skip coil-runtime <why>            not run
    // @xfail coil-runtime #<issue> <why>  a known difference: it must differ,
                                           and the run fails once it does not
                                           (under `--memory` it may match)

With `--memory NAME` after the `--`, `// @skip memory-NAME` lines count too,
as does `// @xfail memory-NAME #<issue> <why>`, which must differ there,
and a file's own `// @memory` wins.

A program with a `main` runs once with no argument, or as each of its `@run`
lines says: the arguments, then what else that run has.

    // @run ["--name", "π"]
    // @run ["in", "out"] {"files": {"in": "text"}, "env": {"X": "1"}, "stdin": "abc"}

Each run starts in an empty directory with those files (a name that ends in
`/` is a directory) and, but for `env`,
no environment of its own but the hash seed; what it leaves there is compared too.

    scripts/coil_runtime_parity.py target/release/coil tests \\
        --target aarch64-unknown-linux-gnu --cc aarch64-linux-gnu-gcc \\
        --runner 'qemu-aarch64 -L /usr/aarch64-linux-gnu' -- -A
"""

import argparse
import collections
import concurrent.futures
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

MISSING = re.compile(r"^\s+(?:host native `(\w+)`|(coil_\w+)) \(in ", re.M)
CELL = "coil-runtime"
JIT_CELL = "coil-runtime-jit"
DIRECTIVE = re.compile(r"^//\s*@([A-Za-z0-9_-]+):?\s?(.*)$")
# What `// @needs` may ask for here: all of it what the wasm engine lacks
# (`missing_platform_feature` in `coil-test/src/runner.rs`). `cwd`, a working
# directory with a path of its own, is a need only this script knows.
NEEDS = {"threads", "word64", "sockets", "symlinks", "ffi", "processes", "deep-stack", "cwd", *(["unix"] if os.name == "posix" else [])}
# The wasm engine's stack is smaller than native code's, most of all on Windows.
OVERFLOW = b"panic: stack overflow: "
EXE = ".exe" if os.name == "nt" else ""


def sources(paths):
    for path in map(Path, paths):
        if path.is_file():
            yield path
            continue
        for file in sorted([*path.rglob("*.coil"), *path.rglob("*.coil.in")]):
            # A `.coil.in` is another harness's, but for this script's own.
            ours = file.suffix == ".coil" or file.parent.name == "programs"
            if ours and "compile_fail" not in file.parts:
                yield file


def header(text):
    """`{name: [values]}` of the `// @name value` lines before the code."""
    found = {}
    for line in text.splitlines():
        if not line.startswith("//"):
            break
        if m := DIRECTIVE.match(line):
            found.setdefault(m[1].lower(), []).append(m[2].strip())
    return found


def for_cell(values, cell=CELL):
    """The text after `cell` on the first line that names it."""
    for value in values:
        name, _, why = value.partition(" ")
        if name == cell:
            return why.strip()
    return None


def strategy(extra):
    """The memory strategy the grants after `--` ask for, or None."""
    return extra[extra.index("--memory") + 1] if "--memory" in extra else None


def run(cmd, timeout, env=None):
    try:
        return subprocess.run(cmd, capture_output=True, timeout=timeout, env=env, stdin=subprocess.DEVNULL)
    except subprocess.TimeoutExpired:
        return None


def same_panic(hosted, coil):
    """Whether two stderrs differ only in backtrace frames the first
    side leaves out: a call that was inlined into its caller."""
    (a, frames), (b, more) = map(split_frames, (hosted, coil))
    more = iter(more)
    return a == b and all(f in more for f in frames)


def split_frames(err):
    """The lines that are no backtrace frame, and the frames' functions."""
    lines = err.splitlines()
    frames = [x.split(b" at ")[0] for x in lines if x.startswith(b"  in ")]
    return [x for x in lines if not x.startswith(b"  in ")], frames


class Cross:
    """How the packaged side is built and run."""

    def __init__(self, target, cc, runner, jit=False):
        self.flags = ["--target", target] if target else []
        self.env = {**os.environ, "CC": cc} if cc else None
        self.runner = shlex.split(runner)
        self.jit = jit


def absolute(extra):
    """`extra` with the directories it names absolute: `coil FILE` compiles in
    the run's own directory."""
    return [str(Path(a).resolve()) if i and extra[i - 1] in ("--root", "--ffi-search-path") else a for i, a in enumerate(extra)]


def compare(coil, file, extra, timeout, cross):
    """`(verdict, detail)` of one program."""
    head = header(file.read_text(encoding="utf-8", errors="replace"))
    lacks = [n for v in head.get("needs", []) for n in v.split() if n not in NEEDS]
    if lacks:
        return "skipped", f"needs {' '.join(lacks)}"
    if (why := for_cell(head.get("skip", []))) is not None:
        return ("skipped", why) if why else ("failed", f"`// @skip {CELL}` gives no reason")
    if (memory := strategy(extra)) and "memory" not in head:
        if (why := for_cell(head.get("skip", []), f"memory-{memory}")) is not None:
            return "skipped", why
    # A known difference from the interpreter is none between two builds of
    # native code: `--jit` reads its own cell's.
    cell = JIT_CELL if cross.jit else CELL
    if cross.jit and (why := for_cell(head.get("skip", []), JIT_CELL)) is not None:
        return ("skipped", why) if why else ("failed", f"`// @skip {JIT_CELL}` gives no reason")
    known = for_cell(head.get("xfail", []), cell)
    # One of this strategy alone, which has to show under it.
    under = memory and "memory" not in head and not cross.jit and for_cell(head.get("xfail", []), f"memory-{memory}")
    if under:
        cell, known, memory = f"memory-{memory}", under, None
    if known is None:
        return observe(coil, file, head, extra, timeout, cross)
    if not re.search(r"#\d+\b", known):
        return "failed", f"`// @xfail {cell}` names no issue"
    verdict, detail = observe(coil, file, head, extra, timeout, cross)
    if verdict == "same":
        if memory:
            # Known under the default strategy; this one may not have it.
            return verdict, detail
        return "failed", f"the same now, but `// @xfail {cell} {known}` lists it: remove that line"
    return ("known", known) if verdict == "differs" else (verdict, detail)


def observe(coil, file, head, extra, timeout, cross):
    """[`compare`], without what the header says of this cell."""
    flags = [w for v in head.get("flags", []) for w in v.split()]
    # A grant given for every program is given once.
    flags = [f for f in flags if f not in extra or f not in ("-A", "--allow-libc", "--allow-memory")]
    if memory := head.get("memory"):
        flags += ["--memory", memory[0].split()[0]]
        if strategy(extra):
            at = extra.index("--memory")
            extra = extra[:at] + extra[at + 2 :]
    with tempfile.TemporaryDirectory(prefix="coil-parity-") as tmp:
        base = [coil, "package", str(file), "--include-tests", "--contracts", "all", *flags, *extra]
        app = os.path.join(tmp, "app" + EXE)
        out = run([*base, *cross.flags, "-o", app], 600, cross.env)
        if out is None or out.returncode or not os.path.exists(app):
            text = out.stderr.decode(errors="replace") if out else "packaging timed out"
            if needs := MISSING.findall(text):
                return "refused", sorted({a or b for a, b in needs})
            if "has no `main`" in text:
                return "skipped", "has no `main`"
            # What does not compile here (a file that needs module roots of
            # its own) is not for this comparison.
            check = run([coil, "compile", str(file), "--include-tests", *flags, *extra, "-o", os.path.join(tmp, "app.ccoil")], 600)
            return "failed" if check is not None and check.returncode == 0 else "skipped", text.strip()[-600:]
        package = [*cross.runner, app]
        # `coil FILE` compiles the file by its absolute path, which its
        # messages name, and as it runs: the package's warnings came out when
        # it was made.
        direct = [coil, str(file.resolve()), "--include-tests", "--contracts", "all", *flags, *absolute(extra)]
        jit, engine = ("jit", [*direct, "--"]), ("wasm engine", [*direct, "--engine", "wasm", "--"])
        apps = [("package", package), jit] if cross.jit else [jit if "needs" in head else engine, ("package", package)]
        compiles = 1 if cross.jit else 0
        for args, given in runs(head.get("run", [])):
            given["dir"] = os.path.join(tmp, "work") if "run" in head else None
            ends = [once(app, args, given, timeout) for _, app in apps]
            if apps[0] is engine and (ends[0] is None or OVERFLOW in ends[0]["stderr"]):
                apps[0] = jit
                ends[0] = once(jit[1], args, given, timeout)
            told = f"with {args}: " if args else ""
            if ends[0] is None:
                return "skipped", f"{told}{apps[0][0]} timed out"
            if ends[1] is None:
                return "differs", f"{told}timed out"
            said = ends[compiles]["stderr"]
            if cross.jit and ends[1]["returncode"] and (needs := MISSING.findall(said.decode(errors="replace"))):
                return "refused", sorted({a or b for a, b in needs})
            ends[compiles]["stderr"] = without_warnings(said.replace(str(file.resolve()).encode(), str(file).encode()))
            for what in ends[0]:
                a, b = (e[what] for e in ends)
                if a != b and not (what == "stderr" and same_panic(a, b)):
                    return "differs", f"{told}{what}: {apps[0][0]} {a!r:.300}, {apps[1][0]} {b!r:.300}"
        return "same", ""


def without_warnings(err):
    """`err` without the compiler's warnings and notes (`Warning: [E...]`,
    `Info: [E...]` to the line that closes its box)."""
    out, inside = [], False
    for line in err.splitlines(keepends=True):
        if not inside and line.startswith((b"Warning: [", b"Info: [")):
            inside = True
        if not inside:
            out.append(line)
        elif line.rstrip().endswith("\u256f".encode()):
            inside = False
    return b"".join(out)


def runs(lines):
    """`(arguments, what else)` of each `@run` line; one plain run without."""
    for line in lines or ["[]"]:
        args, end = json.JSONDecoder().raw_decode(line)
        yield args, json.loads(line[end:].strip() or "{}")


def once(cmd, args, given, timeout):
    """What one run of an executable gives: its status, output and files."""
    work = given["dir"]
    env = None
    if work:
        os.mkdir(work)
        for name, text in given.get("files", {}).items():
            path = Path(work, name)
            if name.endswith("/"):
                path.mkdir(parents=True, exist_ok=True)
            else:
                path.write_text(text, encoding="utf-8")
        # `HOME` (and Windows's) finds the cache of the compiled runtime.
        kept = ("PATH", "SYSTEMROOT", "TEMP", "TMP", "HOME", "LOCALAPPDATA", "USERPROFILE", "COIL_HASH_SEED")
        env = {**{k: v for k, v in os.environ.items() if k.upper() in kept}, **given.get("env", {})}
    given_in = {"input": given["stdin"].encode()} if "stdin" in given else {"stdin": subprocess.DEVNULL}
    try:
        out = subprocess.run([*cmd, *args], capture_output=True, timeout=timeout, env=env, cwd=work, **given_in)
        end = {"returncode": out.returncode, "stdout": out.stdout, "stderr": out.stderr}
        if work:
            end["files"] = {str(p.relative_to(work)): p.read_bytes() if p.is_file() else None for p in sorted(Path(work).rglob("*"))}
        return end
    except subprocess.TimeoutExpired:
        return None
    finally:
        if work:
            shutil.rmtree(work)


def main():
    argv = sys.argv[1:]
    extra = argv[argv.index("--") + 1:] if "--" in argv else []
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("coil", type=lambda p: str(Path(p).resolve()))
    parser.add_argument("paths", nargs="+")
    parser.add_argument("-j", "--jobs", type=int, default=os.cpu_count())
    parser.add_argument("--timeout", type=float, default=30, help="seconds an executable may run")
    parser.add_argument("--max-refused", type=int, help="fail when more programs are refused")
    parser.add_argument("--shard", default="1/1", metavar="I/N", help="only every Nth program, from the Ith")
    parser.add_argument("--target", help="the target of the package (default: the host)")
    parser.add_argument("--cc", help="the C compiler that links for --target")
    parser.add_argument("--runner", default="", help="the command that runs its executables")
    parser.add_argument("--jit", action="store_true", help="compare `coil FILE` against the package")
    args = parser.parse_args(argv[: argv.index("--")] if "--" in argv else argv)

    # Both sides hash with one seed: a program may print a hash.
    os.environ.setdefault("COIL_HASH_SEED", "1")
    part, of = map(int, args.shard.split("/"))
    files = list(sources(args.paths))[part - 1 :: of]
    cross = Cross(args.target, args.cc, args.runner, args.jit)
    counts, needs, alone = collections.Counter(), collections.Counter(), collections.Counter()
    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        jobs = {pool.submit(compare, args.coil, f, extra, args.timeout, cross): f for f in files}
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
    if files and not counts["same"] + counts["known"] + bad:
        print("no program ran on both sides")
        bad += 1
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

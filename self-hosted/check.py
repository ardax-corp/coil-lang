#!/usr/bin/env python3
"""Run the tests with the compiler that `bootstrap.py` made: nothing of the Rust compiler.

    self-hosted/check.py                 # the packages' own tests, then the corpus
    self-hosted/check.py packages        # or one of the two
    self-hosted/check.py corpus tests/strings
    self-hosted/check.py debugger        # gdb, lldb or cdb, whichever the system has
    self-hosted/check.py corpus --wasm   # the corpus as modules of WebAssembly, in Node

The corpus is `tests`. What fails there must be in `known_failures.txt`, and
what is listed there must fail: a line goes when its file passes. As WebAssembly
what `known_failures_wasm.txt` lists must fail too.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

from bootstrap import ARMATURE, GRANTS, HERE, PARTS, REPO, STDLIB, checkout

KNOWN = HERE / "known_failures.txt"
# What fails as WebAssembly only.
WASM = HERE / "known_failures_wasm.txt"
# Node 22 needs the second flag (`scripts/wasi_coil.mjs`).
NODE = "node --no-warnings --no-turbo-fast-api-calls scripts/wasi_coil.mjs"


def known(lists):
    """What is known to fail: a file, or `FILE :: CASE`."""
    lines = (line for of in lists for line in of.read_text().splitlines() if line and not line.startswith("#"))
    return {line.split(" -- ", 1)[0] for line in lines}


def packages(coil, roots):
    """The packages whose tests fail. Not optimized: most of them have the whole compiler in them."""
    failed = []
    for part in reversed(PARTS):
        before = time.time()
        done = subprocess.run([coil, "test", "-O0", *GRANTS, "--allow-ffi-exec", *roots, "tests"],
                              cwd=HERE / part, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, errors="replace")
        last = [line for line in done.stdout.splitlines() if line.startswith("test result")]
        print(f"{part}: {last[0] if last else f'status {done.returncode}'} ({time.time() - before:.0f} s)", flush=True)
        if done.returncode or not last:
            failed.append(part)
            print(done.stdout[-8000:])
    return failed


def corpus(coil, stdlib, paths, wasm):
    """Whether what fails below `paths` is what is known to."""
    lists = [KNOWN, WASM] if wasm else [KNOWN]
    listed, files, failed, summary, trouble = known(lists), set(), set(), None, False
    target = ["--target", "wasm32-wasip1", "--host", NODE] if wasm else []
    run = subprocess.Popen([coil, "test", "--json", "--allow-read", "--allow-write", "--allow-net", "--allow-env", *target,
                            "--root", stdlib / "src", "--root", "examples/src", *paths],
                           cwd=REPO, stdout=subprocess.PIPE, text=True, errors="replace")
    for line in run.stdout:
        told = json.loads(line)
        if told["event"] == "summary":
            summary = told
        elif told["event"] == "error":
            trouble = True
            print(told["message"])
        elif told["event"] == "file":
            file = told["file"]
            files.add(file)
            if told["ok"]:
                continue
            cases = {f"{file} :: {c['name']}": c for c in told["cases"] if not c["ok"] and c["name"] != file}
            # A file that does not compile, and one with nothing but `main`, is one case.
            for name, why in (cases or {file: told}).items():
                failed.add(name)
                if name not in listed:
                    print(f"FAILED {name}\n{json.dumps(why, indent=2)[:3000]}", flush=True)
    run.wait()
    if summary is None:
        sys.exit(f"the tests ended with {run.returncode} and no result")
    # It ends with 1 when a case fails. Anything else is the runner's own end, also after the summary.
    if run.returncode != (0 if summary["ok"] else 1):
        sys.exit(f"the tests ended with {run.returncode} after a result of {summary['failed']} failures")
    where = " and ".join(str(of.relative_to(REPO)) for of in lists)
    # One whose file is gone is never run again.
    fixed = sorted(n for n in listed - failed if n.split(" :: ")[0] in files or not (REPO / n.split(" :: ")[0]).exists())
    for name in fixed:
        print(f"{name} does not fail: remove its line from {where}")
    print(f"corpus: {summary['passed']} of {summary['total']} pass, {len(failed & listed)} fail as {where} say{"" if wasm else "s"}, "
          f"{len(failed - listed)} more fail")
    return not failed - listed and not fixed and not trouble


# What the system's debugger has to say of `debugged/values.coil` once `twice` has come back.
VALUES = [
    ("p->x", "6"),
    ("p->label->as.Inside.text", "origin"),
    ("node->next->point->x", "7"),
    ("xs->len", "3"),
    ("xs->data[1]", "20"),
    ("some.is", "Some"),
    ("some.as.Some", "41"),
    ("pair._0", "5"),
    ("pair._1", r"2\.5"),
    ("text->as.Elsewhere.text", "a text that is longer than thirty bytes"),
    ("shape->is", "Box"),
    ("shape->as.Box._1", "4"),
]

# The same of `debugged/optimized.coil`, before the last `total += twice`.
OPTIMIZED = [("n", "7"), ("scale", r"1\.5"), ("total", "49"), ("x", "2"), ("twice", "4"), ("share", r"1\.6875")]


def debugger(coil, stdlib):
    """Whether the system's debugger stops at a line and shows the values there."""
    values, last, then = VALUES, "total += twice", []
    if os.name == "nt":
        # `cdb` prints the first byte of an array. It refuses a line that is in two places, as
        # the optimizer puts this one: from the line before it is one step.
        values = [(name, "'o'" if want == "origin" else want) for name, want in VALUES]
        last, then = "share = share", ["p"]
    plain = look(coil, stdlib, "values", ["-O0"], ["return m", "let _ = println((n"], [], "coil::twice", values)
    return look(coil, stdlib, "optimized", ["--opt"], [last] * 3, then, "coil::work", OPTIMIZED) and plain


def look(coil, stdlib, program, flags, stops, then, where, values):
    """Runs `debugged/PROGRAM.coil` up to each of `stops` in turn, a part of a line of it, the
    first one in function `where`. At the last one it does `then` and asks for `values`."""
    source = HERE / f"debugged/{program}.coil"
    lines = source.read_text().splitlines()
    at = dict.fromkeys(next(i for i, line in enumerate(lines, 1) if stop in line) for stop in stops)
    with tempfile.TemporaryDirectory() as folder:
        out = Path(folder, program + (".exe" if os.name == "nt" else ""))
        if os.name == "nt":
            # Microsoft's debuggers cannot read the `.pdb` of GNU ld.
            flags = [*flags, "--link-arg=-fuse-ld=lld"]
        subprocess.run([coil, "package", *flags, "--strip-symbols", "none", "--root", stdlib / "src", source, "-o", out],
                       check=True, cwd=REPO)
        names = [name for name, _ in values]
        again = len(stops) - 1
        if os.name == "nt":
            kits = Path(os.environ["ProgramFiles(x86)"], "Windows Kits/10/Debuggers/x64/cdb.exe")
            tool = shutil.which("cdb") or kits
            # With the name of the program it reads its `.pdb` at once.
            steps = ["l+*", *(f"bu `{program}!{source.name}:{n}`" for n in at), "g", "k 2", *["g"] * again, *then,
                     "dv", *(f"?? {name}" for name in names), "q"]
            command = [tool, "-lines", "-y", folder, "-srcpath", source.parent, "-c", "; ".join(steps), out]
        elif sys.platform == "darwin":
            steps = [f"breakpoint set --file {source.name} --line {n}" for n in at]
            steps += ["run", "bt 2", *["continue"] * again, *then, *(f"p {name}" for name in names), "kill"]
            command = ["lldb", "-b", *(x for step in steps for x in ("-o", step)), out]
        else:
            steps = [f"break {source.name}:{n}" for n in at]
            steps += ["run", "bt 2", *["continue"] * again, *then, *(f"print {name}" for name in names), "kill"]
            command = ["gdb", "-q", "-batch", *(x for step in steps for x in ("-ex", step)), out]
        done = subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, errors="replace", timeout=300)
    # In this order, each as a word: a debugger writes more around them.
    rest, missing = done.stdout, []
    for name, want in [("where it is", where), ("who called", "coil::main"), *values]:
        found = re.search(rf"(?<![\w.])(0n)?{want}(?![\w.])", rest)
        if found:
            rest = rest[found.end():]
        else:
            missing.append(f"{name}: no {want}")
    if missing:
        print(done.stdout)
    print("\n".join(missing) or f"{program}: {Path(command[0]).name} shows all {len(values)} values")
    return not missing


# What a page or another host does with a module that is not run once: each has a program and a
# script in `scripts/wasm`, and what the two say.
HOSTS = {
    "exports": "started\ntotal 6\nscale 2.5 1.25\nhello, page\nsaid from coil",
    "frames": "started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\n"
              "page: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)",
}


def hosts(coil, stdlib):
    """Whether modules do what their hosts ask for after the start."""
    right = True
    with tempfile.TemporaryDirectory() as work:
        for name, says in HOSTS.items():
            made = f"{work}/{name}.wasm"
            done = subprocess.run([coil, "package", "--opt", "--target", "wasm32-wasip1", "--root", stdlib / "src",
                                   f"scripts/wasm/{name}.coil", "-o", made],
                                  cwd=REPO, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            if done.returncode == 0:
                done = subprocess.run(["node", "--no-warnings", "--no-turbo-fast-api-calls", f"scripts/wasm/{name}_host.mjs", made],
                                      cwd=REPO, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            good = done.returncode == 0 and done.stdout.rstrip("\n") == says
            right = right and good
            print(f"{name}: {'as its host expects' if good else done.stdout}")
    return right


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("what", nargs="?", choices=("packages", "corpus", "debugger"))
    ap.add_argument("paths", nargs="*", help="files or folders of the corpus")
    ap.add_argument("--coil", type=Path, default=REPO / "target/self-hosted" / ("coil.exe" if os.name == "nt" else "coil"))
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    ap.add_argument("--wasm", action="store_true", help="the corpus as WebAssembly")
    args = ap.parse_args()
    if args.wasm and args.what != "corpus":
        ap.error("--wasm is for the corpus")
    coil = args.coil.resolve()
    if not coil.exists():
        sys.exit(f"no {coil}: self-hosted/bootstrap.py makes it")
    armature = (args.armature or checkout("armature", ARMATURE)).resolve()
    stdlib = (args.stdlib or checkout("coil-stdlib", STDLIB)).resolve()
    roots = [x for root in [*(HERE / p / "src" for p in PARTS), armature / "src", stdlib / "src"] for x in ("--root", root)]
    right = True
    if args.what == "debugger":
        sys.exit(not debugger(coil, stdlib))
    if args.what != "corpus":
        right = not packages(coil, roots)
    if args.what != "packages":
        right = corpus(coil, stdlib, args.paths or ["tests"], args.wasm) and right
        if args.wasm and not args.paths:
            right = hosts(coil, stdlib) and right
    sys.exit(not right)


if __name__ == "__main__":
    main()

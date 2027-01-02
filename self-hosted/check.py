#!/usr/bin/env python3
"""Run the tests with the compiler that `bootstrap.py` made: nothing of the Rust compiler.

    self-hosted/check.py                 # the packages' own tests, the corpus and the command line
    self-hosted/check.py packages        # or one of them
    self-hosted/check.py corpus tests/strings
    self-hosted/check.py corpus --wasm   # the corpus as modules of WebAssembly, in Node
    self-hosted/check.py cli             # the tests that start `coil`

The corpus is `tests` but for `tests/cli`. What fails there must be in `known_failures.txt`, and
what is listed there must fail: a line goes when its file passes. As WebAssembly
what `known_failures_wasm.txt` lists must fail too.
"""

import argparse
import json
import os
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


def cli(coil, stdlib, paths):
    """Whether the tests pass that start `coil` as someone in a shell does."""
    run = subprocess.run([coil, "test", "--allow-exec", "--allow-read", "--allow-write", "--allow-env", "--allow-net",
                          "--root", "tests/cli/src", "--root", stdlib / "src",
                          # Tests that read JSON use `native::json`.
                          "--root", HERE / "native/src", "--root", HERE / "syntax/src", *paths],
                         cwd=REPO, env={**os.environ, "COIL": str(coil), "COIL_STDLIB": str(stdlib / "src")})
    return run.returncode == 0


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
    ap.add_argument("what", nargs="?", choices=("packages", "corpus", "cli"))
    ap.add_argument("paths", nargs="*", help="files or folders of the corpus or of `tests/cli`")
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
    if args.what in (None, "packages"):
        right = not packages(coil, roots)
    if args.what in (None, "corpus"):
        every = sorted(f.relative_to(REPO).as_posix() for f in (REPO / "tests").iterdir()
                       if f.name != "cli" and any(f.rglob("*.coil")))
        right = corpus(coil, stdlib, args.paths or every, args.wasm) and right
        if args.wasm and not args.paths:
            right = hosts(coil, stdlib) and right
    if args.what in (None, "cli"):
        right = cli(coil, stdlib, args.paths or sorted(f.relative_to(REPO).as_posix() for f in (REPO / "tests/cli").glob("*.coil"))) and right
    sys.exit(not right)


if __name__ == "__main__":
    main()

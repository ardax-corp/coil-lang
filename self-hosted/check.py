#!/usr/bin/env python3
"""Run the tests with the compiler that `bootstrap.py` made: nothing of the Rust compiler.

    self-hosted/check.py                 # the packages' own tests, then the corpus
    self-hosted/check.py packages        # or one of the two
    self-hosted/check.py corpus tests/strings
    self-hosted/check.py corpus --wasm   # the corpus as modules of WebAssembly, in Node
    self-hosted/check.py corpus --wasm --threads tests/tasks   # with threads
    self-hosted/check.py pages           # programs for a web page, in Node

The corpus is `tests`. What fails there must be in `known_failures.txt`, and
what is listed there must fail: a line goes when its file passes. As WebAssembly
what `known_failures_wasm.txt` lists must fail too. Files and programs that call
C run there when COIL_TARGETS_DIR names a folder that `scripts/wasm/system_kit.sh` made.
"""

import argparse
import json
import os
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
NODE_THREADS = NODE.replace("wasi_coil", "wasi_threads")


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


def corpus(coil, stdlib, paths, wasm, threads=False):
    """Whether what fails below `paths` is what is known to."""
    lists = [KNOWN, WASM] if wasm else [KNOWN]
    listed, files, failed, summary, trouble = known(lists), set(), set(), None, False
    target = ["--target", "wasm32-wasip1", "--host", NODE] if wasm else []
    if threads:
        target = ["--target", "wasm32-wasip1-threads", "--host", NODE_THREADS]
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


# What the programs in `scripts/wasm` print that call C.
CALLS_C = {
    "c_calls": "abs = 5\nstrlen = 5\nprintf 7 seven 7.25\ntwice = 42\nadd = 11 22\nwrap = 3.0\napply = 27 41\n"
               "each = 60\nwith_text = 8\nhalve = 2.0\nitem = 15\npointers = 8 30 5\ndeclared twice = -42 -8 true",
    "c_waits": "12",
}


def calls_c(coil, stdlib):
    """Whether modules with C in them, `scripts/wasm/c_lib.c` and the C library, work."""
    right = True
    with tempfile.TemporaryDirectory() as work:
        library = f"{work}/libgeo.a"
        for command in (["clang", "--target=wasm32-wasi", "-O2", "-c", "scripts/wasm/c_lib.c", "-o", f"{work}/c_lib.o"],
                        ["ar", "rcs", library, f"{work}/c_lib.o"]):
            subprocess.run(command, cwd=REPO, check=True)
        for name, says in CALLS_C.items():
            for faster in (["--opt"], []):
                made = f"{work}/{name}.wasm"
                done = subprocess.run([coil, "package", *faster, "--target", "wasm32-wasip1", "--allow-libc", "--allow-dload", "geo",
                                       "--link", library, "--root", stdlib / "src", f"scripts/wasm/{name}.coil", "-o", made],
                                      cwd=REPO, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                if done.returncode == 0:
                    done = subprocess.run([*NODE.split(), made], cwd=REPO, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                good = done.returncode == 0 and done.stdout.rstrip("\n") == says
                right = right and good
                print(f"{' '.join([name, *faster])}: {'as it should' if good else done.stdout}")
    return right


# What runs in a web page, in Node instead of one: a cross-section of the examples.
PAGES = ["fib", "vec", "tree", "collections_map", "coro_gen", "coro_send", "thread_join", "thread_channel", "string_fmt", "option",
         "result", "raise_try", "panic"]


def pages(coil, stdlib):
    """Whether programs for `wasm32-unknown-emscripten` do what they do natively, with and without threads. Where there
    is `emcc`, also those that call C."""
    right = True

    def told(what, done, says, status=0):
        nonlocal right
        good = done.returncode == status and done.stdout.rstrip("\n") == says.rstrip("\n")
        right = right and good
        print(f"{what}: {'as it should' if good else f'{done.returncode} {done.stdout} {done.stderr}'}", flush=True)

    def run(*command):
        return subprocess.run(command, cwd=REPO, capture_output=True, text=True)

    def package(what, source, out, *flags):
        nonlocal right
        done = run(coil, "package", "--opt", "--target", "wasm32-unknown-emscripten", "--root", stdlib / "src", *flags, source, "-o", out)
        if done.returncode:
            right = False
            print(f"{what}: {done.stdout}{done.stderr}", flush=True)
        return done.returncode == 0

    with tempfile.TemporaryDirectory() as work:
        for threads in ([], ["--threads"]):
            for name in PAGES:
                what, source, out = " ".join([name, *threads]), f"examples/{name}.coil", f"{work}/{name}.js"
                if package(what, source, out, *threads):
                    own = run(coil, "run", "--opt", "--root", stdlib / "src", source)
                    told(what, run("node", out), own.stdout, own.returncode)
            what = " ".join(["frames", *threads])
            if package(what, "scripts/wasm/frames.coil", f"{work}/frames.html", *threads):
                told(what, run("node", "scripts/wasm/emscripten_frames.cjs", f"{work}/frames.js"), HOSTS["frames"])
            if not shutil.which("emcc"):
                continue
            what, library = " ".join(["c_calls", *threads]), f"{work}/libgeo.a"
            Path(library).unlink(missing_ok=True)
            for command in (["emcc", "-O2", *(["-pthread"] if threads else []), "-c", "scripts/wasm/c_lib.c", "-o", f"{work}/c_lib.o"],
                            ["emar", "rcs", library, f"{work}/c_lib.o"]):
                subprocess.run(command, cwd=REPO, check=True)
            if package(what, "scripts/wasm/c_calls.coil", f"{work}/c_calls.js", "--allow-libc", "--allow-dload", "geo",
                       "--link", library, *threads):
                told(what, run("node", f"{work}/c_calls.js"), CALLS_C["c_calls"])
    return right


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("what", nargs="?", choices=("packages", "corpus", "pages"))
    ap.add_argument("paths", nargs="*", help="files or folders of the corpus")
    ap.add_argument("--coil", type=Path, default=REPO / "target/self-hosted" / ("coil.exe" if os.name == "nt" else "coil"))
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    ap.add_argument("--wasm", action="store_true", help="the corpus as WebAssembly")
    ap.add_argument("--threads", action="store_true", help="with --wasm: each thread in an instance of its own")
    args = ap.parse_args()
    if args.threads and not args.wasm:
        ap.error("--threads is for --wasm")
    if args.wasm and args.what != "corpus":
        ap.error("--wasm is for the corpus")
    coil = args.coil.resolve()
    if not coil.exists():
        sys.exit(f"no {coil}: self-hosted/bootstrap.py makes it")
    armature = (args.armature or checkout("armature", ARMATURE)).resolve()
    stdlib = (args.stdlib or checkout("coil-stdlib", STDLIB)).resolve()
    roots = [x for root in [*(HERE / p / "src" for p in PARTS), armature / "src", stdlib / "src"] for x in ("--root", root)]
    if args.what == "pages":
        sys.exit(not pages(coil, stdlib))
    right = True
    if args.what != "corpus":
        right = not packages(coil, roots)
    if args.what != "packages":
        right = corpus(coil, stdlib, args.paths or ["tests"], args.wasm, args.threads) and right
        if args.wasm and not args.threads and not args.paths:
            right = hosts(coil, stdlib) and right
            if os.environ.get("COIL_TARGETS_DIR"):
                right = calls_c(coil, stdlib) and right
            else:
                print("C in WebAssembly: not tried, COIL_TARGETS_DIR is not set (scripts/wasm/system_kit.sh)")
    sys.exit(not right)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Make `coil` with the compiler written in Coil: no Rust compiler and no cargo.

    self-hosted/bootstrap.py
    target/self-hosted/coil test --root .deps/self-hosted/coil-stdlib/src tests/strings

makes `target/self-hosted/coil` (`native/tools/coil.coil`, with Armature as
its backend) and puts beside it what it needs to run: `prelude`, the text of
the runtime, and `runtime`, where it keeps the code of that. It has `package`,
`run`, `test`, `debug` and `mutate`.

An earlier compiler makes the new one. That is the one of the last run, if
there is one, and otherwise the toolkit of the `edge` release, which is
downloaded as it is and then makes only the one that makes the result.
`--fresh` begins with the download again, and `--seed COIL` with another one.

`--check` lets the result make itself once more, and fails unless what comes
out is the same byte for byte.

`--cache` takes the machine code of functions that did not change from the
runs before: about one minute in place of two if most are the same. A change
to Armature or to the passes of `native::crew` shows only without it, unless
it also changes the version that each of the two has for this.

Armature and coil-stdlib come from GitHub, at the revisions below, into
`.deps/self-hosted`. `--armature DIR` and `--stdlib DIR` take other checkouts.

`--out DIR` puts the result in DIR, which has to be new, empty or from here.

For x86-64 Linux. Needs git, curl and a C compiler, which links.
"""

import argparse
import filecmp
import hashlib
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
DEPS = REPO / ".deps/self-hosted"
PARTS = ("native", "command", "link", "opt", "compiler", "syntax", "mir")
PRELUDE = REPO / "compiler/src/prelude"
DOCS = REPO / "compiler/src/builtin_docs"
GRANTS = ("-A", "--allow-libc", "--allow-memory")

# The revisions that this tree is made and tested with.
ARMATURE = "c42aeb47224867ed3d6f30520248594dd0a80abb"
STDLIB = "0181c4aae53defaa0413aa197f5f6ce87e059b40"

EDGE = "https://github.com/ardax-corp/coil-lang/releases/download/edge"
TOOLKIT = "coil-x86_64-unknown-linux-gnu.tar.gz"

# The file that says a folder is one that this script makes.
MARK = ".made-by-bootstrap"


def say(text):
    print(text, flush=True)


def run(*cmd, **kw):
    done = subprocess.run([str(c) for c in cmd], capture_output=True, text=True, errors="replace", **kw)
    if done.returncode:
        sys.exit(f"{' '.join(str(c) for c in cmd[:3])} ...: status {done.returncode}\n{done.stdout[-4000:]}{done.stderr[-4000:]}")
    return done.stdout


def checkout(name, revision):
    """`.deps/self-hosted/NAME` at `revision`. What someone changed in it stays."""
    there = DEPS / name
    if not (there / ".git").exists():
        if there.exists():
            sys.exit(f"{there} is there and is no git checkout")
        there.mkdir(parents=True)
        run("git", "init", "-q", there)
        run("git", "-C", there, "remote", "add", "origin", f"https://github.com/ardax-corp/{name}")
    git = ("git", "-C", there)
    now = subprocess.run([*map(str, git), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()
    if now != revision:
        if run(*git, "status", "--porcelain", "--untracked-files=no"):
            sys.exit(f"{there} has changes and is not at {revision[:7]}: name it with --{'stdlib' if 'stdlib' in name else name} to use it")
        say(f"{name} {revision[:7]}")
        run(*git, "fetch", "-q", "--depth", "1", "origin", revision)
        run(*git, "checkout", "-q", "--detach", revision)
    return there


def toolkit():
    """The `coil` of the `edge` release."""
    home = DEPS / "edge"
    home.mkdir(parents=True, exist_ok=True)
    get = ("curl", "-fsSL", "--retry", "3", "--proto", "=https", "--proto-redir", "=https")
    sums = run(*get, f"{EDGE}/SHA256SUMS")
    want = next((line.split()[0] for line in sums.splitlines() if line.split()[1:] == [TOOLKIT]), None)
    if want is None:
        sys.exit(f"the edge release has no {TOOLKIT}")
    packed, mark = home / TOOLKIT, home / "sha256"
    if not mark.exists() or mark.read_text() != want:
        say("downloading the edge toolkit")
        run(*get, "-o", packed, f"{EDGE}/{TOOLKIT}")
        have = hashlib.sha256(packed.read_bytes()).hexdigest()
        if have != want:
            sys.exit(f"{TOOLKIT}: its checksum is {have}, not {want}")
        unpacked = home / "toolkit"
        shutil.rmtree(unpacked, ignore_errors=True)
        with tarfile.open(packed) as tar:
            tar.extractall(unpacked, filter="data")
        packed.unlink()
        mark.write_text(want)
    found = sorted((home / "toolkit").rglob("coil"))
    if not found:
        sys.exit(f"{TOOLKIT} has no coil")
    return found[0]


def is_rust(coil):
    """Whether `coil` is the one written in Rust, which has its runtime inside and not beside it."""
    return not (coil.parent / "prelude").is_dir()


def try_out(coil, work, stdlib):
    """Ends here if `coil` cannot run and package a program."""
    source = work / "hello.coil"
    source.write_text('use io::sync::println;\n\nfn main() {\n    let _ = println("hello");\n}\n')
    roots = ("--root", stdlib / "src")
    said = [run(coil, "run", *roots, source)]
    run(coil, "package", *roots, source, "-o", work / "hello")
    said.append(run(work / "hello"))
    if said != ["hello\n"] * 2:
        sys.exit(f"the new compiler makes a program that says {said}")


class Differ(Exception):
    """Two compilers that should be the same are not."""


def claim(out):
    """Makes the folder `out`, where files are replaced, or ends here if it has those of others."""
    mark = out / MARK
    if mark.is_file():
        return
    if out.exists() and (not out.is_dir() or any(out.iterdir())):
        sys.exit(f"{out} was not made by this script and is not empty: name another folder with --out")
    out.mkdir(parents=True, exist_ok=True)
    mark.write_text("self-hosted/bootstrap.py replaces what is in this folder.\n")


def build(seed, work, out, roots, stdlib, args):
    """Makes the compiler in `work`, and puts it in `out` once it runs."""
    # Beside each compiler that is made here, as they are in the end.
    shutil.copytree(PRELUDE, work / "prelude")

    def make(by, name):
        flags = [] if is_rust(by) else ["--opt", "--prelude", work / "prelude"]
        if args.cache and flags:
            flags += ["--cache", out / "cache"]
        before = time.time()
        made = work / name
        run(by, "package", *GRANTS, *flags, *(x for root in roots for x in ("--root", root)),
            HERE / "native/tools/coil.coil", "-o", made, cwd=REPO)
        say(f"{name}, by {by.relative_to(REPO) if by.is_relative_to(REPO) else by}: {time.time() - before:.0f} s")
        return made

    coil = make(seed, "first")
    # That of another backend is there to make one of Armature's.
    if args.check or is_rust(seed):
        coil = make(coil, "second")
    if args.check:
        if not filecmp.cmp(coil, make(coil, "third"), shallow=False):
            raise Differ("the second compiler makes another program of its own source, the third")
        say("it makes itself, byte for byte")
    try_out(coil, work, stdlib)

    shutil.copytree(DOCS, work / "builtin_docs")
    for name in ("prelude", "builtin_docs", "runtime"):
        if (out / name).exists():
            shutil.rmtree(out / name)
    for name in ("prelude", "builtin_docs"):
        (work / name).rename(out / name)
    (out / "runtime").mkdir()
    os.replace(coil, out / "coil")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seed", type=Path, metavar="COIL", help="the compiler to begin with")
    ap.add_argument("--fresh", action="store_true", help="begin with the edge toolkit, not with the last result")
    ap.add_argument("--check", action="store_true", help="check that the result makes itself")
    ap.add_argument("--cache", action="store_true", help="keep the code of functions for the next time")
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    ap.add_argument("--out", type=Path, default=REPO / "target/self-hosted", metavar="DIR")
    args = ap.parse_args()
    if args.check and args.cache:
        ap.error("--check makes all code itself: leave out --cache")
    if (platform.system(), platform.machine()) != ("Linux", "x86_64"):
        sys.exit("only on x86-64 Linux so far")
    out = args.out.resolve()
    armature = (args.armature or checkout("armature", ARMATURE)).resolve()
    stdlib = (args.stdlib or checkout("coil-stdlib", STDLIB)).resolve()
    roots = [*(HERE / p / "src" for p in PARTS), armature / "src", stdlib / "src"]
    for root in roots:
        if not root.is_dir():
            sys.exit(f"{root} is not there")

    last = out / "coil"
    seed = args.seed or (last if last.exists() and not args.fresh else toolkit())
    claim(out)
    # A folder of its own, which goes whatever happens. Beside the result, to be renamed into it.
    work = Path(tempfile.mkdtemp(prefix="work-", dir=out))
    try:
        build(seed.resolve(), work, out, roots, stdlib, args)
    except Differ as e:
        sys.exit(f"{e}: both are in {work}")
    except BaseException:
        shutil.rmtree(work)
        raise
    shutil.rmtree(work)
    say(f"made {last}")


if __name__ == "__main__":
    main()

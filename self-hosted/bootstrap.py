#!/usr/bin/env python3
"""Make `coil` with the compiler written in Coil: no Rust compiler and no cargo.

    self-hosted/bootstrap.py
    target/self-hosted/coil test --root .deps/self-hosted/coil-stdlib/src tests/strings

makes `target/self-hosted/coil` (`native/tools/coil.coil`, with Armature as
its backend) and puts beside it what it needs to run: `prelude`, the text of
the runtime, and `runtime`, where it keeps the code of that. It has `package`,
`run`, `test`, `debug` and `mutate`.

An earlier compiler makes the new one. That is the one of the last run, if
there is one, and otherwise the seed that `bootstrap.lock` names: a release of
this compiler, which is downloaded once, has to have the checksum that is
written there, and makes only the one that makes the result. `--fresh` begins
with the seed again, and `--provenance` also asks GitHub, with `gh`, whether
`self-hosted-seed.yml` made it. `--seed COIL` begins with another compiler, and
`--edge` with the toolkit of the `edge` release, which the Rust compiler made:
the way out if the seed cannot be had.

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
import json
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

LOCK = HERE / "bootstrap.lock"
RELEASES = "https://github.com/ardax-corp/coil-lang/releases/download"
GET = ("curl", "-fsSL", "--retry", "3", "--proto", "=https", "--proto-redir", "=https")

EDGE = f"{RELEASES}/edge"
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


def sha256(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def locked():
    """What `bootstrap.lock` has for this system: the release, its file, the checksum of that, and
    the branch it was made on."""
    lock = json.loads(LOCK.read_text())
    host = f"{platform.machine()}-{platform.system().lower()}"
    if host not in lock["seeds"]:
        sys.exit(f"{LOCK.name} has no seed for {host}: name a compiler with --seed")
    return {"release": lock["release"], **lock["seeds"][host], "branch": lock["branch"]}


def pinned(work, provenance):
    """The `coil` of `bootstrap.lock`, unpacked in `work` from a file that is checked each time."""
    lock = locked()
    release, name, want = lock["release"], lock["file"], lock["sha256"]
    packed = DEPS / "seed" / release / name
    if not packed.exists():
        say(f"downloading {RELEASES}/{release}/{name}")
        packed.parent.mkdir(parents=True, exist_ok=True)
        new = work / name
        run(*GET, "-o", new, f"{RELEASES}/{release}/{name}")
        have = sha256(new)
        if have != want:
            sys.exit(f"{release}/{name}: its checksum is {have}, and {want} in {LOCK.name}")
        os.replace(new, packed)
    have = sha256(packed)
    if have != want:
        sys.exit(f"{packed}: its checksum is {have}, and {want} in {LOCK.name}. Delete it to download it again")
    if provenance:
        run("gh", "attestation", "verify", packed, "--repo", "ardax-corp/coil-lang",
            "--signer-workflow", "ardax-corp/coil-lang/.github/workflows/self-hosted-seed.yml",
            "--source-ref", f"refs/heads/{lock['branch']}")
        say(f"self-hosted-seed.yml made {release} on {lock['branch']}")
    there = work / "seed"
    with tarfile.open(packed) as tar:
        tar.extractall(there, filter="data")
    return there / name.removesuffix(".tar.xz") / "coil"


def toolkit():
    """The `coil` of the `edge` release."""
    home = DEPS / "edge"
    home.mkdir(parents=True, exist_ok=True)
    sums = run(*GET, f"{EDGE}/SHA256SUMS")
    want = next((line.split()[0] for line in sums.splitlines() if line.split()[1:] == [TOOLKIT]), None)
    if want is None:
        sys.exit(f"the edge release has no {TOOLKIT}")
    packed, mark = home / TOOLKIT, home / "sha256"
    if not mark.exists() or mark.read_text() != want:
        say("downloading the edge toolkit")
        run(*GET, "-o", packed, f"{EDGE}/{TOOLKIT}")
        have = sha256(packed)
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


def build(seed, old, work, out, roots, stdlib, args):
    """Makes the compiler in `work`, and puts it in `out` once it runs. If `seed` is an `old` one,
    the one that it makes does that, so that the code of the result is that of this tree."""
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
    if args.check or old or is_rust(seed):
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
    ap.add_argument("--fresh", action="store_true", help="begin with the seed of bootstrap.lock, not with the last result")
    ap.add_argument("--provenance", action="store_true", help="check with gh where that seed was made")
    ap.add_argument("--edge", action="store_true", help="begin with the toolkit of the edge release, made by the Rust compiler")
    ap.add_argument("--check", action="store_true", help="check that the result makes itself")
    ap.add_argument("--cache", action="store_true", help="keep the code of functions for the next time")
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    ap.add_argument("--out", type=Path, default=REPO / "target/self-hosted", metavar="DIR")
    args = ap.parse_args()
    if args.check and args.cache:
        ap.error("--check makes all code itself: leave out --cache")
    if args.seed and (args.fresh or args.edge) or args.fresh and args.edge:
        ap.error("one of --seed, --fresh and --edge")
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
    fresh = args.fresh or not (args.seed or args.edge or last.exists())
    if args.provenance and not fresh:
        ap.error("--provenance is for the seed of bootstrap.lock: add --fresh")
    claim(out)
    # A folder of its own, which goes whatever happens. Beside the result, to be renamed into it.
    work = Path(tempfile.mkdtemp(prefix="work-", dir=out))
    try:
        seed = pinned(work, args.provenance) if fresh else args.seed or (toolkit() if args.edge else last)
        build(seed.resolve(), fresh, work, out, roots, stdlib, args)
    except Differ as e:
        sys.exit(f"{e}: both are in {work}")
    except BaseException:
        shutil.rmtree(work)
        raise
    shutil.rmtree(work)
    say(f"made {last}")


if __name__ == "__main__":
    main()

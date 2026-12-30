#!/usr/bin/env python3
"""Compare the programs of the repositories beside coil-lang, as compare.py does.

Takes every repository with a `coil.toml` beside coil-lang (or under `--beside`), or
only those named, and coil's own packages and `examples/projects`. The modules of each are looked for
under the `roots` of its `coil.toml`, and those of the repositories it depends on, which it
finds by the names of the modules that the files import. What a file prints is compared
where both can run it: a server that is missing stops both the same way, and for a native
library that is neither installed nor in `--native DIR` (as `lib<NAME>.so`) one is made
with `cc` whose functions all give 0.

Prints one line for each repository, and below them what is not as it should be.
"""

import argparse
import ctypes.util
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

from compare import PARTS, REPO

KINDS = ["same run", "refused", "wrong", "other run"]


def roots_of(folder):
    """The folders of the package's own modules."""
    folder = folder.resolve()
    toml = tomllib.loads((folder / "coil.toml").read_text())
    named = [(folder / r).resolve() for r in toml.get("module", {}).get("roots", ["./src"])]
    return [r for r in named if r.is_dir() and r.is_relative_to(folder)]


def stem(library):
    """The name by which `coil --allow-dload` knows a library."""
    return re.sub(r"\.(so(\..*)?|dylib|dll)$", "", library).removeprefix("lib")


def imports(files):
    """The first names of the modules that `files` import."""
    return {m for f in files for m in re.findall(r"^\s*(?:pub )?use (\w+)", f.read_text(errors="replace"), re.M)}


def has_program(file):
    return re.search(r"^\s*(?:async )?(?:fn main\(|test\()", file.read_text(errors="replace"), re.M)


def stand_ins(files, there, to):
    """Makes a library in the folder `to` for each that the `extern` blocks of `files` name
    and that is not there, with their functions. Gives the names of all."""
    wanted = {}
    for f in files:
        for library, body in re.findall(r'^\s*extern "([^"]+)" \{(.*?)^\}', f.read_text(errors="replace"), re.M | re.S):
            functions = wanted.setdefault(stem(library), set())
            for attrs, name in re.findall(r"((?:#\[[^\n]*\]\s*)*)fn (\w+)\(", re.sub(r"//.*", "", body)):
                symbol = re.search(r'symbol\("(\w+)"\)', attrs)
                functions.add(symbol[1] if symbol else name)
    to.mkdir(parents=True, exist_ok=True)
    for library, functions in wanted.items():
        made = to / f"lib{library}.so"
        if library == "c" or ctypes.util.find_library(library) or there and (there / made.name).exists():
            made.unlink(missing_ok=True)
            continue
        code = "".join(f"long {f}(void) {{ return 0; }}\n" for f in sorted(functions))
        subprocess.run(["cc", "-w", "-fno-builtin", "-shared", "-fPIC", "-x", "c", "-", "-o", made], input=code, text=True, check=True)
    return sorted(wanted)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("names", nargs="*", help="only these repositories or packages")
    ap.add_argument("--beside", type=Path, default=REPO.parent, metavar="DIR", help="the folder the repositories are in")
    ap.add_argument("--native", type=Path, metavar="DIR", help="where native libraries are")
    ap.add_argument("--keep", type=Path, metavar="DIR", help="work in this folder, and leave it for the next run")
    ap.add_argument("--compiler", type=Path, metavar="FILE", help="as compare.py has it")
    ap.add_argument("--timeout", type=int, default=20, metavar="SECS", help="stop a program that runs for longer")
    ap.add_argument("--no-opt", action="store_true", help="do not optimize the programs built here")
    ap.add_argument("--show", type=int, default=5, metavar="N", help="print N cases of each kind")
    ap.add_argument("--jobs", type=int, default=2, metavar="N", help="run N processes at a time")
    args = ap.parse_args()
    beside = args.beside.resolve()
    others = {d.name: d for d in sorted(beside.iterdir()) if (d / "coil.toml").exists() and not (d / "self-hosted").exists()}
    # What each repository gives, by the first name of its modules.
    giver = {}
    for d in others.values():
        for r in roots_of(d):
            for m in r.iterdir():
                if m.is_dir() or m.suffix == ".coil":
                    giver.setdefault(m.stem, []).append(d)
    parts = {p: REPO / "self-hosted" / p for p in PARTS}
    projects = {f"projects/{d.name}": d for d in sorted((REPO / "examples/projects").iterdir()) if d.is_dir()}
    below, bad = [], False
    print(f"{'':24}{'files':>7}" + "".join(f"{k:>11}" for k in [*KINDS, "other"]), flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        tmp = args.keep.resolve() if args.keep else Path(tmp)
        tmp.mkdir(parents=True, exist_ok=True)
        (tmp / "build.ccoil").unlink(missing_ok=True)
        for name, d in {**others, **parts, **projects}.items():
            if args.names and name not in args.names:
                continue
            files = sorted(f for f in d.rglob("*.coil") if not any(p.startswith(".") for p in f.relative_to(d).parts))
            if name in parts:
                roots = [REPO / "self-hosted" / p / "src" for p in PARTS]
            else:
                # The repositories it needs, and those that these need.
                roots, need, seen = roots_of(d), [d], {d}
                while need:
                    at = need.pop()
                    local = {m.stem for r in roots_of(at) for m in r.iterdir()}
                    used = files if at == d else [f for r in roots_of(at) for f in r.rglob("*.coil")]
                    for m in sorted(imports(used) - local):
                        for o in giver.get(m, []):
                            # Two may have a module of one name: a library is what is meant.
                            if o not in seen and o.name.startswith("coil-"):
                                seen.add(o)
                                need.append(o)
                                roots += roots_of(o)
            programs = [f for f in files if has_program(f) and "compile_fail" not in f.parts]
            if not programs:
                print(f"{name:24}{0:7}", flush=True)
                continue
            made = tmp / "native" / name
            native = stand_ins({*programs, *(f for r in roots for f in r.rglob("*.coil"))}, args.native, made)
            flags = [f"--allow-dload {s} --dload-trusted {s}" for s in native]
            flags += [f"--ffi-search-path {p.resolve()}" for p in [*([args.native] if args.native else []), made]]
            # What the programs write is not put in the repository.
            work = tmp / "work" / name
            shutil.rmtree(work, ignore_errors=True)
            shutil.copytree(d, work, ignore=shutil.ignore_patterns(".git"))
            cmd = [sys.executable, Path(__file__).with_name("compare.py"), *programs, "--jobs", str(args.jobs), "--show", str(args.show),
                   "--stdlib", beside / "coil-stdlib/src", "--cwd", work, "--compiler", args.compiler or tmp / "build.ccoil",
                   "--timeout", str(args.timeout), "--flags=" + " ".join(flags), *(x for r in roots for x in ("--root", r))]
            if args.keep:
                cmd += ["--keep", tmp / name.replace("/", "-")]
            if not args.no_opt:
                cmd.append("--opt")
            done = subprocess.run(cmd, capture_output=True, text=True)
            *lines, last = done.stdout.splitlines() or [""]
            counts = {k: int(n) for n, k in re.findall(r"(\d+) ([a-z ]+)", last.partition(": ")[2])}
            built = re.search(r"(\d+) compile", last)
            if not built:
                sys.exit(f"{name}: {done.stdout}{done.stderr}")
            left = len(programs) - int(built[1])
            more = sum(n for k, n in counts.items() if k not in KINDS)
            print(f"{name:24}{len(programs):7}" + "".join(f"{counts.get(k, 0):11}" for k in KINDS) + f"{more:11}" + (f"   ({left} the Rust compiler does not take)" if left else ""), flush=True)
            if lines:
                below.append(f"\n{name}:\n" + "\n".join(lines))
            bad |= done.returncode != 0
    print("\n".join(below))
    sys.exit(bad)


if __name__ == "__main__":
    main()

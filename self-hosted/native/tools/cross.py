#!/usr/bin/env python3
"""Compare programs that `tools/build.coil` makes for another machine with
the same programs for this one.

Builds every .coil program under the given folders (`tests` and `examples` by
default) twice, links both, runs the one for TARGET with qemu or wine, and
compares what they print and how they end. A program for macOS is only
linked.

A target links with the link kit of its name in `--kits DIR`
(`docs/internals/cross-targets.md`) and lld, or with `--cc COMMAND`; without
either `<arch>-linux-gnu-gcc` or MinGW's gcc does. `--run COMMAND` is what
runs its programs. The host's own programs are linked with `cc`.
"""

import argparse
import collections
import concurrent.futures
import os
import re
import shlex
import subprocess
import sys
import tempfile
import threading
import tomllib
from pathlib import Path

from compare import COIL, GRANTS, PACKAGE, PARTS, REPO, guard, plain, run

MACHO = {"x86_64": ("x86_64", "10.12"), "aarch64": ("arm64", "11.0")}


def linker(target, kits, cc):
    """What links an object, as a function of it and the program."""
    kit = kits / target if kits else None
    if cc or not kit or not (kit / "kit.toml").exists():
        arch = target.split("-")[0].removesuffix("gc")
        own = shlex.split(cc or ("x86_64-w64-mingw32-gcc" if "windows" in target else f"{arch}-linux-gnu-gcc"))
        more = ["-lws2_32", "-ladvapi32", "-lbcrypt"] if "windows" in target else ["-lm"]
        return lambda obj, out: [*own, "-o", out, obj, *more]
    k = tomllib.loads((kit / "kit.toml").read_text())
    flavor = k["lld_flavor"]
    if flavor == "elf":
        head = ["-flavor", "gnu", "-static", "--gc-sections", "--eh-frame-hdr", "-z", "noexecstack"]
    elif flavor == "mingw":
        head = ["-flavor", "gnu", "-m", "i386pep", "--subsystem", "console", "--gc-sections", "-Bstatic"]
    else:
        arch, least = MACHO[target.split("-")[0]]
        head = ["-flavor", "darwin", "-arch", arch, "-platform_version", "macos", least, least, "-dead_strip", "-adhoc_codesign"]
    group = (["--start-group"], ["--end-group"]) if flavor != "macho" else ([], [])
    files = {name: [kit / f for f in k[name]] for name in ("pre", "libs", "post")}
    return lambda obj, out: ["lld", *head, "-o", out, f"-L{kit}", *files["pre"], obj, *group[0], *files["libs"],
                             *(f"-l{x}" for x in k["system"]), *group[1], *files["post"]]


def runner(target, given):
    """What stands before a program for `target` to run it here, or None."""
    if given:
        return shlex.split(given)
    if "darwin" in target:
        return None
    if "windows" in target:
        return ["/usr/lib/wine/wine64"]
    arch = target.split("-")[0].removesuffix("gc")
    return [f"qemu-{arch}", "-L", f"/usr/{arch}-linux-gnu"]


def ran(cmd, seconds, out, **kw):
    """Runs a program with what it prints in files: what wine starts keeps a pipe open."""
    names = [f"{out}.{x}" for x in ("stdout", "stderr")]
    with open(names[0], "wb") as o, open(names[1], "wb") as e:
        try:
            ends = subprocess.run(cmd, stdin=subprocess.DEVNULL, stdout=o, stderr=e, timeout=seconds, **kw).returncode
        except subprocess.TimeoutExpired:
            ends = "no end"
    texts = [Path(n).read_bytes() for n in names]
    for n in names:
        os.unlink(n)
    return subprocess.CompletedProcess(cmd, ends, *texts)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path)
    ap.add_argument("--target", required=True, metavar="TRIPLE")
    ap.add_argument("--repo", type=Path, default=REPO, help="where `tests`, `examples` and the runtime's sources are")
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--armature", type=Path, default=REPO.parent / "armature/src")
    ap.add_argument("--build", type=Path, help="`tools/build.coil` as a program; made if not given")
    ap.add_argument("--kits", type=Path, help="the folder of the link kits")
    ap.add_argument("--cc", default="", help="the command that links for the target")
    ap.add_argument("--run", default="", help="the command that runs a program of the target")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    ap.add_argument("--from", type=int, default=0, dest="first", metavar="N", help="and begin with the N-th")
    ap.add_argument("--show", type=int, default=10, metavar="N", help="print N cases of each kind")
    ap.add_argument("--opt", action="store_true")
    ap.add_argument("--keep", type=Path, help="work in this folder, and leave it")
    ap.add_argument("--jobs", type=int, default=os.cpu_count(), metavar="N")
    ap.add_argument("--time", type=int, default=60, metavar="S", help="the most seconds a program may take")
    args = ap.parse_args()
    folders = args.folders or [args.repo / "tests", args.repo / "examples"]
    files = sorted(f for d in folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
                   if "compile_fail" not in f.parts)[args.first::args.every]
    threading.Thread(target=guard, daemon=True).start()
    pool = concurrent.futures.ThreadPoolExecutor(args.jobs)
    link, start = linker(args.target, args.kits, args.cc), runner(args.target, args.run)
    counts, shown = collections.Counter(), collections.Counter()
    # Wine 9 stops where TMPDIR is set.
    env = {k: v for k, v in os.environ.items() if k in ("HOME", "PATH", "WINEPREFIX")} | {"WINEDEBUG": "-all"}
    with tempfile.TemporaryDirectory() as tmp:
        tmp = args.keep.resolve() if args.keep else Path(tmp)
        (tmp / "rt").mkdir(parents=True, exist_ok=True)
        build = args.build
        if not build:
            build = tmp / "build"
            roots = [x for p in PARTS for x in ("--root", PACKAGE.parent / p / "src")]
            if run([COIL, "package", "-A", *roots, "--root", args.armature, "--root", args.stdlib, "-o", build,
                    PACKAGE / "tools/build.coil"], 600).returncode:
                sys.exit("cannot make tools/build.coil")

        def made(f, target, out):
            """Builds the object, and says why where there is none."""
            out.unlink(missing_ok=True)
            done = run([build, *GRANTS, "--file-flags", "--target", target, "--runtime", tmp / "rt", "--jobs", "1", "--root", args.stdlib,
                        "--root", args.repo / "examples/src", *(["--opt"] if args.opt else []),
                        "--prelude", args.repo / "compiler/src/prelude", f, out], 100)
            return "" if out.exists() else done.stderr.decode(errors="replace")[-400:] or f"ends {done.returncode}"

        def check(i):
            f = files[i]
            objs = [tmp / f"{i}.{x}.o" for x in ("host", "to")]
            programs = [tmp / f"{i}.host", tmp / f"{i}.to.exe"]
            try:
                why = made(f, "host", objs[0])
                if why:
                    return "no program", why
                if why := made(f, args.target, objs[1]):
                    return "refused", why
                for cmd in (["cc", "-o", programs[0], objs[0], "-lm"], link(objs[1], programs[1])):
                    if (cc := run(cmd)).returncode:
                        why = "\n".join(sorted(set(re.findall(r"undefined.*|multiple.*|.*rror.*", cc.stderr.decode(errors="replace"))))[:6])
                        return ("does not link" if cmd[0] != "cc" else "no program"), why
                if not start:
                    return "links", ""
                a = ran([programs[0]], args.time, programs[0], cwd=f.parent, env=env)
                b = ran([*start, programs[1]], args.time, programs[1], cwd=f.parent, env=env)
                for x in (a, b):
                    if "fn drop(" in f.read_text(errors="replace"):
                        x.stdout = b"\n".join(sorted(x.stdout.split(b"\n")))
                    # Windows ends a process that stops itself with a number of its own.
                    if isinstance(x.returncode, int) and "windows" in args.target:
                        x.returncode &= 255
                if (a.stdout, a.returncode) != (b.stdout, b.returncode):
                    if a.stdout != ran([programs[0]], args.time, programs[0], cwd=f.parent, env=env).stdout:
                        return "differs each time", ""
                    kind = "crashes" if isinstance(b.returncode, int) and b.returncode < 0 else "takes too long" if b.returncode == "no end" else "other run"
                    return kind, (b.stdout[-200:] + b.stderr[-300:]).decode(errors="replace") + f" (ends {b.returncode}, not {a.returncode})"
                if plain(a.stderr) != plain(b.stderr):
                    return "other errors", b.stderr[-300:].decode(errors="replace")
                return "same run", ""
            finally:
                if not args.keep:
                    for x in objs + programs:
                        x.unlink(missing_ok=True)

        for i, (kind, why) in enumerate(pool.map(check, range(len(files)))):
            counts[kind] += 1
            if kind not in ("same run", "links", "no program", "differs each time"):
                shown[kind] += 1
                if shown[kind] <= args.show:
                    print(f"{kind}: {i} {files[i]}: {why}", flush=True)
    print(f"{len(files)} files: " + ", ".join(f"{n} {k}" for k, n in counts.most_common()))
    sys.exit(any(k not in ("same run", "links", "no program", "differs each time") for k in counts))


if __name__ == "__main__":
    main()

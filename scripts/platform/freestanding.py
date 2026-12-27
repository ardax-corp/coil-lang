#!/usr/bin/env python3
"""The platform layer (#3518) against the Linux runtime.

Describes Linux x86-64 as a system the runtime written in Coil does not
know (`os_name = "freestanding"`, a target file), so the runtime reaches it
only through `coil_platform.h`, and implements that table with libc and
POSIX threads (`linux_platform.c`). Then, for each `.coil` file with a
`main` or tests:

- packages it with `--include-tests` for the host, as usual;
- packages it with `--emit obj` for the target file, and links the object
  with the table's implementation with `cc`;
- runs both and compares stdout and the exit code.

The first object also has its undefined symbols checked: every one must be
a `coil_platform_*` function or one of the C basics the header names.

    scripts/platform/freestanding.py COIL [--root DIR]... [PATH]...

A file that uses what the table leaves out (files, sockets, processes,
signals, the terminal: `@flags` grants, `open(`, or `fs::`, `net::`,
`process::`)
is skipped. `// @skip platform <why>` in a file's header skips it too.
"""

import argparse
import concurrent.futures as cf
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CELL = "platform"
# The C basics `coil_platform.h` lets the runtime call.
C_BASICS = {
    "malloc", "calloc", "realloc", "free", "memcpy", "memmove", "memset", "memcmp", "strcmp",
    "fmod", "pow", "abort", "exit", "atexit",
}
OUTSIDE = re.compile(r"\b(fs|net|process|signal|tty|terminal|dir|file)::|\b(stdin|open)\(|^// @(flags|needs|run)\b", re.M)
TARGET = """format = 1
name = "x86_64-freestanding"
arch = "x86_64"
object = "elf"
c_abi = "sysv64"
os_name = "freestanding"
link = "none"
"""


def header(path):
    lines = []
    for line in path.read_text(errors="replace").splitlines():
        if not line.startswith("//"):
            break
        lines.append(line)
    return lines


def wanted(path):
    text = path.read_text(errors="replace")
    if "fn main" not in text and "test(" not in text:
        return False
    if OUTSIDE.search(text):
        return False
    pat = re.compile(rf"^// @skip {CELL}\b")
    return not any(pat.match(line) for line in header(path))


def files(paths):
    out = []
    for p in paths:
        p = Path(p)
        found = [p] if p.is_file() else sorted(f for f in p.rglob("*.coil") if "compile_fail" not in f.parts)
        out.extend(f for f in found if wanted(f))
    return out


def undefined(obj):
    p = subprocess.run(["nm", "-u", str(obj)], capture_output=True, text=True, check=True)
    return {line.split()[-1] for line in p.stdout.splitlines() if line.strip()}


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("coil", type=Path)
    ap.add_argument("paths", nargs="*")
    ap.add_argument("--root", action="append", default=[], help="module root (repeatable)")
    ap.add_argument("-j", "--jobs", type=int, default=max(1, (os.cpu_count() or 2) // 2))
    ap.add_argument("--timeout", type=float, default=120, help="seconds per step")
    ap.add_argument("--cc", default=os.environ.get("CC", "cc"))
    args = ap.parse_args()
    coil = args.coil.resolve()

    work = Path(tempfile.mkdtemp(prefix="coil-platform-"))
    target = work / "target.toml"
    target.write_text(TARGET)
    roots = [x for r in args.root for x in ("--root", str(Path(r).resolve()))]
    env = dict(os.environ, COIL_HASH_SEED="1")

    def run(cmd, cwd=None):
        return subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=args.timeout, cwd=cwd or ROOT)

    # The header comes from `coil package`, beside the first object.
    probe = work / "probe"
    probe.mkdir()
    (probe / "main.coil").write_text("fn main() {}\n")
    p = run([str(coil), "package", "--target", str(target), "--emit", "obj", "-o", str(probe / "main.o"), str(probe / "main.coil")])
    if p.returncode != 0:
        sys.exit(f"cannot package for the target file:\n{p.stderr}")
    table = work / "platform.o"
    p = run([args.cc, "-O1", "-I", str(probe), "-c", str(HERE / "linux_platform.c"), "-o", str(table)])
    if p.returncode != 0:
        sys.exit(f"cannot compile linux_platform.c:\n{p.stderr}")
    extra = sorted(s for s in undefined(probe / "main.o") if not s.startswith("coil_platform_") and s not in C_BASICS)
    if extra:
        sys.exit("the runtime calls functions coil_platform.h does not allow: " + " ".join(extra))
    print(f"imports: only coil_platform_* and the C basics")

    todo = files(args.paths or [ROOT / "tests"])

    def one(i, src):
        d = work / str(i)
        d.mkdir()
        host = d / "host"
        obj = d / "app.o"
        exe = d / "app"
        p = run([str(coil), "package", "--include-tests", "-A", *roots, "-o", str(host), str(src)])
        if p.returncode != 0:
            return "skip", src, "the host packaging refuses it"
        p = run([str(coil), "package", "--include-tests", "-A", *roots, "--target", str(target), "--emit", "obj", "-o", str(obj), str(src)])
        if p.returncode != 0:
            return "fail", src, "packaging for the target file failed:\n" + p.stderr[-2000:]
        p = run([args.cc, str(obj), str(table), "-o", str(exe), "-lpthread", "-lm"])
        if p.returncode != 0:
            return "fail", src, "linking failed:\n" + p.stderr[-2000:]
        try:
            want = run([str(host)], cwd=d)
        except subprocess.TimeoutExpired:
            # A packaged program runs without contract checks: a loop
            # whose `decreases` stops it runs on.
            return "skip", src, "the host build does not finish"
        try:
            got = run([str(exe)], cwd=d)
        except subprocess.TimeoutExpired:
            return "fail", src, "timed out"
        if (want.stdout, want.returncode) != (got.stdout, got.returncode):
            return "fail", src, f"exit {want.returncode} -> {got.returncode}\n--- host\n{want.stdout[-1500:]}{want.stderr[-500:]}\n--- platform\n{got.stdout[-1500:]}{got.stderr[-1500:]}"
        shutil.rmtree(d, ignore_errors=True)
        return "ok", src, ""

    counts = {"ok": 0, "skip": 0, "fail": 0}
    with cf.ThreadPoolExecutor(args.jobs) as pool:
        for status, src, why in pool.map(lambda a: one(*a), enumerate(todo)):
            counts[status] += 1
            if status == "fail":
                print(f"FAIL {src.relative_to(ROOT) if src.is_relative_to(ROOT) else src}: {why}", flush=True)
    print(f"{counts['ok']} ok, {counts['skip']} skipped, {counts['fail']} failed")
    if counts["fail"] == 0:
        shutil.rmtree(work, ignore_errors=True)
    sys.exit(1 if counts["fail"] else 0)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compiled wasm code against the interpreter, over the `.coil` corpus.

Packages each test file twice for `wasm32-wasip1` with `--include-tests`
(its generated `main` runs its cases, or its own `main` runs): once on the
MIR interpreter (`COIL_WASM_CODEGEN=0`) and once compiled (the default),
runs both under Node's WASI and compares stdout and the exit code. A file both packagings
refuse (FFI, sockets) is skipped. See docs/internals/wasm.md, "Compiled code".

    scripts/wasm_codegen_parity.py COIL RUNNER_WASM [--root DIR]... [PATH]...

PATH defaults to `tests/`. `// @skip wasm-codegen <why>` in a file's header
skips it; `// @xfail wasm-codegen #issue` marks a filed difference (it must
differ, and fails the run once it agrees).
"""

import argparse
import concurrent.futures as cf
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NODE = ["node", "--no-warnings", "--no-turbo-fast-api-calls", str(ROOT / "scripts" / "wasi_coil.mjs")]
CELL = "wasm-codegen"


def header(path):
    lines = []
    for line in path.read_text(errors="replace").splitlines():
        if not line.startswith("//"):
            break
        lines.append(line)
    return lines


def marked(lines, what):
    pat = re.compile(rf"^// @{what} {re.escape(CELL)}\b")
    return any(pat.match(line) for line in lines)


def files(paths):
    out = []
    for p in paths:
        p = Path(p)
        if p.is_file():
            out.append(p)
            continue
        for f in sorted(p.rglob("*.coil")):
            if "compile_fail" in f.parts:
                continue
            out.append(f)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("coil", type=Path)
    ap.add_argument("runner", type=Path)
    ap.add_argument("paths", nargs="*", default=[str(ROOT / "tests")])
    ap.add_argument("--root", action="append", default=[], help="module root (repeatable)")
    ap.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--shard", help="I/N: every Nth file starting at I")
    ap.add_argument("--timeout", type=float, default=300, help="seconds per run")
    args = ap.parse_args()

    todo = files(args.paths)
    if args.shard:
        i, n = (int(x) for x in args.shard.split("/"))
        todo = todo[i - 1 :: n]
    work = Path(tempfile.mkdtemp(prefix="wasm-parity-"))
    roots = [x for r in args.root for x in ("--root", r)]
    env = dict(os.environ, COIL_HASH_SEED="1")

    def package(src, out, codegen):
        cmd = [str(args.coil), "package", "--include-tests", "-A", *roots, "--target", "wasm32-wasip1",
               "--runner", str(args.runner), "-o", str(out), str(src)]
        e = dict(env, COIL_WASM_CODEGEN="1" if codegen else "0")
        p = subprocess.run(cmd, env=e, capture_output=True, text=True, timeout=args.timeout, cwd=ROOT)
        return p.returncode == 0, p.stderr

    def run(module):
        try:
            p = subprocess.run(NODE + [str(module)], env=env, capture_output=True, timeout=args.timeout, cwd=ROOT)
            return p.returncode, p.stdout
        except subprocess.TimeoutExpired:
            return "timeout", b""

    def check(index_src):
        index, src = index_src
        lines = header(src)
        if marked(lines, "skip"):
            return "skip", src, ""
        base = work / f"{index}"
        ok_c, err_c = package(src, base.with_suffix(".c.wasm"), True)
        ok_i, err_i = package(src, base.with_suffix(".i.wasm"), False)
        if not ok_i and not ok_c:
            return "skip", src, "packaging refused"
        if ok_i != ok_c:
            return "fail", src, "packaging differs:\n" + (err_c if not ok_c else err_i)[-800:]
        got = run(base.with_suffix(".c.wasm"))
        want = run(base.with_suffix(".i.wasm"))
        for f in base.parent.glob(f"{index}.*.wasm"):
            f.unlink()
        same = got == want
        if marked(lines, "xfail"):
            return ("xfail", src, "") if not same else ("fail", src, "agrees, but is marked @xfail wasm-codegen")
        if same:
            return "ok", src, ""
        detail = f"interpreted: exit {want[0]}, {want[1][-400:]!r}\ncompiled:    exit {got[0]}, {got[1][-400:]!r}"
        return "fail", src, detail

    counts = {}
    failed = []
    with cf.ThreadPoolExecutor(args.jobs) as ex:
        for status, src, detail in ex.map(check, enumerate(todo)):
            counts[status] = counts.get(status, 0) + 1
            rel = os.path.relpath(src, ROOT)
            if status == "fail":
                failed.append(rel)
                print(f"FAIL {rel}\n  " + detail.replace("\n", "\n  "), flush=True)
    print(" ".join(f"{k} {v}" for k, v in sorted(counts.items())))
    if failed:
        print(f"{len(failed)} files differ:\n  " + "\n  ".join(failed))
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()

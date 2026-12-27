#!/usr/bin/env python3
"""The threaded wasm build against the one without threads (#3519).

Packages each `.coil` test file that uses threads (`thread::`, or a
`// @needs threads` header) twice with `--include-tests`: for
`wasm32-wasip1-threads`, whose runner runs `thread::spawn` jobs on worker
threads, and for `wasm32-wasip1`, which runs each job when it is joined. Runs
both under wasmtime (threads on for the first) and compares stdout and the
exit code. A file both packagings refuse (FFI, sockets) is skipped. A file
marked `// @needs threads` (threads that must run at the same time) runs
on the threaded build only, and its tests must pass.

    scripts/wasm/threads_parity.py COIL THREADS_RUNNER RUNNER WASMTIME [--root DIR]... [PATH]...

The wasmtime has to run wasi-threads (`-S threads`): wasmtime 39, for one.
PATH defaults to `tests/`. `// @skip wasm-threads <why>` in a file's header
skips it; `// @xfail wasm-threads #issue` marks a filed difference (it must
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

ROOT = Path(__file__).resolve().parent.parent.parent
CELL = "wasm-threads"
USES_THREADS = re.compile(r"\bthread::|^// @needs threads\b", re.M)
NEEDS_THREADS = re.compile(r"^// @needs .*\bthreads\b")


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
        found = [p] if p.is_file() else sorted(f for f in p.rglob("*.coil") if "compile_fail" not in f.parts)
        out.extend(f for f in found if USES_THREADS.search(f.read_text(errors="replace")))
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("coil", type=Path)
    ap.add_argument("threads_runner", type=Path)
    ap.add_argument("runner", type=Path)
    ap.add_argument("wasmtime", type=Path)
    ap.add_argument("paths", nargs="*", default=[str(ROOT / "tests")])
    ap.add_argument("--root", action="append", default=[], help="module root (repeatable)")
    ap.add_argument("-j", "--jobs", type=int, default=max(1, (os.cpu_count() or 2) // 2))
    ap.add_argument("--workers", type=int, default=4, help="COIL_MAX_WORKER_THREADS of the threaded runs")
    ap.add_argument("--timeout", type=float, default=300, help="seconds per run")
    args = ap.parse_args()

    todo = files(args.paths)
    work = Path(tempfile.mkdtemp(prefix="wasm-threads-"))
    roots = [x for r in args.root for x in ("--root", r)]
    env = dict(os.environ, COIL_HASH_SEED="1")

    def package(src, out, triple, runner):
        cmd = [str(args.coil), "package", "--include-tests", "-A", *roots, "--target", triple,
               "--runner", str(runner), "-o", str(out), str(src)]
        p = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=args.timeout, cwd=ROOT)
        return p.returncode == 0, p.stderr

    def run(module, threads):
        flags = ["-W", "threads=y", "-S", "threads=y", "--env", f"COIL_MAX_WORKER_THREADS={args.workers}"] if threads else []
        cmd = [str(args.wasmtime), "run", "--dir", ".", *flags, "--env", "COIL_HASH_SEED=1", str(module)]
        try:
            p = subprocess.run(cmd, env=env, capture_output=True, timeout=args.timeout, cwd=ROOT)
            return p.returncode, p.stdout
        except subprocess.TimeoutExpired:
            return "timeout", b""

    def check(index_src):
        index, src = index_src
        lines = header(src)
        if marked(lines, "skip"):
            return "skip", src, ""
        base = work / f"{index}"
        threaded, single = base.with_suffix(".t.wasm"), base.with_suffix(".s.wasm")
        if any(NEEDS_THREADS.match(line) for line in lines):
            # Threads that must run at the same time: only the threaded
            # build runs it, and its tests pass.
            ok, err = package(src, threaded, "wasm32-wasip1-threads", args.threads_runner)
            if not ok:
                return "fail", src, "packaging failed:\n" + err[-800:]
            got = run(threaded, True)
            threaded.unlink(missing_ok=True)
            if got[0] == 0:
                return "ok", src, ""
            return "fail", src, f"threads: exit {got[0]}, {got[1][-400:]!r}"
        ok_t, err_t = package(src, threaded, "wasm32-wasip1-threads", args.threads_runner)
        ok_s, err_s = package(src, single, "wasm32-wasip1", args.runner)
        if not ok_t and not ok_s:
            return "skip", src, "packaging refused"
        if ok_t != ok_s:
            return "fail", src, "packaging differs:\n" + (err_t if not ok_t else err_s)[-800:]
        got = run(threaded, True)
        want = run(single, False)
        for f in (threaded, single):
            f.unlink(missing_ok=True)
        same = got == want
        if marked(lines, "xfail"):
            return ("xfail", src, "") if not same else ("fail", src, f"agrees, but is marked @xfail {CELL}")
        if same:
            return "ok", src, ""
        detail = f"one thread: exit {want[0]}, {want[1][-400:]!r}\nthreads:    exit {got[0]}, {got[1][-400:]!r}"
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

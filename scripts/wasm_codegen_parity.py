#!/usr/bin/env python3
"""Compiled wasm code against the interpreter, over the `.coil` corpus.

Packages each test file twice for `wasm32-wasip1` with `--include-tests`
(its generated `main` runs its cases, or its own `main` runs): once on the
MIR interpreter (`COIL_WASM_CODEGEN=0`) and once compiled (the default),
runs both under Node's WASI and compares stdout and the exit code. A file both packagings
refuse (FFI, sockets) is skipped. See docs/internals/wasm.md, "Compiled code".

    scripts/wasm_codegen_parity.py COIL RUNNER_WASM [--root DIR]... [PATH]...
    scripts/wasm_codegen_parity.py COIL native [--root DIR]... [PATH]...

With `native` for the runner, each file is packaged on the runtime written
in Coil (`--runtime coil`) instead, and compared with the same program run
natively (`coil --include-tests FILE`). A file whose `// @needs` names
something WASI lacks is skipped, as `// @skip wasm-coil <why>` skips one;
`// @xfail wasm-coil #issue` marks a filed difference. What packaging
refuses is listed by reason, and counts for `--max-refused`.
`--target wasm32-unknown-emscripten` packages for Emscripten.

It also sums the bodies the wasm emitter refused (they run on the interpreter
inside the package) and prints them grouped by reason; `--max-refused N` fails
the run when there are more than N.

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
EMSCRIPTEN = "wasm32-unknown-emscripten"


def header(path):
    lines = []
    for line in path.read_text(errors="replace").splitlines():
        if not line.startswith("//"):
            break
        lines.append(line)
    return lines


def marked(lines, what, cell=CELL):
    pat = re.compile(rf"^// @{what} {re.escape(cell)}\b")
    return any(pat.match(line) for line in lines)


# What a program on WASI does without (docs/internals/test-runner.md, `@needs`).
LACKS = {"sockets", "symlinks", "ffi", "processes", "threads", "unix", "wasm"}


def needs(lines):
    return {w for line in lines if (m := re.match(r"^// @needs (.*)$", line)) for w in re.split(r"[\s,]+", m.group(1)) if w}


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


NOTE = re.compile(r"^note: `(.*)` runs on the interpreter: (.*)$")


def refusals(src, stderr):
    """The bodies a compiled packaging left to the interpreter, by name and reason."""
    return [m.groups() for m in map(NOTE.match, stderr.splitlines()) if m]


def reason_kind(why):
    """A refusal's reason without the names and numbers that vary."""
    why = re.sub(r"`[^`]*`", "`…`", why)
    why = re.sub(r"\b\d+\b", "N", why)
    return why[:120]


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("coil", type=Path)
    ap.add_argument("runner", type=Path)
    ap.add_argument("paths", nargs="*", default=[str(ROOT / "tests")])
    ap.add_argument("--target", default="wasm32-wasip1", choices=["wasm32-wasip1", EMSCRIPTEN], help="with `native`: the target to package for")
    ap.add_argument("--root", action="append", default=[], help="module root (repeatable)")
    ap.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--shard", help="I/N: every Nth file starting at I")
    ap.add_argument("--timeout", type=float, default=300, help="seconds per run")
    ap.add_argument("--max-refused", type=int, help="fail when more bodies than this run on the interpreter")
    ap.add_argument("--top", type=int, default=25, help="refusal reasons to list")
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
        e = dict(env, COIL_WASM_CODEGEN="1" if codegen else "0", COIL_WASM_REFUSALS="1")
        p = subprocess.run(cmd, env=e, capture_output=True, text=True, timeout=args.timeout, cwd=ROOT)
        return p.returncode == 0, p.stderr

    def run(module):
        cmd = ["node", "--no-warnings"] if module.suffix == ".js" else NODE
        try:
            p = subprocess.run(cmd + [str(module)], env=env, capture_output=True, timeout=args.timeout, cwd=ROOT)
            return p.returncode, p.stdout
        except subprocess.TimeoutExpired:
            return "timeout", b""

    def check(index_src):
        index, src = index_src
        lines = header(src)
        if marked(lines, "skip"):
            return "skip", src, "", []
        base = work / f"{index}"
        ok_c, err_c = package(src, base.with_suffix(".c.wasm"), True)
        refused = refusals(src, err_c) if ok_c else []
        ok_i, err_i = package(src, base.with_suffix(".i.wasm"), False)
        if not ok_i and not ok_c:
            return "skip", src, "packaging refused", []
        if ok_i != ok_c:
            return "fail", src, "packaging differs:\n" + (err_c if not ok_c else err_i)[-800:], refused
        got = run(base.with_suffix(".c.wasm"))
        want = run(base.with_suffix(".i.wasm"))
        for f in base.parent.glob(f"{index}.*.wasm"):
            f.unlink()
        same = got == want
        if marked(lines, "xfail"):
            return ("xfail", src, "", refused) if not same else ("fail", src, "agrees, but is marked @xfail wasm-codegen", refused)
        if same:
            return "ok", src, "", refused
        detail = f"interpreted: exit {want[0]}, {want[1][-400:]!r}\ncompiled:    exit {got[0]}, {got[1][-400:]!r}"
        return "fail", src, detail, refused

    def check_coil(index_src):
        index, src = index_src
        lines = header(src)
        if marked(lines, "skip", "wasm-coil") or needs(lines) & LACKS:
            return "skip", src, "", []
        script = args.target == EMSCRIPTEN
        module = work / (f"{index}.js" if script else f"{index}.wasm")
        memory = next((["--memory", m.group(1)] for line in lines if (m := re.match(r"^// @memory (\w+)", line))), [])
        flags = ["--include-tests", "-A", *memory, *roots]
        try:
            p = subprocess.run([str(args.coil), "package", *flags, "--profile", "dev", "--target", args.target, "--runtime", "coil", "-o", str(module), str(src)],
                               env=env, capture_output=True, text=True, timeout=args.timeout, cwd=ROOT)
            if p.returncode != 0:
                gaps = [l.strip() for l in p.stderr.splitlines() if l.startswith("  ") and "help:" not in l]
                if "cannot run on the runtime written in Coil" in p.stderr:
                    return "refused", src, "", [(g, g) for g in gaps]
                native = subprocess.run([str(args.coil), *flags, str(src)], env=env, capture_output=True, timeout=args.timeout, cwd=ROOT)
                return ("skip", src, "", []) if native.returncode != 0 else ("fail", src, p.stderr[-800:], [])
            n = subprocess.run([str(args.coil), *flags, str(src)], env=env, capture_output=True, timeout=args.timeout, cwd=ROOT)
        except subprocess.TimeoutExpired as e:
            return "fail", src, f"timed out: {e.cmd[:2]}", []
        want = (n.returncode, n.stdout)
        # Emscripten prints whole lines: a last one without its newline gets one.
        if script and want[1] and not want[1].endswith(b"\n"):
            want = (want[0], want[1] + b"\n")
        got = run(module)
        for f in {module, module.with_suffix(".wasm")}:
            f.unlink()
        if marked(lines, "xfail", "wasm-coil"):
            return ("xfail", src, "", []) if got != want else ("fail", src, "agrees, but is marked @xfail wasm-coil", [])
        if got == want:
            return "ok", src, "", []
        return "fail", src, f"native: exit {want[0]}, {want[1][-400:]!r}\nwasm:   exit {got[0]}, {got[1][-400:]!r}", []

    coil = str(args.runner) == "native"
    counts = {}
    failed = []
    reasons = {}
    refused_total = 0
    with cf.ThreadPoolExecutor(args.jobs) as ex:
        for status, src, detail, refused in ex.map(check_coil if coil else check, enumerate(todo)):
            counts[status] = counts.get(status, 0) + 1
            refused_total += len(refused)
            for name, why in refused:
                kind = reason_kind(why)
                n, example = reasons.get(kind, (0, f"{os.path.relpath(src, ROOT)}: {name}"))
                reasons[kind] = (n + 1, example)
            rel = os.path.relpath(src, ROOT)
            if status == "fail":
                failed.append(rel)
                print(f"FAIL {rel}\n  " + detail.replace("\n", "\n  "), flush=True)
    print(" ".join(f"{k} {v}" for k, v in sorted(counts.items())))
    print(f"refused {refused_total} " + ("times (what the package lacks)" if coil else "bodies (run on the interpreter)"))
    for kind, (n, example) in sorted(reasons.items(), key=lambda kv: -kv[1][0])[: args.top]:
        print(f"  {n:6}  {kind}\n          e.g. {example}")
    if failed:
        print(f"{len(failed)} files differ:\n  " + "\n  ".join(failed))
    over = args.max_refused is not None and refused_total > args.max_refused
    if over:
        print(f"{refused_total} refused, more than --max-refused {args.max_refused}")
    sys.exit(1 if failed or over else 0)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Differential fuzzing of the Coil compiler and engines.

Generates random programs with `gen.py`, runs each one under several
configurations (native code at several -O levels, the MIR interpreter, other
memory strategies, an AOT executable) and compares every run with the
reference model's stdout and panic. A disagreement, a compiler crash, a crash
of the program or a hang is a finding: it is written to the output directory
with the program, what was expected and what each configuration did, and,
unless `--no-reduce`, a reduced program that still shows it.

    python3 scripts/fuzz/fuzz.py --coil target/release/coil --seeds 0:200
    python3 scripts/fuzz/fuzz.py --coil target/release/coil --time 600 -j 4
    python3 scripts/fuzz/fuzz.py --coil target/release/coil --replay 1234

Exit status 1 when there are findings, so a CI job can run it on a budget.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ProcessPoolExecutor, as_completed

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen  # noqa: E402
import reduce as reducer  # noqa: E402

# Program generators: --gen NAME picks one. Each module has
# `generate(seed, size) -> (program, (stdout lines, panic or None))`, where the
# program has `.src()`. Only "core" (gen.py) has a reducer.
GENERATORS = {"core": "gen"}


def generator(name):
    import importlib
    return importlib.import_module(GENERATORS[name])

# name -> extra flags for `coil FILE`. "aot" is handled on its own.
CONFIGS = {
    "native-O2": [],
    "native-O0": ["-O0"],
    "native-O3": ["-O3"],
    "native-O1": ["-O1"],
    "native-noinline": ["-O2", "--fold-calls", "off", "--auto-par", "off"],
    "mir-O0": ["--mir"],
    "mir-O2": ["--mir", "-O2"],
    "arena": ["--memory", "arena"],
    "gc": ["--memory", "gc"],
    "early-free-check": ["--early-free", "check"],
    "aot": None,
}
DEFAULT_CONFIGS = ["native-O2", "native-O0", "native-O3", "mir-O0", "mir-O2", "arena", "gc"]

ICE_PATTERNS = [
    re.compile(r"panicked at"),
    re.compile(r"internal compiler error", re.I),
    re.compile(r"body without MIR"),
    re.compile(r"has no native code"),
    re.compile(r"not compiled for this runtime"),
    re.compile(r"RUST_BACKTRACE"),
]
COMPILE_ERROR = re.compile(r"(?:^|\n)Error:? ?\[(E\d{4})\]", re.I)
PANIC_LINE = re.compile(r"(?:^|\n)(?:thread '[^']*' )?panic(?:ked)?(?: at [^:\n]*)?:?\s*(.*)")


class Outcome:
    def __init__(self, kind, stdout="", stderr="", code=None, detail=""):
        self.kind = kind  # ok | panic | reject | ice | crash | timeout
        self.stdout = stdout
        self.stderr = stderr
        self.code = code
        self.detail = detail

    def to_json(self):
        return {"kind": self.kind, "code": self.code, "detail": self.detail,
                "stdout": self.stdout[-4000:], "stderr": self.stderr[-4000:]}


def run_cmd(cmd, timeout, cwd=None, env=None):
    try:
        p = subprocess.run(cmd, cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                           timeout=timeout, start_new_session=True)
        return p.returncode, p.stdout.decode("utf-8", "replace"), p.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired as e:
        try:
            os.killpg(e.pid if hasattr(e, "pid") else 0, signal.SIGKILL)
        except Exception:
            pass
        out = (e.stdout or b"").decode("utf-8", "replace")
        err = (e.stderr or b"").decode("utf-8", "replace")
        return None, out, err


def classify(code, out, err, compile_phase=False):
    if code is None:
        return Outcome("timeout", out, err, code)
    for pat in ICE_PATTERNS:
        if pat.search(err):
            lines = err.splitlines()
            first = next((l for l in lines if "internal compiler error" in l), None) or \
                next((l for l in lines if pat.search(l)), "")
            # Group by message, not by value numbers or thread ids.
            return Outcome("ice", out, err, code, re.sub(r"\d+", "N", first.strip())[:200])
    m = COMPILE_ERROR.search(err)
    if m and (compile_phase or not out):
        return Outcome("reject", out, err, code, m.group(1))
    if code < 0 or code >= 128 and code not in (255,):
        return Outcome("crash", out, err, code, "signal %d" % (-code if code < 0 else code - 128))
    if code != 0:
        return Outcome("panic", out, err, code, panic_message(err))
    return Outcome("ok", out, err, code)


def panic_message(err):
    m = re.search(r"(?m)^panic: (.*?)(?: at \S+:\d+:\d+)?$", err)
    if m:
        return m.group(1)[:200]
    for line in err.splitlines():
        low = line.lower()
        for key in ("integer overflow", "division by zero", "shift count out of range", "out of bounds",
                    "negative exponent", "boom", "e0", "e1", "e2", "e3", "e4", "e5", "e6"):
            if key in low:
                return key
    lines = [l for l in err.splitlines() if l.strip()]
    return lines[0][:200] if lines else ""


def run_config(coil, name, src_path, workdir, timeout):
    base = [coil, "--no-build-cache"]
    if name == "aot":
        exe = os.path.join(workdir, "prog.bin")
        code, out, err = run_cmd([coil, "package", src_path, "-o", exe], timeout * 6, cwd=workdir)
        o = classify(code, out, err, compile_phase=True)
        if o.kind != "ok":
            return o
        code, out, err = run_cmd([exe], timeout, cwd=workdir)
        return classify(code, out, err)
    code, out, err = run_cmd(base + CONFIGS[name] + [src_path], timeout, cwd=workdir)
    return classify(code, out, err)


def expected_kind(exp):
    out, panic = exp
    return "panic" if panic else "ok"


def verdict(exp, o):
    """None when the run agrees with the model, else a short reason."""
    out, panic = exp
    want = "".join(l + "\n" for l in out)
    if o.kind in ("ice", "crash", "timeout", "reject"):
        return o.kind + (": " + o.detail if o.detail else "")
    if panic is None:
        if o.kind != "ok":
            return "unexpected panic: %s" % o.detail
        if o.stdout != want:
            return "stdout differs"
        return None
    if o.kind != "panic":
        return "missing panic (%s)" % panic
    if not want.startswith(o.stdout) and o.stdout != want:
        return "stdout differs before the panic"
    if o.stdout != want:
        return "stdout differs before the panic"
    if panic.lower() not in o.stderr.lower():
        return "panic message differs (want %r): %s" % (panic, o.detail)
    return None


def verdict_key(v):
    """The part of a verdict that names the kind of finding: an ICE keeps its
    message, anything else drops the detail after the colon."""
    return v if v.startswith("ice") else v.split(":")[0]


def check_program(coil, prog, exp, configs, timeout, keep_dir=None):
    """Run `prog` under every config: {config: (Outcome, verdict)}."""
    with tempfile.TemporaryDirectory(prefix="coilfuzz-") as d:
        path = os.path.join(d, "prog.coil")
        with open(path, "w") as f:
            f.write(prog.src())
        res = {}
        for c in configs:
            o = run_config(coil, c, path, d, timeout)
            res[c] = (o, verdict(exp, o))
            if o.kind == "reject":
                # Every config compiles the same front end: one rejection is enough.
                break
        return res


def fuzz_one(args):
    coil, seed, size, configs, timeout, gname = args
    sys.setrecursionlimit(20000)
    prog, exp = generator(gname).generate(seed, size)
    res = check_program(coil, prog, exp, configs, timeout)
    bad = {c: (o.to_json(), v) for c, (o, v) in res.items() if v}
    return seed, bad, exp


def save_finding(outdir, seed, size, bad, exp, prog, reduced=None):
    d = os.path.join(outdir, "seed-%d" % seed)
    os.makedirs(d, exist_ok=True)
    with open(os.path.join(d, "prog.coil"), "w") as f:
        f.write(prog.src())
    with open(os.path.join(d, "finding.json"), "w") as f:
        json.dump({"seed": seed, "size": size, "expected_stdout": exp[0], "expected_panic": exp[1],
                   "runs": bad}, f, indent=2)
    if reduced is not None:
        with open(os.path.join(d, "reduced.coil"), "w") as f:
            f.write(reduced[0].src())
        out, panic = reduced[1]
        with open(os.path.join(d, "reduced.expected"), "w") as f:
            f.write("".join(l + "\n" for l in out))
            f.write("// panic: %s\n" % panic)
    return d


def parse_seeds(s):
    if ":" in s:
        a, b = s.split(":")
        return range(int(a), int(b))
    return [int(x) for x in s.split(",")]


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--coil", default="target/release/coil")
    ap.add_argument("--seeds", default=None, help="A:B (half-open) or a comma list")
    ap.add_argument("--time", type=float, default=None, help="run for this many seconds from --start")
    ap.add_argument("--start", type=int, default=None, help="first seed with --time (default: random)")
    ap.add_argument("--replay", type=int, default=None, help="run one seed and print each config's result")
    ap.add_argument("--size", type=float, default=1.0, help="program size factor")
    ap.add_argument("--configs", default=",".join(DEFAULT_CONFIGS),
                    help="comma list from: " + ", ".join(CONFIGS))
    ap.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--timeout", type=float, default=20.0)
    ap.add_argument("--out", default="fuzz-findings")
    ap.add_argument("--no-reduce", action="store_true")
    ap.add_argument("--gen", default="core", help="program generator: " + ", ".join(GENERATORS))
    a = ap.parse_args()
    sys.setrecursionlimit(20000)
    coil = os.path.abspath(a.coil)
    configs = a.configs.split(",")
    for c in configs:
        if c not in CONFIGS:
            ap.error("unknown config %s" % c)

    if a.gen not in GENERATORS:
        ap.error("unknown generator %s" % a.gen)
    g = generator(a.gen)
    if a.gen != "core":
        a.no_reduce = True

    if a.replay is not None:
        prog, exp = g.generate(a.replay, a.size)
        res = check_program(coil, prog, exp, configs, a.timeout)
        print("expected panic: %s, %d lines" % (exp[1], len(exp[0])))
        for c, (o, v) in res.items():
            print("%-18s %-8s %s" % (c, o.kind, v or "agrees"))
            if v and o.kind in ("reject", "ice", "crash"):
                print("    " + "\n    ".join(o.stderr.strip().splitlines()[:12]))
        return 0

    if a.seeds:
        seeds = iter(parse_seeds(a.seeds))
    else:
        start = a.start if a.start is not None else int.from_bytes(os.urandom(3), "big") * 1000
        seeds = iter(range(start, start + 10 ** 9))
    deadline = time.time() + a.time if a.time else None

    stats = {"programs": 0, "findings": 0, "rejects": 0}
    groups = {}
    os.makedirs(a.out, exist_ok=True)
    pending = {}
    with ProcessPoolExecutor(max_workers=a.jobs) as pool:
        def submit():
            if deadline and time.time() > deadline:
                return False
            try:
                s = next(seeds)
            except StopIteration:
                return False
            pending[pool.submit(fuzz_one, (coil, s, a.size, configs, a.timeout, a.gen))] = s
            return True

        for _ in range(a.jobs * 2):
            if not submit():
                break
        while pending:
            done = next(as_completed(list(pending)))
            seed = pending.pop(done)
            try:
                seed, bad, exp = done.result()
            except Exception as e:  # a generator or model bug
                print("seed %d: harness error %r" % (seed, e), flush=True)
                submit()
                continue
            stats["programs"] += 1
            if bad:
                sig = tuple(sorted((c, verdict_key(v)) for c, (_, v) in bad.items()))
                if all(o["kind"] == "reject" for o, _ in bad.values()):
                    stats["rejects"] += 1
                    code = next(iter(bad.values()))[0]["detail"]
                    sig = ("reject", code)
                stats["findings"] += 1
                first = sig not in groups
                groups.setdefault(sig, []).append(seed)
                prog, _ = g.generate(seed, a.size)
                d = save_finding(a.out, seed, a.size, bad, exp, prog)
                print("seed %d: %s%s -> %s" % (seed, "NEW " if first else "", "; ".join(
                    "%s %s" % (c, v) for c, (_, v) in sorted(bad.items())), d), flush=True)
            submit()

    # Reduce one program per signature.
    if not a.no_reduce:
        for sig, ss in groups.items():
            seed = ss[0]
            prog, exp = gen.generate(seed, a.size)
            failing = sorted({c for c, _ in sig}) if sig[0] != "reject" else configs[:1]
            print("reducing seed %d (%s)..." % (seed, ", ".join(failing)), flush=True)
            red = reducer.reduce_program(coil, prog, exp, failing, a.timeout, sig)
            if red is not None:
                save_finding(a.out, seed, a.size, {}, exp, prog, red)
                print("  -> %s/seed-%d/reduced.coil (%d lines)" % (a.out, seed, red[0].src().count("\n")),
                      flush=True)

    print("\n%d programs, %d with findings (%d rejected by the compiler), %d distinct signatures" % (
        stats["programs"], stats["findings"], stats["rejects"], len(groups)))
    for sig, ss in sorted(groups.items(), key=lambda kv: -len(kv[1])):
        print("  %4d  %s  e.g. seed %d" % (len(ss), sig, ss[0]))
    with open(os.path.join(a.out, "summary.json"), "w") as f:
        json.dump({"stats": stats, "groups": [{"signature": list(map(list, s)) if s and isinstance(s[0], tuple)
                                               else list(s), "seeds": v} for s, v in groups.items()]}, f, indent=2)
    return 1 if groups else 0


if __name__ == "__main__":
    sys.exit(main())

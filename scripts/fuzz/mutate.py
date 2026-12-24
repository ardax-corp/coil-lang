#!/usr/bin/env python3
"""Front-end crash fuzzing: mutate real Coil sources and feed them to the
compiler and the formatter.

Every input, however broken, must end in a diagnostic or a successful
compile; a Rust panic, a crash or a hang in `coil compile` or `coil fmt` is a
finding. Mutations work on tokens of files from the corpora (`tests/`,
`examples/`, the stdlib): delete, duplicate, swap or replace a token range,
splice a range from another file, or truncate.

    python3 scripts/fuzz/mutate.py --coil target/release/coil --count 2000
    python3 scripts/fuzz/mutate.py --coil target/release/coil --time 600

Findings go to `--out` as `mut-<n>.coil` with the command's stderr beside it.
"""

import argparse
import glob
import os
import random
import re
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ProcessPoolExecutor

TOKEN = re.compile(r'"(?:[^"\\\n]|\\.)*"|//[^\n]*|[A-Za-z_][A-Za-z0-9_]*|\d+(?:\.\d+)?|::|->|=>|\.\.=?|[<>=!]=|&&|\|\||\?\?|\*\*|<<|>>|\S|\s+')
VOCAB = ["fn", "let", "if", "else", "while", "for", "in", "match", "return", "raise", "panic", "class", "enum",
         "trait", "impl", "use", "mut", "readonly", "gen", "yield", "resume", "defer", "comptime", "static",
         "pub", "new", "self", "as", "typeof", "default", "break", "continue", "const", "type", "true", "false",
         "{", "}", "(", ")", "[", "]", "<", ">", ",", ";", ":", "::", "->", "=>", "?", "??", ".", "..", "..=",
         "=", "+", "-", "*", "/", "%", "&", "|", "^", "!", "~", "**", "<<", ">>", "0", "1", "-1",
         "9223372036854775807", '""', '"x"', "int", "string", "bool", "Vec<int>", "Option<int>", "_",
         "unit", "never", "x", "T", "#[derive(Show)]", "test(\"t\") {", "fn () => 1", "Option::None"]

ICE = re.compile(r"panicked at|internal compiler error|body without MIR|has no native code|RUST_BACKTRACE",
                 re.I)


def corpus(roots):
    files = []
    for r in roots:
        files += glob.glob(os.path.join(r, "**", "*.coil"), recursive=True)
    return sorted(f for f in files if os.path.getsize(f) < 20000)


def mutate(r, src, other):
    toks = TOKEN.findall(src)
    sig = [i for i, t in enumerate(toks) if not t.isspace()]
    if not sig:
        return src
    for _ in range(r.randint(1, 3)):
        sig = [i for i, t in enumerate(toks) if not t.isspace()] or [0]
        i = r.choice(sig)
        j = min(len(toks), i + r.choice([1, 1, 1, 2, 3, 5, 12]))
        k = r.randint(0, 6)
        if k == 0:
            del toks[i:j]
        elif k == 1:
            toks[i:i] = toks[i:j]
        elif k == 2:
            toks[i] = r.choice(VOCAB)
        elif k == 3:
            toks.insert(i, " " + r.choice(VOCAB) + " ")
        elif k == 4:
            a = r.choice(sig)
            toks[i], toks[a] = toks[a], toks[i]
        elif k == 5:
            ot = TOKEN.findall(other)
            if ot:
                a = r.randrange(len(ot))
                toks[i:j] = ot[a:a + r.randint(1, 30)]
        else:
            del toks[r.choice(sig):]
    return "".join(toks)


def run(cmd, timeout, cwd):
    try:
        p = subprocess.run(cmd, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout)
        return p.returncode, p.stderr.decode("utf-8", "replace")
    except subprocess.TimeoutExpired:
        return None, "timeout"


def one(args):
    coil, roots, files, seed, timeout = args
    r = random.Random(seed)
    path = r.choice(files)
    with open(path, encoding="utf-8", errors="replace") as f:
        src = f.read()
    with open(r.choice(files), encoding="utf-8", errors="replace") as f:
        other = f.read()
    m = mutate(r, src, other)
    with tempfile.TemporaryDirectory(prefix="coilmut-") as d:
        p = os.path.join(d, "m.coil")
        with open(p, "w") as f:
            f.write(m)
        rootflags = []
        for root in roots:
            rootflags += ["--root", root]
        for cmd, t in (([coil, "compile", "-A"] + rootflags + [p, "-o", os.path.join(d, "o.ccoil")], timeout),
                       ([coil, "fmt", "--check", p], timeout / 2)):
            code, err = run(cmd, t, d)
            bad = None
            if code is None:
                bad = "timeout"
            elif code < 0:
                bad = "signal %d" % -code
            elif ICE.search(err):
                bad = next((l for l in err.splitlines() if ICE.search(l)), "ice")[:200]
            if bad:
                return seed, path, m, os.path.basename(cmd[0]) + " " + cmd[1], bad, err
    return seed, path, None, None, None, None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--coil", default="target/release/coil")
    ap.add_argument("--corpus", action="append", default=None,
                    help="directories of .coil sources (default: tests, examples, ../coil-stdlib/src)")
    ap.add_argument("--root", action="append", default=None, help="module roots (default: the stdlib)")
    ap.add_argument("--count", type=int, default=500)
    ap.add_argument("--time", type=float, default=None)
    ap.add_argument("--start", type=int, default=None)
    ap.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--timeout", type=float, default=30.0)
    ap.add_argument("--out", default="fuzz-findings/mutate")
    a = ap.parse_args()
    coil = os.path.abspath(a.coil)
    here = os.getcwd()
    stdlib = None
    for c in (os.path.join(here, ".deps/coil-stdlib/src"), os.path.join(here, "../coil-stdlib/src")):
        if os.path.isdir(c):
            stdlib = os.path.abspath(c)
            break
    roots = [os.path.abspath(r) for r in (a.root or ([stdlib] if stdlib else []))]
    corp = a.corpus or [d for d in ("tests", "examples", stdlib) if d and os.path.isdir(d)]
    files = corpus(corp)
    if not files:
        ap.error("no .coil files in %s" % corp)
    os.makedirs(a.out, exist_ok=True)
    start = a.start if a.start is not None else int.from_bytes(os.urandom(3), "big") * 1000
    deadline = time.time() + a.time if a.time else None
    count = 10 ** 9 if a.time else a.count
    found = {}
    n = 0
    with ProcessPoolExecutor(max_workers=a.jobs) as pool:
        batch = a.jobs * 8
        s = start
        while n < count and (deadline is None or time.time() < deadline):
            jobs = [(coil, roots, files, s + i, a.timeout) for i in range(min(batch, count - n))]
            s += len(jobs)
            for seed, path, m, cmd, bad, err in pool.map(one, jobs):
                n += 1
                if m is None:
                    continue
                key = (cmd, re.sub(r"\d+", "N", bad))
                first = key not in found
                found.setdefault(key, []).append(seed)
                out = os.path.join(a.out, "mut-%d.coil" % seed)
                with open(out, "w") as f:
                    f.write(m)
                with open(out + ".stderr", "w") as f:
                    f.write("%s\nfrom %s\n\n%s" % (cmd, path, err))
                print("%s%s: %s (from %s) -> %s" % ("NEW " if first else "", cmd, bad, os.path.relpath(path), out),
                      flush=True)
    print("\n%d mutants, %d distinct crashes" % (n, len(found)))
    for (cmd, bad), seeds in sorted(found.items(), key=lambda kv: -len(kv[1])):
        print("  %4d  %s: %s  e.g. mut-%d.coil" % (len(seeds), cmd, bad, seeds[0]))
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())

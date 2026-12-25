#!/usr/bin/env python3
"""Ill-typed program fuzzing: every program must be rejected, at the right place.

Takes a well-typed program from `gen.py`, inserts one statement that is
certainly ill-typed at a random statement position, and compiles it. The
compiler must reject it with an error code, point at the inserted line, say
what it was told (for the mutations that know the expected and found types),
and not crash or run the program. Anything else is a finding:

- accepted: the program compiled (and maybe ran),
- ice / crash / timeout: the front end crashed or hung,
- wrong line: the error points somewhere else (or nowhere, as #3592 did),
- wrong code / wrong message: another error than the mutation causes.

    python3 scripts/fuzz/illtyped.py --coil target/release/coil --seeds 0:300 -j 4
    python3 scripts/fuzz/illtyped.py --coil target/release/coil --replay 17
"""

import argparse
import os
import random
import re
import sys
import tempfile
from concurrent.futures import ProcessPoolExecutor

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import fuzz  # noqa: E402
import gen  # noqa: E402

# (statement, error code, (expected, found) or None). `zz` names are fresh in
# every generated program; `none`, `out`, `pick`, `P` and `Sh` always exist.
MUTATIONS = [
    ('let zz: int = "s";', "E0102", ("int", "string")),
    ("let zz: string = 1;", "E0102", ("string", "int")),
    ('let zz = 1 + "a";', "E0102", None),
    ("let zz = none() + 1;", "E0102", None),
    ("let zz: bool = 3;", "E0102", ("bool", "int")),
    ("let zz: int = none();", "E0102", ("int", "Option<int>")),
    ("let zz: int = Option::Some(1);", "E0102", ("int", "Option<int>")),
    ("let zz: Vec<int> = [true];", "E0102", None),
    ("let zz: (int, int) = (1, true);", "E0102", None),
    ("let zz: P = 1;", "E0102", ("P", "int")),
    ("let zz: Sh = Sh::B(true);", "E0102", None),
    ("out(5);", "E0102", ("string", "int")),
    ('out("a", "b");', "E0119", None),
    ("out();", None, None),
    ("let zz = undefined_name_q;", "E0100", None),
    ("let zz = nofn_q(1);", "E0101", None),
    ("let zz = Sh::D;", "E0203", None),
    ('if 1 { out("x"); }', "E0102", ("bool", "int")),
    ('while "x" { out("x"); }', "E0102", ("bool", "string")),
    ('let zz = pick(true, 1, "s");', "E0102", None),
    ("let zz = 3; let zz2 = zz.nosuch_q();", None, None),
    ("let zz = new P(1, 2, [1]); let zz2 = zz.nosuch_q;", None, None),
    ("let zz = new P(1, 2, [1]); let zz2 = zz.nosuch_q();", None, None),
    ("let zz = new P(1, 2);", None, None),
    ("let zz = new P(1, true, [1]);", "E0102", None),
    ('let zz = 1 == "a";', "E0102", None),
    ("let zz = -true;", "E0102", None),
    ("let zz: Result<int, string> = Result::Ok(\"a\");", "E0102", None),
    ("let zz = [1, 2][true];", "E0102", None),
    ('let zz = none().unwrap_or("s");', "E0102", None),
    ("let zz = (1, 2).x;", None, None),
    ("let zz: int = [1, 2];", "E0102", None),
    ("let zz: Vec<int> = [1, 2]; zz.push(true);", "E0102", None),
    ("let zz = 1; let zz2 = zz(2);", None, None),
    ("let zz = fn (int a) => a + 1; let zz2 = zz(true);", "E0102", None),
    ("let zz: int = 1 < 2;", "E0102", ("int", "bool")),
    ("let zz = true && 1;", "E0102", None),
    ("let zz: int = \"%v\".len() + true;", "E0102", None),
]

LOC = re.compile(r"\.coil:(\d+):(\d+)")
CODE = re.compile(r"\[(E\d{4})\]")


def mutant(seed, size=1.0):
    """(source, inserted line number, mutation)."""
    prog, _ = gen.generate(seed, size)
    lines = prog.src().split("\n")
    r = random.Random(seed * 7919 + 1)
    spots = []
    depth = 0
    for i, l in enumerate(lines):
        if l.startswith("fn ") or l.startswith("    pub fn "):
            depth = 1
        # Not a trait's method declaration (`fn weight(S x) -> int;`).
        if depth and l.rstrip().endswith(";") and l.startswith("    ") and not l.lstrip().startswith("fn "):
            spots.append(i)
    if not spots:
        spots = [next(i for i, l in enumerate(lines) if l.startswith("fn main"))]
    at = r.choice(spots)
    stmt, code, pair = r.choice(MUTATIONS)
    ind = re.match(r" *", lines[at]).group(0) or "    "
    lines.insert(at + 1, ind + stmt)
    return "\n".join(lines), at + 2, (stmt, code, pair)


def check(coil, seed, timeout=20.0):
    src, line, (stmt, code, pair) = mutant(seed)
    with tempfile.TemporaryDirectory(prefix="coilfuzz-it-") as d:
        path = os.path.join(d, "prog.coil")
        with open(path, "w") as f:
            f.write(src)
        rc, out, err = fuzz.run_cmd([coil, "--no-build-cache", path], timeout, cwd=d)
    o = fuzz.classify(rc, out, err, compile_phase=True)
    # The first error; warnings (unreachable code after an inserted spot) don't count.
    at = err.find("Error:")
    first = err[at:].split("\n───╯")[0] if at >= 0 else ""
    got = CODE.search(first)
    loc = LOC.search(first)
    why = None
    if o.kind in ("ice", "crash", "timeout"):
        why = o.kind + (": " + o.detail if o.detail else "")
    elif not got:
        why = "accepted" if o.kind in ("ok", "panic") else "no error code"
    elif code and got.group(1) != code and got.group(1) != "E0001":
        why = "wrong code %s (want %s)" % (got.group(1), code)
    elif got.group(1) == "E0001":
        why = "parse error"  # the mutation is meant to parse: a generator bug or a parser bug
    elif not loc:
        why = "no location"
    elif int(loc.group(1)) != line:
        why = "wrong line %s (want %d)" % (loc.group(1), line)
    elif pair and "expected `%s`, found `%s`" % pair not in first:
        why = "wrong message (want expected `%s`, found `%s`)" % pair
    return seed, why, stmt, line, first.strip()[:400], src


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--coil", default="target/release/coil")
    ap.add_argument("--seeds", default="0:200")
    ap.add_argument("--replay", type=int, default=None)
    ap.add_argument("-j", "--jobs", type=int, default=os.cpu_count() or 2)
    ap.add_argument("--timeout", type=float, default=20.0)
    ap.add_argument("--out", default="fuzz-findings-illtyped")
    a = ap.parse_args()
    coil = os.path.abspath(a.coil)
    if a.replay is not None:
        seed, why, stmt, line, first, src = check(coil, a.replay, a.timeout)
        print("inserted at line %d: %s\n%s\n-> %s" % (line, stmt, first, why or "agrees"))
        return 0
    seeds = fuzz.parse_seeds(a.seeds)
    groups = {}
    os.makedirs(a.out, exist_ok=True)
    with ProcessPoolExecutor(max_workers=a.jobs) as pool:
        for seed, why, stmt, line, first, src in pool.map(check, [coil] * len(seeds), seeds,
                                                          [a.timeout] * len(seeds)):
            if not why:
                continue
            key = (why.split(" (")[0].split(":")[0] if not why.startswith("ice") else why, stmt)
            new = key not in groups
            groups.setdefault(key, []).append(seed)
            if new:
                with open(os.path.join(a.out, "seed-%d.coil" % seed), "w") as f:
                    f.write(src)
                print("seed %d: NEW %s; %s at line %d\n    %s" % (seed, why, stmt, line,
                                                                 first.replace("\n", "\n    ")[:300]), flush=True)
    print("\n%d programs, %d distinct findings" % (len(seeds), len(groups)))
    for k, ss in sorted(groups.items(), key=lambda kv: -len(kv[1])):
        print("  %4d  %s | %s  e.g. seed %d" % (len(ss), k[0], k[1], ss[0]))
    return 1 if groups else 0


if __name__ == "__main__":
    sys.exit(main())

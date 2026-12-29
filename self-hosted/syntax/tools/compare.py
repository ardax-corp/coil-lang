#!/usr/bin/env python3
"""Compare the parser written in Coil with the one in Rust.

Both read every .coil file under the given folders (this repository by
default) and print its tree in one form; the trees must be the same, and so
must the verdict on files that do not parse. `--mutate N` also compares the
verdicts on N files broken at random.

Needs `cargo build --release -p coil` and
`cargo build --release -p parser --example dump_ast`.
"""

import argparse
import collections
import os
import random
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent

# What only the Coil parser reads: syntax for the compiler to come, and chains
# of operators, which it reads in a loop.
ONLY_COIL = {
    "tests/patterns/compile_fail/guard_not_syntax.coil",
    "tests/patterns/compile_fail/or_pattern_not_syntax.coil",
    "tests/patterns/compile_fail/tuple_scrutinee_pattern.coil",
    "tests/syntax/compile_fail/nesting_assignment_chain_past_the_limit.coil",
    "tests/syntax/compile_fail/nesting_power_chain_past_the_limit.coil",
}

TOKEN = re.compile(r'//[^\n]*|"(?:\\.|[^"\\])*"|\w+|\s+|[^\w\s]')
WORDS = (
    "( ) { } [ ] , ; : :: . .. = == < > -> => + - * ! ? & | if else match fn let return readonly mut "
    'comptime as new 1 1.5 "s" x T pub static const in for while # ... use type default _ raise yield ?? ++ '
    "region defer self where uses with true"
).split()


def dump(files, folder, stdlib):
    rust, coil = folder / "rust", folder / "coil"
    rust.mkdir()
    coil.mkdir()
    listing = folder / "list"
    listing.write_text("".join(f"{f}\n" for f in files))
    release = REPO / "target/release"
    with listing.open() as names:
        subprocess.run([release / "examples/dump_ast", rust], stdin=names, check=True)
    subprocess.run(
        [release / "coil", "--allow-read", "--allow-write", "--allow-env", "--root", "src", "--root", stdlib,
         "tools/dump.coil", "--", coil, listing],
        cwd=PACKAGE, check=True,
    )
    for i, f in enumerate(files):
        a, b = rust / str(i), coil / str(i)
        if a.exists() and b.exists():
            yield f, a.read_text(errors="replace"), b.read_text(errors="replace")


def verdict(a, b):
    bad_a, bad_b = a.startswith("ERROR"), b.startswith("ERROR")
    if bad_a and bad_b:
        return "both reject"
    if bad_a:
        return "only Rust rejects"
    if bad_b:
        return "only Coil rejects"
    return "same tree" if a == b else "other tree"


def mutants(files, count, folder):
    small = [f for f in files if 200 < os.path.getsize(f) < 2500 and "compile_fail" not in str(f)]
    folder.mkdir()
    out = []
    for i in range(count):
        tokens = TOKEN.findall(random.choice(small).read_text(errors="replace"))
        at = [k for k, t in enumerate(tokens) if not t.isspace() and not t.startswith("//")]
        if len(at) < 5:
            continue
        for _ in range(random.choice([1, 1, 1, 2])):
            k, j = random.choice(at), random.choice(at)
            tokens[k] = random.choice(["", f"{tokens[k]} {random.choice(WORDS)} ", random.choice(WORDS), f"{tokens[k]} {tokens[j]} "])
        path = folder / f"{i}.coil"
        path.write_text("".join(tokens))
        out.append(path)
    return out


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO])
    ap.add_argument("--stdlib", default=str(REPO.parent / "coil-stdlib/src"))
    ap.add_argument("--mutate", type=int, default=0, metavar="N")
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    random.seed(args.seed)
    files = sorted(
        f for d in args.folders for f in d.resolve().rglob("*.coil")
        if not {"target", ".deps"} & set(f.parts) and PACKAGE not in f.parents
    )
    failed = False
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        (tmp / "all").mkdir()
        counts = collections.Counter()
        for f, a, b in dump(files, tmp / "all", args.stdlib):
            v = verdict(a, b)
            if v == "only Rust rejects" and any(str(f).endswith(k) for k in ONLY_COIL):
                v = "only Coil reads"
            counts[v] += 1
            if v in ("only Rust rejects", "only Coil rejects", "other tree"):
                failed = True
                x, y = next(((x, y) for x, y in zip(a.split("\n"), b.split("\n")) if x != y), (a[:200], b[:200]))
                j = next((j for j, (p, q) in enumerate(zip(x, y)) if p != q), 0)
                print(f"{v}: {f}\n  Rust: {x[max(0, j - 50):j + 100]}\n  Coil: {y[max(0, j - 50):j + 100]}")
        print(", ".join(f"{n} {v}" for v, n in counts.most_common()))
        if args.mutate:
            broken = mutants(files, args.mutate, tmp / "mutants")
            (tmp / "broken").mkdir()
            counts = collections.Counter(verdict(a, b) for _, a, b in dump(broken, tmp / "broken", args.stdlib))
            # Some differ on purpose, so these are for reading, not a check.
            print("mutants:", ", ".join(f"{n} {v}" for v, n in counts.most_common()))
    sys.exit(failed)


if __name__ == "__main__":
    main()

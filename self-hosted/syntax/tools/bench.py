#!/usr/bin/env python3
"""How fast the parser reads whole projects.

    tools/bench.py ../../../wire ../../../spool

Packages `tools/bench.coil` as it would ship and parses every .coil file under
each folder, as one project: with its dependencies when they are checked out
in it. Prints the best of ROUNDS rounds. `--instructions` counts them under
callgrind too, for one round (the difference between two rounds and one),
which says more about a small change than time does.

`--binary OLD --binary NEW` times programs packaged before (`--keep PATH`)
instead, to compare two versions of the parser.
"""

import argparse
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent


def run(binary, listing, rounds):
    out = subprocess.run([binary, listing, str(rounds)], capture_output=True, text=True, check=True).stdout
    return [int(x) for x in out.split()]


def instructions(binary, listing):
    def count(rounds):
        done = subprocess.run(
            ["valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null", binary, listing, str(rounds)],
            capture_output=True, text=True, check=True)
        return int(re.search(r"refs:\s+([\d,]+)", done.stderr)[1].replace(",", ""))
    return count(2) - count(1)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="+", type=Path)
    ap.add_argument("--stdlib", default=str(REPO.parent / "coil-stdlib/src"))
    ap.add_argument("--coil", default=str(REPO / "target/release/coil"))
    ap.add_argument("--rounds", type=int, default=15)
    ap.add_argument("--instructions", action="store_true")
    ap.add_argument("--binary", action="append", default=[])
    ap.add_argument("--keep", metavar="PATH")
    args = ap.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        binaries = [str(Path(b).resolve()) for b in args.binary]
        if not binaries:
            binaries = [str(Path(args.keep).resolve()) if args.keep else f"{tmp}/bench"]
            done = subprocess.run(
                [args.coil, "package", "--release", "--root", "src", "--root", args.stdlib,
                 "--allow-read", "--allow-env", "-o", binaries[0], "tools/bench.coil"],
                cwd=PACKAGE, capture_output=True, text=True)
            if done.returncode:
                sys.exit(done.stdout + done.stderr)
        for folder in args.folders:
            files = sorted(f for f in folder.resolve().rglob("*.coil") if "target" not in f.parts)
            listing = Path(tmp) / "list"
            listing.write_text("".join(f"{f}\n" for f in files))
            for binary in binaries:
                count, size, nodes, tokens, lex, parse = run(binary, listing, args.rounds)
                line = (f"{folder.resolve().name}: {count} files, {size / 1e6:.2f} MB, {nodes} nodes: "
                        f"{parse / 1000:.1f} ms, {size / parse:.1f} MB/s (lexer {lex / 1000:.1f} ms)")
                if args.instructions:
                    line += f", {instructions(binary, listing) / size:.0f} instructions a byte"
                print(line, flush=True)


if __name__ == "__main__":
    main()

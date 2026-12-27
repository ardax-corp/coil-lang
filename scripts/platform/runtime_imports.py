#!/usr/bin/env python3
"""List the C functions the runtime written in Coil imports, by group.

    scripts/platform/runtime_imports.py COIL [--target TRIPLE ...] [--check]

Packages an empty program with `--emit obj` for each target (default: Linux
on x86-64 and arm64), reads the object's undefined symbols with `nm -u`, and
sorts them into the groups of `runtime_imports.txt` (#3518). `--check` fails
when an import is in no group, so a new dependency on the system is a
decision someone makes, not an accident. Without it, prints the groups and
what each target imports from them.
"""

import argparse
import subprocess
import sys
import tempfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
LIST = HERE / "runtime_imports.txt"
TARGETS = ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"]


def groups(path=LIST):
    """`{name: (kind, [symbols])}` in file order."""
    out, current = {}, None
    for n, raw in enumerate(path.read_text().splitlines(), 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        if line.startswith("["):
            name, _, kind = line.strip("[]").partition(" ")
            if kind not in ("core", "optional", ""):
                sys.exit(f"{path}:{n}: unknown kind `{kind}`")
            current = out.setdefault(name, (kind or "helpers", []))
        elif current is None:
            sys.exit(f"{path}:{n}: `{line}` before any [group]")
        else:
            current[1].append(line)
    return out


def imports(coil, triple, work):
    src = work / "empty.coil"
    src.write_text("fn main() {}\n")
    obj = work / f"{triple}.o"
    p = subprocess.run([coil, "package", "--target", triple, "--emit", "obj", "-o", str(obj), str(src)], capture_output=True, text=True)
    if p.returncode != 0:
        sys.exit(f"{triple}: coil package failed:\n{p.stderr}")
    nm = subprocess.run(["nm", "-u", str(obj)], capture_output=True, text=True, check=True)
    return sorted({line.split()[-1] for line in nm.stdout.splitlines() if line.strip()})


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("coil")
    ap.add_argument("--target", action="append", dest="targets")
    ap.add_argument("--check", action="store_true")
    args = ap.parse_args()
    known = groups()
    where = {s: g for g, (_, syms) in known.items() for s in syms}
    failed = False
    with tempfile.TemporaryDirectory(prefix="runtime-imports-") as tmp:
        for triple in args.targets or TARGETS:
            syms = imports(args.coil, triple, Path(tmp))
            unknown = [s for s in syms if s not in where]
            used = {}
            for s in syms:
                if s in where:
                    used.setdefault(where[s], []).append(s)
            print(f"{triple}: {len(syms)} imports")
            for g, (kind, _) in known.items():
                print(f"  {g} ({kind}): {len(used.get(g, []))}")
            if unknown:
                failed = True
                print(f"  in no group ({len(unknown)}): {' '.join(unknown)}")
    if failed and args.check:
        sys.exit(f"the runtime imports C functions {LIST.name} does not list: add each to its group (#3518)")


if __name__ == "__main__":
    main()

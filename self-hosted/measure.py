#!/usr/bin/env python3
"""Compare the machine code of Armature with Cranelift's on the programs of `examples/perf`.

    self-hosted/bootstrap.py
    self-hosted/measure.py                          # all programs
    self-hosted/measure.py examples/perf/fib.coil   # or some

Each program is made by

- `stock`: `coil` of the `edge` release, which has Cranelift and the optimizer in Rust;
- `armature`: `target/self-hosted/coil`. `--coil NAME=PROGRAM` takes others, and may be given more
  than once, to compare revisions of Armature (`bootstrap.py --armature DIR --out DIR` makes one);
- `same`: our own compiler and optimizer up to MIR, and Cranelift from there. What is between
  `stock` and `same` comes from the optimizers, and between `same` and `armature` from the backends.

Said of each: the instructions it runs (callgrind), the bytes of its `.text`, its time, and the
time and the most memory of the compiler. What a program that does nothing needs is taken off,
but not for the compiler. `same` runs from memory, so it has instructions alone, and
those without what the C library runs; `armature` against `same` leaves that out on both sides.

Calls are not folded (`--fold-calls off`) and loops not put on threads (`--auto-par off`), or
the programs would be constants. Contracts are checked as in a release.

Results are kept in `target/perf` and only missing ones are made, for the same compilers and source.
`--json FILE` writes all numbers, `--worst N` lists the programs that are most behind, each with
the functions that it runs most.

For x86-64 Linux. Needs Valgrind and a C compiler, which links.
"""

import argparse
import collections
import concurrent.futures
import hashlib
import json
import math
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

from bootstrap import ARMATURE, GRANTS, HERE, PARTS, PRELUDE, REPO, STDLIB, checkout, toolkit

EMPTY = "fn main() {\n}\n"
# Below this many instructions of its own a program says more of how it starts than of its code.
LEAST = 20_000
# These print how long they took, or what depends on the seed of a hash.
VARYING = {"dict_count", "instance_clone_pair_args", "structural_pair_hash", "text_scan_long", "text_scan_short", "vec_bulk",
           "vec_byte_scan", "vec_lanes", "vec_reduce"}
ENV = {**os.environ, "COIL_MAX_WORKER_THREADS": "1"}


def digest(*parts):
    h = hashlib.sha256()
    for p in parts:
        h.update(p if isinstance(p, bytes) else str(p).encode())
        h.update(b"\0")
    return h.hexdigest()[:20]


# Runs a command and writes its status, CPU and wall time in ms and most memory in KiB to a file.
# It is a process of its own as the system counts the memory of the one that starts a command to
# that command, and this script needs more than some compilers.
RUNNER = """
import json, os, sys, time
before = time.perf_counter()
pid = os.fork()
if pid == 0:
    os.execvp(sys.argv[2], sys.argv[2:])
_, status, used = os.wait4(pid, 0)
wall = time.perf_counter() - before
with open(sys.argv[1], "w") as f:
    json.dump([os.waitstatus_to_exitcode(status), (used.ru_utime + used.ru_stime) * 1000, wall * 1000, used.ru_maxrss], f)
"""


def measured(cmd, **kw):
    """The status of `cmd`, what it says, its CPU and wall time in ms and the most memory it had in KiB."""
    with tempfile.NamedTemporaryFile() as used:
        done = subprocess.run([sys.executable, "-I", "-S", "-c", RUNNER, used.name, *map(str, cmd)],
                              stdin=subprocess.DEVNULL, capture_output=True, env=ENV, **kw)
        status, cpu, wall, memory = json.loads(used.read())
        return status, done.stdout, done.stderr, cpu, wall, memory


def counted(profile):
    """The instructions in a callgrind profile, by (object, function)."""
    names, ob, fn, call = {}, "", "", False
    found = collections.Counter()

    def named(kind, text):
        m = re.match(r"\((\d+)\)(?: (.*))?", text)
        if m[2] is not None:
            names[kind, m[1]] = m[2]
        return names[kind, m[1]]

    for line in profile.read_text(errors="replace").splitlines():
        key, eq, text = line.partition("=")
        if eq and key in ("ob", "cob"):
            at = named("ob", text)
            ob = at if key == "ob" else ob
        elif eq and key in ("fn", "cfn"):
            at = named("fn", text)
            fn = at if key == "fn" else fn
        elif key == "calls":
            call = True
        elif line and line[0] in "0123456789+-*":
            # The line after `calls=` is what the callee ran, which it also says itself.
            if not call:
                found[ob, re.sub(r"'\d+$", "", fn)] += int(line.split()[1])
            call = False
    return found


def callgrind(cmd, own, tmp):
    """What `cmd` says, and its instructions: all, and by function those of the object `own`."""
    profile = tmp / "profile"
    done = measured(["valgrind", "--tool=callgrind", f"--callgrind-out-file={profile}", *cmd])
    if not profile.exists():
        return done, 0, {}
    found = counted(profile)
    mine = {fn: n for (ob, fn), n in found.items() if ob == own}
    return done, sum(found.values()), mine


def why(said):
    """The first line of an error."""
    lines = [line.strip() for line in said.decode(errors="replace").splitlines() if line.strip()]
    return next((line for line in lines if "rror" in line or "panic" in line), lines[-1] if lines else "no reason given")


def text_size(program):
    said = subprocess.run(["size", "-A", program], capture_output=True, text=True, check=True).stdout
    return sum(int(line.split()[1]) for line in said.splitlines() if line.startswith(".text"))


class Perf:
    def __init__(self, args):
        self.out = REPO / "target/perf"
        self.out.mkdir(parents=True, exist_ok=True)
        self.stdlib = (args.stdlib or checkout("coil-stdlib", STDLIB)).resolve() / "src"
        self.stock = (args.stock or toolkit()).resolve()
        self.coils = dict(args.coil or [("armature", REPO / "target/self-hosted/coil")])
        for name, coil in self.coils.items():
            if not coil.exists():
                sys.exit(f"{name}: no {coil}: self-hosted/bootstrap.py makes it")
        self.ids = {name: digest(Path(c).read_bytes()) for name, c in {"stock": self.stock, **self.coils}.items()}
        self.repeat = args.repeat
        self.archives = None
        if not args.no_same:
            self.archives = self.archiver(args)
            self.ids["same"] = digest(self.ids["stock"], self.archives.read_bytes())

    def archiver(self, args):
        """`link/tools/build.coil` as a program: our compiler, which writes MIR for `coil run`."""
        coil = next(iter(self.coils.values()))
        sources = [p.read_bytes() for part in PARTS for p in sorted((HERE / part / "src").rglob("*.coil"))]
        made = self.out / f"archiver-{digest(self.ids[next(iter(self.coils))], *sources)}"
        if not made.exists():
            armature = (args.armature or checkout("armature", ARMATURE)).resolve()
            roots = [*(HERE / p / "src" for p in PARTS), armature / "src", self.stdlib]
            new = made.with_suffix(".new")
            done = measured([coil, "package", *GRANTS, "--opt", *(x for r in roots for x in ("--root", r)),
                             HERE / "link/tools/build.coil", "-o", new], cwd=REPO)
            if done[0]:
                sys.exit(f"cannot make link/tools/build.coil: {done[2].decode(errors='replace')[-2000:]}")
            new.rename(made)
        return made

    def command(self, name, source, to):
        roots = ["-A", "--allow-dload", "z", "--dload-trusted", "z", "--root", self.stdlib, "--root", REPO / "examples/src"]
        if name == "stock":
            return [self.stock, "package", "--release", "--no-build-cache", "--fold-calls", "off", "--auto-par", "off",
                    *roots, source, "-o", to]
        if name == "same":
            return [self.archives, *roots, "--opt", "--fold-calls", "off", "--prelude", PRELUDE, source, to]
        return [self.coils[name], "package", "--opt", "--fold-calls", "off", *roots, source, "-o", to]

    def kept(self, what, name, source):
        how = self.command(name, "", "")[1:]
        return self.out / f"{digest(what, self.ids[name], *how, source.read_bytes())}.json"

    def compiled(self, name, source, tmp):
        """Time and memory of the compiler, each the least of some runs. One at a time, or they slow each other."""
        keep = self.kept(f"compiled {self.repeat}", name, source)
        if keep.exists():
            return json.loads(keep.read_text())
        runs = []
        for _ in range(self.repeat):
            status, _, err, cpu, wall, memory = measured(self.command(name, source, tmp / "program"))
            if status:
                return {"failed": why(err)}
            runs.append((cpu, wall, memory))
        got = dict(zip(("compile_cpu_ms", "compile_ms", "compile_kib"), map(min, zip(*runs))))
        took = []
        while len(took) < 5 and sum(took) < 1000:
            took.append(measured([tmp / "program"])[4])
        got["run_ms"] = min(took)
        keep.write_text(json.dumps(got))
        return got

    def ran(self, name, source):
        """The instructions and the size of what `name` makes of `source`."""
        keep = self.kept("run", name, source)
        if keep.exists():
            return json.loads(keep.read_text())
        with tempfile.TemporaryDirectory(dir=self.out) as tmp:
            tmp = Path(tmp)
            program = tmp / ("program.ccoil" if name == "same" else "program")
            made = measured(self.command(name, source, program))
            if made[0]:
                return {"failed": why(made[2])}
            if name == "same":
                cmd, own = [self.stock, "run", "-A", program], "???"
                # Compiles it and keeps the code, so that the second run is the program's alone.
                measured(["valgrind", "--tool=none", *cmd])
            else:
                cmd, own = [program], str(program)
            done, all_, mine = callgrind(cmd, own, tmp)
            got = {"status": done[0], "output": digest(done[1]), "own": sum(mine.values()), "functions": dict(sorted(mine.items(), key=lambda x: -x[1])[:12])}
            if name != "same":
                got |= {"all": all_, "text": text_size(program)}
        keep.write_text(json.dumps(got))
        return got


def mean(ratios):
    ratios = [r for r in ratios if r]
    return f"{math.exp(sum(map(math.log, ratios)) / len(ratios)):.3f}" if ratios else "-"


def ratio(a, b, key, empty_a, empty_b, least=0):
    """`a` against `b`, each without what a program that does nothing needs."""
    if key not in a or key not in b:
        return None
    x, y = a[key] - empty_a.get(key, 0), b[key] - empty_b.get(key, 0)
    return x / y if min(x, y) > 0 and max(x, y) >= least else None


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="*", type=Path)
    ap.add_argument("--coil", action="append", metavar="NAME=PROGRAM",
                    type=lambda s: (s.partition("=")[0], Path(s.partition("=")[2]).resolve()))
    ap.add_argument("--stock", type=Path, metavar="COIL", help="the compiler with Cranelift, in place of the edge toolkit")
    ap.add_argument("--armature", type=Path, metavar="DIR", help="a checkout of Armature")
    ap.add_argument("--stdlib", type=Path, metavar="DIR", help="a checkout of coil-stdlib")
    ap.add_argument("--no-same", action="store_true", help="leave out our MIR with Cranelift")
    ap.add_argument("--no-times", action="store_true", help="only what is the same each time: instructions and bytes")
    ap.add_argument("--repeat", type=int, default=1, metavar="N", help="compile N times and take the least")
    ap.add_argument("--jobs", type=int, default=os.cpu_count(), metavar="N", help="programs counted at a time")
    ap.add_argument("--worst", type=int, default=10, metavar="N")
    ap.add_argument("--json", type=Path, metavar="FILE")
    args = ap.parse_args()
    perf = Perf(args)
    empty = perf.out / "empty.coil"
    empty.write_text(EMPTY)
    files = [empty, *(args.files or sorted((REPO / "examples/perf").glob("*.coil")))]
    results = {f: {} for f in files}

    def count(job):
        f, name = job
        try:
            return f, name, perf.ran(name, f)
        except Exception as e:
            return f, name, {"failed": repr(e)}

    with concurrent.futures.ThreadPoolExecutor(args.jobs) as pool:
        # The first program alone: it makes what the compilers keep for the next ones.
        for part in files[:1], files[1:]:
            for f, name, got in pool.map(count, [(f, n) for f in part for n in perf.ids]):
                results[f][name] = got
    if not args.no_times:
        with tempfile.TemporaryDirectory() as tmp:
            for f in files:
                for name in perf.ids:
                    if name != "same" and "failed" not in results[f][name]:
                        results[f][name] |= perf.compiled(name, f, Path(tmp))
    report(results, empty, list(perf.coils), args)


def report(results, empty, coils, args):
    none = results.pop(empty)
    for f, got in results.items():
        for name, g in got.items():
            if "failed" in g:
                print(f"{f.stem}: {name}: {g['failed']}")
        good = {n: g for n, g in got.items() if "failed" not in g}
        if f.stem not in VARYING and len({(g["status"], g["output"]) for g in good.values()}) > 1:
            print(f"{f.stem}: they print different things: " + ", ".join(f"{n} {g['status']} {g['output'][:6]}" for n, g in good.items()))
    print(f"\n{len(results)} programs, geometric means:\n")
    rows = [("instructions", "all", "stock", LEAST), ("bytes of code", "text", "stock", 0),
            ("instructions, same MIR", "own", "same", LEAST),
            ("run time", "run_ms", "stock", 1)]
    for name in coils:
        for title, key, other, least in rows:
            if other not in none:
                continue
            all_ = [ratio(g[name], g[other], key, none[name], none[other], least) for g in results.values()]
            all_ = [r for r in all_ if r]
            if not all_:
                continue
            print(f"| {name} / {other} | {title} | {mean(all_)} | {len(all_)} programs |")
        for title, key in (("compiler, CPU time", "compile_cpu_ms"), ("compiler, time", "compile_ms"),
                           ("compiler, most memory", "compile_kib")):
            all_ = [r for g in results.values() if (r := ratio(g[name], g["stock"], key, {}, {}))]
            if all_:
                print(f"| {name} / stock | {title} | {mean(all_)} | {len(all_)} programs |")
    name = coils[-1]
    far = [(r, f) for f, g in results.items() if (r := ratio(g[name], g["stock"], "all", none[name], none["stock"], LEAST))]
    print(f"\nMost behind, {name} / stock:\n")
    for r, f in sorted(far, reverse=True)[:args.worst]:
        g = results[f]
        print(f"{f.stem}: {r:.2f}, same MIR {ratio(g[name], g.get('same', {}), 'own', none[name], none.get('same', {}), LEAST) or 0:.2f}"
              f" ({g['stock']['all']:,} -> {g[name]['all']:,})")
        for n in "stock", name:
            print(f"    {n}: " + ", ".join(f"{k} {v:,}" for k, v in list(g[n]["functions"].items())[:4]))
    if args.json:
        args.json.write_text(json.dumps({"empty": none, **{f.stem: g for f, g in results.items()}}, indent=1))


if __name__ == "__main__":
    main()

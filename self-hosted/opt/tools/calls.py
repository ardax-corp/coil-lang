#!/usr/bin/env python3
"""Write random programs whose functions take and return small objects, for the
compare.py of `self-hosted/link` to run with `--opt`.

    python3 tools/calls.py FOLDER --count 100 --seed 1
    python3 ../link/tools/compare.py FOLDER --opt
"""

import argparse
import random
from pathlib import Path

HEAD = """use io::sync::println;
use string::format;

class Spot {
    pub x: int,
    pub name: string,
}

readonly class Pair {
    pub a: float,
    pub b: float,
}

class Both {
    pub spot: Spot,
    pub list: Vec<int>,
    pub n: int,
}

fn first((int, string) t) -> int {
    let (a, _) = t;
    return a;
}

fn second((int, string) t) -> string {
    let (_, b) = t;
    return b;
}

"""
TYPES = {"spot": "Spot", "pair": "Pair", "both": "Both", "duo": "(int, string)", "int": "int", "text": "string"}


class Maker:
    """One function. It calls itself and those before it."""

    def __init__(self, r, k, before):
        self.r, self.k, self.before = r, k, before
        self.takes = [r.choice(list(TYPES)) for _ in range(r.randint(1, 3))]
        self.gives = r.choice(["spot", "spot", "pair", "both", "duo", "duo", "int"])
        self.have = [(f"p{i}", t) for i, t in enumerate(self.takes)]
        self.fresh = 0
        self.lines = []
        for _ in range(r.randint(2, 5)):
            self.step()

    def pick(self, t):
        names = [n for n, x in self.have if x == t]
        return self.r.choice(names) if names else None

    def value(self, t, depth=2):
        """An expression of type `t`."""
        r = self.r
        if depth == 0 or r.random() < 0.5:
            n = self.pick(t)
            if n:
                return n
        deep = max(depth - 1, 0)
        if t == "int":
            of = r.choice(self.have + [("n", "int")])
            return {
                "int": f"{of[0]} + {r.randint(0, 5)}", "spot": f"{of[0]}.x", "pair": f"({of[0]}.a as int)", "both": r.choice([f"{of[0]}.n", f"{of[0]}.spot.x", f"{of[0]}.list.len()"]),
                "duo": f"first({of[0]})", "text": f"{of[0]}.len()",
            }[of[1]]
        if t == "text":
            of = r.choice(self.have)
            return {"spot": f"{of[0]}.name", "duo": f"second({of[0]})", "both": f"{of[0]}.spot.name", "text": of[0]}.get(of[1], f'format("t%i", {self.value("int", deep)})')
        if depth > 0 and r.random() < 0.3:
            f = [m for m in self.before if m.gives == t]
            if f:
                return r.choice(f).call(self, "1", deep)
        if t == "pair":
            return f"new Pair(({self.value('int', deep)}) as float, {r.randint(0, 9)}.5)"
        if t == "spot":
            return f"new Spot({self.value('int', deep)}, {self.value('text', deep)})"
        if t == "duo":
            return f"({self.value('int', deep)}, {self.value('text', deep)})"
        return f"new Both({self.value('spot', deep)}, [{self.value('int', deep)}, n], {self.value('int', deep)})"

    def call(self, at, n, depth):
        args = [at.value(t, depth) for t in self.takes]
        return f"f{self.k}({', '.join(args + [n])})"

    def new(self, t, e):
        self.fresh += 1
        self.lines.append(f"let v{self.fresh} = {e};")
        self.have.append((f"v{self.fresh}", t))

    def step(self):
        r = self.r
        pick = r.random()
        mine = [(n, t) for n, t in self.have if t in ("spot", "both") and n.startswith("v")]
        if pick < 0.35:
            self.new(self.gives, self.call(self, "n - 1", 2))
        elif pick < 0.55 and self.before:
            f = r.choice(self.before)
            self.new(f.gives, f.call(self, r.choice(["1", "n - 1"]), 2))
        elif pick < 0.7 and mine:
            n, t = r.choice(mine)
            self.lines.append(r.choice([f"{n}.x = {self.value('int')};", f"{n}.name = {self.value('text')};"]) if t == "spot"
                              else r.choice([f"{n}.n = {self.value('int')};", f"{n}.spot = {self.value('spot')};", f"{n}.list.push({self.value('int')});"]))
        elif pick < 0.8:
            self.lines.append(f"if ({self.value('int')}) & 1 == {r.randint(0, 1)} {{ return {self.value(self.gives)}; }}")
        elif pick < 0.88:
            n = self.pick(self.gives)
            if n and n.startswith("v"):
                self.lines.append(f"if n > 1 {{ {n} = {self.value(self.gives)}; }}")
        else:
            t = r.choice(["spot", "duo", "both", "pair", "text"])
            self.new(t, self.value(t))

    def text(self):
        params = ", ".join([f"{TYPES[t]} p{i}" for i, t in enumerate(self.takes)] + ["int n"])
        have, self.have = self.have, [(f"p{i}", t) for i, t in enumerate(self.takes)]
        first = self.value(self.gives, 1)
        self.have = have
        body = "\n    ".join(self.lines)
        return f"fn f{self.k}({params}) -> {TYPES[self.gives]} {{\n    if n <= 0 {{\n        return {first};\n    }}\n    {body}\n    return {self.value(self.gives)};\n}}\n"


SHOW = {
    "spot": ('"%i %s"', "{0}.x & 0xffff, {0}.name"), "pair": ('"%f %f"', "{0}.a, {0}.b"), "duo": ('"%i %s"', "first({0}) & 0xffff, second({0})"),
    "both": ('"%i %s %i %i"', "{0}.spot.x & 0xffff, {0}.spot.name, {0}.list.len(), {0}.n & 0xffff"), "int": ('"%i"', "{0} & 0xffff"),
}


def program(r):
    makers = []
    for k in range(5):
        makers.append(Maker(r, k, list(makers)))
    functions = [m.text() for m in makers]
    main = Maker(r, 9, [])
    lines = []
    for m in makers:
        for _ in range(2):
            main.have = [("i", "int")]
            shape, words = SHOW[m.gives]
            lines.append(f"let v = {m.call(main, str(r.randint(0, 3)), 2).replace(', n]', ', i]').replace('n +', 'i +')};\n        let _ = println(format({shape}, {words.format('v')}));")
    body = "\n        ".join(lines)
    return HEAD + "\n".join(functions) + f"\nfn main() {{\n    for i in 0..3 {{\n        {body}\n    }}\n}}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for n in range(args.seed, args.seed + args.count):
        (args.folder / f"calls{n}.coil").write_text(program(random.Random(n)))


if __name__ == "__main__":
    main()

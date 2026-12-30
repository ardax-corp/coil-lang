#!/usr/bin/env python3
"""Write random programs of loops over arrays, for compare.py to run.

    python3 tools/loops.py FOLDER --count 100 --seed 1
    python3 tools/compare.py FOLDER
"""

import argparse
import random
from pathlib import Path


class Loop:
    """One function with a loop over `a`, `b` (what it reads), `out` and `text`."""

    def __init__(self, r, k):
        self.r, self.k = r, k
        self.float = r.random() < 0.35
        self.ty = "float" if self.float else r.choice(["int", "int", "byte"])
        self.number = "float" if self.float else "int"
        self.offsets = r.choice([["i"], ["i"], ["i", "i + 1"], ["i", "i + d"], ["i + d"], ["i - 1", "i + 2", "i"]])
        self.text = not self.float and r.random() < 0.2

    def literal(self):
        if self.float:
            return self.r.choice(["0.5", "-1.0", "2.0", "0.0", "123456789.0"])
        return str(self.r.choice([0, 1, 1, 2, 3, 7, 32, 65, 90, 255, -1]))

    def value(self, depth):
        r = self.r
        if depth == 0 or r.random() < 0.15:
            pick = r.random()
            if pick < 0.6:
                e = f"{r.choice(['a', 'b'])}[{r.choice(self.offsets)}]"
                return e if self.ty != "byte" else f"({e} as int)"
            if pick < 0.7:
                return "(i as float)" if self.float else "i"
            if pick < 0.8:
                return "k"
            if pick < 0.85 and self.text:
                return "(text[i] as int)"
            return self.literal()
        x, y = self.value(depth - 1), self.value(depth - 1)
        if r.random() < 0.1:
            return f"(0.0 - {x})" if self.float else f"(0 - {x})"
        ops = ["+", "-", "*", "+", "*"] + (["/"] if self.float else ["&", "|", "^"])
        if not self.float and r.random() < 0.05:
            ops = ["/"]
        return f"({x} {r.choice(ops)} {y})"

    def test(self):
        r = self.r
        one = lambda: f"{self.value(r.randint(0, 1))} {r.choice(['<', '<=', '>', '>=', '==', '!='])} {self.value(0)}"
        return one() if r.random() < 0.7 else f"{one()} {r.choice(['&&', '||'])} {one()}"

    def assigned(self, name, depth):
        """Statements that set the local `name`."""
        r = self.r
        if r.random() < 0.6:
            return f"let {name} = {self.value(depth)};"
        other = f" else {{ {name} = {self.value(depth)}; }}" if r.random() < 0.5 else ""
        return f"let {name} = {self.value(depth)}; if {self.test()} {{ {name} = {self.value(depth)}; }}{other}"

    def stored(self, e):
        return f"(({e}) & 255) as byte" if self.ty == "byte" else e

    def write(self):
        r = self.r
        kind = r.choice(["store", "fold", "fold", "push", "both"])
        lines = [self.assigned("x", r.randint(1, 2))]
        at = r.choice(self.offsets)
        if kind in ("store", "both"):
            store = f"out[{at}] = {self.stored('x')};"
            pick = r.random()
            if pick < 0.2:
                store = f"if {self.test()} {{ {store} }}"
            elif pick < 0.4:
                store = f"if {self.test()} {{ {store} }} else {{ out[{at}] = {self.stored(self.value(1))}; }}"
            elif pick < 0.5:
                store += f" out[{r.choice(self.offsets)}] = {self.stored(self.value(1))};"
            lines.append(store)
        if kind in ("fold", "both"):
            ops = ["+", "+", "-", "*"] + ([] if self.float else ["&", "|", "^"])
            op = r.choice(ops)
            fold = f"s = s {op} x;" if r.random() < 0.8 or op == "-" else f"s = x {op} s;"
            pick = r.random()
            if pick < 0.25:
                fold = f"if {self.test()} {{ {fold} }}"
            elif pick < 0.35:
                fold = f"if {self.test()} {{ {fold} }} else {{ s = s {op} {self.value(0)}; }}"
            elif pick < 0.55:
                fold = f"if x {r.choice(['<', '<=', '>', '>='])} s {{ s = x; }}"
            lines.append(fold)
        if kind == "push":
            push = f"made.push({self.stored('x')});"
            pick = r.random()
            if pick < 0.3:
                push = f"if {self.test()} {{ {push} }} else {{ made.push({self.stored(self.value(1))}); }}"
            elif pick < 0.4:
                push = f"if {self.test()} {{ {push} }}"
            lines.append(push)
        limit = r.choice(["n", "n", "a.len()", "out.len()", "text.len()" if self.text else "b.len()"])
        body = "\n        ".join(lines)
        head = f"for i in from..{limit} {{" if r.random() < 0.5 else f"let i = from;\n    while i < {limit} {{"
        step = "" if head.startswith("for") else "\n        i += 1;"
        zero = "0.0" if self.float else "0"
        return f"""fn loop{self.k}(Vec<{self.ty}> out, Vec<{self.ty}> a, Vec<{self.ty}> b, string text, {self.number} k, int from, int n, int d) -> {self.number} {{
    let s = {r.choice([zero, 'k', zero])};
    let made: Vec<{self.ty}> = [];
    {head}
        {body}{step}
    }}
    return s{' + ' + ('(made.len() as float)' if self.float else 'made.len()') + ' + told' + self.ty + '(made)' if kind == 'push' else ''};
}}
"""

    def items(self, n):
        r = self.r
        small = r.random() < 0.8
        out = []
        for _ in range(n):
            if self.float:
                out.append(r.choice(["0.5", "-0.0", "1.25", "-3.0", "100000000.0", "2.0"]))
            elif self.ty == "byte":
                out.append(f"{r.randint(0, 255)} as byte")
            else:
                out.append(str(r.randint(-9, 9) if small or r.random() < 0.95 else r.choice([2**62, -(2**62), 2**31])))
        return "[" + ", ".join(out) + "]"

    def calls(self):
        r = self.r
        n = r.choice([0, 1, 5, 8, 9, 16, 20, 33, 70])
        out = []
        for _ in range(2):
            length = n + r.choice([0, 2, 3])
            k = self.literal()
            shared = r.random() < 0.15
            j = f"{self.k}_{len(out)}"
            text = "".join(r.choice("abcXYZ 09") for _ in range(length))
            out.append(f"""    let a{j}: Vec<{self.ty}> = {self.items(length)};
    let b{j}: Vec<{self.ty}> = {self.items(length)};
    let o{j}: Vec<{self.ty}> = {self.items(length)};
    let _ = println(format("{self.k} %{'f' if self.float else 'i'}", loop{self.k}(o{j}, {'o' + j if shared else 'a' + j}, b{j}, "{text}", {k}, {r.choice([0, 0, 1, 2])}, {n}, {r.choice([0, 1, 2, 3])})));
    let _ = println(format("  %{'f' if self.float else 'i'}", told{self.ty}(o{j})));
""")
        return out


TOLD = """fn toldint(Vec<int> v) -> int {
    let h = 7;
    for x in v {
        h = (h * 31 & 0xffffffff) ^ (x & 0xffffff);
    }
    return h;
}

fn toldbyte(Vec<byte> v) -> int {
    let h = 7;
    for x in v {
        h = (h * 31 & 0xffffffff) ^ (x as int);
    }
    return h;
}

fn toldfloat(Vec<float> v) -> float {
    let h = 0.0;
    for x in v {
        h = h * 0.5 + x;
    }
    return h;
}
"""


def program(r):
    loops = [Loop(r, k) for k in range(6)]
    calls = [c for loop in loops for c in loop.calls()]
    r.shuffle(calls)
    return "use io::sync::println;\nuse string::format;\n\n" + "\n".join(loop.write() for loop in loops) + "\n" + TOLD + "\nfn main() {\n" + "".join(calls) + "}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for n in range(args.seed, args.seed + args.count):
        (args.folder / f"loops{n}.coil").write_text(program(random.Random(n)))


if __name__ == "__main__":
    main()

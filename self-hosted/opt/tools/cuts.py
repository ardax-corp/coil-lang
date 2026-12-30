#!/usr/bin/env python3
"""Write random programs that cut strings and read the pieces, for compare.py
to run.

    python3 tools/cuts.py FOLDER --count 100 --seed 1
    python3 tools/compare.py FOLDER
"""

import argparse
import random
from pathlib import Path

WORDS = ["", "a", "ab", "b", "abc", "é", "日", "aé"]


class Reader:
    """A function that cuts `s`."""

    def __init__(self, r, k):
        self.r, self.k = r, k
        self.names, self.lines, self.fresh = ["s"], [], 0

    def number(self, name="s"):
        r = self.r
        return r.choice(["0", "1", "2", "3", "7", "k", "k + 1", "i", "i + 1", "i + 3", "0 - 1", f"{name}.len()", f"{name}.len() - 1", "99"])

    def new(self):
        self.fresh += 1
        return f"p{self.fresh}"

    def cut(self, of):
        r = self.r
        other = r.choice(['""', '"ab"', '"é"', "t", of])
        call = f"slice_bytes({of}, {self.number(of)}, {self.number(of)})"
        if r.random() < 0.4:
            return f"cut({of}, {self.number(of)}, {self.number(of)})"
        return f"match {call} {{ Result::Ok(x) => x, Result::Err(_) => {other} }}"

    def test(self, p):
        r = self.r
        return r.choice([
            f"{p}.len() > {r.randint(0, 4)}",
            f'{p} == "{r.choice(WORDS)}"',
            f'"{r.choice(WORDS)}" != {p}',
            f"{p} == t",
            f'({p}.len() > 0 && {p}[0] == "a")',
        ])

    def read(self, p):
        r = self.r
        pick = r.random()
        if pick < 0.2:
            return f"h = h * 3 + {p}.len();"
        if pick < 0.4:
            return f"if {self.test(p)} {{ h += {r.randint(1, 9)}; }}"
        if pick < 0.7:
            return f"let j = 0; while j < {p}.len() {{ h = (h * 31 + ({p}[j] as int)) & 0xffffff; j += 1; }}"
        if pick < 0.8:
            return f"if {self.test(p)} {{ h += total({p}); }}"
        if pick < 0.86:
            return f"if k > 100 {{ return {p}[{self.number(p)}] as int; }}"
        if pick < 0.9:
            return f"kept.push({p});"
        return f"if {p}.len() > 2 {{ h += {p}[{p}.len() - 1] as int; }}"

    def steps(self, depth):
        r = self.r
        out, here = [], list(self.names)
        for _ in range(r.randint(2, 4)):
            pick = r.random()
            if pick < 0.45:
                p = self.new()
                out.append(f"let {p} = {self.cut(r.choice(self.names))};")
                self.names.append(p)
                out.append(self.read(p))
            elif pick < 0.55 and len(self.names) > 1:
                p = r.choice(self.names[1:])
                out.append(f"if {self.test(p)} {{ {p} = {self.cut(r.choice(self.names))}; }}")
            elif pick < 0.65:
                p, o = self.new(), self.new()
                of = r.choice(self.names)
                out.append(f"let {o} = piece({of}, {self.number(of)}, {self.number(of)});")
                if r.random() < 0.3:
                    out.append(f"if {self.test(of)} {{ {o} = {r.choice(['Option::None', 'Option::Some(t)', f'Option::Some({self.cut(of)})'])}; }}")
                if r.random() < 0.5:
                    out.append(f"let {p} = {o}.unwrap_or({r.choice(['t', of, chr(34) * 2])});")
                    self.names.append(p)
                    out.append(self.read(p))
                else:
                    out.append(f"if let Option::Some({p}) = {o} {{ {self.read(p)} }}")
            elif pick < 0.8 and depth > 0:
                inner = "\n        ".join(self.steps(depth - 1))
                out.append(f"while i < {r.choice(['4', '6', 's.len()'])} {{\n        {inner}\n        i += {r.choice([1, 1, 2])};\n    }}\n    i = 0;")
            else:
                out.append(self.read(r.choice(self.names)))
        self.names = here
        return out

    def text(self):
        body = "\n    ".join(self.steps(1))
        return f"""fn read{self.k}(string s, string t, int k) -> int {{
    let h = 7;
    let i = 0;
    let kept: Vec<string> = [];
    {body}
    for x in kept {{
        h = h * 5 + x.len();
    }}
    return h;
}}
"""


HEAD = """use io::sync::println;
use string::{format, slice_bytes};

fn cut(string s, int a, int e) -> string {
    return match slice_bytes(s, a, e) {
        Result::Ok(x) => x,
        Result::Err(_) => "",
    };
}

fn piece(string s, int a, int e) -> Option<string> {
    if a > e {
        return Option::None;
    }
    return match slice_bytes(s, a, e) {
        Result::Ok(x) => Option::Some(x),
        Result::Err(_) => Option::Some(""),
    };
}

fn total(string s) -> int {
    let n = 0;
    let i = 0;
    while i < s.len() {
        n += s[i] as int;
        i += 1;
    }
    return n;
}

"""


def program(r):
    readers = [Reader(r, k) for k in range(5)]
    calls = []
    for reader in readers:
        for _ in range(4):
            s, t = ("".join(r.choice(["a", "b", "c", "ab", "é", "日", " ", "0"]) for _ in range(r.randint(0, 9))) for _ in "st")
            # One made while the program runs, too.
            made = f'format("{s}%i", {r.randint(0, 99)})' if r.random() < 0.6 else f'"{s}"'
            calls.append(f'    let _ = println(format("{reader.k} %i", read{reader.k}({made}, "{t}", {r.randint(0, 5)})));')
    # The last may stop the program.
    calls.append(f'    let _ = println(format("%i", read{r.randint(0, 4)}(format("abc%i", 12), "ab", 101)));')
    return HEAD + "\n".join(reader.text() for reader in readers) + "\nfn main() {\n" + "\n".join(calls) + "\n}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for n in range(args.seed, args.seed + args.count):
        (args.folder / f"cuts{n}.coil").write_text(program(random.Random(n)))


if __name__ == "__main__":
    main()

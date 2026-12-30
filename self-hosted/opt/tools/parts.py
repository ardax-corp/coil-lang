#!/usr/bin/env python3
"""Write random programs that write to parts of parts of objects, some of which
have a second owner or a second name (`mut`), for the compare.py of `self-hosted/link` to run with
`--opt`, or the one here.

    python3 tools/parts.py FOLDER --count 100 --seed 1
    python3 ../link/tools/compare.py FOLDER --opt
"""

import argparse
import random
from pathlib import Path

HEAD = """use io::sync::println;
use string::format;

class Leaf {
    pub n: int,
    pub list: Vec<int>,
}

class Mid {
    pub leaf: Leaf,
    pub leaves: Vec<Leaf>,
    pub rows: Vec<Vec<int>>,
}

class Top {
    pub mid: Mid,
    pub mids: Vec<Mid>,
}

fn leaf(int n) -> Leaf {
    return new Leaf(n, [n, n + 1, n + 2]);
}

fn mid(int n) -> Mid {
    return new Mid(leaf(n), [leaf(n + 1), leaf(n + 2)], [[n], [n, 2, 3]]);
}

fn top(int n) -> Top {
    return new Top(mid(n), [mid(n + 3), mid(n + 5)]);
}

fn same_list(Vec<int> l) -> Vec<int> {
    return l;
}

fn same_leaf(Leaf l) -> Leaf {
    return l;
}

fn same_mid(Mid m) -> Mid {
    return m;
}

fn of_list(Vec<int> l) -> int {
    let h = 7;
    for x in l {
        h = (h * 31 + x) & 0xffffff;
    }
    return h;
}

fn of_leaf(Leaf l) -> int {
    return (of_list(l.list) * 5 + l.n) & 0xffffff;
}

fn of_mid(Mid m) -> int {
    let h = of_leaf(m.leaf);
    for l in m.leaves {
        h = (h * 3 + of_leaf(l)) & 0xffffff;
    }
    for r in m.rows {
        h = (h * 3 + of_list(r)) & 0xffffff;
    }
    return h;
}

fn of_top(Top t) -> int {
    let h = of_mid(t.mid);
    for m in t.mids {
        h = (h * 3 + of_mid(m)) & 0xffffff;
    }
    return h;
}

"""


class Writer:
    """A function that changes `t`, `u` and names of their parts."""

    def __init__(self, r, k):
        self.r, self.k, self.names, self.fresh = r, k, [("t", "Top"), ("u", "Top")], 0

    def index(self, n):
        return self.r.choice(["0", "1", "i & 1", "1 - (i & 1)"] + (["i % 5"] if self.r.random() < 0.08 else [])) if n > 1 else "0"

    def place(self, kind):
        """A place of type `kind`."""
        r = self.r
        own = [n for n, k in self.names if k == kind]
        if own and (kind == "Top" or r.random() < 0.3):
            return r.choice(own)
        if kind == "Mid":
            return r.choice([f"{self.place('Top')}.mid", f"{self.place('Top')}.mids[{self.index(2)}]"])
        if kind == "Leaf":
            return r.choice([f"{self.place('Mid')}.leaf", f"{self.place('Mid')}.leaves[{self.index(2)}]"])
        return r.choice([f"{self.place('Leaf')}.list", f"{self.place('Mid')}.rows[{self.index(2)}]"])

    def value(self, kind):
        r = self.r
        if r.random() < 0.6:
            return self.place(kind)
        return {"Top": "top(i)", "Mid": "mid(i)", "Leaf": "leaf(i)", "List": "[i, 2]"}[kind]

    def step(self, deep):
        r = self.r
        pick = r.random()
        if pick < 0.2:
            return f"{self.place('Leaf')}.n {r.choice(['=', '+='])} {r.choice(['i', 'h & 15', '3'])};"
        if pick < 0.4:
            return f"{self.place('List')}[0] {r.choice(['=', '+='])} {r.choice(['i', 'h & 15', '3'])};"
        if pick < 0.5:
            return f"{self.place('List')}.push({r.choice(['i', 'h & 7'])});"
        if pick < 0.62:
            kind = r.choice(["Mid", "Leaf", "List", "Top"])
            # What is written before a parameter is bound anew is not the same in
            # each engine of the Rust compiler.
            at = "u" if kind == "Top" else self.place(kind)
            return f"{at} = {self.value(kind)};"
        if pick < 0.7 and deep == 0:
            kind = r.choice(["Mid", "Leaf", "List"])
            self.fresh += 1
            at = self.place(kind)
            self.names.append((f"p{self.fresh}", kind))
            by = r.random()
            if by < 0.25:
                return f"let p{self.fresh} = mut {at};"
            if by < 0.5:
                return f"let p{self.fresh} = same_{kind.lower()}({at});"
            return f"let p{self.fresh} = {at};"
        if pick < 0.8 and deep < 2:
            place = self.place("List")
            return f"for j in 0..{place}.len() {{ {place}[j] = {place}[j] * 2 + 1; {self.step(2)} {place}[0] &= 0xffff; }}"
        if pick < 0.85 and deep < 2:
            return f"if h & {r.choice([1, 2, 4])} == 0 {{ {self.step(2)} }}"
        kind, read = r.choice([("Top", "of_top"), ("Mid", "of_mid"), ("Leaf", "of_leaf"), ("List", "of_list")])
        return f"h = (h * 5 + {read}({self.place(kind)})) & 0xffffff;"

    def text(self):
        r = self.r
        steps = [self.step(0) for _ in range(r.randint(3, 9))]
        ends = "".join(f"        h = (h * 5 + {dict(Mid='of_mid', Leaf='of_leaf', List='of_list')[k]}({n})) & 0xffffff;\n" for n, k in self.names[2:])
        body = "".join(f"        {s}\n" for s in steps)
        return f"""fn change{self.k}(Top t, int turns) -> int {{
    let u = {r.choice(['t', 'top(9)'])};
    let h = 1;
    for i in 0..turns {{
{body}{ends}    }}
    return (h * 7 + of_top(t) * 3 + of_top(u)) & 0xffffff;
}}
"""


def program(r):
    count = r.randint(1, 3)
    parts = [Writer(r, k).text() for k in range(count)]
    lines = "    let t = top(1);\n"
    for turns in (1, 4):
        for k in range(count):
            lines += f'    let _ = println(format("%i %i", change{k}(t, {turns}), of_top(t)));\n'
    return HEAD + "\n".join(parts) + "\nfn main() {\n" + lines + "}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for n in range(args.seed, args.seed + args.count):
        (args.folder / f"parts{n}.coil").write_text(program(random.Random(n)))


if __name__ == "__main__":
    main()

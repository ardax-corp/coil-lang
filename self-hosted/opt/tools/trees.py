#!/usr/bin/env python3
"""Write random programs that build trees and arrays of objects, read them and
sometimes keep a part, for the compare.py of `self-hosted/link` to run with
`--opt`. Some panic in a task, half way through a tree.

    python3 tools/trees.py FOLDER --count 100 --seed 1
    python3 ../link/tools/compare.py FOLDER --opt
"""

import argparse
import random
from pathlib import Path

HEAD = """use io::sync::println;
use string::format;

enum Tree {
    None,
    Leaf(int),
    Named(string),
    Node(Tree, Tree),
}

class Cell {
    pub id: int,
    pub name: string,
    pub tree: Tree,
    pub next: Option<Cell>,
}

fn sum(Tree t) -> int {
    return match t {
        Tree::None => 1,
        Tree::Leaf(v) => v,
        Tree::Named(s) => s.len(),
        Tree::Node(l, r) => sum(l) + 2 * sum(r),
    };
}

// A part of its argument.
fn pick(Tree t, int n) -> Tree {
    return match t {
        Tree::Node(l, r) => if n == 0 {
            t
        } else if n & 1 == 0 {
            pick(l, n - 1)
        } else {
            pick(r, n - 1)
        },
        default => t,
    };
}

fn mirror(Tree t) -> Tree {
    return match t {
        Tree::Node(l, r) => Tree::Node(mirror(r), mirror(l)),
        default => t,
    };
}

fn chain(Cell c) -> int {
    let n = 0;
    let at = Option::Some(c);
    while let Option::Some(x) = at {
        n = n * 3 + x.id + x.name.len() + sum(x.tree);
        n = n & 0xffffff;
        at = x.next;
    }
    return n;
}

fn total(Vec<Cell> cells) -> int {
    let n = 0;
    for c in cells {
        n = (n * 5 + c.id + sum(c.tree)) & 0xffffff;
    }
    return n;
}

"""


def leaf(r):
    return r.choice(["Tree::None", "Tree::Leaf(n)", "Tree::Leaf(k * 7)", 'Tree::Named("abc")', 'Tree::Named(format("%i", k))', "given"])


def builder(r, k):
    """A function that makes a tree of depth `n`; it may take in `given`."""
    calls = [f"build{k}(n - 1, k + {r.randint(0, 2)}, given)" for _ in range(2)]
    if k and r.random() < 0.4:
        calls[r.randint(0, 1)] = f"build{r.randint(0, k - 1)}(n - 1, k, given)"
    if r.random() < 0.2:
        calls[0] = leaf(r)
    if r.random() < 0.2:
        calls[1] = f"mirror({calls[1]})"
    if r.random() < 0.2:
        calls[1] = f"pick({calls[1]}, {r.randint(0, 2)})"
    extra = ""
    if r.random() < 0.3:
        extra = f"    let t = {calls[0]};\n    if sum(t) & 1 == {r.randint(0, 1)} {{\n        return {r.choice(['t', 'given', 'Tree::Node(t, t)', leaf(r)])};\n    }}\n"
        calls[0] = "t"
    return f"""fn build{k}(int n, int k, Tree given) -> Tree {{
    if n <= 0 {{
        return {leaf(r)};
    }}
{extra}    return Tree::Node({calls[0]}, {calls[1]});
}}
"""


def cells(r, k, trees):
    """A function that fills an array, or links its cells."""
    tree = lambda: r.choice([leaf(r), f"build{r.randint(0, trees - 1)}(i % 4, i, given)"])
    lines = []
    if r.random() < 0.5:
        lines.append(f"if i % {r.randint(2, 4)} == 1 {{ out[i / 2] = new Cell(k, \"new\", {tree()}, Option::None); }}")
    if r.random() < 0.3:
        lines.append(f"if i == {r.randint(1, 9)} {{ out.pop(); }}")
    if r.random() < 0.3:
        lines.append(f"if i % 3 == 2 {{ out[0].tree = {tree()}; }}")
    if r.random() < 0.3:
        lines.append(f"if i == 12 {{ last = Option::None; }}")
    body = "\n        ".join(lines)
    name = r.choice(['"x"', 'format("c%i", i)'])
    return f"""fn cells{k}(int n, int k, Tree given) -> Vec<Cell> {{
    let out: Vec<Cell> = [];
    let last: Option<Cell> = Option::None;
    let i = 0;
    while i < n {{
        let c = new Cell(i * k, {name}, {tree()}, {r.choice(['last', 'Option::None'])});
        out.push(c);
        last = Option::Some(c);
        {body}
        i += 1;
    }}
    return out;
}}
"""


def turn(r, trees, arrays):
    out = []
    for _ in range(r.randint(1, 3)):
        given = r.choice(["Tree::Leaf(i)", "kept", "Tree::None"])
        if r.random() < 0.6:
            out.append(f"let t = build{r.randint(0, trees - 1)}({r.randint(0, 5)}, i, {given});")
            out.append("n += sum(t);")
            for _ in range(r.randint(0, 2)):
                out.append(r.choice([
                    "n += sum(mirror(t));", f"kept = pick(t, {r.randint(0, 3)});", "all.push(t);", f"n += sum(pick(t, {r.randint(0, 3)}));",
                    f"if i == {r.randint(0, 4)} {{ kept = t; }}", "if n > 500000 { return n; }", f"if i == {r.randint(0, 6)} {{ break; }}",
                    "let m = mirror(t); n += sum(m); n += sum(t);", "n += chain(new Cell(i, \"\", t, Option::None));",
                    f"for j in 0..{r.randint(1, 3)} {{ n += sum(mirror(t)) + j; }}", f"t = Tree::Node(t, build{r.randint(0, trees - 1)}(2, i, t)); n += sum(t);",
                ]))
        else:
            out.append(f"let c = cells{r.randint(0, arrays - 1)}({r.choice([1, 5, 40])}, i, {given});")
            out.append("n += total(c);")
            for _ in range(r.randint(0, 2)):
                out.append(r.choice([
                    "n += chain(c[c.len() - 1]);", "kept = c[0].tree;", "all.push(c[0].tree);", "if i == 3 { cell = Option::Some(c[c.len() - 1]); }",
                    "for x in c { n += x.name.len(); }", "n += c.len();", "c.push(c[0]); n += total(c);", f"n += c[{r.choice([0, 0, 0, 90])}].id;",
                ]))
        out.append("n = n & 0xffffff;")
    return "\n        ".join(out)


def tasks(r, runs):
    """What runs each of the functions in a task, where one leaf is a panic."""
    head = HEAD.replace("Tree::Leaf(v) => v,", f'Tree::Leaf(v) => if v == {r.choice([1, 2, 5, 14, 21, 35])} {{\n            panic "boom"\n        }} else {{\n            v\n        }},', 1)
    head = head.replace("use string::format;", "use string::format;\nuse task::{scope, Scope, TaskError};")
    head += """fn shown(int n) -> int {
    let _ = println(format("%i", n));
    return 0;
}

"""
    lines = "".join(f"""        let r = scope(fn (Scope s) use (i) {{
            s.spawn(fn () use (i) => shown(run{k}(i)));
            0
        }});
        let _ = println(match r {{
            Result::Err(TaskError::Panicked(m)) => m,
            default => "ended",
        }});
""" for k in range(runs))
    return head, "    for i in 1..6 {\n" + lines + "    }\n"


def program(r):
    trees, arrays = r.randint(1, 3), r.randint(1, 2)
    parts = [builder(r, k) for k in range(trees)] + [cells(r, k, trees) for k in range(arrays)]
    runs = r.randint(1, 3)
    for k in range(runs):
        parts.append(f"""fn run{k}(int turns) -> int {{
    let n = 0;
    let kept = Tree::None;
    let all: Vec<Tree> = [];
    let cell: Option<Cell> = Option::None;
    for i in 0..turns {{
        {turn(r, trees, arrays)}
    }}
    for t in all {{
        n += sum(t);
    }}
    if let Option::Some(c) = cell {{
        n += chain(c);
    }}
    return n + sum(kept);
}}
""")
    lines = "".join(f'    let _ = println(format("%i", run{k}({n})));\n' for n in (1, 7) for k in range(runs))
    head = HEAD
    if r.random() < 0.3:
        head, lines = tasks(r, runs)
    return head + "\n".join(parts) + "\nfn main() {\n" + lines + "}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--count", type=int, default=100)
    ap.add_argument("--seed", type=int, default=1)
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for n in range(args.seed, args.seed + args.count):
        (args.folder / f"trees{n}.coil").write_text(program(random.Random(n)))


if __name__ == "__main__":
    main()

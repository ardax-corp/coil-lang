#!/usr/bin/env python3
"""Measure the compiler in Coil against the one in Rust on the same programs.

Makes programs of N units, compiles them with both from source to MIR in one
process at `-O 0`, and prints the best of `--runs` in milliseconds. Units are
three functions of loops, branches, calls and arithmetic, or with `--objects` a
class with methods, an enum and functions of strings, `Vec`s and matches.

`--cost` also compiles each once in a process of its own and prints the peak
resident memory in MiB and, under callgrind, the instructions in millions.

The Rust compiler does more: it also compiles the runtime and the prelude,
which is what its empty program costs, and checks what this compiler leaves
out. Its column `less empty` has that cost taken off.

Needs `cargo build --release -p coil` and `cargo build --release -p compiler
--example compile_time`.
"""

import argparse
import os
import re
import subprocess
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
RELEASE = REPO / "target/release"

UNIT = """
// Unit @I@.
fn g@I@(int a, int b) -> int {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    return a;
}

fn h@I@(int a, int b) -> int {
    let sum = @I@;
    for i in 0..a {
        if i % @M@ == 0 && i > b {
            continue;
        }
        sum += (i ^ b) * 3 + g@I@(i + 1, b + 1);
        if sum > 1000000 {
            sum = sum % 1000003;
        } else if sum < 0 {
            break;
        }
    }
    return sum + @P@;
}

fn k@I@(float x, bool on) -> float {
    let y = x * 1.5 + @I@.25;
    let n = 0;
    while y > 1.0 && n < 50 {
        y = if on { y / 2.0 } else { y - 1.0 };
        n++;
    }
    return y + (n as float);
}
"""


OBJECTS = """
class Item@I@ { pub name: string, pub price: int, pub tags: Vec<string>, }
enum Event@I@ { Add(Item@I@), Drop(string), Scale { by: int, from: int }, Stop }

impl Item@I@ {
    pub static fn of(string name, int price) -> Item@I@ { return new Item@I@(name, price, []); }
    pub fn tag(string s) { self.tags.push(s + self.price.show()); }
    pub fn text() -> string {
        let out = self.name + ":" + self.price.show();
        for t in self.tags {
            out = out + "," + t;
        }
        return out;
    }
}

fn find@I@(Vec<Item@I@> items, string name) -> Option<int> {
    let i = 0;
    while i < items.len() {
        if items[i].name == name {
            return Option::Some(i);
        }
        i += 1;
    }
    return Option::None;
}

fn apply@I@(Vec<Item@I@> items, Event@I@ e) -> int {
    return match e {
        Event@I@::Add(x) => {
            items.push(x);
            items.len()
        },
        Event@I@::Drop(name) => match find@I@(items, name) {
            Option::Some(at) => {
                let _ = items.remove(at);
                at
            },
            Option::None => -1,
        },
        Event@I@::Scale { by, from } => {
            let i = from;
            while i < items.len() {
                items[i].price *= by;
                items[i].tag("x");
                i += 1;
            }
            i - from
        },
        Event@I@::Stop => 0,
    };
}

fn play@I@(int n) -> string {
    let items: Vec<Item@I@> = [];
    let sum = 0;
    for i in 0..n {
        let e = if i % 3 == 0 {
            Event@I@::Scale { by: i + 1, from: i / 2 }
        } else if i % 5 == 4 {
            Event@I@::Drop("i" + (i - 1).show())
        } else {
            Event@I@::Add(Item@I@::of("i" + i.show(), i * @M@))
        };
        sum += apply@I@(items, e);
    }
    let out = sum.show();
    for x in items {
        out = out + " " + x.text();
    }
    return out;
}
"""


def program(units, objects=False):
    if objects:
        out = "".join(OBJECTS.replace("@I@", str(i)).replace("@M@", str(i % 7 + 2)) for i in range(units))
        calls = "".join(f"    n += play{i}({i % 9}).len();\n" for i in range(units))
        return f"{out}\nfn main() {{\n    let n = 0;\n{calls}}}\n"
    out = "".join(
        UNIT.replace("@I@", str(i)).replace("@M@", str(i % 7 + 2)).replace("@P@", f"h{i - 1}(b % 7, a)" if i else "a")
        for i in range(units)
    )
    calls = "".join(f"    total += h{i}({i % 5 + 2}, {i % 3});\n    f += k{i}(total as float, total > {i});\n" for i in range(units))
    return f"{out}\nfn main() {{\n    let total = 0;\n    let f = 0.0;\n{calls}}}\n"


def cost(command):
    """Peak MiB and millions of instructions of one run of `command`."""
    child = subprocess.Popen(command, stdout=subprocess.DEVNULL)
    _, status, used = os.wait4(child.pid, 0)
    if status:
        raise SystemExit(f"{command} failed")
    out = subprocess.run(["valgrind", "--tool=callgrind", "--callgrind-out-file=/dev/null", *command], check=True, capture_output=True, text=True)
    count = re.search(r"Collected : (\d+)", out.stderr)
    return used.ru_maxrss / 1024, int(count[1]) / 1e6


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--objects", action="store_true", help="programs of classes, enums, strings and Vecs")
    ap.add_argument("--cost", action="store_true", help="memory and instructions too (needs valgrind)")
    ap.add_argument("units", nargs="*", type=int, default=[3, 30, 300, 1500])
    args = ap.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        files = []
        for n in [0, *args.units]:
            files.append(tmp / f"{n}.coil")
            files[-1].write_text(program(n, args.objects))
        subprocess.run([RELEASE / "coil", "package", "--release", "--allow-read", "--allow-env", "--root", "src", "--root", "../syntax/src",
                        "--root", "../mir/src", "--root", args.stdlib.resolve(), "tools/bench.coil", "-o", tmp / "bench"],
                       cwd=PACKAGE, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def times(tool):
            out = subprocess.run([tool, str(args.runs), *files], check=True, stdout=subprocess.PIPE, text=True).stdout
            return [[int(n) / 1e6 for n in line.split()] for line in out.splitlines()]

        tools = [tmp / "bench", RELEASE / "examples/compile_time"]
        coil, rust = map(times, tools)
        costs = [[cost([t, "0", f]) for t in tools] for f in files] if args.cost else []
    print(f"{'lines':>7} | {'Coil: parse':>11} {'check':>8} {'MIR':>8} | {'Rust: check':>11} {'MIR':>8} {'less empty':>10}")
    for n, c, r in zip([0, *args.units], coil, rust):
        lines = program(n, args.objects).count("\n")
        print(f"{lines:7} | {c[0]:11.1f} {c[1]:8.1f} {c[2]:8.1f} | {r[0]:11.1f} {r[1]:8.1f} {r[1] - rust[0][1]:10.1f}")
    if costs:
        print(f"\n{'lines':>7} | {'Coil: MiB':>10} {'M instr':>9} | {'Rust: MiB':>10} {'M instr':>9}")
    for n, (c, r) in zip([0, *args.units], costs):
        print(f"{program(n, args.objects).count(chr(10)):7} | {c[0]:10.1f} {c[1]:9.0f} | {r[0]:10.1f} {r[1]:9.0f}")


if __name__ == "__main__":
    main()

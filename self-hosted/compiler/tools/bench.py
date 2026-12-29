#!/usr/bin/env python3
"""Time the compiler in Coil against the one in Rust on the same programs.

Makes programs of N units (three functions of loops, branches, calls and
arithmetic each), compiles them with both from source to MIR in one process at
`-O 0`, and prints the best of `--runs` in milliseconds.

The Rust compiler does more: it also compiles the runtime and the prelude,
which is what its empty program costs, and checks what this compiler leaves
out. Its column `less empty` has that cost taken off.

Needs `cargo build --release -p coil` and `cargo build --release -p compiler
--example compile_time`.
"""

import argparse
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


def program(units):
    out = "".join(
        UNIT.replace("@I@", str(i)).replace("@M@", str(i % 7 + 2)).replace("@P@", f"h{i - 1}(b % 7, a)" if i else "a")
        for i in range(units)
    )
    calls = "".join(f"    total += h{i}({i % 5 + 2}, {i % 3});\n    f += k{i}(total as float, total > {i});\n" for i in range(units))
    return f"{out}\nfn main() {{\n    let total = 0;\n    let f = 0.0;\n{calls}}}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("units", nargs="*", type=int, default=[3, 30, 300, 1500])
    args = ap.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        files = []
        for n in [0, *args.units]:
            files.append(tmp / f"{n}.coil")
            files[-1].write_text(program(n))
        subprocess.run([RELEASE / "coil", "package", "--release", "--allow-read", "--allow-env", "--root", "src", "--root", "../syntax/src",
                        "--root", "../mir/src", "--root", args.stdlib.resolve(), "tools/bench.coil", "-o", tmp / "bench"],
                       cwd=PACKAGE, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        def times(tool):
            out = subprocess.run([tool, str(args.runs), *files], check=True, capture_output=True, text=True).stdout
            return [[int(n) / 1e6 for n in line.split()] for line in out.splitlines()]

        coil, rust = times(tmp / "bench"), times(RELEASE / "examples/compile_time")
    print(f"{'lines':>7} | {'Coil: parse':>11} {'check':>8} {'MIR':>8} | {'Rust: check':>11} {'MIR':>8} {'less empty':>10}")
    for n, c, r in zip([0, *args.units], coil, rust):
        lines = program(n).count("\n")
        print(f"{lines:7} | {c[0]:11.1f} {c[1]:8.1f} {c[2]:8.1f} | {r[0]:11.1f} {r[1]:8.1f} {r[1] - rust[0][1]:10.1f}")


if __name__ == "__main__":
    main()

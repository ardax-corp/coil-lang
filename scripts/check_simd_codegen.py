#!/usr/bin/env python3
"""Check packed instruction selection without executing code for a foreign CPU."""

import argparse
import re
import subprocess
import tempfile
from pathlib import Path


PROBE = """\
use simd::{add4, imul8, splat32};

fn main() {
    let a = black_box(3);
    let b = black_box(4);
    let (u, v) = splat32(a);
    let (x0, x1, x2, x3, x4, x5, x6, x7) = imul8(
        (a, b, u, v, b, u, v, a),
        (b, a, b, a, u, v, b, a),
    );
    let f = black_box(1.0);
    let (p, q, r, s) = add4((f, f, f, f), (1.0, 2.0, 3.0, 4.0));
    black_box(x0 ^ x1 ^ x2 ^ x3 ^ x4 ^ x5 ^ x6 ^ x7);
    black_box(p + q + r + s);
}
"""

# Check only the operations under test. Counts, symbols and register
# allocation may change. A stronger encoding on an older target is a bug.
FEATURES = {"vaddpd", "vpbroadcastd", "vpmullq"}
EXPECTED = {
    "x86-64": {"addpd"},
    "sandybridge": {"vaddpd"},
    "x86-64-v3": {"vaddpd", "vpbroadcastd"},
    "x86-64-v4": FEATURES,
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coil", default="target/release/coil")
    parser.add_argument("--objdump", default="objdump")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        src = Path(directory) / "probe.coil"
        src.write_text(PROBE, encoding="utf-8")
        for cpu, expected in EXPECTED.items():
            obj = src.with_suffix(f".{cpu}.o")
            subprocess.run(
                [args.coil, "package", "--fold-calls", "off",
                 "--target", "x86_64-unknown-linux-musl", "--target-cpu", cpu,
                 "--emit", "obj", src, "-o", obj],
                check=True,
            )
            assembly = subprocess.check_output([args.objdump, "-d", obj], text=True)
            ops = set(re.findall(r"\b(?:v?addpd|vpbroadcastd|vpmullq)\b", assembly))
            missing = expected - ops
            unexpected = (ops & FEATURES) - expected
            if missing or unexpected:
                raise SystemExit(f"{cpu}: missing {sorted(missing)}, unexpected {sorted(unexpected)}")
            print(cpu, *sorted(ops))


if __name__ == "__main__":
    main()

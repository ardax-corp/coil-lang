#!/usr/bin/env python3
"""Check packed instruction selection without executing code for a foreign CPU."""

import argparse
import re
import subprocess
import tempfile
from pathlib import Path


PROBE = """\
use simd::{add4, imul8, splat32};
use simd::{load_bytes, store_bytes, add_i8x16, reverse_i8x16, splat8, splat16};
use simd::{iload2, istore2, zip_low_i32x4, mul_i32x4, lt_i16x8, sum_i32x4};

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
    let bytes: Vec<byte> = Vec::new();
    let i = 0;
    while i < 17 {
        bytes.push(i as byte);
        i += 1;
    }
    let block = load_bytes(bytes, 1);
    let inc = add_i8x16(reverse_i8x16(block), splat8(a));
    store_bytes(bytes, 0, inc);
    black_box(bytes[0]);
    let words = Vec::from([a,b,u,v]);
    let prod = mul_i32x4(iload2(words,1),inc);
    let mask = lt_i16x8(splat16(b),zip_low_i32x4(prod,block));
    istore2(words,1,mask);
    black_box(sum_i32x4(iload2(words,1)));
}
"""

# Check only the operations under test. Counts, symbols and register
# allocation may change. A stronger encoding on an older target is a bug.
AVX = {"vaddpd", "vpaddb", "vpcmpgtw", "vpshufb", "vpmulld", "vpmovsxdq", "vpunpckldq"}
AVX2 = AVX | {"vpbroadcastb", "vpbroadcastw", "vpbroadcastd"}
FEATURES = AVX2 | {"vpmullq"}
EXPECTED = {
    "x86-64": {"addpd", "paddb", "pcmpgtw"},
    "sandybridge": AVX,
    "x86-64-v3": AVX2,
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
            ops = set(re.findall(r"\b[a-z][a-z0-9]+\b", assembly)) & (FEATURES | EXPECTED["x86-64"])
            # Indexed, non-stack operands distinguish vector accesses from spills.
            for scale in (1, 8):
                addr = rf"\(%r\w+,%r\w+,{scale}\)"
                for operands in (rf"{addr},%xmm", rf"%xmm\d+,{addr}"):
                    if not re.search(rf"\bv?movdqu\s+{operands}", assembly):
                        raise SystemExit(f"{cpu}: missing packed memory access {operands}")
            missing = expected - ops
            unexpected = (ops & FEATURES) - expected
            if missing or unexpected:
                raise SystemExit(f"{cpu}: missing {sorted(missing)}, unexpected {sorted(unexpected)}")
            print(cpu, *sorted(ops))


if __name__ == "__main__":
    main()

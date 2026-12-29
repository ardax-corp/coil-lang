#!/usr/bin/env python3
"""Regenerate the unrolled Coil expressions recognized by coil-native/src/packed.rs.

Run from the repository root with coil-fmt on PATH
(`spool setup` or scripts/install_coil_tools.sh). Expansion keeps the
16-element tuple out of arithmetic bodies (it would be heap allocated).
The checked-in Coil source works without Python or any SIMD runtime.
"""

import argparse
import subprocess
import tempfile
from pathlib import Path


SOURCE = Path("compiler/src/prelude/simd.coil")
START = "/// Packed 8-bit lanes."
END = "/// All bits set for each equal lane, zero otherwise.\n#[inline(never)]\nfn eq_i64x2"


def tuple_of(items):
    return "(" + ", ".join(items) + ")"


def unpack(width, i, prefix=""):
    word = prefix + ("lo" if i < 64 // width else "hi")
    shift = 64 - width - (i * width % 64)
    if shift:
        word = f"({word} << {shift})"
    return f"{word} >> {64 - width}"


def pack(width, names):
    def word(lanes):
        terms = []
        for i, lane in enumerate(lanes):
            shift = f" << {i * width}" if i else ""
            terms.append(f"(({lane} & {2**width - 1}){shift})")
        return " | ".join(terms)

    half = len(names) // 2
    return tuple_of([word(names[:half]), word(names[half:])])


def operations(width, a, b):
    for op in ("add", "sub", "mul"):
        yield op, f"Lane-wise {op} modulo 2^{width}.", [
            f"wrapping_{op}({x}, {y})" for x, y in zip(a, b)
        ]
    mask = 2 ** (width - 1) - 1
    for op, label, test in (
        ("eq", "equal", "{x} == {y}"),
        ("lt", "signed less-than", "{x} < {y}"),
        ("ult", "unsigned less-than", f"({{y}} ^ {mask}) < ({{x}} ^ {mask})"),
    ):
        yield op, f"All bits set for each {label} lane, zero otherwise.", [
            f"wrapping_sub(0, ({test.format(x=x, y=y)}) as int)" for x, y in zip(a, b)
        ]
    yield "reverse", "Reverse lane order across both words.", a[::-1]
    zipped = [lane for pair in zip(a, b) for lane in pair]
    for half, start in (("low", 0), ("high", len(a))):
        yield f"zip_{half}", f"Interleave the {half} halves, starting with a.", zipped[start:start + len(a)]
    yield "sum", "Sum sign-extended lanes, wrapping at 64 bits.", a


def generate(width):
    n = 128 // width
    ty = f"I{width}x{n}"
    lanes = tuple_of(["int"] * n)
    a = [f"a{i}" for i in range(n)]
    b = [f"b{i}" for i in range(n)]
    yield f"""/// Packed {width}-bit lanes. Lane zero occupies the low bits of the first word.
type {ty} = I64x2;

/// Truncate each lane to its low {width} bits.
#[inline(never)]
fn pack{width}({lanes} lanes) -> {ty} {{
    let {tuple_of(a)} = lanes;
    return {pack(width, a)};
}}

/// Sign extend each packed lane to int.
#[inline(never)]
fn unpack{width}({ty} value) -> {lanes} {{
    let (lo, hi) = value;
    return {tuple_of(unpack(width, i) for i in range(n))};
}}"""
    if width != 32:  # splat32 already belongs to the word-pair API
        mask = 2**width - 1
        yield f"""/// Repeat the low {width} bits in every lane.
#[inline(never)]
fn splat{width}(int value) -> {ty} {{
    let word = wrapping_mul(value & {mask}, {(2**64 - 1) // mask});
    return (word, word);
}}"""
    for op, doc, values in operations(width, a, b):
        inputs = "a" if op in ("reverse", "sum") else "ab"
        params = ", ".join(f"{ty} {x}" for x in inputs)
        ret = "int" if op == "sum" else ty
        body = [f"/// {doc}", "#[inline(never)]", f"fn {op}_i{width}x{n}({params}) -> {ret} {{"]
        indices = range(n)
        if op == "zip_low":
            indices = range(n // 2)
        elif op == "zip_high":
            indices = range(n // 2, n)
        for x in inputs:
            body.append(f"    let ({x}lo, {x}hi) = {x};")
            body.extend(f"    let {x}{i} = {unpack(width, i, x)};" for i in indices)
        if op == "sum":
            result = " + ".join(values)
        else:
            body.extend(f"    let r{i} = {v};" for i, v in enumerate(values))
            result = pack(width, [f"r{i}" for i in range(n)])
        yield "\n".join([*body, f"    return {result};", "}"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true")
    parser.add_argument("--fmt", default="coil-fmt")
    args = parser.parse_args()
    original = SOURCE.read_text()
    start = original.index(START)
    end = original.index(END, start)
    code = "\n\n".join(item for width in (8, 16, 32) for item in generate(width))
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "simd.coil"
        path.write_text(original[:start] + code + "\n\n" + original[end:])
        subprocess.run([args.fmt, path], check=True)
        formatted = path.read_text()
    if formatted != original:
        if args.check:
            raise SystemExit(f"{SOURCE} needs regeneration")
        SOURCE.write_text(formatted)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compare AOT Coil scalar and explicit SIMD with the existing coil-simd crate."""

import argparse
import json
from pathlib import Path
from statistics import median
import subprocess
import tempfile


HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
SIZES = {8: 262144, 256: 4096, 8192: 128, 262147: 4}
KERNELS = ("add", "mul", "xor", "dot")


def run(*cmd):
    subprocess.run(cmd, check=True, cwd=ROOT)


def measure(exe, samples):
    output = subprocess.check_output([exe], cwd=ROOT, text=True)
    for line in output.splitlines():
        key, n, reps, elapsed = line.split()
        n, reps, elapsed = int(n), int(reps), int(elapsed)
        factor = (4 if n == 8 else 64) if key.startswith("rust-") else 1
        if reps != factor * SIZES[n] or elapsed <= 0:
            raise ValueError(f"invalid sample: {line}")
        samples[n].setdefault(key, []).append(elapsed / (n * reps))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--coil", default="target/release/coil")
    parser.add_argument("--stdlib", default="../coil-stdlib/src")
    parser.add_argument("--json", type=Path, help="save raw ns/element samples")
    args = parser.parse_args()
    samples = {n: {} for n in SIZES}
    with tempfile.TemporaryDirectory() as work:
        path = Path(work)
        lib = path / "libcoil_simd.rlib"
        # Compile the dependency-free crate as a separate library so no
        # benchmark code or target-specific flags reach the runtime.
        run("rustc", "--edition=2024", "-O", "-Aunsafe_op_in_unsafe_fn", "--crate-type=rlib", "--crate-name=coil_simd",
            "coil-simd/src/lib.rs", "-o", lib)
        run("rustc", "--edition=2024", "-O", HERE / "kernels.rs",
            "--extern", f"coil_simd={lib}", "-o", path / "rust")
        run(args.coil, "package", "--fold-calls", "off", "--target-cpu", "native",
            "--root", args.stdlib, HERE / "kernels.coil", "-o", path / "coil")
        for order in [("coil", "rust"), ("rust", "coil"), ("coil", "rust")]:
            for exe in order:
                measure(path / exe, samples)

    if args.json:
        args.json.write_text(json.dumps(samples, indent=2) + "\n")
    print("median ns/element   scalar     SIMD     Rust   scalar/SIMD   SIMD/Rust")
    for n, data in samples.items():
        extra = "wide-chain" if n == 8 else "alloc-add"
        for key in (("chain",) if n == 8 else KERNELS):
            times = [data[f"{impl}-{key}"] for impl in ("scalar", "simd", "rust")]
            if any(len(values) != 27 for values in times) or len(data[extra]) != 27:
                raise ValueError(f"incomplete samples for {key} at {n}")
            scalar, simd, rust = map(median, times)
            print(f"{n:7} {key:8} {scalar:8.3f} {simd:8.3f} {rust:8.3f}"
                  f" {scalar / simd:12.2f} {simd / rust:11.2f}")
        label = "simd::add8 chain" if n == 8 else "allocating simd::add"
        print(f"{n:7} {label} {median(data[extra]):8.3f}")


if __name__ == "__main__":
    main()

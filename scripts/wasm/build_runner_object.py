#!/usr/bin/env python3
"""Build the wasm runner as an object lld can link C libraries into (#3515).

    scripts/wasm/build_runner_object.py [--triple TRIPLE] [--out DIR] [--lld LLD]

`coil package --target wasm32-wasip1` puts a program into `coil-embed.wasm`,
a finished module. A program that links C (`--link-static`) needs the runner
linked again with those libraries, so beside the module this writes, into
DIR (default target/wasm32-wasip1/release):

    coil-embed.o      the runner's Rust code (coil-embed, its crates and the
                      standard library) as one relocatable object: `lld
                      -flavor wasm -r` over what rustc links the module from
    crt1-command.o    wasi-libc's start file and C library, from the Rust
    libc.a            toolchain's self-contained wasm32-wasip1 set
    libcompiler_builtins.a
                      the toolchain's compiler_builtins (what the C library
                      and the runner call for 128-bit arithmetic and the like)

coil links them with lld in the order crt1-command.o, coil-embed.o, the
program's libraries, libc.a, libcompiler_builtins.a (docs/internals/wasm.md,
"Linking C").

With `--triple wasm32-unknown-emscripten` (emsdk on PATH) it writes
coil-embed.o and libcompiler_builtins.a, and emcc-flags.txt, the flags
rustc gave emcc (one a line): coil links the runner again with emcc, which
brings Emscripten's own C library (docs/internals/wasm.md, "Emscripten"). Builds coil-embed for wasm32-wasip1 in release first
(`-C save-temps` keeps the objects rustc links). The lld is `--lld`, else `COIL_LLD`, else the Rust
toolchain's rust-lld; it must be at least as new as the toolchain's (a
newer wasi-libc needs symbols an older lld does not define).
"""

from __future__ import annotations

import argparse
import os
import shlex
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WASI = "wasm32-wasip1"
EMSCRIPTEN = "wasm32-unknown-emscripten"


def sysroot() -> Path:
    out = subprocess.run(["rustc", "--print", "sysroot"], check=True, capture_output=True, text=True).stdout
    return Path(out.strip())


def default_lld(root: Path) -> str:
    if os.environ.get("COIL_LLD"):
        return os.environ["COIL_LLD"]
    host = subprocess.run(["rustc", "-vV"], check=True, capture_output=True, text=True).stdout
    triple = next(l.split(": ", 1)[1] for l in host.splitlines() if l.startswith("host: "))
    exe = ".exe" if os.name == "nt" else ""
    return str(root / "lib" / "rustlib" / triple / "bin" / f"rust-lld{exe}")


def link_line(triple: str) -> list[str]:
    """What rustc runs to link coil-embed.wasm, split into arguments."""
    # Touch the binary's root so cargo runs rustc (and prints the line) even
    # when nothing changed.
    (ROOT / "coil-embed" / "src" / "main.rs").touch()
    cmd = [
        "cargo", "rustc", "--release", "--target", triple, "-p", "coil-embed", "--bin", "coil-embed", "--",
        "-C", "save-temps", "--print", "link-args",
    ]
    out = subprocess.run(cmd, cwd=ROOT, check=True, capture_output=True, text=True).stdout
    for line in out.splitlines():
        if "rust-lld" in line or "wasm-ld" in line or '"emcc"' in line:
            args = shlex.split(line)
            # Emscripten's line starts with the environment rustc sets.
            return args[args.index("emcc"):] if "emcc" in args else args
    sys.exit("error: no link line in rustc's output:\n" + out)


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--triple", default=WASI, choices=[WASI, EMSCRIPTEN])
    ap.add_argument("--out", type=Path)
    ap.add_argument("--lld")
    a = ap.parse_args()
    out = a.out or ROOT / "target" / a.triple / "release"
    root = sysroot()
    lld = a.lld or default_lld(root)
    self_contained = root / "lib" / "rustlib" / a.triple / "lib" / "self-contained"

    args = link_line(a.triple)
    inputs = [p for p in args if p.endswith((".o", ".rlib")) and not p.endswith("crt1-command.o")]
    builtins = [p for p in inputs if Path(p).name.startswith("libcompiler_builtins-")]
    if len(builtins) != 1:
        sys.exit("error: rustc's link line names no single compiler_builtins")
    inputs.remove(builtins[0])
    if not any(p.endswith(".o") for p in inputs):
        sys.exit("error: rustc's link line names no object of coil-embed")
    missing = [p for p in inputs if not Path(p).is_file()]
    if missing:
        sys.exit("error: rustc removed what it linked (no -C save-temps?): " + ", ".join(missing))

    out.mkdir(parents=True, exist_ok=True)
    obj = out / "coil-embed.o"
    subprocess.run([lld, "-flavor", "wasm", "-r", "-o", str(obj), *inputs], check=True)
    shutil.copy2(builtins[0], out / "libcompiler_builtins.a")
    if a.triple == EMSCRIPTEN:
        (out / "emcc-flags.txt").write_text("\n".join(emcc_flags(args)) + "\n")
        print(f"wrote {obj} ({obj.stat().st_size} bytes), libcompiler_builtins.a and emcc-flags.txt to {out}")
        return
    for name in ("crt1-command.o", "libc.a"):
        shutil.copy2(self_contained / name, out / name)
    print(f"wrote {obj} ({obj.stat().st_size} bytes), crt1-command.o, libc.a and libcompiler_builtins.a to {out}")


def emcc_flags(args: list[str]) -> list[str]:
    """rustc's emcc flags without its inputs, output and search paths."""
    flags = []
    it = iter(args[1:])
    for x in it:
        if x in ("-o", "-L"):
            next(it)
        elif x == "-s":
            flags.append("-s" + next(it))
        elif x.endswith((".o", ".rlib")) or x.startswith(("-B", "-L")):
            continue
        else:
            flags.append(x)
    return flags


if __name__ == "__main__":
    main()

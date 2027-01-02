#!/usr/bin/env python3
"""Make what LLVM's linker alone adds a program for a web page to: NAME.a and NAME-link.txt in
the folder OUT, where emcc has just linked NAME.o. For scripts/wasm/build_web_base.sh.

    web_archive.py OUT NAME < what `emcc -v -Wl,--trace` says

The archive has NAME.o and the members of Emscripten's libraries that were linked with it. What
emcc does after the linker makes a module smaller and faster to load, and a module works without.
"""
import re
import shlex
import subprocess
import sys
import tempfile
from pathlib import Path


def exports(module):
    """The names of the functions and globals that a module of WebAssembly exports."""
    data, at, out = module.read_bytes(), 8, []

    def number():
        nonlocal at
        value = shift = 0
        while True:
            byte = data[at]
            at += 1
            value |= (byte & 127) << shift
            shift += 7
            if byte < 128:
                return value

    while at < len(data):
        kind = data[at]
        at += 1
        size = number()
        end = at + size
        if kind == 7:
            for _ in range(number()):
                size = number()
                name = data[at:at + size].decode()
                at += size
                # 1 and 2 are the table and the memory.
                if data[at] in (0, 3):
                    out.append(name)
                at += 1
                number()
        at = end
    return out


def main():
    out, name = Path(sys.argv[1]), sys.argv[2]
    told = sys.stdin.read().splitlines()
    line = next(shlex.split(text) for text in told if re.match(r'\s*"?[^ ]*wasm-ld(\.exe)?"? ', text))
    flags, k = [], 1
    while k < len(line):
        word = line[k]
        if word in ("-o", "-mllvm"):
            k += 1
        elif word == "-z":
            flags += [word, line[k + 1]]
            k += 1
        # A program may have more data than there is memory at first: the linker makes it fit.
        elif word.startswith("-") and not re.match(r"-[lL]|-t$|--trace|--export(-if-defined)?=|--initial-memory=", word):
            flags.append(word)
        k += 1
    # What the script of Emscripten calls. The linker of an older LLVM does not know all its own symbols.
    flags += [f"--export-if-defined={symbol}" for symbol in exports(out / f"{name}.wasm") if not symbol.startswith("coil_")]
    flags += ["--allow-undefined", "--gc-sections", "-O2", "--strip-all"]
    (out / f"{name}-link.txt").write_text("".join(f"{flag}\n" for flag in dict.fromkeys(flags)))

    ar = Path(line[0]).with_name("llvm-ar")
    archive = out / f"{name}.a"
    archive.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory() as work:
        for k, text in enumerate(told):
            member = re.fullmatch(r"(.+\.a)\((.+)\)", text)
            if member:
                own = Path(work) / str(k)
                own.mkdir()
                subprocess.run([ar, "x", member[1], member[2]], cwd=own, check=True)
                subprocess.run([ar, "qcS", archive, own / member[2]], check=True)
            elif text.endswith(".o") and Path(text).is_file():
                subprocess.run([ar, "qcS", archive, text], check=True)
    subprocess.run([ar, "s", archive], check=True)


main()

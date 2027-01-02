#!/usr/bin/env python3
"""Compare the errors of the compiler in Coil with those of the one in Rust.

Gives every file of the `compile_fail` folders, or those named, to both and compares the code,
message, position, help and label of each error:

- `same`; `label`, `help` and `place`: only that differs.
- `parser`: both refuse the text on the same line, in other words.
- `first`: the one in Coil reports the first ones and not what follows from them.
- `left`: it reports none, or fewer, and leaves something out, which says nothing against it.
- `none`, `other`: the kinds to look at, printed with both sides.
- `known`: differs on purpose, `errors_known.txt` says why.

With `--warnings` it compares the warnings in the files themselves instead, which are to
be named: `less` where something was left out, `other` else.

Needs `cargo build --release -p coil`.
"""

import argparse
import collections
import concurrent.futures
import hashlib
import re
import subprocess
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
COIL = REPO / "target/release/coil"
EXAMPLES = REPO / "examples/src"


def plain(text):
    return re.sub(r"\s+", " ", text).strip()


def told(text, word, own=None):
    """The errors or warnings in `text`, those about the file `own` if given: code, message, place, help, labels."""
    out = []
    for part in re.split(r"^(?=Error: |Warning: )", text, flags=re.M):
        m = re.match(word + r": (?:\[(E\d+)\] )?(.*)\n.*?\[ (.*?):(\d+:\d+)", part)
        if m and (own is None or m[3] == str(own)):
            help = " ".join(x.strip(" │") for x in re.findall(r"(?:Help|Note)[^:]*: ?(.*(?:\n +│ +.*)*)", part))
            out.append((m[1], m[2], m[4], plain(help), plain(" | ".join(sorted(re.findall(r"[╰├]─+ (.*)", part))))))
        elif part.startswith(word) and not m:
            out.append(("?", part.split("\n")[0], "", "", ""))
    return out


def kind_of(want, got, left):
    line = lambda x: x[2].split(":")[0]
    if sorted(want) == sorted(got):
        # Those of other modules may come in another place.
        return "same"
    if [x[:3] for x in want] == [x[:3] for x in got]:
        return "label" if [x[3] for x in want] == [x[3] for x in got] else "help"
    if [x[:2] for x in want] == [x[:2] for x in got]:
        return "place"
    if want and got and want[0][0] == got[0][0] == "E0001" and line(want[0]) == line(got[0]):
        return "parser"
    if got and [x[:3] for x in got] == [x[:3] for x in want][: len(got)]:
        return "first"
    if left and all(x[:3] in [y[:3] for y in want] for x in got):
        return "left"
    return "other" if got else "none"


def warned(want, got, left):
    if sorted(want) == sorted(got):
        return "same"
    if sorted(x[:3] for x in want) == sorted(x[:3] for x in got):
        return "label"
    return "less" if left and all(x in want for x in got) else "other"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("files", nargs="*", type=Path)
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--root", type=Path, action="append", default=[], help="another folder of modules")
    ap.add_argument("--warnings", action="store_true", help="compare the warnings")
    ap.add_argument("--all", action="store_true", help="print every file that differs")
    ap.add_argument("--compiler", type=Path, help="tools/compile.coil as a .ccoil, instead of compiling it")
    ap.add_argument("--cache", type=Path, help="a folder for what the Rust compiler says, read again next time")
    args = ap.parse_args()
    stdlib = args.stdlib.resolve()
    roots = [str(x) for r in (stdlib, EXAMPLES, *(r.resolve() for r in args.root)) for x in ("--root", r)]
    files = [f.resolve() for x in args.files for f in (sorted(x.rglob("*.coil")) if x.is_dir() else [x])]
    files = files or sorted(f for d in ("tests", "examples") for f in (REPO / d).rglob("*.coil") if "compile_fail" in f.parts)
    word = "Warning" if args.warnings else "Error"
    known = {}
    for line in (PACKAGE / "tools/errors_known.txt").read_text().splitlines():
        if line and not line.startswith("#"):
            name, _, why = line.partition(": ")
            known[name] = why

    def name_of(f):
        return str(f.relative_to(REPO.resolve())) if f.is_relative_to(REPO.resolve()) else str(f).partition("/coil-lang/")[2] or str(f)

    # A program that may not do what it does has no warnings.
    grants = ["-A", "--allow-libc", "--allow-memory", "--allow-ffi-exec"] if args.warnings else []

    def flags(f):
        """What a test's `// @flags` line lets it do, and nothing else, as `coil test` has it."""
        lines = re.findall(r"^// @flags (.*)$", f.read_text(errors="replace"), re.M)
        return grants + [x for line in lines for x in line.split()]

    def rust(f):
        kept = args.cache and args.cache / hashlib.sha256(str((f, roots, flags(f))).encode() + f.read_bytes()).hexdigest()
        if kept and kept.exists():
            text = kept.read_text()
        else:
            # No function has the name: only the errors are printed.
            done = subprocess.run([COIL, "dissect", "--tests", *flags(f), *roots, "--root", f.parent, "--fn", "no such function", f],
                                  capture_output=True, text=True, cwd=REPO)
            text = done.stdout + done.stderr
            if kept:
                args.cache.mkdir(parents=True, exist_ok=True)
                kept.write_text(text)
        return told(text, word, f if args.warnings else None)

    counts = collections.Counter()
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(3) as pool:
        tmp = Path(tmp)
        compiler = args.compiler
        if not compiler:
            compiler = tmp / "compile.ccoil"
            own = [x for r in ("src", "../syntax/src", "../mir/src") for x in ("--root", PACKAGE / r)]
            subprocess.run([COIL, "compile", "-A", *own, "--root", stdlib, PACKAGE / "tools/compile.coil", "-o", compiler], cwd=REPO, check=True)

        def coil(at):
            """Gives the files from `at` on to the one in Coil; goes on after one that stops it."""
            out = []
            while len(out) < len(at):
                rest = at[len(out):]
                with tempfile.TemporaryDirectory(dir=tmp) as dir:
                    dir = Path(dir)
                    (dir / "list").write_text("".join(f"{f}\n" for f in rest))
                    done = subprocess.run([COIL, "run", "-A", compiler, "--", *grants, "--file-flags", "--prelude", REPO / "compiler/src/prelude", *roots, dir, dir / "none", dir / "list"], cwd=REPO, capture_output=True, text=True)
                    for i in range(len(rest)):
                        if not (dir / f"{i}.err").exists():
                            out.append(((done.stdout + done.stderr)[-900:], "a crash"))
                            break
                        out.append(((dir / f"{i}.err").read_text(), (dir / f"{i}.no").read_text().strip()))
            return out

        half = (len(files) + 1) // 2
        parts = [files[:half], files[half:]] if len(files) > 30 else [files]
        ours = [x for part in pool.map(coil, parts) for x in part]
        for f, want, (text, left) in zip(files, pool.map(rust, files), ours):
            got = told(text, word, f if args.warnings else None)
            kind = warned(want, got, left) if args.warnings else kind_of(want, got, left)
            if left == "a crash":
                kind = "crash"
            elif kind != "same" and name_of(f) in known:
                kind = "known"
            counts[kind] += 1
            if kind in ("none", "other", "crash") or args.all and kind not in ("same", "known"):
                print(f"\n{kind}: {name_of(f)}")
                for side, list in (("rust", want), ("coil", got)):
                    for x in list:
                        if x not in (got if side == "rust" else want):
                            print(f"  {side}  {x[0]} {x[1]} @ {x[2]}" + (f"  help: {x[3]}" if x[3] else "") + (f"  label: {x[4]}" if x[4] else ""))
                if kind == "crash":
                    print(text)
                elif left:
                    print("  left  " + left.replace("\n", "; ")[:300])
    print("\n" + ", ".join(f"{k} {n}" for k, n in counts.most_common()))


if __name__ == "__main__":
    main()

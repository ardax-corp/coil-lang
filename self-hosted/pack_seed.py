#!/usr/bin/env python3
"""Pack the compiler that `bootstrap.py` made, as the seed of clean builds.

    self-hosted/bootstrap.py --fresh --check
    self-hosted/pack_seed.py DIR

makes `DIR/coil-seed-x86_64-linux.tar.xz` and prints its SHA-256. In it are

- `coil`, the command, linked with a static C library, so that it runs on
  other Linux systems than the one that made it. It is there to run `coil package` on the compiler's sources;
- `prelude`, the text of the runtime that belongs to it;
- `builtin_docs`, what `coil builtin-docs` tells;
- `seed.json`: the commit, what the compiler was made with, and how.

`self-hosted-seed.yml` does this for a new name in `seed.txt` and releases it.
Needs xz and the static C library (in libc6-dev on Ubuntu).
"""

import hashlib
import json
import shutil
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True

from bootstrap import ARMATURE, DEPS, DOCS, GRANTS, PARTS, PRELUDE, REPO, STDLIB, checkout, run, say

COIL = REPO / "target/self-hosted/coil"
NAME = "coil-seed-x86_64-linux"


def main():
    if len(sys.argv) != 2 or sys.argv[1].startswith("-"):
        sys.exit(__doc__)
    if not COIL.exists():
        sys.exit(f"no {COIL}: self-hosted/bootstrap.py --fresh --check makes it")
    out = Path(sys.argv[1]).resolve()
    out.mkdir(parents=True, exist_ok=True)
    # Without the place of this checkout, which would be in the program otherwise.
    roots = [f"self-hosted/{p}/src" for p in PARTS] + [str((checkout(*of) / "src").relative_to(REPO)) for of in (("armature", ARMATURE), ("coil-stdlib", STDLIB))]
    flags = ["package", *GRANTS, "--opt", "--link=-static", "--prelude", "compiler/src/prelude",
             *(x for root in roots for x in ("--root", root)),
             "self-hosted/native/tools/coil.coil"]
    with tempfile.TemporaryDirectory(dir=out) as temp:
        folder = Path(temp) / NAME
        folder.mkdir()
        run(COIL, *flags, "-o", folder / "coil", cwd=REPO)
        run("strip", folder / "coil")
        shutil.copytree(PRELUDE, folder / "prelude")
        shutil.copytree(DOCS, folder / "builtin_docs")
        about = {
            "commit": run("git", "-C", REPO, "rev-parse", "HEAD").strip(),
            "changed": bool(run("git", "-C", REPO, "status", "--porcelain", "--untracked-files=no")),
            "armature": ARMATURE,
            "coil-stdlib": STDLIB,
            "made from the edge toolkit with the SHA-256": (DEPS / "edge/sha256").read_text(),
            "host": "x86-64 Linux, with a C compiler that links",
            "commands": ["self-hosted/bootstrap.py --fresh --check", "target/self-hosted/coil " + " ".join(flags)],
        }
        (folder / "seed.json").write_text(json.dumps(about, indent=2) + "\n")
        packed = out / f"{NAME}.tar.xz"
        # The same bytes for the same files.
        run("tar", "-C", temp, "--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner", "--mode=u=rwX,go=rX",
            "-cJf", packed, NAME)
    say(f"{hashlib.sha256(packed.read_bytes()).hexdigest()}  {packed.name}")


if __name__ == "__main__":
    main()

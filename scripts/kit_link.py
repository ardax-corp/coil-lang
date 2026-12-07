#!/usr/bin/env python3
"""Link program objects into an executable with a target's link kit and lld
alone, the way `coil package --target` does: the release jobs check every kit
with it before it ships (a kit that cannot link hello world never reaches
`edge`).

    scripts/kit_link.py --kit targets/TRIPLE --lld LLD -o OUT program.o ...

The kit layout: docs/internals/link-kits.md; kit.toml and the link coil runs:
docs/internals/cross-targets.md.
"""

from __future__ import annotations

import argparse
import subprocess
import sys
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11: kit.toml is flat, a tiny reader does.
    tomllib = None


def read_kit(path: Path) -> dict:
    text = path.read_text()
    if tomllib is not None:
        return tomllib.loads(text)
    out: dict = {}
    for line in text.splitlines():
        line = line.split("#", 1)[0].strip()
        if not line or "=" not in line:
            continue
        key, value = (s.strip() for s in line.split("=", 1))
        if value.startswith("["):
            out[key] = [v.strip().strip('"') for v in value.strip("[]").split(",") if v.strip()]
        elif value.startswith('"'):
            out[key] = value.strip('"')
        else:
            out[key] = int(value)
    return out


def lld_args(kit_dir: Path, kit: dict, objects: list[str], out: str) -> list[str]:
    pre = [str(kit_dir / f) for f in kit["pre"]]
    libs = [str(kit_dir / f) for f in kit["libs"]]
    post = [str(kit_dir / f) for f in kit["post"]]
    system = [f"-l{n}" for n in kit["system"]]
    flavor = kit["lld_flavor"]
    if flavor == "elf":
        return ["-flavor", "gnu", "-static", "--gc-sections", "-o", out, *pre, *objects,
                "--start-group", *libs, "--end-group", f"-L{kit_dir}", *system, *post]
    if flavor == "mingw":
        return ["-flavor", "gnu", "-m", "i386pep", "--gc-sections", "-o", out, *pre, *objects,
                "--start-group", *libs, "--end-group", f"-L{kit_dir}", *system, *post]
    if flavor == "macho":
        arch = "arm64" if kit["triple"].startswith("aarch64") else "x86_64"
        return ["-flavor", "darwin", "-arch", arch, "-platform_version", "macos", "11.0", "11.0",
                "-dead_strip", "-adhoc_codesign", "-o", out, *pre, *objects, *libs, f"-L{kit_dir}", *system, *post]
    sys.exit(f"error: unknown lld_flavor {flavor!r} in {kit_dir / 'kit.toml'}")


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--kit", required=True, type=Path)
    ap.add_argument("--lld", required=True)
    ap.add_argument("-o", dest="out", required=True)
    ap.add_argument("objects", nargs="+")
    a = ap.parse_args()
    kit = read_kit(a.kit / "kit.toml")
    if kit.get("format") != 1:
        sys.exit(f"error: {a.kit / 'kit.toml'} has format {kit.get('format')!r}, this script reads 1")
    # A path, not a name to look up (Windows runs a relative path only from
    # the current directory's own listing).
    lld = str(Path(a.lld).resolve()) if ("/" in a.lld or "\\" in a.lld) else a.lld
    args = [lld, *lld_args(a.kit, kit, a.objects, a.out)]
    print(" ".join(args), flush=True)
    sys.exit(subprocess.run(args).returncode)


if __name__ == "__main__":
    main()

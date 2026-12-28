"""Format-check and run standalone Coil examples from the agent skills."""

import argparse
from pathlib import Path
import re
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("stdlib", type=Path, help="coil-stdlib/src directory")
    args = parser.parse_args()
    skills = Path(__file__).resolve().parents[1] / ".claude" / "skills"
    with tempfile.TemporaryDirectory(prefix="coil-skills-") as tmp:
        files = []
        for skill in sorted(skills.glob("*/SKILL.md")):
            source = skill.read_text(encoding="utf-8")
            blocks = re.findall(r"^```coil\n(.*?)^```$", source, re.MULTILINE | re.DOTALL)
            for index, code in enumerate(blocks, 1):
                path = Path(tmp) / f"{skill.parent.name}-{index}.coil"
                path.write_text(code, encoding="utf-8")
                files.append(path)
        if not files:
            parser.error("no Coil examples found")
        subprocess.run(["coil", "fmt", "--check", *files], check=True)
        for engine in ("native", "wasm"):
            subprocess.run(
                ["coil", "test", "--engine", engine, "--root", args.stdlib, *files],
                check=True,
            )


if __name__ == "__main__":
    main()

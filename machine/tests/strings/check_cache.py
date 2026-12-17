"""Check cache misses in a runtime-only trace of frozen.coil or intern.coil."""
from pathlib import Path
import sys


def check(mode, fixture, path):
    flags = {"rc": 1, "arena": 1, "gc": 3, "none": 0}[mode]
    if fixture == "frozen":
        expected = ["miss", f"plan {flags | 4} 2", "published", "cached frozen"] * 2
    elif fixture == "intern":
        expected = ["miss", f"plan {flags} {int(bool(flags))}", "cached local"]
    else:
        raise SystemExit("expected frozen or intern")
    lines = path.read_text().splitlines()
    actual = [s.removeprefix("cache-policy ") for s in lines if s.startswith("cache-policy ")]
    if actual != expected:
        raise SystemExit(f"{path}: unexpected or missing cache route {actual}")
    if any(s.startswith("str-policy backing ") and s.endswith(" global")
           and s != "str-policy backing array-probe global" for s in lines):
        raise SystemExit(f"{path}: global string backing")
    print(path, "grants", actual.count("miss"), "published", actual.count("published"),
          "unplanned", 0, "array probes", lines.count("str-policy backing array-probe global"))


if __name__ == "__main__":
    check(sys.argv[1], sys.argv[2], Path(sys.argv[3]))

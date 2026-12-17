"""Single-worker intern.coil trace with two identical nonliteral arguments."""
from collections import Counter
from pathlib import Path
import sys

from check_audit import check_routes


def check(mode, path):
    body = path.read_text()
    rows = [s.removeprefix("intern-policy ") for s in body.splitlines()
            if s.startswith("intern-policy ")]
    # Each args() supplies the program name and two identical arguments.
    # The first vector stays live during the second call. The only literal
    # reaching the local cache is the check mark used by concat.
    expected = []
    for kind, hit in [("owned", False)] * 2 + [("owned", True)] * 4 + [("borrowed", False)]:
        expected.append(f"request {kind}")
        expected.extend(("plan 1 1", "reuse") if hit else ("plan 0 2", "create"))
    flags = {"none": 0, "gc": 3, "arena": 1, "rc": 1}[mode]
    expected.append(f"pin {flags} {int(bool(flags))}")
    if rows != expected:
        raise SystemExit(f"{path}: missing or unexpected intern route: {rows}")
    check_routes(body, mode, "intern")
    events = Counter(body.splitlines())
    frees = events["str-policy counted-free 14"]
    if frees != (2 if mode == "rc" else 0):
        raise SystemExit(f"{path}: unexpected interned frees {frees}")
    print(path, "create", rows.count("create"), "reuse", rows.count("reuse"),
          rows[-1], "unplanned", 0, "interned frees", frees)


if __name__ == "__main__":
    check(sys.argv[1], Path(sys.argv[2]))

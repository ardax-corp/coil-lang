"""Check a single string-audit stderr log. Pass the memory mode then the file."""
from collections import Counter
from pathlib import Path
import sys


def check(mode, path):
    before, trace = path.read_text().split("begin-string-test\n")
    body, after = trace.split("end-string-test\n")
    events = Counter(body.splitlines())
    for event in (
        "storage Copy 0", "storage Decode 1", "storage Decode 2",
        "storage Slice 2", "storage SharedSlice 3", "storage Join 66",
        "storage Join 74", "storage SharedJoin 4", "claim true", "claim false",
        "retain 0", "retain 2", "backing owned strategy", "backing shared strategy",
    ):
        if not events["str-policy " + event]:
            raise SystemExit(f"missing {event}")
    if mode == "rc" and not events["str-policy retain 1"]:
        raise SystemExit("exclusive RC view did not compact in place")
    if mode == "rc" and not events["str-policy release 0 3"]:
        raise SystemExit("no ordinary counted string reached the Coil release schedule")
    if mode != "rc" and any(row.startswith("str-policy release ") for row in events):
        raise SystemExit("unexpected counted release of an uncounted string")
    for phase, log in (("startup", before), ("program", body), ("shutdown", after)):
        rows = [s for s in log.splitlines() if s.startswith("str-policy ")]
        storage = sum(s.startswith("str-policy storage ") for s in rows)
        retention = sum(s.startswith("str-policy retain ") for s in rows)
        global_buffers = sum(s.endswith(("owned global", "shared global")) for s in rows)
        release = rows.count("str-policy backing release strategy")
        print(phase, "storage", storage, "retention", retention,
              "global backing", global_buffers, "shared releases", release)
        if phase == "program" and global_buffers:
            raise SystemExit("global backing during workload")


if __name__ == "__main__":
    check(sys.argv[1], Path(sys.argv[2]))

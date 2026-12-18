"""Check a single string-audit stderr log. Pass mode, log and optional fixture."""
from collections import Counter
from pathlib import Path
import sys


def check_routes(body, mode, fixture):
    # Match each grant to a completed slab return, then to the caller
    # consuming the word. An address can recur after recycling.
    pending = None
    direct = 0
    plans = Counter()
    frees = Counter()
    for line in body.splitlines():
        if not line.startswith("str-policy "):
            continue
        _, event, *args = line.split()
        if event == "direct-plan":
            addr, plan = args
            if pending or plan != "3" or not int(addr):
                raise SystemExit("unexpected direct grant")
            pending = ("direct-free", addr)
        elif event in ("direct-free", "direct-return"):
            if pending != (event, *args):
                raise SystemExit(f"unmatched {event}")
            if event == "direct-free":
                pending = ("direct-return", *args)
            else:
                pending = None
                direct += 1
        elif event == "release":
            facts, plan = map(int, args)
            if not 0 <= facts < 8 or plan != (3, 0, 13, 0, 14, 0, 57, 0)[facts]:
                raise SystemExit("incorrect release plan")
            if plan:
                plans[plan] += 1
        elif event == "counted-free":
            frees[int(args[0])] += 1
        elif event not in ("storage", "retain", "claim", "backing"):
            raise SystemExit(f"unplanned string route {event}")
    if pending or plans != frees:
        raise SystemExit("incomplete or unscheduled terminal release")
    if mode != "rc" and (direct or plans):
        raise SystemExit("unexpected counted release")
    if fixture == "batch" and direct != 64:
        raise SystemExit(f"expected 64 scheduled inline returns, got {direct}")
    if fixture == "mixed" and direct != 1:
        raise SystemExit("expected a single inline return in the mixed batch")
    if fixture in ("weak", "mixed") and frees[13] != 1:
        raise SystemExit("expected one weak clear and terminal free")
    print("direct", direct, "counted", sum(frees.values()), "weak", frees[13])


def check_backing(mode, events):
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


def check(mode, path, fixture="backing"):
    before, trace = path.read_text().split("begin-string-test\n")
    body, after = trace.split("end-string-test\n")
    check_routes(body, mode, fixture)
    if fixture == "backing":
        check_backing(mode, Counter(body.splitlines()))
    elif fixture not in ("batch", "weak", "mixed") or mode != "rc":
        raise SystemExit("expected backing or an rc fixture (batch, weak, mixed)")
    for phase, log in (("startup", before), ("program", body), ("shutdown", after)):
        rows = [s for s in log.splitlines() if s.startswith("str-policy ")]
        storage = sum(s.startswith("str-policy storage ") for s in rows)
        retention = sum(s.startswith("str-policy retain ") for s in rows)
        global_buffers = sum(s.endswith(("owned global", "shared global")) for s in rows)
        array_global = rows.count("str-policy backing array-probe global")
        array_bound = rows.count("str-policy backing array-probe strategy")
        release = rows.count("str-policy backing release strategy")
        print(phase, "storage", storage, "retention", retention,
              "global strings", global_buffers, "shared releases", release,
              "array probes global", array_global, "bound", array_bound)
        if global_buffers or "str-policy backing release global" in rows:
            raise SystemExit(f"global string backing during {phase}")
        if phase == "program" and array_global:
            raise SystemExit("global byte-array probe during workload")


if __name__ == "__main__":
    check(sys.argv[1], Path(sys.argv[2]), *sys.argv[3:])

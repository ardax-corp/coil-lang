#!/usr/bin/env python3
"""Sum the register spills and reloads a corpus run's native code has, and
compare them with another run's.

`coil test` appends one line per compiled function that spills to the file
`COIL_NATIVE_SPILLS` names (tab-separated: file, function, spills, reloads;
`coil-test/src/runner.rs`, `report_spills`). Spill counts are static (one per
instruction, not per execution), so two runs of the same code give the same
numbers on any machine: a change between a base and a head run is the
compiler's.

    scripts/spill_report.py HEAD.tsv [--base BASE.tsv] [--summary FILE] [--top N]

Prints a Markdown report (and appends it to `--summary`, such as
`$GITHUB_STEP_SUMMARY`). Advisory only: it always exits 0 once it has read
its input.
"""

import argparse
import sys
from collections import defaultdict
from pathlib import Path


def load(path):
    """`{(file, function): (spills, reloads)}`, summing repeated rows."""
    counts = defaultdict(lambda: [0, 0])
    for line in Path(path).read_text(encoding="utf-8", errors="replace").splitlines():
        parts = line.split("\t")
        if len(parts) != 4:
            continue
        file, func, spills, reloads = parts
        try:
            counts[(file, func)][0] += int(spills)
            counts[(file, func)][1] += int(reloads)
        except ValueError:
            continue
    return {k: tuple(v) for k, v in counts.items()}


def totals(counts):
    spills = sum(s for s, _ in counts.values())
    reloads = sum(r for _, r in counts.values())
    return spills, reloads


def pct(new, old):
    return f"{(new - old) * 100 / old:+.1f}%" if old else "n/a"


def report(head, base, top):
    spills, reloads = totals(head)
    out = ["## Register spills (native code, corpus)", ""]
    if base is None:
        out.append(f"{spills + reloads} moves: {spills} spills, {reloads} reloads in {len(head)} functions. No base run to compare with.")
        rows = sorted(head.items(), key=lambda kv: -sum(kv[1]))[:top]
        if rows:
            out += ["", "| moves | function | file |", "|---:|---|---|"]
            out += [f"| {sum(v)} | `{f}` | {file} |" for (file, f), v in rows]
        return "\n".join(out) + "\n"
    b_spills, b_reloads = totals(base)
    out.append("| | base | head | change |")
    out.append("|---|---:|---:|---:|")
    out.append(f"| spills | {b_spills} | {spills} | {pct(spills, b_spills)} |")
    out.append(f"| reloads | {b_reloads} | {reloads} | {pct(reloads, b_reloads)} |")
    out.append(f"| moves | {b_spills + b_reloads} | {spills + reloads} | {pct(spills + reloads, b_spills + b_reloads)} |")
    # Only functions both runs compiled: a new or removed test is not a change.
    both = head.keys() & base.keys()
    changes = [(sum(head[k]) - sum(base[k]), k) for k in both if sum(head[k]) != sum(base[k])]
    common_head = sum(sum(head[k]) for k in both)
    common_base = sum(sum(base[k]) for k in both)
    out += ["", f"Functions in both runs: {len(both)}, moves {common_base} -> {common_head} ({pct(common_head, common_base)})."]
    for title, rows in (("More spills", sorted((c for c in changes if c[0] > 0), reverse=True)), ("Fewer spills", sorted(c for c in changes if c[0] < 0))):
        rows = rows[:top]
        if not rows:
            continue
        out += ["", f"### {title}", "", "| change | base | head | function | file |", "|---:|---:|---:|---|---|"]
        out += [f"| {d:+d} | {sum(base[k])} | {sum(head[k])} | `{k[1]}` | {k[0]} |" for d, k in rows]
    return "\n".join(out) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("head")
    parser.add_argument("--base")
    parser.add_argument("--summary")
    parser.add_argument("--top", type=int, default=15)
    args = parser.parse_args()
    if not Path(args.head).is_file():
        print(f"spill_report: no {args.head}: nothing was counted", file=sys.stderr)
        return 0
    head = load(args.head)
    base = load(args.base) if args.base and Path(args.base).is_file() else None
    text = report(head, base, args.top)
    print(text)
    if args.summary:
        with open(args.summary, "a", encoding="utf-8") as f:
            f.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())

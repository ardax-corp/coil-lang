#!/usr/bin/env python3
"""Hosted vs strict AOT parity and link audit for the Coil-owned scheduler.

For each fixture in tests/scheduler_parity/ (`<name>.coil.in`, with its
expected stdout in `<name>.expected`) this builds and runs:

  hosted-jit  `coil FILE`                    the hosted runtime, JIT
  hosted-aot  `coil package FILE`            the hosted runtime, linked with libcoil.a
  strict      `coil package <strict flags>`  the runtime-free (strict) AOT profile

and compares stdout, stderr, the exit status and the `cleanup ...` event
lines. Hosted results must also match `<name>.expected` (stdout) and the
expected exit status below, and every cleanup line must appear exactly once.

Every link goes through a `cc` wrapper that records the argv and asks the
linker for a map file, so the audit reads the real link inputs, not what the
CLI says it passed. The audit then reads the executable's symbols (`nm`) and
dynamic imports (`readelf -d` / `otool -L` / `objdump -p`):

  * a strict executable must not link coil-rt / libcoil.a (no input, map
    entry or symbol naming them, no Rust runtime symbols);
  * the strict no-task control must not contain the scheduler
    (`--scheduler-pattern`);
  * negative control: the hosted AOT build of a task fixture links libcoil.a
    and the hosted scheduler, so both audits must flag it there. If they do
    not, the audit is blind and the run fails.

A strict case the compiler cannot build yet (unknown flag, or the profile
refuses the program) is PENDING, never PASS. `--require-strict` turns PENDING
into a failure, for once the strict scheduler lands.

Usage:
  python3 scripts/scheduler_parity.py --bin target/release [--root STDLIB_SRC]
      [--strict-flag=--runtime-free --strict-flag=--strip-symbols=none]
      [--scheduler-pattern REGEX] [--json OUT.json] [--require-strict]

`--runtime-coil` audits the general Coil runtime (`coil package --runtime
coil`) in the strict column instead of the `--runtime-free` profile. It adds
`io_park`, which needs public Stream reads. That build schedules tasks with
the runtime's own scheduler (rt.coil), not machine/coil/scheduler, so a pass
there says nothing about the #3487 worker. Its bodies carry numbered names
(`coil_rt_fn_N`), so this mode audits the Rust runtime's absence only: it
cannot tell whether the no-task binary contains the scheduler.

The strict defaults preserve symbols for the #3487 / #3488 link audit.
Use the scheduler's scope_parity.sh to include the opt-in lowering cases.
"""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

HERE = Path(__file__).resolve().parent.parent
FIXTURES = HERE / "tests" / "scheduler_parity"

# name -> (uses tasks, expected exit status is zero)
CASES = {
    "task_park": (True, True),
    "task_fail": (True, False),
    "no_task": (False, True),
}

# Run with --runtime-coil only: the --runtime-free profile has no Stream binding.
RUNTIME_COIL_CASES = {"io_park": (True, True)}
# Grants a fixture needs, and the FIFOs it opens in its working directory.
CASE_FLAGS = {"io_park": ["--allow-read", "--allow-write"]}
CASE_FIFOS = {"io_park": ["park.fifo"]}

RUNTIME_PATTERN = r"libcoil(_rt|_load)?\.(?:a|so|dylib)|coil[_-]rt|coil_rt_|rust_eh_personality|__rust_|rust_begin_unwind|\.rlib\b"
# The Coil runtime names its own bodies `coil_rt_*`, so only the Rust runtime's
# library and symbols count against it. Every hosted build must still match.
RUST_RUNTIME_PATTERN = r"libcoil(_rt|_load)?\.(?:a|so|dylib)|rust_eh_personality|__rust_|rust_begin_unwind|\.rlib\b"
# Match symbols, not the task_park fixture path in a link command.
SCHEDULER_PATTERN = (
    r"coil_bootstrap_task_|task_wait_events|\d+machine\d+task\d|machine::task::"
    r"|coil_task_entry|coil_exchange_roots|context_(?:bind|new|free|dispose|replace|retire|read|write|self)"
    r"|swapcontext|makecontext|libcontext\.a"
)
SCHEDULER = HERE / "machine" / "coil" / "scheduler"
CONTROLS = {
    "scope_shared": (True, True),
    "scope_shared_cancel": (True, True),
    "scope_failure": (True, True), "scope_isolation": (True, True), "scope_sibling": (True, True),
    "scope_channel": (True, True), "scope_drain": (True, True),
    "scope_range": (True, True), "scope_probe": (True, True),
    "scope_vector": (True, True), "plain": (False, True),
}


PASS, FAIL, PENDING = "pass", "FAIL", "pending"


def wrapper_script(log_dir: Path, real_cc: str) -> Path:
    """A `cc` that logs its argv and asks the linker for a map file."""
    path = log_dir / "cc-wrap"
    map_flag = "-Wl,-map,$map" if sys.platform == "darwin" else "-Wl,-Map=$map"
    path.write_text(
        "#!/bin/sh\n"
        f'dir="{log_dir}"\n'
        'n=$(ls "$dir" | grep -c "^link-.*\\.argv$")\n'
        'map="$dir/link-$n.map"\n'
        'printf "%s\\n" "$@" > "$dir/link-$n.argv"\n'
        # Compile-only calls (an adapter `.c` -> `.o`) take no map flag.
        'case " $* " in *" -c "*) exec ' + real_cc + ' "$@" ;; esac\n'
        f'exec {real_cc} "$@" {map_flag}\n'
    )
    path.chmod(0o755)
    return path


def run(cmd, env=None, cwd=None, timeout=120, input=None):
    try:
        p = subprocess.run(cmd, env=env, cwd=cwd, capture_output=True, timeout=timeout, input=input)
        return p.returncode, p.stdout.decode(errors="replace"), p.stderr.decode(errors="replace")
    except subprocess.TimeoutExpired:
        return None, "", f"timed out after {timeout}s"


def cleanup_events(stdout: str):
    return [l for l in stdout.splitlines() if l.startswith("cleanup ")]


def tool_output(cmd):
    if not shutil.which(cmd[0]):
        return None
    p = subprocess.run(cmd, capture_output=True, text=True)
    return p.stdout + p.stderr if p.returncode == 0 else None


def audit(app: Path, link_dir: Path):
    """Symbols, imports and recorded link inputs of `app`."""
    symbols = tool_output(["nm", "-a", str(app)]) or ""
    if sys.platform == "darwin":
        imports = tool_output(["otool", "-L", str(app)]) or ""
    elif os.name == "nt":
        imports = tool_output(["objdump", "-p", str(app)]) or ""
    else:
        imports = tool_output(["readelf", "-d", str(app)]) or ""
    argv = "".join(p.read_text(errors="replace") for p in sorted(link_dir.glob("link-*.argv")))
    maps = "".join(p.read_text(errors="replace") for p in sorted(link_dir.glob("link-*.map")))
    defined = sum(1 for l in symbols.splitlines() if re.match(r"^[0-9a-fA-F]+ [TtDdBbRr] ", l))
    return {
        "symbols": symbols,
        "imports": imports,
        "link_argv": argv,
        "link_map": maps,
        "defined_symbols": defined,
        "links_recorded": len(list(link_dir.glob("link-*.argv"))),
        "maps_recorded": len(list(link_dir.glob("link-*.map"))),
    }


def find(pattern, a):
    hits = {}
    for key in ("symbols", "imports", "link_argv", "link_map"):
        m = re.search(pattern, a[key], re.I)
        if m:
            hits[key] = m[0]
    return hits


def blind(a):
    """Why an audit could not see anything, or None."""
    if a["defined_symbols"] == 0:
        return "no symbols (stripped, or nm missing)"
    if not a["imports"].strip():
        return "no dynamic import inspection"
    if not a["link_map"].strip():
        return "empty or missing link map"
    if a["links_recorded"] == 0:
        return "the cc wrapper saw no link"
    if a["maps_recorded"] == 0:
        return "the linker wrote no map"
    return None


def package(cli, src: Path, out: Path, flags, root, work: Path, real_cc, missing_rt=False, typed_scopes=False):
    link_dir = work / ("links-" + out.name)
    link_dir.mkdir()
    cc = wrapper_script(link_dir, real_cc)
    env = dict(os.environ, CC=str(cc))
    triple = subprocess.run(["rustc", "-vV"], capture_output=True, text=True).stdout
    m = re.search(r"^host: (\S+)", triple, re.M)
    if m:
        env["CC_" + m[1].replace("-", "_")] = str(cc)
    if typed_scopes:
        env["COIL_EXPERIMENTAL_SCOPES"] = "1"
    if missing_rt:
        env["COIL_RT_LIB"] = str(work / "missing-libcoil.a")
    cmd = [str(cli), "package", "--no-build-cache", *flags]
    if root:
        cmd += ["--root", root]
    # Relative names, so a panic location reads the same in every build.
    cmd += [src.name, "-o", out.name]
    code, so, se = run(cmd, env=env, cwd=work, timeout=600)
    return code, so + se, link_dir


def outcome(code, stdout, stderr):
    return {"exit": code, "stdout": stdout, "stderr": stderr, "cleanup": cleanup_events(stdout)}


def compare(ref, got):
    diffs = []
    for key in ("stdout", "stderr", "cleanup"):
        if ref[key] != got[key]:
            diffs.append(key)
    if ref["exit"] != got["exit"]:
        diffs.append(f"exit {ref['exit']} vs {got['exit']}")
    return diffs


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--bin", required=True, help="directory holding the coil binary")
    ap.add_argument("--root", help="stdlib source root (--root)")
    ap.add_argument("--strict-flag", action="append", dest="strict_flags")
    ap.add_argument("--flag", action="append", default=[], help="grant or flag for every build, hosted and strict")
    ap.add_argument("--scheduler-pattern", default=SCHEDULER_PATTERN)
    ap.add_argument("--runtime-pattern")
    ap.add_argument("--timeout", type=int, default=60, help="seconds per program run")
    ap.add_argument("--json")
    ap.add_argument("--require-strict", action="store_true")
    ap.add_argument("--typed-scopes", action="store_true", help="enable experimental strict compiler task lowering")
    ap.add_argument("--runtime-coil", action="store_true",
                    help="audit `coil package --runtime coil` in the strict column, with the Stream fixtures")
    ap.add_argument("--context-lib", type=Path, help="local #3487 provider archive")
    ap.add_argument("--only", action="append", help="fixture names to run")
    ap.add_argument("--fixtures", default=str(FIXTURES), help="fixture directory (default tests/scheduler_parity)")
    ap.add_argument("--case", action="append", metavar="NAME[:notask][:fail]",
                    help="run these fixtures instead of the built-in list (a self-check against another profile)")
    a = ap.parse_args()
    if a.runtime_coil and a.typed_scopes:
        ap.error("--runtime-coil has its own scheduler and cannot use --typed-scopes")
    a.runtime_pattern = a.runtime_pattern or (RUST_RUNTIME_PATTERN if a.runtime_coil else RUNTIME_PATTERN)
    profile = "--runtime=coil" if a.runtime_coil else "--runtime-free"
    strict_flags = a.strict_flags or [profile, "--strip-symbols=none", "--fold-calls=off"]
    suffix = ".exe" if os.name == "nt" else ""
    cli = Path(a.bin).resolve() / ("coil" + suffix)
    real_cc = os.environ.get("CC", "cc")
    rows, failures, report = [], [], {}
    negative_seen = False
    cases = CASES
    if a.typed_scopes:
        if not a.context_lib or a.case:
            ap.error("--typed-scopes requires --context-lib and the built-in cases")
        cases = {**CASES, **CONTROLS}
    if a.runtime_coil:
        cases = {**CASES, **RUNTIME_COIL_CASES}
    if a.only and not a.case and set(a.only) - cases.keys():
        ap.error("unknown fixture")
    if a.case:
        cases = {}
        for c in a.case:
            name, *opts = c.split(":")
            cases[name] = ("notask" not in opts, "fail" not in opts)

    with tempfile.TemporaryDirectory(prefix="coilparity-") as tmp:
        work = Path(tmp)
        fixtures = Path(a.fixtures)
        for name, (uses_tasks, zero_exit) in cases.items():
            if a.only and name not in a.only:
                continue
            src = work / (name + ".coil")
            control = a.typed_scopes and name in CONTROLS
            base = SCHEDULER if control else fixtures
            if control and name == "plain":
                src.write_bytes((base / "plain.coil").read_bytes())
                want = "plain"
            else:
                src.write_bytes((base / (name + ".coil.in")).read_bytes())
                want = (base / (name + ".expected")).read_text()
            stdin_path = fixtures / (name + ".stdin")
            stdin = stdin_path.read_bytes() if stdin_path.exists() else b""
            row = {"fixture": name, "tasks": uses_tasks,
                   "strict_path": "original source, typed pass enabled" if a.typed_scopes else "original source"}
            notes = []
            flags = [*a.flag, *CASE_FLAGS.get(name, [])]
            for fifo in CASE_FIFOS.get(name, []):
                os.mkfifo(work / fifo)

            # Hosted, JIT.
            cmd = [str(cli), *flags] + (["--root", a.root] if a.root else []) + [src.name]
            jit = outcome(*run(cmd, cwd=tmp, timeout=a.timeout, input=stdin))

            def hosted_ok(o, label):
                problems = []
                if o["stdout"] != want:
                    problems.append("stdout differs from .expected")
                if o["exit"] is None or (o["exit"] == 0) != zero_exit:
                    problems.append(f"exit {o['exit']}")
                dup = {e for e in o["cleanup"] if o["cleanup"].count(e) != 1}
                if dup:
                    problems.append(f"cleanup not exactly once: {sorted(dup)}")
                if problems:
                    notes.append(f"{label}: " + "; ".join(problems))
                return not problems

            row["hosted_jit"] = PASS if hosted_ok(jit, "hosted-jit") else FAIL

            # Hosted, AOT with libcoil.a (also the negative control).
            app = work / ("hosted-" + name + suffix)
            code, log, links = package(cli, src, app, flags, a.root, work, real_cc)
            if code != 0:
                row["hosted_aot"] = PENDING
                notes.append("hosted-aot: package failed: " + (log.strip().splitlines() or ["?"])[-1])
                aot = None
            else:
                aot = outcome(*run([str(app)], cwd=tmp, timeout=a.timeout, input=stdin))
                ok = hosted_ok(aot, "hosted-aot")
                d = compare(jit, aot)
                if d:
                    notes.append("hosted-aot vs jit: " + ", ".join(d))
                row["hosted_aot"] = PASS if ok and not d else FAIL
                au = audit(app, links)
                report.setdefault("hosted_audit", {})[name] = {
                    "runtime": find(a.runtime_pattern, au),
                    "scheduler": find(a.scheduler_pattern, au),
                }
                if uses_tasks:
                    why = blind(au)
                    rt, sch = find(a.runtime_pattern, au), find(a.scheduler_pattern, au)
                    if why or "link_map" not in rt or "symbols" not in sch or "link_map" not in sch:
                        row["negative_control"] = FAIL
                        notes.append(f"negative control blind: {why or ''} runtime={rt} scheduler={sch}")
                    else:
                        row["negative_control"] = PASS
                        negative_seen = True
                        report.setdefault("negative_control", {})[name] = {"runtime": rt, "scheduler": sch}

            # Strict AOT.
            sapp = work / ("strict-" + name + suffix)
            extra = []
            if a.typed_scopes and uses_tasks:
                # The GNU map lists dynamic imports in its cross references.
                extra = ["--link-arg=-Wl,--cref", "--root", str(SCHEDULER), "--allow-dload", "context",
                         "--dload-trusted", "context", "--link-static", f"context={a.context_lib.resolve()}"]
            code, log, links = package(cli, src, sapp, [*flags, *strict_flags, *extra],
                                       a.root, work, real_cc, missing_rt=True, typed_scopes=a.typed_scopes)
            if code != 0:
                row["strict"] = PENDING
                first = next((l for l in log.splitlines() if "error" in l.lower()), (log.strip().splitlines() or ["?"])[-1])
                notes.append("strict: not built: " + first.strip()[:200])
            else:
                au = audit(sapp, links)
                why = blind(au)
                rt = find(a.runtime_pattern, au)
                sch = find(a.scheduler_pattern, au)
                problems = []
                if why:
                    problems.append("audit blind: " + why)
                if rt:
                    problems.append(f"links the runtime: {rt}")
                if not uses_tasks and sch:
                    problems.append(f"no-task binary contains the scheduler: {sch}")
                if uses_tasks and not a.runtime_coil:
                    for symbol in ("coil_task_entry", "coil_exchange_roots", "context_bind", "swapcontext"):
                        if not re.search(rf"\b{symbol}\b", au["symbols"]) or symbol not in au["link_map"]:
                            problems.append(f"missing scheduler symbol or map entry: {symbol}")
                    if "libcontext.a" not in au["link_map"]:
                        problems.append("context provider missing from link map")
                report.setdefault("strict_audit", {})[name] = {"runtime": rt, "scheduler": sch, "blind": why}
                env = {"PATH": os.environ.get("PATH", "")} if os.name == "nt" else {}
                got = outcome(*run([str(sapp)], env=env, cwd=tmp, timeout=a.timeout, input=stdin))
                d = compare(jit, got)
                if d:
                    problems.append("vs hosted: " + ", ".join(d))
                if got["stdout"] != want:
                    problems.append("stdout differs from .expected")
                row["strict"] = FAIL if problems else PASS
                notes.extend("strict: " + p for p in problems)
            row["notes"] = notes
            rows.append(row)
            for k in ("hosted_jit", "hosted_aot", "negative_control", "strict"):
                if row.get(k) == FAIL or ((control or (k == "strict" and a.require_strict)) and row.get(k) == PENDING):
                    failures.append(f"{name}: {k}")

    if not negative_seen and not a.only and not a.case:
        failures.append("no negative control ran: the audit is unproven")

    print(f"{'fixture':<10} {'hosted-jit':<10} {'hosted-aot':<10} {'neg-ctl':<8} strict")
    for r in rows:
        print(f"{r['fixture']:<10} {r['hosted_jit']:<10} {r['hosted_aot']:<10} {r.get('negative_control', '-'):<8} {r['strict']}")
        for n in r["notes"]:
            print("    " + n)
    print("strict flags:", " ".join(strict_flags))
    if a.json:
        Path(a.json).write_text(json.dumps({"rows": rows, "audit": report, "failures": failures, "strict_flags": strict_flags}, indent=2))
    if failures:
        print("FAILED:", ", ".join(failures))
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

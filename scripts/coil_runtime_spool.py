#!/usr/bin/env python3
"""Package the whole of Spool and use it.

    scripts/coil_runtime_spool.py BUILD SPOOL TRIPLE

BUILD holds `coil` and its helpers, SPOOL is a checkout of
ardax-corp/spool, TRIPLE the host. The dependencies are cloned at the
revisions its coil.toml pins, and coil-tls's library is fetched for TRIPLE
(`scripts/fetch_tls.sh`). Then the executable makes a project and works on
it: each command must exit as `STEPS` says and none may panic.
"""

import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib

EXE = ".exe" if os.name == "nt" else ""
GRANTS = [f"--allow-{g}" for g in ("read", "write", "net", "env", "exec", "exit")]
# What `spool` is asked for, before a project and in it, with the exit status.
BEFORE = [(["--version"], 0), (["--help"], 0), (["no-such-command"], 1), (["tree"], 1), (["new", "app"], 0)]
STEPS = [(["install"], 0), (["tree"], 0), (["check"], 0), (["run"], 0), (["test"], 0), (["build"], 0),
         (["remove", "absent"], 1), (["remove", "stdlib"], 0), (["check"], 1)]


def clone(deps, table):
    roots = []
    for name, dep in table.items():
        into = deps / name
        if not into.exists():
            subprocess.run(["git", "init", "-q", into], check=True)
            subprocess.run(["git", "-C", into, "fetch", "-q", "--depth", "1", dep["git"], dep["rev"]], check=True)
            subprocess.run(["git", "-C", into, "checkout", "-q", "FETCH_HEAD"], check=True)
        roots += ["--root", str(into / "src")]
    return roots


def package(coil, spool, roots, out):
    tls = spool / ".bootstrap/tls-native/native"
    cmd = [coil, "package", "--root", str(spool / "src"), *roots, *GRANTS, "--allow-dload", "tls",
           "--ffi-search-path", str(tls), "--dload-trusted", "tls", "--link-static", f"tls={tls / 'libtls.a'}",
           "-o", str(out), "spool.coil"]
    subprocess.run(cmd, cwd=spool, check=True)


def session(app, build, stdlib):
    """How many commands of `app` did not end as they should."""
    bad = 0
    with tempfile.TemporaryDirectory(prefix="coil π ") as tmp:
        home, work = Path(tmp, "home"), Path(tmp, "work")
        home.mkdir()
        work.mkdir()
        env = {**os.environ, "PATH": os.pathsep.join([str(build), os.environ["PATH"]]), "COIL_HASH_SEED": "1",
               "HOME": str(home), "USERPROFILE": str(home), "XDG_CACHE_HOME": str(home / "cache"), "NO_COLOR": "1"}

        def step(cwd, args, want):
            nonlocal bad
            end = subprocess.run([app, *args], cwd=cwd, env=env, capture_output=True, stdin=subprocess.DEVNULL, timeout=300)
            ok = end.returncode == want and b"panic" not in end.stderr
            bad += not ok
            print(f"{'ok' if ok else 'failed'}: spool {' '.join(args)} (exit {end.returncode})", flush=True)
            if not ok:
                print(f"  expected exit {want}\n  stdout {end.stdout!r}\n  stderr {end.stderr!r}")

        for args, want in BEFORE:
            step(work, args, want)
        manifest = work / "app/coil.toml"
        if manifest.exists():
            text = manifest.read_text(encoding="utf-8")
            # By a relative path: Spool takes `D:/...` for one (ardax-corp/spool#105).
            shutil.copytree(stdlib, work / "stdlib", ignore=shutil.ignore_patterns(".git"))
            text = re.sub(r"(?m)^stdlib\s*=.*$", 'stdlib = { path = "../stdlib" }', text)
            manifest.write_text(text, encoding="utf-8")
        for args, want in STEPS:
            step(work / "app", args, want)
    return bad


def main():
    build, spool, triple = Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve(), sys.argv[3]
    coil = str(build / f"coil{EXE}")
    deps = spool / ".deps"
    deps.mkdir(exist_ok=True)
    table = tomllib.loads((spool / "coil.toml").read_text(encoding="utf-8"))["dependencies"]
    roots = clone(deps, table)
    if not (spool / ".bootstrap/tls-native/native/libtls.a").exists():
        # By its path: Windows looks in System32, where `bash` is WSL's, first.
        subprocess.run([shutil.which("bash"), "scripts/fetch_tls.sh", triple], cwd=spool, check=True)
    out = spool / f"spool-packaged{EXE}"
    package(coil, spool, roots, out)
    print(f"{out.stat().st_size} bytes", flush=True)
    return 1 if session(out, build, deps / "stdlib") else 0


if __name__ == "__main__":
    sys.exit(main())

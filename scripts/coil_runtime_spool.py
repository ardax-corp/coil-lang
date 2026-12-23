#!/usr/bin/env python3
"""Package the whole of Spool on both runtimes and use both.

    scripts/coil_runtime_spool.py BUILD SPOOL TRIPLE

BUILD holds `coil` and its helpers, SPOOL is a checkout of
ardax-corp/spool, TRIPLE the host. The dependencies are cloned at the
revisions its coil.toml pins, and coil-tls's library is fetched for TRIPLE
(`scripts/fetch_tls.sh`). Then each executable makes a project and works on
it in a directory of its own: output, exit status and files must match.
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
TIMES = re.compile(rb"\b\d+(\.\d+)?\s?(ns|us|ms|s)\b")
SEED = re.compile(rb"\bseed 0x[0-9a-f]+")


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


def package(coil, spool, roots, out, *mode):
    tls = spool / ".bootstrap/tls-native/native"
    cmd = [coil, "package", "--root", str(spool / "src"), *roots, *GRANTS, "--allow-dload", "tls",
           "--ffi-search-path", str(tls), "--dload-trusted", "tls", "--link-static", f"tls={tls / 'libtls.a'}",
           *mode, "-o", str(out), "spool.coil"]
    subprocess.run(cmd, cwd=spool, check=True)


def session(app, build, stdlib):
    """What `app` prints for each command, and the files it leaves."""
    steps = []
    with tempfile.TemporaryDirectory(prefix="coil π ") as tmp:
        home, work = Path(tmp, "home"), Path(tmp, "work")
        home.mkdir()
        work.mkdir()
        env = {**os.environ, "PATH": os.pathsep.join([str(build), os.environ["PATH"]]), "COIL_HASH_SEED": "1",
               "HOME": str(home), "USERPROFILE": str(home), "XDG_CACHE_HOME": str(home / "cache"), "NO_COLOR": "1"}

        def step(cwd, *args):
            end = subprocess.run([app, *args], cwd=cwd, env=env, capture_output=True, stdin=subprocess.DEVNULL, timeout=300)
            texts = [end.stdout, end.stderr]
            for path in (tmp, tmp.replace("\\", "/"), str(app)):
                texts = [t.replace(path.encode(), b"TMP") for t in texts]
            steps.append((args, end.returncode, *(SEED.sub(b"seed", TIMES.sub(b"T", t)) for t in texts)))

        step(work, "--version")
        step(work, "--help")
        step(work, "no-such-command")
        step(work, "tree")
        step(work, "new", "app")
        manifest = work / "app/coil.toml"
        if manifest.exists():
            text = manifest.read_text(encoding="utf-8")
            text = re.sub(r"(?m)^stdlib\s*=.*$", lambda _: f'stdlib = {{ path = "{stdlib.as_posix()}" }}', text)
            manifest.write_text(text, encoding="utf-8")
        for args in (["install"], ["tree"], ["check"], ["run"], ["test"], ["build"], ["remove", "absent"], ["remove", "stdlib"], ["check"]):
            step(work / "app", *args)
        files = {p.relative_to(work).as_posix(): p.stat().st_size for p in sorted(work.rglob("*"))
                 if p.is_file() and p.suffix in (".coil", ".toml", ".lock")}
    return steps, files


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
    ends = []
    for name, mode in (("rust", ["--runtime", "rust"]), ("coil", ["--runtime", "coil"])):
        out = spool / f"spool-{name}{EXE}"
        package(coil, spool, roots, out, *mode)
        print(f"{name}: {out.stat().st_size} bytes", flush=True)
        ends.append(session(out, build, deps / "stdlib"))
    (rust, files), (ours, made) = ends
    bad = 0
    for a, b in zip(rust, ours, strict=True):
        same = a == b
        bad += not same
        print(f"{'same' if same else 'differs'} spool {' '.join(a[0])} (exit {a[1]})")
        if not same:
            print(f"  rust   {a[1:]!r}\n  coil   {b[1:]!r}")
    if files != made:
        bad += 1
        print(f"differs: files\n  rust   {files}\n  coil   {made}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())

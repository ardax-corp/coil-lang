"""Linux GNU x64. Test Spool checkout validation without a remote fetch.

python3 scripts/runtime_free_checkout.py BUILD SPOOL_SOURCE DEPS LIBTLS
The checkout, sentinel and home all live inside a disposable directory.
"""
import hashlib
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from runtime_free_discovery import HOST, PINS, REV, check
from runtime_free_smoke import audit


def exercise(base, integrity, links):
    with tempfile.TemporaryDirectory(dir=base, prefix="checkout π ") as tmp:
        root = Path(tmp)
        env = dict(PATH="/usr/bin", HOME=tmp, XDG_CACHE_HOME=tmp, GIT_ALLOW_PROTOCOL="",
                   GIT_CONFIG_NOSYSTEM="1", GIT_TERMINAL_PROMPT="0")
        marker = root / "sentinel/keep"
        marker.parent.mkdir()
        marker.write_text("untouched")
        pool = root / "coil/git/checkouts"
        work = pool / "local"
        work.mkdir(parents=True)

        def git(*args):
            return subprocess.check_output(["git", *args], cwd=work, env=env, text=True).strip()

        def run(app, *args, status=0, output=b""):
            result = subprocess.run([app, *args], cwd=root, env=env, capture_output=True, timeout=20)
            assert (result.returncode, result.stdout, result.stderr) == (status, output, b""), result
            assert marker.read_text() == "untouched"

        git("init", "-q")
        (work / "src").mkdir()
        (work / "src/app.coil").write_text("fn main() {}\n")
        git("add", "src")
        git("-c", "user.name=Test", "-c", "user.email=local@example.invalid", "commit", "-qm", "local")
        rev = git("rev-parse", "HEAD")
        tree = git("rev-parse", "HEAD^{tree}")
        (work / "outside").symlink_to(marker.parent)
        for valid in (True, False):
            expected = tree if valid else "1" * 40
            work = work.rename(pool / expected)
            (root / "coil.lock").write_text(f"""# spool lockfile v1

[[package]]
name = 'local'
git = 'https://example.invalid/local/checkout.git'
tag = ''
ref = '{rev}'
rev = '{rev}'
content_hash = '{expected}'
""")
            error = f"integrity mismatch for local: expected {expected}, got {tree}"
            run(integrity, status=0 if valid else 23, output=b"" if valid else error.encode())
            assert work.exists() == valid

        link = root / "link"
        for target in ("sentinel", "missing"):
            run(links, target, "link")
            assert os.readlink(link) == target
        link.unlink()
        link.write_text("regular")
        run(links, "sentinel", "link", status=22)
        assert link.read_text() == "regular"


def gate(base, build, spool, deps, tls):
    assert f"host: {HOST}" in subprocess.check_output(["rustc", "-vV"], text=True)
    assert hashlib.sha256(tls.read_bytes()).hexdigest() == "14e9d0cdec808697f5d6d1579140540a3979d9dd53f18592072110b7d4da008a"
    check(spool, REV)
    roots = ["--root", spool / "src"]
    for name, revision in PINS.items():
        check(deps / name, revision)
        roots.extend(["--root", deps / name / "src"])
    for mode in ("host", "strict"):
        apps = []
        for case in ("integrity", "links"):
            source = base / (case + ".coil")
            source.write_bytes(Path(f"tests/runtime_free_checkout_{case}.coil.in").read_bytes())
            app = base / f"{case}-{mode}"
            flags = ["--allow-env", "--allow-read", "--allow-write", "--allow-exit"]
            if case == "integrity":
                flags.extend(["--allow-exec", "--allow-net", "--allow-dload", "tls",
                              "--dload-trusted", "tls", "--link-static", f"tls={tls}"])
            archive = build / "libcoil.a"
            if mode == "strict":
                archive = base / "missing.a"
                flags.append("--runtime-free")
            subprocess.run([build / "coil", "package", *roots, *flags, "--no-build-cache", source, "-o", app],
                           env=dict(os.environ, COIL_RT_LIB=str(archive)), check=True)
            if mode == "strict":
                audit(app, threaded=False)
            apps.append(app)
        exercise(base, *apps)
        print(mode, "offline populated lock, mismatch cleanup and link replacement passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require assertions")
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:]))

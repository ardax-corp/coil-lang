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


def exercise(base, integrity, links, constraints, canon, root_cons, pin, predicate):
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

        # No transport is opened. The imported resolver only validates
        # fields and emits tab-separated constraints for these cases.
        url = "https://example.invalid/a/foo.git"
        row = f"g\tlocal\t{url}\tlatest\t"
        expected = f"local\t{url}\tlatest\ttest\n"
        run(constraints)
        run(constraints, "p\tlib\tlib d")
        run(constraints, *([row] * 12), output=expected.encode())
        run(constraints, row, "p\tlib\tlib d", row, output=expected.encode())
        run(constraints, *[row.replace("local", f"test{i}") for i in range(20)],
            output="".join(expected.replace("local", f"test{i}") for i in range(20)).encode())
        other = url.replace("foo.git", "bar.git")
        run(constraints, row, row.replace(url, other), status=23,
            output=f"package local: git url mismatch (test wants {url}, test wants {other})".encode())

        revision = "c" * 40
        run(pin, "name π", "latest", "latest", output=b"HEAD")
        run(pin, "name π", "@v1", "@v1", output=b"v1")
        run(pin, "name π", "1", "2")
        run(pin, "name π", "@v1", "@v2", status=23, output="diamond conflict for name π: ".encode())
        run(pin, "name π", "latest", "@" + revision, output=revision.encode())

        # Both url and requirements come from resolver helpers. The
        # predicate borrows them through a second checked call.
        for tag, req, ref, status in (
            ("v1.2.3", "^1.0.0", "", 0), ("v2.1.0", "^1.0.0", "", 23),
            ("broken", "^1.0.0", "", 23), ("1.2.3", "bad", "", 23),
            ("1.2.3", "@HEAD", "HEAD", 0),
        ):
            locked = f"dep\thttps://example.invalid/foo.git\t{tag}\t{rev}\t{tree}\t\t\t{ref}"
            run(predicate, locked, req, ref, status=status)

        library = root / "lib d"
        library.mkdir()
        for count, conflict in ((0, False), (1, False), (12, False), (1, True)):
            fields = "".join(f'one{i} = {{ git = "{url}", version = "1.0.0" }}\n' for i in range(count))
            (root / "coil.toml").write_text('[package]\nname="app"\n[dependencies]\nlib = { path = "lib d" }\n' + fields)
            if conflict:
                fields = fields.replace(url, other)
            (library / "coil.toml").write_text('[package]\nname="lib"\n[dependencies]\n' + fields)
            rows = "".join(f"one{i}\t{url}\t1.0.0\t{name}\n" for name in ("app", "lib") for i in range(count))
            if conflict:
                rows = f"package one0: git url mismatch (app wants {url}, lib wants {other})"
            run(root_cons, str(root), status=23 if conflict else 0, output=rows.encode())

        (root / "dir π").mkdir()
        (root / "alias").symlink_to("dir π")
        run(canon, "alias", output=os.fsencode(root / "dir π"))
        run(canon, "alias/..", output=os.fsencode(root))
        run(canon, "missing", status=23, output=b"cannot resolve missing")
        os.mkdir(os.fsencode(root) + b"/x\x80")
        os.symlink(b"x\x80", os.fsencode(root) + b"/bad")
        run(canon, "bad", output=os.fsencode(root / "x\ufffd"))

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
        for case in ("integrity", "links", "constraints", "canon", "root", "pin", "predicate"):
            source = base / (case + ".coil")
            source.write_bytes(Path(f"tests/runtime_free_checkout_{case}.coil.in").read_bytes())
            app = base / f"{case}-{mode}"
            flags = ["--allow-env", "--allow-read", "--allow-write", "--allow-exit"]
            if case in ("root", "constraints", "pin", "predicate"):
                flags.extend(["--allow-exec", "--allow-net", "--allow-dload", "tls", "--dload-trusted", "tls"])
            if case == "integrity":
                flags.extend(["--allow-exec", "--allow-net", "--allow-dload", "tls",
                              "--dload-trusted", "tls", "--link-static", f"tls={tls}"])
            archive = build / "libcoil.a"
            if mode == "strict":
                archive = base / "missing.a"
                link_map = base / f"{case}.map"
                flags.extend(["--runtime-free", f"--link-arg=-Wl,-Map,{link_map}"])
            subprocess.run([build / "coil", "package", *roots, *flags, "--no-build-cache", source, "-o", app],
                           env=dict(os.environ, COIL_RT_LIB=str(archive)), check=True)
            if mode == "strict":
                audit(app, threaded=False)
                inputs = link_map.read_text()
                assert all(name not in inputs for name in ("libcoil.a", "coil_rt_", "coil_native_run", ".rlib"))
                print(case, "link map clean")
            apps.append(app)
        exercise(base, *apps)
        print(mode, "offline populated lock, mismatch cleanup, link replacement and root constraints passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require assertions")
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:]))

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


def exercise(base, integrity, links, constraints, canon, root_cons, pin, predicate,
             collect, tags, versions, revision, roundtrip, hooks, authors, modules, project_roots, status, search, trusted, projected, dload, library):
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

        for count in (0, 1, 2, 97):
            expected = "prefix\n" + "".join("πA\n" if i % 2 == 0 else "πB\n" for i in range(count))
            run(projected, "π", *(["x"] * count), output=expected.encode())

        def native_row(name, stem, pin):
            return (f"[[package]]\nname='{name}'\ngit='https://example.com/{name}'\n"
                    f"tag='v1'\nrev='abc'\ncontent_hash='ddd'\n[[package.native]]\nstem='{stem}'\nsha256='{pin}'\n")

        lock_rows = (native_row("coil-test", "plugin", "a"*64) + native_row("other", "", "b"*64)
                     + native_row("third", "plugin", "a"*64) + native_row("bad", "bad", "bad"))
        run(dload, "", "")
        run(dload, "[dependencies]\ncoil-test={trusted=true}\ntest={trusted=true}\nother={trusted=false}", lock_rows,
            output=(b"--dload-pin\nplugin=" + b"a"*64 + b"\n--dload-pin\nother=" + b"b"*64
                    + b"\n--dload-trusted\ncoil-test\n--dload-trusted\ntest\n--dload-trusted\nplugin\n"))
        run(dload, "[dependencies]\nbad={trusted=1}", lock_rows, status=23,
            output=b"dependency bad key trusted must be a bool")

        # Match the native row format from manifest::ffi_native_row.
        libdir = root / "native dir"
        libdir.mkdir()
        row = "thing\tthing\t1\tnative dir" + "\t"*9
        run(library, str(root), row, output=b"\n")
        for filename in ("thing.dylib", "thing.so", "thing.dll", "libthing.dylib", "libthing.so"):
            path = libdir / filename
            path.touch()
            run(library, str(root), row, output=(str(path) + "\n").encode())
        direct = root / "direct"
        direct.touch()
        run(library, str(root), row.replace("native dir", "direct"), output=(str(direct) + "\n").encode())

        run(trusted, "")
        deps = "[dependencies]\n"
        run(trusted, deps + 'a={trusted=true}\nb={trusted=1}', status=23,
            output=b"dependency b key trusted must be a bool")
        variants = ("{trusted=true}", "{trusted=false}", '{path="local"}', '"v1"')
        rows = [f"dep{n}={variants[n % 4]}" for n in range(96)]
        run(trusted, deps + "\n".join(rows),
            output="".join(f"dep{n}\n" for n in range(0, 96, 4)).encode())

        kit = root / "kit π"
        kit.mkdir()
        run(status, str(kit), "host", "v1", status=1, output=f"no kit.toml in {kit}".encode())
        (kit / "kit.toml").write_text('triple = "host"\ncoil_build_id = "v1"\n')
        run(status, str(kit), "wrong", "v1", status=1, output=b"kit.toml names host, not wrong")
        run(status, str(kit), "host", "", status=1,
            output=b"this coil does not build for other targets; `spool self-update`")
        run(status, str(kit), "host", "old", status=1,
            output=b"from another coil build; `spool target add host` refreshes it")
        run(status, str(kit), "host", "v1", output=str(kit).encode())

        project = root / "project π"
        project.mkdir()
        run(project_roots, str(project), status=23, output=f"{project}/coil.toml not found".encode())
        (project / "coil.toml").write_text('[package]\nname="app"\n')
        run(project_roots, str(project), output=f"{project}/src\n".encode())
        linked = project / ".spool/deps"
        linked.mkdir(parents=True)
        for name in ("zz", "aa", "zz-copy"):
            src = project / name.split("-")[0]
            src.mkdir(exist_ok=True)
            (linked / name).symlink_to(src)
        prefix = f"{project}/src\n{linked}\n"
        run(project_roots, str(project), output=(prefix + f"{project}/aa\n{project}/zz\n").encode())
        (project / "zz/io").mkdir()
        (project / "zz/text.coil").touch()
        (project / "zz/io/file.coil").touch()
        run(project_roots, str(project), output=(prefix + f"{project}/zz\n{project}/aa\n").encode())

        # Two links name the same dependency. Its paths come after project
        # paths, deduplicated in first-seen order and confined to the checkout.
        (project / "zz/native").mkdir()
        (project / "unrelated").mkdir()
        (project / "zz/coil.toml").write_text(
            '[ffi]\nsearch_paths=["native","native","missing","../unrelated"]')
        run(search, str(project), "", output=f"{project}/zz/native\n".encode())
        run(search, str(project), '[ffi]\nsearch_paths=["lib","lib","foo"]',
            output=f"{project}/lib\n{project}/foo\n{project}/zz/native\n".encode())
        run(search, str(project), '[ffi]\nsearch_paths=["lib",1]', status=23,
            output=b"[ffi] search_paths must be an array of strings")

        run(modules, "", output=b"./src\n")
        run(modules, "[module]\nroots=[]", output=b"./src\n")
        run(modules, '[module]\nroots=["./π","./two"]', output="./π\n./two\n".encode())
        run(modules, "[module]\nroots=[123]", status=23, output=b"[module] roots must be an array of strings")
        for data in ("", "[package]", "[package]\nauthors=[]"):
            run(authors, data)
        run(authors, '[package]\nauthors=["π","two"]', output="π\ntwo\n".encode())
        for value in ('["first",1]', "42"):
            run(authors, "[package]\nauthors=" + value, status=23,
                output=b"[package] authors must be an array of strings")
        names = [f"row{n}" for n in range(100)]
        run(authors, "[package]\nauthors=[" + ",".join(f'"{name}"' for name in names) + "]",
            output="".join(name + "\n" for name in names).encode())

        run(hooks, *(["", "old", "-"] * 100), output=b"+o!" * 100)
        run(tags, "")
        run(tags, "bad", status=23, output=b"expected sha and ref")
        run(tags, "a refs/heads/x")
        run(tags, "a\trefs/tags/vπ\nb refs/tags/vπ^{}\n", output="vπ\tb\n".encode())
        run(tags, "".join(f"{i}  refs/tags/v{i%10}^{{}}\n" for i in range(100)),
            output="".join(f"v{i}\t{90+i}\n" for i in range(10)).encode())

        run(versions, "^1.0.0", "v1.2.3", "v1.5.2", "v1.2.9", output=b"v1.5.2")
        run(versions, "^1.0.0", status=23, output=b"no tag matches requirement ^1.0.0")
        run(versions, "^1.1", "v1.1", "v1.3.4", "v1.3.5-rc", output=b"v1.3.4")
        run(versions, "^2.0", "v1.9.0", "v2.0", "v2.0.1", output=b"v2.0.1")
        run(versions, "^1.0.0", *(f"v1.{i%40}.{i}" for i in range(100)), output=b"v1.39.79")
        run(versions, "bad", "v1.2.3", status=23, output=b"invalid integer")

        git("init", "-q")
        (work / "src").mkdir()
        (work / "src/app.coil").write_text("fn main() {}\n")
        git("add", "src")
        git("-c", "user.name=Test", "-c", "user.email=local@example.invalid", "commit", "-qm", "local")
        rev = git("rev-parse", "HEAD")
        tree = git("rev-parse", "HEAD^{tree}")
        # Only the isolated Git helper may use the file transport. Exercise
        # a fresh checkout, an existing tree, failure and recovery.
        cache = root / "revision cache π"
        cache.mkdir()
        offline = dict(env, GIT_ALLOW_PROTOCOL="file", HOME=str(cache),
                       XDG_CACHE_HOME=str(cache), LC_ALL="C")
        checkout = cache / "coil/git/checkouts"
        for ref in (rev, "HEAD", "missing", "HEAD"):
            url = work.as_uri()
            r = subprocess.run([revision, url, ref], cwd=cache, env=offline,
                               capture_output=True, timeout=20)
            if ref == "missing":
                assert r.returncode == 23 and b"missing" in r.stderr, r
                assert r.stdout == f"git checkout of {url} at missing failed (exit 4)".encode(), r
            else:
                assert (r.returncode, r.stdout, r.stderr) == (0, tree.encode(), b""), r
            assert (checkout / tree / "src/app.coil").read_text() == "fn main() {}\n"
            assert not list(checkout.glob(".tmp-*"))
        # The populated writer preserves native blocks. The plain serializer
        # forwards empty defaults through several typed wrappers.
        lock = root / "coil.lock"
        rows = "".join(f"[[package]]\nname = '{name}'\ngit = '{url}'\ntag = 'v1.0.0'\n"
                       f"rev = '{rev}'\ncontent_hash = '{tree}'\n\n" for name in ("zz", "aa"))
        native = '[[package.native]]\nstem = "libfoo"\nsha256 = "' + "c"*64 + '"\n'
        for suffix in ("", native):
            lock.write_text("# spool lockfile v1\n\n" + rows + suffix)
            for _ in range(2):
                r = subprocess.run([roundtrip], cwd=root, env=env, capture_output=True, timeout=15)
                assert (r.returncode, r.stderr) == (0, b""), r
                assert r.stdout.index(b"name = 'aa'") < r.stdout.index(b"name = 'zz'")
                assert b"[[package.native]]" not in r.stdout
                assert lock.read_bytes().count(b"[[package.native]]") == int(bool(suffix))
                if suffix:
                    assert b"c"*64 in lock.read_bytes()
                else:
                    assert lock.read_bytes() == r.stdout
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

        # Both returned vectors outlive the scan. Only an unsatisfied
        # lock should put the package on the work list.
        dep = f'local = {{ git = "{url}", version = "^1.0.0" }}\n'
        (root / "coil.toml").write_text('[package]\nname="app"\n[dependencies]\nlib = { path = "lib d" }\n' + dep)
        manifest = '[package]\nname="lib"\n[dependencies]\n' + dep
        (library / "coil.toml").write_text(manifest)
        checkout = pool / tree
        checkout.mkdir()
        (checkout / "coil.toml").write_text('[package]\nname="local"\n[dependencies]\n')
        (root / "coil.lock").unlink()
        for tag in (None, "v1.2.3", "v2.0.0"):
            if tag:
                (root / "coil.lock").write_text(
                    f"# spool lockfile v1\n\n[[package]]\nname = 'local'\ngit = '{url}'\n"
                    f"tag = '{tag}'\nrev = '{rev}'\ncontent_hash = '{tree}'\n")
            rows = "".join(f"cons:local\t{url}\t^1.0.0\t{name}\n" for name in ("app", "lib"))
            if tag != "v1.2.3":
                rows += f"todo:local\t{url}\n"
            run(collect, str(root), output=rows.encode())
        (library / "coil.toml").write_text(manifest.replace(url, other))
        run(collect, str(root), status=23,
            output=f"package local: git url mismatch (app wants {url}, lib wants {other})".encode())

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


def check_products(base, build, stdlib):
    # Retain the first prefix across repeated calls. The other lane is
    # read immediately. Failed calls must leave both old slots droppable.
    src = base / "product.coil"
    original = Path("tests/runtime_free_row_product.coil.in").read_text()
    src.write_text(original)
    cmd = [build / "coil", "package", "--root", stdlib, "--allow-exit", "--no-build-cache", src]
    strict = dict(os.environ, COIL_RT_LIB=str(base / "missing.a"))
    for mode in ("host", "strict"):
        exe = base / f"product-{mode}"
        if mode == "host":
            env = dict(os.environ, COIL_RT_LIB=str(build / "libcoil.a"))
        else:
            env = strict
            cmd.append("--runtime-free")
        subprocess.run([*cmd, "-o", exe], env=env, check=True)
        if mode == "strict":
            audit(exe, threaded=False)
        for args in ([], ["a"], ["π", "λ", "x"], ["a", "stop"], ["stop"], list(map(str, range(100)))):
            expected = "".join("r:" + a for a in args if a != "stop")
            expected += "error:stop" if "stop" in args else "l:" + args[0] if args else ""
            out = subprocess.run([exe, *args], env={}, cwd=base, capture_output=True, timeout=10)
            assert (out.returncode, out.stdout, out.stderr) == (23 if "stop" in args else 0, expected.encode(), b""), out

    cc = base / "product-cc"
    subprocess.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    faults = dict(strict, CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
                  RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))
    probe = base / "product-probe"
    subprocess.run([*cmd, "-o", probe], check=True, env=faults)
    # Six allocations per successful pair, one for an error, and a
    # discarded write per printed field. Inject failure at each position.
    for args in (["a", "b", "c"], ["a", "stop"], ["stop"]):
        writes = []
        for a in args:
            if a == "stop":
                writes.extend([None, b"error:stop"])
            else:
                writes.extend([None] * 6 + [("r:" + a).encode()])
        status = 23 if "stop" in args else 0
        if not status:
            writes.append(b"l:a")
        for n in range(len(writes) + 2):
            run = subprocess.run([probe, *args], cwd=base, capture_output=True, timeout=10,
                                 env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1", RF_RECORD_EXIT="1"))
            fatal = 0 < n <= len(writes) and writes[n-1] is None
            expected = b"".join(w for j, w in enumerate(writes, 1) if w and j != n and (not fatal or j < n))
            assert (run.returncode, run.stdout, run.stderr) == (1 if fatal else status, expected, b""), (n, run)
    src.write_text(original.replace("return (left, right);", "return (source, right);"))
    out = subprocess.run([*cmd, "-o", base / "loan"], env=strict, capture_output=True)
    assert out.returncode and b"independently owned fields" in out.stderr and not (base / "loan").exists(), out
    print("Repeated products, 33 allocation failures and input rejection passed")


def gate(base, build, spool, deps, tls):
    assert f"host: {HOST}" in subprocess.check_output(["rustc", "-vV"], text=True)
    assert hashlib.sha256(tls.read_bytes()).hexdigest() == "14e9d0cdec808697f5d6d1579140540a3979d9dd53f18592072110b7d4da008a"
    check(spool, REV)
    check_products(base, build, deps / "stdlib/src")
    roots = ["--root", spool / "src"]
    for name, revision in PINS.items():
        check(deps / name, revision)
        roots.extend(["--root", deps / name / "src"])
    for mode in ("host", "strict"):
        apps = []
        for case in ("integrity", "links", "constraints", "canon", "root", "pin", "predicate",
                     "collect", "tags", "versions", "revision", "roundtrip", "hooks", "authors",
                     "modules", "project_roots", "status", "search", "trusted", "projected", "dload", "library"):
            source = base / (case + ".coil")
            source.write_bytes(Path(f"tests/runtime_free_checkout_{case}.coil.in").read_bytes())
            app = base / f"{case}-{mode}"
            flags = ["--allow-env", "--allow-read", "--allow-write", "--allow-exit"]
            if case not in ("links", "canon"):
                flags.extend(["--allow-exec", "--allow-net", "--allow-dload", "tls", "--dload-trusted", "tls"])
            if case in ("integrity", "status"):
                flags.extend(["--link-static", f"tls={tls}"])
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
                if case in ("tags", "hooks", "trusted", "projected", "library"):
                    # Test both text lanes, watched replacements and the failure
                    # arm. The adapter verifies that all owners have drained.
                    env = dict(os.environ, COIL_RT_LIB=str(archive),
                               CC_x86_64_unknown_linux_gnu=str(base / "product-cc"), RF_OBJCOPY="objcopy",
                               RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))
                    probe = base / f"{case}-probe"
                    subprocess.run([build / "coil", "package", *roots, *flags[:-1],
                                    "--no-build-cache", source, "-o", probe], env=env, check=True)
                if case == "projected":
                    # Ordinary return. The test adapter checks all owners
                    # have drained even if a later allocation fails.
                    lines = [s.encode() for s in ("prefix\n", "πA\n", "πB\n", "πA\n")]
                    for n in range(38):
                        result = subprocess.run([probe, "π", "1", "2", "3"], cwd=base, timeout=10,
                                                capture_output=True, env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1"))
                        code, output = 0, lines
                        if 1 <= n <= 36:
                            if n >= 30 and n % 2 == 0:  # Discarded write failed.
                                j = (n - 30) // 2
                                output = lines[:j] + lines[j + 1:]
                            else:
                                code, output = 1, lines[:max(0, (n - 29) // 2)]
                        assert (result.returncode, result.stdout, result.stderr) == (code, b"".join(output), b""), (n, result)
                    print("36 projected row allocation failures passed")
                if case == "library":
                    (base / "dir").mkdir()
                    row = "thing\tthing\t1\tdir" + "\t"*9
                    for n in range(118):
                        result = subprocess.run([probe, base, row], cwd=base, timeout=10,
                                                capture_output=True, env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1"))
                        code = 0 if n in (0, 116, 117) else 1
                        output = b"\n" if n in (0, 117) else b""
                        assert (result.returncode, result.stdout, result.stderr) == (code, output, b""), (n, result)
                    print("116 native library search allocation failures passed")
                if case == "trusted":
                    # A second retained lookup follows a successful append.
                    # Only the final discarded write can fail nonfatally.
                    for flag, count, status, expected in (
                        ("false", 119, 0, b"a\n"),
                        ("1", 120, 23, b"dependency b key trusted must be a bool"),
                    ):
                        arg = "[dependencies]\na={trusted=true}\nb={trusted=" + flag + "}"
                        for n in range(count + 2):
                            result = subprocess.run([probe, arg], cwd=base, timeout=10, capture_output=True,
                                                    env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1", RF_RECORD_EXIT="1"))
                            code = status if n in (0, count, count + 1) else 1
                            output = expected if n in (0, count + 1) else b""
                            assert (result.returncode, result.stdout, result.stderr) == (code, output, b""), (n, result)
                    print("239 nested lookup allocation failures passed")
                if case == "hooks":
                    # Each visit allocates two result lanes, then writes a
                    # marker. Only discarded write failures are recoverable.
                    for n in range(11):
                        r = subprocess.run([probe, "", "old", "-"], cwd=base, capture_output=True,
                                           timeout=10, env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1"))
                        expected = b"+o!"
                        code = 0
                        if n in (3, 6, 9):
                            expected = expected[:n//3-1] + expected[n//3:]
                        elif 0 < n < 10:
                            code, expected = 1, expected[:n//3]
                        assert (r.returncode, r.stdout, r.stderr) == (code, expected, b""), (n, r)
                    print("9 repeated product allocation failures passed")
                if case == "tags":
                    for arg, count, status, expected in (
                        ("a\trefs/tags/vπ\nb refs/tags/vπ^{}\n", 45, 0, "vπ\tb\n".encode()),
                        ("bad", 6, 23, b"expected sha and ref"),
                        ("a refs/heads/x", 10, 0, b""),
                    ):
                        for n in range(count + 2):
                            result = subprocess.run([probe, arg], cwd=base, timeout=10, capture_output=True,
                                                    env=dict(RF_FAULT=str(n), RF_PARSE_CASE="1", RF_RECORD_EXIT="1"))
                            # Only the discarded write result is nonfatal.
                            code = status if n in (0, count + 1) or n == count and expected else 1
                            output = expected if n in (0, count + 1) else b""
                            assert (result.returncode, result.stdout, result.stderr) == (code, output, b""), (n, result)
                    print("61 tag parser allocation failures passed")
            apps.append(app)
        exercise(base, *apps)
        print(mode, "offline populated lock, mismatch cleanup, link replacement and root constraints passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require assertions")
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:]))

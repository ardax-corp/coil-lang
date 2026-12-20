"""Native width app using Spool's actual cli dependency and direct native link checks."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit
from runtime_free_spool import SPOOL, STDLIB, EXT, dependencies

CLI = "b1f3e28841c0638cbce72f1c7a1d7f71630bbb20"


def vector_result_faults(probe, home):
    # Allocate the first row, then succeed, raise a literal or raise a concatenation.
    for last, text in [("a=1", "π:🍎a:1"), ("bad", "usage"), ("oops", "fail:oops"),
                       ("none", "no separator")]:
        ok = last == "a=1"
        for failure in range(14 if ok else 9):
            result = subprocess.run([probe, "π=🍎", last], cwd=home, capture_output=True, timeout=20,
                                    env={"RF_FAULT": str(failure), "RF_PARSE_CASE": "1"})
            status, out = (0 if ok else 2), text
            if 1 <= failure <= (11 if ok else 7):
                status, out = 1, ""
            elif failure:
                out = {8: "", 12: "a:1", 13: "π:🍎"}[failure]
            assert (result.returncode, result.stdout, result.stderr) == (status, out.encode(), b""), result


def split_checks(hosted, strict, probe, home):
    cases = [[], ["no match"], ["="], ["=right", "left="],
             ["a=b=c", "α=🍎", "missing", "a=b"], ["x"*4096+"=y"],
             ["α=π", "", "=x", "none", "a=b=c"]*100]
    for args in cases:
        out = "".join(b+a+b for a, sep, b in (s.partition("=") for s in args) if sep).encode()
        for app in (hosted, strict):
            r = subprocess.run([app,*args],cwd=home,env={},capture_output=True,timeout=30)
            assert (r.returncode,r.stdout,r.stderr)==(0,out,b""), (app,args[:2],r)
    for fault in range(11):
        # Two slice owners per match, followed by three temporary output buffers.
        r = subprocess.run([probe,"a=b","none","x=y"],cwd=home,capture_output=True,timeout=20,
                           env={"RF_SPLIT_CASE":"1","RF_FAULT":str(fault)})
        expected = list(b"babyxy")
        if fault in (1,2,6,7):
            expected = expected[:0 if fault<=2 else 3]
        elif fault:
            del expected[fault-3 if fault<=5 else fault-5]
        assert (r.returncode,r.stdout,r.stderr)==(int(fault in (1,2,6,7)),bytes(expected),b""), (fault,r)
    print("Seven split comparisons, ten allocation failures and balanced releases passed")


def gate(base, build, stdlib, spool, library, host):
    for path, revision in ((stdlib, STDLIB), (library, CLI)):
        assert subprocess.check_output(["git", "-C", path, "rev-parse", "HEAD"], text=True).strip() == revision
        dest = base / ("stdlib" if path == stdlib else "cli")
        shutil.copytree(path / "src", dest / "src")
        shutil.copyfile(path / "coil.toml", dest / "coil.toml")
    assert hashlib.sha256(spool.read_bytes()).hexdigest() == SPOOL[host]
    root = base / "app"
    (root / "src").mkdir(parents=True)
    manifest = Path("scripts/fixtures/runtime_free_spool/app/coil.toml").read_text()
    (root / "coil.toml").write_text(manifest.replace('rules = { path = "../display rules" }',
                                                   'cli = { path = "../cli" }').replace('labeler', 'width'))
    shutil.copyfile("tests/runtime_free_width.coil.in", root / "src/main.coil")
    home = base / "home"
    home.mkdir()
    cli = build / ("coil" + EXT)
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COIL", "SPOOL"))}
    env.update(HOME=str(home), USERPROFILE=str(home), COIL_HOME=str(home / ".coil"),
               XDG_CACHE_HOME=str(home / "cache"), SPOOL_IGNORE_SCRIPTS="1",
               COIL=str(cli), COIL_RT_LIB=str(build / "libcoil.a"))
    subprocess.run([spool, "install"], cwd=root, env=env, check=True)
    plan = json.loads(subprocess.check_output([spool, "flags", "--json", "--for", "build", "--native"],
                                              cwd=root, env=env))
    assert root.samefile(plan["root"]) and cli.samefile(plan["coil"])
    assert (plan["mode"], plan["kind"]) == ("native", "app")
    flags = plan["flags"] + plan["package"]
    assert any(f == "--root" and (base / "cli/src").samefile(flags[i + 1]) for i, f in enumerate(flags))
    hosted, strict, native, wrapper = [base / (name + EXT) for name in ("hosted", "strict", "native", "link")]
    subprocess.run([spool, "build", "--native", "-o", hosted], cwd=root, env=env, check=True)
    subprocess.run(["rustc", "--edition=2024", "tests/support/runtime_free_link.rs", "-o", wrapper], check=True)
    hosted_env = env.copy()
    env.update(COIL_RT_LIB=str(base / "missing.a"), LINK_REPORT=str(base))
    env["CC_" + host.replace("-", "_")] = str(wrapper)

    def package(entry, app, *extra):
        subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", *extra,
                        entry, "-o", app], cwd=root, env=env, check=True)
        audit(app, threaded=False)
        dependencies(app)
        assert (base / "linked.bin").read_bytes() == app.read_bytes()
        link = (base / "link.map").read_text(errors="replace")
        assert "coil_bootstrap_rf_main" in link
        assert not re.search(r"libcoil\.a|\.rlib\b|coil_rt_|__rust_|rust_eh_personality|winpthread", link, re.I)

    package(plan["entry"], strict)
    dependencies(hosted)
    for args, expected in [([], "usage"), (["🍎"], "🍎: wide\n"), (["\u0301"], "\u0301: zero\n"),
                           (["π"], "π: narrow\n"), (["e\u0301"], "e\u0301: narrow\n"),
                           ([""], ": zero\n"), (["ab"], "ab: wide\n"), (["界"], "界: wide\n"),
                           (["A"], "A: narrow\n"), (["x", "y"], "usage")]:
        for app in (hosted, strict):
            result = subprocess.run([app, *args], cwd=home, env={}, capture_output=True, timeout=20)
            assert (result.returncode, result.stdout, result.stderr) == (
                0 if len(args) == 1 else 64, expected.encode(), b""), result
    print(host, "ten Spool width comparisons passed")

    fault_cc = base / ("fault" + EXT)
    probe = base / ("probe" + EXT)
    subprocess.run(["rustc", "--edition=2024", "tests/support/runtime_free_cc.rs", "-o", fault_cc], check=True)
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    tools = sysroot / "lib" / "rustlib" / host / "bin"
    faults = dict(env, RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()),
                  RF_OBJCOPY="objcopy" if EXT else str(tools / "llvm-objcopy"))
    faults["CC_" + host.replace("-", "_")] = str(fault_cc)
    subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", plan["entry"],
                    "-o", probe], cwd=root, env=faults, check=True)
    for failure in range(5):
        result = subprocess.run([probe, "界"], cwd=home, env={"RF_FAULT": str(failure)},
                                capture_output=True, timeout=20)
        assert result.returncode == int(failure in (1, 2, 3)) and not result.stderr, result
        assert result.stdout == (b"" if failure else "界: wide\n".encode()), result
    print(host, "balanced app allocations on success and four injected failures")

    # Keep a live owned vector across a checked read in a helper. Its backing
    # block, ownership link and string must all be released, even on error.
    index = root / "src/index.coil"
    shutil.copyfile("tests/runtime_free_index.coil.in", index)
    subprocess.run([cli, "package", *flags, "--no-build-cache", index, "-o", hosted],
                   cwd=root, env=hosted_env, check=True)
    package(index, native)
    subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free",
                    index, "-o", probe], cwd=root, env=faults, check=True)
    for arg, offset in [("a", -1), ("", 0), ("a", 0), ("a", 1), ("a", 2),
                        ("🍎", 0), ("🍎", 1), ("🍎", 3), ("🍎", 4)]:
        data = arg.encode()
        results = []
        for app in (hosted, native, probe):
            r = subprocess.run([app, arg, *(["x"] * (offset + 1))], cwd=home, timeout=20,
                               env={"RF_INDEX_CASE": "1", "RF_FAULT": "0"}, capture_output=True)
            results.append((r.returncode, r.stdout, r.stderr))
        assert results[0] == results[1] == results[2], results
        if 0 <= offset < len(data):
            assert results[0] == (data[offset], b"", b""), results
        else:
            assert results[0][:2] == (1, b"") and results[0][2].startswith(
                b"panic: index out of bounds at "), results
    print(host, "nine checked string index comparisons and allocation balances passed")

    split = root / "src/split.coil"
    shutil.copyfile("tests/runtime_free_split.coil.in", split)
    subprocess.run([cli, "package", *flags, "--no-build-cache", split, "-o", hosted],
                   cwd=root, env=hosted_env, check=True)
    package(split, native)
    subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free",
                    split, "-o", probe], cwd=root, env=faults, check=True)
    split_checks(hosted, native, probe, home)

    # Both the named archive and the extra linker argument are necessary.
    cc = os.getenv("CC", "cc")
    for name, code in [("rules", "extern int64_t offset(void); int64_t app_weight(int64_t x){return x+offset();}"),
                       ("offset", "int64_t offset(void){return 259;}")]:
        (base / (name + ".c")).write_text("#include <stdint.h>\n" + code + "\n")
        subprocess.run([cc, "-c", name + ".c"], cwd=base, check=True)
    archive = base / "librules.a"
    subprocess.run(["ar", "rcs", archive, "rules.o"], cwd=base, check=True)
    src = root / "src/native.coil"
    src.write_text('extern "rules" { fn app_weight(int x) -> int; }\nuse env::exit;\n'
                   'fn main() { if app_weight(4294967296) != 4294967555 { exit(25); } }\n')
    extra = ["--allow-dload", "rules", "--dload-trusted", "rules", "--link-static", "rules=" + str(archive),
             "--link-arg", base / "offset.o"]
    package(src, native, *extra)
    subprocess.run([native], check=True, env={}, cwd=home, timeout=20)
    assert "app_weight" in (base / "link.map").read_text(errors="replace")
    for fixture, cases in [
        ("vectors", [([], 23, ""), (["-v", "run", *list("12345678")], 0, "run12345678-v"),
                     (["-q", "-v", "🍎", "π", ""], 0, "🍎π-q-v"),
                     (["-q", "run", *(["a"] * 513)], 0, "run" + "a" * 513 + "-q")]),
        ("slice_rows", [([], 0, ""), (["aπ"], 0, ":a??"), (["🍎", "", "xy"], 0, ":????::xy"),
                        (["aπ🍎z"] * 50, 0, ":a??????z" * 50), (["z" * 256], 0, ":" + "z" * 256)]),
        ("rows", [([], 0, ""), (list("0123456789"), 0, "".join("r:" + s for s in "0123456789")),
                  (["α", "x", "🍎"] * 100, 0, "r:αr:xr:🍎" * 100)]),
        ("span", [([], 85, ""), (["apple", "q"], 86, ""), (["π🍎", "🍎"], 26, ""),
                  (["π🍎", "π"], 2, ""), (["", ""], 0, ""), (["aaaab", "ab"], 35, "")]),
        ("result", [([], 75, ""), (["hello", "π"], 3, ""), (["err🍎"], 1, "err🍎")]),
        ("vec_result", [([], 0, ""), (["a=1","π=🍎"], 0, "a:1π:🍎"),
                        (["a=b","bad"], 2, "usage"), (["oops"], 2, "fail:oops"),
                        (["x=y","none"], 2, "no separator"),
                        (["x=y"] * 256, 0, "x:y" * 256)]),
    ]:
        src.write_bytes(Path(f"tests/runtime_free_{fixture}.coil.in").read_bytes())
        subprocess.run([cli, "package", *flags, "--no-build-cache", src,
                        "-o", hosted], cwd=root, env=hosted_env, check=True)
        package(src, native)
        for args, status, output in cases:
            for app in (hosted, native):
                result = subprocess.run([app, *args], cwd=home, env={}, capture_output=True, timeout=20)
                assert (result.returncode, result.stdout, result.stderr) == (status, output.encode(), b""), result
        if fixture == "vec_result":
            subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                            "-o", probe], cwd=root, env=faults, check=True)
            vector_result_faults(probe, home)
        if fixture == "slice_rows":
            subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                            "-o", probe], cwd=root, env=faults, check=True)
            # Source, four slices, one block and four owners, then four writes.
            for failure in range(15):
                result = subprocess.run([probe, "aπ"], cwd=home, capture_output=True, timeout=20,
                                        env={"RF_FAULT": str(failure), "RF_PARSE_CASE": "1"})
                chunks = list(b":a??")
                if failure > 10:
                    del chunks[failure - 11]
                expected = (1, b"") if 1 <= failure <= 10 else (0, bytes(chunks))
                assert (result.returncode, result.stdout, result.stderr) == (*expected, b""), result
        if fixture == "rows":
            subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                            "-o", probe], cwd=root, env=faults, check=True)
            for failure in range(33):
                result = subprocess.run([probe, *cases[1][0]], cwd=home, capture_output=True, timeout=20,
                                        env={"RF_FAULT": str(failure), "RF_ROW_CASE": "1"})
                chunks = ["r:" + s for s in cases[1][0]]
                if failure > 22:
                    del chunks[failure - 23]
                expected = (1, b"") if 1 <= failure <= 22 else (0, "".join(chunks).encode())
                assert (result.returncode, result.stdout, result.stderr) == (*expected, b""), result
        if fixture == "vectors":
            subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                            "-o", probe], cwd=root, env=faults, check=True)
            for failure in range(14):
                result = subprocess.run([probe, *cases[1][0]], cwd=home, capture_output=True, timeout=20,
                                        env={"RF_FAULT": str(failure), "RF_VECTOR_CASE": "1"})
                chunks = ["run", *list("12345678"), "-v"]
                if failure > 3:
                    del chunks[failure - 4]
                expected = (1, b"") if 1 <= failure <= 3 else (0, "".join(chunks).encode())
                assert (result.returncode, result.stdout, result.stderr) == (*expected, b""), result
    print(host, "vector ownership, injected failures and tagged results passed")
    # Exercise the classified ABI and ordered cleanup on every native host.
    subprocess.run([cc, "-c", "tests/support/runtime_free_native.c", "-o", base / "extra.o"], check=True)
    subprocess.run(["ar", "rcs", archive, "extra.o"], cwd=base, check=True)
    for fixture, expected, inputs in [
        ("guard", b"", []), ("flags", b"", []), ("table", b"", []), ("native", b"", extra), ("group", b"", []), ("args_fallback", b"", []),
        ("atomic", b"", []), ("capacity", b"", []),
        ("buffer", b"", []), ("static", b"ISPRYEBDCA", []), ("cleanup", b"SYABNBBE", []),
    ]:
        src.write_bytes(Path(f"tests/runtime_free_{fixture}.coil.in").read_bytes())
        subprocess.run([cli, "package", *flags, "--no-build-cache", *inputs, src,
                        "-o", hosted], cwd=root, env=hosted_env, check=True)
        package(src, native, *inputs)
        for app in (hosted, native):
            for _ in range(3):
                result = subprocess.run([app], cwd=home, env={}, capture_output=True, timeout=20)
                assert (result.returncode, result.stdout, result.stderr) == (0, expected, b""), result
            if fixture == "args_fallback":
                bad = subprocess.run([app, "π", "bad"], cwd=home, env={}, capture_output=True, timeout=20)
                assert (bad.returncode, bad.stdout, bad.stderr) == (31, b"", b""), bad
            if fixture == "static":
                failed = subprocess.run([app, "fail"], cwd=home, env={}, capture_output=True, timeout=20)
                assert (failed.returncode, failed.stdout, failed.stderr) == (37, b"I", b""), failed
    print(host, "typed native calls and ordered cleanup passed")
    marker = base / "link.argv"
    marker.unlink()
    body = src.read_text()
    static = Path("tests/runtime_free_static.coil.in").read_text()
    atomic = Path("tests/runtime_free_atomic.coil.in").read_text()
    capacity = Path("tests/runtime_free_capacity.coil.in").read_text()
    buffer = Path("tests/runtime_free_buffer.coil.in").read_text()
    guard = Path("tests/runtime_free_guard.coil.in").read_text()
    rows = Path("tests/runtime_free_rows.coil.in").read_text()
    merged = Path("tests/runtime_free_slice_rows.coil.in").read_text()
    for change, diagnostic in [
        (split.read_text().replace("let (k,v)=parts;", "let (k,v)=parts; saved.push(k);")
             .replace("let i=1;", "let saved: Vec<string> = Vec::new(); let i=1;"), b"unsupported"),
        (guard.replace("checked(6) != 6 { exit(18)", "checked(10) != 10 { exit(18)"),
         b"conflicting constant arguments"),
        # Literal panics now lower. A specialized helper that always panics
        # still has no supported return frame and must fail before linking.
        (guard.replace("checked(6)", "checked(5)"), b"checked: invalid result frame"),
        (rows.replace("fn main()", "fn escape(string s) { let _=write(stdout(),to_bytes(s)); }\nfn main()")
             .replace("let _=write(stdout(),to_bytes(rows[j]));", "escape(rows[j]);"), b"may escape"),
        (merged.replace("out.push(piece);", "out.push(piece); out.push(s);"), b"unsupported"),
        (atomic.replace("fn main() {", "fn read_cell(Atomic a) -> int { return a.load(); } fn main() {")
             .replace("flag.load()", "read_cell(flag)"), b"unsupported object lifetime"),
        (capacity.replace("256 * 32", "256 * 256"), b"initializer"),
        (buffer.replace("cells.set(0,", "cells.set(2,"), b"initializer"),
        (buffer.replace("alias.get(1)", "alias.get(2)"), b"unsupported"),
        (buffer.replace("alias.set(1,", "alias.set(2,"), b"unsupported"),
        (static.replace("store[1] =", "store[4] ="), b"static vector"),
        (static.replace("store[1] =", "let alias = store; store[1] =").replace("store.len()", "alias.len()"),
         b"static vector"),
        (static.replace("return Vec::new();", 'panic("failed"); return Vec::new();'), b"initializer"),
    ]:
        src.write_text(change)
        result = subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                                 "-o", base / "unsafe"], cwd=root, env=env, capture_output=True)
        assert result.returncode and diagnostic in result.stderr and not marker.exists(), result
    src.write_text(body.replace("a.id < b.id", "10 / id > 5"))
    result = subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", src,
                             "-o", base / "unsafe"], cwd=root, env=env, capture_output=True)
    assert result.returncode and b"potentially unwinding" in result.stderr and not marker.exists(), result
    src.write_text('extern "rules" { fn app_weight(int x) -> string; }\n'
                   'fn main() { let _ = app_weight(1); }\n')
    result = subprocess.run([cli, "package", *flags, "--no-build-cache", "--runtime-free", *extra, src,
                             "-o", base / "bad"], cwd=root, env=env, capture_output=True)
    assert result.returncode and b"ExternCall" in result.stderr and not marker.exists(), result
    print(host, "archive, additional object and pre-link rejection passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require Python assertions")
    rust = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line[6:] for line in rust.splitlines() if line.startswith("host: "))
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:]), host)

"""GNU Linux x64. Run from repo root with BUILD, DEPS and a pinned hosted SPOOL."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

from runtime_free_spool import SPOOL, STDLIB, check_link, dependencies


def gate(base, build, deps, spool):
    host = "x86_64-unknown-linux-gnu"
    assert hashlib.sha256(spool.read_bytes()).hexdigest() == SPOOL[host]
    for name, revision in [("toml", "ab540479e25b092e5b90ae66a174946e6c7836c4"), ("stdlib", STDLIB)]:
        lib = deps / name
        assert sp.check_output(["git", "-C", lib, "rev-parse", "HEAD"], text=True).strip() == revision
        shutil.copytree(lib / "src", base / name / "src")
        shutil.copyfile(lib / "coil.toml", base / name / "coil.toml")
    root, home, report = base / "app", base / "home", base / "report"
    shutil.copytree("scripts/fixtures/runtime_free_toml", root)
    home.mkdir()
    report.mkdir()
    cli = build / "coil"
    env = {k:v for k,v in os.environ.items() if not k.startswith(("COIL", "SPOOL"))}
    env.update(HOME=str(home), USERPROFILE=str(home), COIL_HOME=str(home / ".coil"),
               XDG_CACHE_HOME=str(home / "cache"), SPOOL_IGNORE_SCRIPTS="1",
               COIL=str(cli), COIL_RT_LIB=str(build / "libcoil.a"))
    sp.run([spool, "install"], cwd=root, env=env, check=True)
    plan = json.loads(sp.check_output([spool, "flags", "--json", "--for", "build", "--native"],
                                      cwd=root, env=env))
    print(json.dumps(plan))
    assert Path(plan["root"]).samefile(root) and Path(plan["coil"]).samefile(cli)
    assert (plan["mode"], plan["kind"], plan["for"]) == ("native", "app", "build")
    assert (root / plan["entry"]).samefile(root / "src/main.coil")
    flags = plan["flags"] + plan["package"]
    assert any(f == "--root" and (root / flags[i+1]).samefile(base / "toml/src")
               for i,f in enumerate(flags))
    ordinary, hosted, strict = (base / name for name in ("ordinary", "hosted", "strict"))
    sp.run([spool, "build", "--native", "-o", ordinary], cwd=root, env=env, check=True)
    cmd = [cli, "package", *flags, "--no-build-cache", plan["entry"]]
    sp.run([*cmd, "-o", hosted], cwd=root, env=env, check=True)
    wrapper = base / "link"
    sp.run(["rustc", "--edition=2024", "tests/support/runtime_free_link.rs", "-o", wrapper], check=True)
    strict_env = dict(env, COIL_RT_LIB=str(base / "absent.a"), LINK_REPORT=str(report),
                      CC_x86_64_unknown_linux_gnu=str(wrapper))
    sp.run([*cmd, "--runtime-free", "-o", strict], cwd=root, env=strict_env, check=True)
    check_link(report, strict, host, threaded=False,
               defines=("-D_DEFAULT_SOURCE", "-D_POSIX_C_SOURCE=200809L"))
    for app in (ordinary, hosted, strict):
        dependencies(app)
    tests = [(None,3), (b"",0), (b"x=[",2), (b"a=1\na=2",2),
             (b'x="\xff"',2), (b'k="""one\ntwo"""\nx=[{i=1},[2.25,nan]]',0),
             ((root/"coil.toml").read_bytes(),0), ((deps/"stdlib/coil.toml").read_bytes(),0),
             (b"\n".join(f"k{i}={i}".encode() for i in range(80)),0)]
    for idx,(data,code) in enumerate(tests):
        path = base / f"input π {idx}.toml"
        if data is not None:
            path.write_bytes(data)
        for app in (ordinary, hosted, strict):
            run = sp.run([app,path],env={},cwd=home,capture_output=True,timeout=10)
            assert (run.returncode,run.stdout,run.stderr)==(code,b"",b""), (idx,app,run)
    print(len(tests), "TOML inputs matched ordinary Spool, hosted and strict AOT")
    # The same generated flags and missing archive, with an allocator probe
    # that checks the live set immediately before the language exit.
    probe, cc = base / "probe", base / "fault-cc"
    sp.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    fault_env = dict(env, COIL_RT_LIB=str(base / "absent.a"),
                     CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
                     RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))
    sp.run([*cmd, "--runtime-free", "-o", probe], cwd=root, env=fault_env, check=True)
    cases = [(b"a=1", 0, 38),
             (b'k="""long' + bytes([92, 10]) + b'   escape"""\na=[{x=2},[0.25,nan]]\n', 0, 102),
             (b"x=[", 2, 33), (b"x=1\nx=2", 2, 47)]
    path = base / "probe.toml"
    for data, code, count in cases:
        path.write_bytes(data)
        for n in range(count + 2):
            run = sp.run([probe, path], cwd=home, timeout=10, capture_output=True,
                         env=dict(RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT=str(n)))
            expected = 1 if 1 <= n <= count else code
            assert (run.returncode, run.stdout, run.stderr) == (expected, b"", b""), (data, n, run)
    print(sum(count for _, _, count in cases), "allocation failure checks passed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        gate(Path(folder), *(Path(a).resolve() for a in sys.argv[1:]))

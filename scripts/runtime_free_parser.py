"""Linux x64 regressions. Run at repo root with BUILD and DEPS."""
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile
import time

from runtime_free_discovery import check_allocations
from runtime_free_smoke import audit


def check_files(base, build, deps, src, name, before, after):
    for strict in (False, True):
        folder = base / f"{name}-{strict}"
        folder.mkdir()
        (folder / "directory").mkdir()
        for filename, data in before.items():
            (folder / filename).write_bytes(data)
        exe = base / f"{name}-{strict}.bin"
        archive = base / "missing.a" if strict else build / "libcoil.a"
        sp.run([build / "coil", "package", "--no-build-cache", "--allow-exit",
                "--allow-read", "--allow-write", "--root", deps / "stdlib/src",
                src, "-o", exe, *(["--runtime-free"] if strict else [])],
               check=True, env=dict(os.environ, COIL_RT_LIB=str(archive)))
        if strict:
            audit(exe, threaded=False)
        sp.run([exe], cwd=folder, env={}, timeout=10, check=True)
        assert (folder / "directory").is_dir()
        assert {f.name: f.read_bytes() for f in folder.iterdir() if f.is_file()} == after
    print(name, "hosted and strict filesystem effects matched")


def check_present(base, build, deps):
    # A payload-bearing callback must never take the absent specialization.
    src = base / "present.coil"
    src.write_bytes(Path("tests/runtime_free_parser/present.coil.in").read_bytes())
    cmd = [build / "coil", "package", "--no-build-cache", "--allow-exit",
           "--root", deps / "stdlib/src", src]
    hosted = base / "present-host"
    sp.run([*cmd, "-o", hosted], check=True,
           env=dict(os.environ, COIL_RT_LIB=str(build / "libcoil.a")))
    assert sp.run([hosted], cwd=base, env={}, timeout=10).returncode == 1
    strict = base / "present-free"
    result = sp.run([*cmd, "--runtime-free", "-o", strict], capture_output=True,
                    env=dict(os.environ, COIL_RT_LIB=str(base / "missing.a")))
    assert result.returncode and b"E0900" in result.stderr and not strict.exists(), result
    print("payload callback correctly rejected")


def check_temporary(base, build, deps):
    # A synchronous C reader borrows the formatted path. Its return status
    # must survive the drop, including when it reports an ordinary error.
    src = base / "temporary.coil"
    src.write_bytes(Path("tests/runtime_free_parser/temporary.coil.in").read_bytes())
    (base / "reader.c").write_text(
        '#include <stdint.h>\n#include <string.h>\n'
        'const char *snapshot(int64_t n) {static char buf[2];buf[0]=(char)(97+n);return buf;}\n'
        'const char *borrow(const char *p) {return p;}\n'
        'int64_t read_path(const char *p) {return strcmp(p, "log π.txt") ? -1 : 0;}\n')
    sp.run(["cc", "-c", "reader.c"], cwd=base, check=True)
    sp.run(["ar", "rcs", "libreader.a", "reader.o"], cwd=base, check=True)
    cmd = [build / "coil", "package", "--no-build-cache", "--allow-exit", "--allow-env",
           "--allow-dload", "reader", "--dload-trusted", "reader",
           "--link-static", f"reader={base}/libreader.a", "--root", deps / "stdlib/src", src]
    cc = base / "reader-cc"
    sp.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    for mode in ("host", "free", "probe"):
        exe = base / f"reader-{mode}"
        archive = build / "libcoil.a" if mode == "host" else base / "missing.a"
        env = dict(os.environ, COIL_RT_LIB=str(archive))
        if mode == "probe":
            env.update(CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
                       RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))
        sp.run([*cmd, "-o", exe, *([] if mode == "host" else ["--runtime-free"])],
               check=True, env=env)
        if mode == "free":
            audit(exe, threaded=False)
        for name, status in [("log π", 0), ("bad", 7)]:
            for n in range(32 if mode == "probe" else 1):
                run = sp.run([exe], cwd=base, timeout=10, capture_output=True,
                             env=dict(LOG_NAME=name, RF_PARSE_CASE="1", RF_RECORD_EXIT="1",
                                      RF_FAULT=str(n)))
                assert not run.stdout and not run.stderr, run
                if not n:
                    assert run.returncode == status, run
                elif run.returncode == status:
                    assert n > 1
                    print(name, n - 1, "native text allocation failures passed")
                    break
                else:
                    assert run.returncode == 1, run
            else:
                assert mode != "probe"
    # A returned pointer can alias either a unique or a watched argument.
    # Neither may be interpreted as a separately owned native result.
    for rhs in ('""', "path"):
        src.write_text('''use env::{exit, var};
use string::format;
extern "reader" { fn borrow(string path) -> string; }
fn main() {
    let stem = var("LOG_NAME").ok() ?? "log π";
    let path = format("%s.txt", stem);
    if borrow(path) == ''' + rhs + ''' { exit(7); }
    exit(0);
}
''')
        rejected = base / "alias"
        result = sp.run([*cmd, "--runtime-free", "-o", rejected], capture_output=True,
                        env=dict(os.environ, COIL_RT_LIB=str(base / "missing.a")))
        assert result.returncode and b"ExternCall to borrow" in result.stderr, result
        assert not rejected.exists()
    print("unique and watched native string aliases correctly rejected")
    snapshot = base / "foreign_rows.coil"
    snapshot.write_bytes(Path("tests/runtime_free_parser/foreign_rows.coil.in").read_bytes())
    check_allocations(base, build, deps, snapshot, 13, extra=(
        "--allow-dload", "reader", "--dload-trusted", "reader", "--link-static",
        f"reader={base}/libreader.a"))


def check_returned_values(base, build, deps):
    # Padded C records with field order different from Coil slot order.
    sp.run(["cc", "-c", "tests/runtime_free_parser/packet.c", "-o", base / "packet.o"],
           check=True)
    sp.run(["ar", "rcs", base / "libpacket.a", base / "packet.o"], check=True)
    sp.run(["cc", "-c", "tests/runtime_free_parser/config.c", "-o", base / "config.o"],
           check=True)
    sp.run(["ar", "rcs", base / "libcfg.a", base / "config.o"], check=True)
    folder = base / "entries"
    folder.mkdir()
    for name in (".dot", *"abcdefghijk", "π", os.fsdecode(b"\xff")):
        (folder / name).touch()
    three = base / "three"
    three.mkdir()
    (base / "content").write_text("hello π")
    (base / "bad").write_bytes(b"\xff")
    for item in ("a", "ab", "π"):
        (three / item).touch()
    for name, count, extra in (
        ("forward", 77, ("--root", deps / "toml/src")),
        ("propagate", 87, ("--root", deps / "toml/src")),
        ("lookup", 211, ("--root", deps / "toml/src")),
        ("key", 82, ("--root", deps / "toml/src")),
        ("variant", 0, ()),
        ("enum_result", 1, ()),
        ("tail_rows", 4, ()),
        ("group", 13, ()),
        ("probe", 6, ()),
        ("message_exits", 3, ()),
        ("early_return", 5, ()),
        ("mixed_product", 10, ()),
        ("pair_rows", 45, ()),
        ("sort_key", 60, ()),
        ("checked_format", 13, ()),
        ("text_first", 2, ()),
        ("tuple_text", 16, ()),
        ("relay_key", 18, ()),
        ("guarded", 3, ()),
        ("dynamic_split", 38, ()),
        ("split_lengths", 15, ()),
        ("record_identity", 1, ()),
        ("config", 1, ("--allow-dload", "cfg", "--dload-trusted", "cfg",
                       "--link-static", f"cfg={base}/libcfg.a")),
        ("packet", 31, ("--allow-dload", "packet", "--dload-trusted", "packet",
                          "--link-static", f"packet={base}/libpacket.a")),
        ("records", 29, ()),
        ("multiple", 277, ("--root", deps / "toml/src")),
        ("error_input", 10, ("--allow-read",)),
        ("loan", 115, ("--root", deps / "toml/src")),
        ("option", 106, ("--root", deps / "toml/src")),
        ("branch", 4, ()),
        ("zero", 2, ()),
        ("list", 16, ("--allow-read",)),
        ("twotext", 6, ()),
        ("discard", 10, ()),
        ("unique", 39, ()),
        ("relay", 5, ()),
        ("rebuild", 16, ()),
        ("tuple", 12, ("--allow-read",)),
        ("empty", 0, ()),
        ("mount", 1, ()),
        ("copy", 6, ()),
        ("status", 10, ()),
        ("vkerr", 3, ()),
        ("order", 0, ()),
        # Trivial heap merges fold before lowering the two traversal loops.
        ("carry", 30, ("--allow-read",)),
        ("readopt", 26, ("--allow-read",)),
        ("sorted", 53, ("--allow-read",)),
        ("decode", 73, ("--root", deps / "toml/src")),
        ("device", 0, ()),
        ("dir", 44, ("--allow-read",)),
        ("filter", 47, ("--allow-read",)),
    ):
        src = base / (name + ".coil")
        src.write_bytes(Path(f"tests/runtime_free_parser/{name}.coil.in").read_bytes())
        if name in ("propagate", "lookup", "option", "key", "loan", "multiple"):
            decoder = (base / "forward.coil").read_text().split("// TEST", 1)[0]
            src.write_text(decoder + src.read_text())
        check_allocations(base, build, deps, src, count, extra=extra)


def check_scratch(base, build, deps):
    src = base / "scratch.coil"
    src.write_bytes(Path("tests/runtime_free_parser/scratch.coil.in").read_bytes())
    for strict in (False, True):
        home = base / f"home π {strict}"
        home.mkdir()
        exe = base / f"scratch-{strict}"
        archive = base / "missing.a" if strict else build / "libcoil.a"
        sp.run([build / "coil", "package", "--no-build-cache", "--allow-exit",
                "--allow-read", "--allow-write", "--allow-env", "--root", deps / "stdlib/src",
                src, "-o", exe, *(["--runtime-free"] if strict else [])],
               check=True, env=dict(os.environ, COIL_RT_LIB=str(archive)))
        if strict:
            audit(exe, threaded=False)
        for _ in range(2):
            lo = time.time_ns()
            r = sp.run([exe], cwd=base, env={"HOME": str(home)}, capture_output=True,
                       check=True, timeout=10)
            hi = time.time_ns()
            target = home / ".cache/spool/tmp"
            stem = str(target / "test-").encode()
            assert target.is_dir() and not r.stderr and r.stdout.startswith(stem), r
            assert lo <= int(r.stdout[len(stem):]) <= hi, r
        blocked = home / "file"
        blocked.touch()
        r = sp.run([exe], cwd=base, env={"HOME": str(blocked)}, timeout=10, capture_output=True)
        assert (r.returncode, r.stdout, r.stderr) == (3, b"", b""), r
    print("Scratch paths, wall time and directory errors matched")


def check_capture(base, build, deps):
    # The pinned Linux shell helper explicitly launches POSIX sh.
    folder = Path("tests/runtime_free_parser")
    prefix = (folder / "scratch.coil.in").read_text().split("fn main()", 1)[0]
    src = base / "capture.coil"
    src.write_text(prefix + (folder / "capture.coil.in").read_text())
    for strict in (False, True):
        home = base / f"capture home π {strict}"
        home.mkdir()
        exe = base / f"capture-{strict}"
        archive = base / "missing.a" if strict else build / "libcoil.a"
        sp.run([build / "coil", "package", "--no-build-cache", "--allow-exec",
                "--allow-env", "--allow-read", "--allow-write", "--allow-exit",
                "--root", deps / "stdlib/src", src, "-o", exe,
                *(["--runtime-free"] if strict else [])], check=True,
               env=dict(os.environ, COIL_RT_LIB=str(archive)))
        if strict:
            audit(exe, threaded=False)
        for path, code in [("/bin:/usr/bin", 0), (str(home), 2), ("/bin:/usr/bin", 0)]:
            run = sp.run([exe], env={"PATH": path, "HOME": str(home)}, cwd=base,
                         capture_output=True, timeout=15)
            assert (run.returncode, run.stdout, run.stderr) == (code, b"", b""), run
            assert not list((home / ".cache/spool/tmp").iterdir())
    print("POSIX shell capture, missing sh and cleanup matched")


def gate(base, build, deps):
    check_capture(base, build, deps)
    check_scratch(base, build, deps)
    check_returned_values(base, build, deps)
    check_temporary(base, build, deps)
    check_present(base, build, deps)
    for name, count in [("scanner", 4), ("rows", 15), ("numbers", 0),
                        ("absent", 0), ("rotate", None), ("rename", None), ("remove", None)]:
        src = base / f"{name}.coil"
        src.write_bytes(Path(f"tests/runtime_free_parser/{name}.coil.in").read_bytes())
        if count is not None:
            check_allocations(base, build, deps, src, count)
        elif name == "remove":
            check_files(base, build, deps, src, name,
                        {"from π": b"a", "to 日": b"b", "keep": b"k"}, {"keep": b"k", "out": b"done"})
        elif name == "rotate":
            check_files(base, build, deps, src, name,
                        {"data": b"now", "data.1": b"old", "data.2": b"older"},
                        {"data.1": b"now", "data.2": b"old"})
        else:
            check_files(base, build, deps, src, name,
                        {"from π": b"new", "to 日": b"old"}, {"to 日": b"new"})


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        gate(Path(folder), *(Path(a).resolve() for a in sys.argv[1:]))

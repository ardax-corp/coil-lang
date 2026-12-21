"""Linux GNU x64. Run from repo root with BUILD STDLIB_SRC [SPOOL_SRC DEPS LIBTLS]."""
from pathlib import Path
import os
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit


def check(base):
    build, stdlib, *extra = [Path(a).resolve() for a in sys.argv[1:]]
    cc = base / "cc-probe"
    subprocess.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    missing = base / "missing"
    normal = dict(os.environ, COIL_RT_LIB=str(build / "libcoil.a"))
    strict = dict(os.environ, COIL_RT_LIB=str(missing))
    probe = dict(strict, CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
                 RF_HEADER=str(Path("tests/runtime_free_stream_faults.h").resolve()))

    def package(name, mode, change=None, reject=False):
        source = Path(f"tests/runtime_free_{name}.coil.in").read_text()
        src = base / "main.coil"
        src.write_text(change(source) if change else source)
        exe = base / (name + "-" + mode)
        args = [build / "coil", "package", "--root", stdlib, "--allow-read", "--allow-exit",
                "--no-build-cache", src, "-o", exe]
        if name == "fetch_record":
            spool, deps, tls = extra
            args += ["--root", spool, "--allow-net", "--allow-write", "--allow-env",
                     "--allow-exec", "--allow-dload", "tls", "--dload-trusted", "tls",
                     "--link-static", f"tls={tls}"]
            for dep in sorted(deps.iterdir()):
                if dep.name != "stdlib":
                    args += ["--root", dep / "src"]
        if mode != "host":
            args += ["--runtime-free"]
        env = {"host": normal, "probe": probe}.get(mode, strict)
        result = subprocess.run(args, env=env, capture_output=True)
        if reject:
            assert result.returncode and b"E0900" in result.stderr and not exe.exists(), result.stderr
            return
        assert not result.returncode, result.stderr
        if mode == "strict":
            audit(exe, threaded=False)
        return exe

    def run(app, expected, status=0, args=(), **env):
        p = subprocess.run([app, *args], env=env, cwd=base, capture_output=True, timeout=10)
        assert (p.returncode, p.stdout, p.stderr) == (status, expected, b""), p

    data = base / "many bytes π"
    data.write_bytes(bytes(range(256)) * 17 + b"\0\xff")
    empty = base / "empty"
    empty.touch()
    buf = data.read_bytes()
    payload = f"{len(buf)} {sum(buf)}".encode()
    for mode in ("host", "strict", "probe"):
        app = package("refill", mode)
        args = dict(RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT="0") if mode == "probe" else {}
        for path, status, output in ((empty, 0, b"0 0"), (data, 0, payload),
                                     (base, 23, b"broken"), (missing, 23, b"unavailable")):
            run(app, output, status, [path], RF_OPEN=str(int(path != missing)), **args)
    run(app, b"broken", 23, [data], RF_IO_ERROR="1", RF_OPEN="1", **args)
    package("refill", "mutation", lambda s: s.replace("let j=0;", "buf.push(0); let j=0;"), True)
    print("borrowed chunk across helper loop, wildcard errors, rollback and mutation rejection passed")

    for name, expected, count in (("rebuild", "πvalue π!".encode(), 4),
                                  ("record_error", b"rejected test", 5)):
        for mode in ("host", "strict", "probe"):
            app = package(name, mode)
            run(app, expected, RF_PARSE_CASE="1", RF_FAULT="0")
        # Each field must have its own armed watch when the next copy fails.
        for n in range(1, count + 1):
            run(app, b"", 1, RF_PARSE_CASE="1", RF_FAULT=str(n))
        print(name, "hosted/strict parity and", count, "allocation failures passed")
    for mode in ("host", "strict"):
        run(package("record_error", mode, lambda s: s.replace("opts.n == 1", "opts.n == 2")), b"")
    print("record receiver success passed")

    for mode in ("host", "strict", "probe"):
        app = package("chunks", mode)
        env = dict(RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT="0") if mode == "probe" else {}
        for path, status, output in ((empty, 0, b"0 0"), (data, 0, payload),
                                     (base, 23, b"read: Other"), (missing, 23, b"open: NotFound")):
            run(app, output, status, [path], RF_OPEN=str(int(path != missing)), **env)
    run(app, b"read: Other", 23, [data], RF_IO_ERROR="1", RF_OPEN="1", **env)
    # Fail each allocation through the final (explicitly discarded) stdout write.
    for path, count, status in ((data, 4, 0), (base, 3, 23), (missing, 2, 23)):
        for n in range(1, count + 1):
            env["RF_FAULT"] = str(n)
            run(app, b"", status if n == count else 1, [path], **env)
    package("chunks", "leak", lambda s: s.replace("let _ = close(s);", ""), True)
    print("chunked reads, EINTR, EIO, 9 allocation failures and unclosed handle rejection passed")
    package("outer_only", "unwind", lambda s: s.replace("return n;",
            'if n == 9 { panic("stop"); } return n;'), True)
    mixed = package("mixed_record", "probe")
    for n in (1, 2):
        run(mixed, b"", 1, RF_FAULT=str(n), RF_PARSE_CASE="1")
    run(mixed, "πvalue π".encode(), RF_FAULT="0", RF_PARSE_CASE="1")
    print("deferred panic rejected and mixed record allocation cleanup passed")
    cases = [("mixed_record", "πvalue π".encode()),("show_only", b"42"), ("outer_only", b"cleanup\ndone\n"),
             ("static_owner", b"released"), ("typed_error", b"failed")]
    if extra:
        cases.append(("fetch_record", b"range"))
    for name, expected in cases:
        for mode in ("host", "strict"):
            run(package(name, mode), expected)
        print(name, "hosted/strict parity")
    for n in (0, 2):
        for mode in ("host", "strict"):
            run(package("typed_error", mode, lambda s: s.replace("complete(1)", f"complete({n})")), b"")
    print("integer success and fieldless error passed")


with tempfile.TemporaryDirectory() as tmp:
    check(Path(tmp))

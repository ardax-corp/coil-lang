"""Linux GNU integration gate. See docs/internals/runtime-free-thread.md for inputs."""
import hashlib
import os
from pathlib import Path
import re
import socket
import ssl
import subprocess as sp
import sys
import tempfile

from runtime_free_smoke import audit

TESTS = Path(__file__).resolve().parents[1] / "tests"


def certificate():
    def openssl(*args):
        sp.run(["openssl", *args], check=True, stderr=sp.PIPE)

    key = ["-newkey", "rsa:2048", "-nodes"]
    openssl("req", "-x509", *key, "-keyout", "ca.key", "-out", "ca.pem", "-days", "2",
            "-subj", "/CN=LocalTestCA", "-addext", "basicConstraints=critical,CA:TRUE")
    openssl("req", *key, "-keyout", "local.key", "-out", "local.csr", "-subj", "/CN=localhost")
    Path("ext").write_text("subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\nextendedKeyUsage=serverAuth\n")
    openssl("x509", "-req", "-in", "local.csr", "-CA", "ca.pem", "-CAkey", "ca.key",
            "-CAcreateserial", "-out", "local.pem", "-days", "1", "-extfile", "ext")
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain("local.pem", "local.key")
    return ctx


def exchange(ctx, app, reply, expected):
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen(1)
        with socket.create_connection(listener.getsockname()) as client, listener.accept()[0] as server:
            server.settimeout(8)
            proc = sp.Popen([app], pass_fds=(client.fileno(),), env={"TEST_FD": str(client.fileno())},
                            stdout=sp.PIPE, stderr=sp.PIPE)
            client.close()
            try:
                with ctx.wrap_socket(server, server_side=True, suppress_ragged_eofs=False) as tls:
                    assert tls.recv(1) == b"X"
                    tls.sendall(reply)
                    assert tls.recv(1) == b""  # close_notify, not a truncated connection
            finally:
                try:
                    result = proc.communicate(timeout=10)
                except sp.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
                assert (proc.returncode, *result) == (expected, b"", b""), (proc.returncode, result)


def rust_symbols(path):
    lines = sp.check_output(["nm", "--defined-only", path], text=True).splitlines()
    return {s.split()[-1] for s in lines if re.search(r" (?:_R|_ZN|__rust_|rust_)", s)}


def native_ownership(args, build, sdl_lib, vk_lib):
    src = Path("owner.coil")
    src.write_bytes((TESTS / "runtime_free_sdl_owner.coil.in").read_bytes())
    env = dict(os.environ, LD_LIBRARY_PATH=f"{sdl_lib}:{vk_lib}", LIBRARY_PATH=str(vk_lib),
               XDG_DATA_HOME=str(Path.cwd() / "π data"))
    env.pop("RF_FAULT", None)
    env.pop("RF_TEST_DIR", None)
    sp.run(["cc", "-c", TESTS / "support/runtime_free_sdl.c", "-o", "owner.o"], check=True)
    wrap = "--link-arg=-Wl,--wrap=SDL_GetPrefPath,--wrap=SDL_GetBasePath,--wrap=SDL_free,--wrap=exit"
    common = [*args, "--allow-env", wrap, "--link-arg=" + str(Path.cwd() / "owner.o"), src]
    env["COIL_RT_LIB"] = str(build / "libcoil.a")
    sp.run([*common, "-o", "owner-host"], env=env, check=True)
    sp.run(["./owner-host"], env=env, check=True, timeout=20)
    env["COIL_RT_LIB"] = str(Path.cwd() / "absent.a")
    tool = Path.cwd() / "fault-cc"
    sp.run(["rustc", TESTS / "support/runtime_free_cc.rs", "-o", tool], check=True)
    env.update(CC_x86_64_unknown_linux_gnu=str(tool), RF_OBJCOPY="objcopy",
               RF_HEADER=str(TESTS / "runtime_free_text_faults.h"))
    exe = Path.cwd() / "owner-free"
    sp.run([*common, "--runtime-free", "-o", exe], env=env, check=True)
    audit(exe, threaded=False)
    # Real base path borrow, explicit null, valid owned path, invalid UTF-8,
    # null from the producer. Assert both native and Coil drains before exit.
    for n in range(15):
        code = int(1 <= n <= 13)
        count = 0 if n in (1, 2, 3) else 1 if n in (4, 5) else 2
        run = sp.run([exe], env=dict(env, RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT=str(n)),
                     capture_output=True, text=True, timeout=20)
        assert (run.returncode, run.stdout, run.stderr) == (
            code, "", f"before exit {code} acquired={count} released={count}\n"), (n, run)
    # A present override skips the third acquisition, even for an empty value.
    for value, code in [("", 0), ("a b π", 6)]:
        for app in ("./owner-host", exe):
            run = sp.run([app], env=dict(env, RF_TEST_DIR=value, RF_FAULT="0",
                                       RF_RECORD_EXIT="1", RF_PARSE_CASE="1"),
                         capture_output=True, text=True, timeout=20)
            assert (run.returncode, run.stdout) == (code, ""), run
            if app == exe:
                assert run.stderr == f"before exit {code} acquired=2 released=2\n", run
    # The same helper has already been specialized for a real owner.
    # A subsequent borrowed argument must still fail before linking.
    src.write_text('use env::exit;\nuse sdl3::sys::{take_c_string, SDL_GetBasePath, SDL_GetPrefPath};\n'
                   'fn main() {\n'
                   '    if take_c_string(SDL_GetPrefPath("coil","sample")).len() < 1 { exit(3); }\n'
                   '    if take_c_string(SDL_GetBasePath()).len() < 1 { exit(4); }\n}\n')
    rejected = sp.run([*args, "--runtime-free", src, "-o", "bad-owner"], env=env,
                      capture_output=True, text=True)
    assert rejected.returncode and "requires a direct owned SDL pointer" in rejected.stderr
    assert not Path("bad-owner").exists()
    print("SDL owner, borrowed, null, invalid UTF-8 and thirteen allocation failures passed")


def gate(build, std, tls, archive, graphics_std, sdl, vk, sdl_lib, vk_lib):
    for folder, sha in zip((std, tls, graphics_std, sdl, vk), (
            "597d093c9d316048b9e3587e828ef391006555b1", "ed7b96c76730b504c04588e77ab0d32670345359",
            "81bb4710d9eba48fe45842d633ffabc20c96e8e7", "b652f90bbc810ee017bc15e71e3bb928a199dec4",
            "8cebdbdd32e3447e1941fe9a577126ee27975576")):
        assert sp.check_output(["git", "-C", folder, "rev-parse", "HEAD"], text=True).strip() == sha
    for lib in (archive, sdl_lib / "libSDL3.so", vk_lib / "libvulkan.so"):
        print(lib.resolve(), hashlib.sha256(lib.read_bytes()).hexdigest())
    ctx = certificate()
    sp.run(["cc", "-c", TESTS / "support/runtime_free_tls.c", "-o", "testio.o"], check=True)
    sp.run(["ar", "rcs", "libtestio.a", "testio.o"], check=True)
    for name in ("tls", "graphics", "instance"):
        source = Path("main.coil")
        source.write_bytes((TESTS / f"runtime_free_{name}.coil.in").read_bytes())
        roots = (std, tls) if name == "tls" else (graphics_std, sdl, vk)
        args = [build / "coil", "package", "--allow-exit", "--no-build-cache"]
        for folder in roots:
            args.extend(["--root", folder / "src"])
        if name == "tls":
            for lib, path in (("tls", archive), ("testio", Path.cwd() / "libtestio.a")):
                args.extend(["--allow-dload", lib, "--dload-trusted", lib, "--link-static", f"{lib}={path}"])
            args.append("--link-arg=-Wl,--wrap=coil_tls_free")
        else:
            for lib, version, path in (("SDL3", "3.4.22", sdl_lib), ("vulkan", "1", vk_lib)):
                args.extend(["--allow-dload", lib, "--dload-trusted", lib, "--ffi-search-path", path,
                             "--ffi-native", f"name={lib},version={version},path={path}"])
        if name == "graphics":
            native_ownership(args, build, sdl_lib, vk_lib)
        for strict in (False, True):
            app = Path.cwd() / (name + ("-strict" if strict else "-hosted"))
            link = app.with_suffix(".map")
            env = dict(os.environ, COIL_RT_LIB=str(Path.cwd() / "absent.a" if strict else build / "libcoil.a"),
                       LD_LIBRARY_PATH=f"{sdl_lib}:{vk_lib}", LIBRARY_PATH=str(vk_lib))
            sp.run([*args, f"--link-arg=-Wl,-Map,{link}", source, "-o", app,
                    *(["--runtime-free"] if strict else [])], check=True, env=env)
            mapping = link.read_text(errors="replace")
            dynamic = sp.check_output(["readelf", "-d", app], text=True)
            print(app.name, app.stat().st_size, re.findall(r"NEEDED.*?\[(.*?)\]", dynamic))
            assert ("libcoil.a" in mapping) != strict
            if strict:
                symbols = sp.check_output(["nm", app], text=True)
                assert "coil_bootstrap_rf_main" in symbols
                assert not re.search(r"libcoil|coil_rt_|coil_native_run|coil_bootstrap_primitive|\.rlib",
                                     mapping + symbols + dynamic)
                if name == "tls":
                    assert f"{archive}(tls.o)" in mapping
                    rust = rust_symbols(app)
                    assert rust and not rust - rust_symbols(archive)
                    print(len(rust), "Rust symbols attributed to libtls.a")
                else:
                    audit(app, threaded=False)
            if name == "tls":
                for reply, status in [(b"Y", 0), (b"Z", 34), (b"Y", 0)]:
                    exchange(ctx, app, reply, status)
            else:
                result = sp.run([app], env=env, timeout=30, capture_output=True)
                assert (result.returncode, result.stdout, result.stderr) == (0, b"", b""), result
            print(app.name, "passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require Python assertions")
    inputs = [Path(p).resolve() for p in sys.argv[1:]]
    with tempfile.TemporaryDirectory() as tmp:
        os.chdir(tmp)
        gate(*inputs)

"""GNU Linux x64. Pass BUILD, Mainspring checkout with resolved .spool/deps, Vulkan lib dir."""
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile


def gate(folder, build, engine, sdk):
    src = folder / "main.coil"
    src.write_bytes(Path("tests/runtime_free_parser/arena.coil.in").read_bytes())
    roots = engine / ".spool/deps"
    cmd = [build / "coil", "package", "--no-build-cache", "--allow-exit",
           "--root", roots / "stdlib", "--root", roots / "vulkan",
           "--allow-dload", "vulkan", "--dload-trusted", "vulkan",
           "--ffi-search-path", sdk, "--ffi-native", f"name=vulkan,version=1,path={sdk}",
           "--link-arg=-lvulkan", src]
    wrapper = folder / "cc-probe"
    sp.run(["rustc", "--edition=2024", "tests/support/runtime_free_cc.rs", "-o", wrapper], check=True)
    for mode in ("host", "strict", "probe"):
        exe = folder / mode
        link = folder / (mode + ".map")
        archive = build / "libcoil.a" if mode == "host" else folder / "missing.a"
        env = dict(os.environ, COIL_RT_LIB=str(archive))
        if mode == "probe":
            env.update(CC_x86_64_unknown_linux_gnu=str(wrapper), RF_OBJCOPY="objcopy",
                       RF_BLOCK_PROBE="1", RF_HEADER=str(Path("tests/runtime_free_parser/blocks.h").resolve()))
        sp.run([*cmd, *([] if mode == "host" else ["--runtime-free"]),
                f"--link-arg=-Wl,-Map,{link}", "-o", exe], env=env, check=True)
        if mode == "strict":
            symbols = sp.check_output(["nm", exe], text=True)
            assert "libcoil.a" not in link.read_text() and "libvulkan.so" in link.read_text()
            assert "coil_bootstrap_rf_clear_blocks" in symbols
            assert "calloc@" in symbols and "free@" in symbols
            assert all(s not in symbols for s in ("rust_eh_personality", "coil_rt_", "__rust_alloc"))
        if mode != "probe":
            result = sp.run([exe], env={}, cwd=folder, capture_output=True, timeout=10)
            assert (result.returncode, result.stdout, result.stderr) == (0, b"", b""), result
            print(mode, "reset and final drop passed")
            continue
        for n in range(15):
            result = sp.run([exe], env={"RF_FAULT":str(n)}, cwd=folder, capture_output=True, timeout=10)
            assert result.returncode == int(1 <= n <= 13) and not result.stdout, result
            assert b"before exit" in result.stderr and b"live=0" in result.stderr, result
            assert (b"out of memory" in result.stderr) == (1 <= n <= 13 and n not in (2, 11, 13)), result
            print(n, result.stderr.decode().splitlines()[-1])


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        gate(Path(folder), *(Path(a).resolve() for a in sys.argv[1:]))

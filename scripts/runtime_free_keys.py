"""Linux x64 GNU. Run from repo root with the CLI build dir and stdlib/src from the pinned Spool dependencies."""
import os
from pathlib import Path
import subprocess as sp
import sys
import tempfile

from runtime_free_smoke import audit


def run(app, *args, **env):
    r = sp.run([app, *args], env=env, cwd="/", capture_output=True, timeout=10)
    return r.returncode, r.stdout, r.stderr


def check(base, build, stdlib):
    cc = base / "cc-probe"
    sp.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    faults = dict(CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
                  RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))

    def package(name, mode, *flags, reject=False):
        src = base / (name + ".coil")
        if name == "growth":
            text = (stdlib.parent.parent / "toml/src/toml.coil").read_text()
            store = text[text.index("class Store {"):text.index("    pub fn nth_child(")]
            inserts = []
            for i, key in enumerate([*range(18), 1]):
                inserts.append(f'        let id{i} = self.store.add(0,false,0,0.0,"","π{key}");')
                inserts.append(f"        self.store.attach(root,id{i});")
            data = Path("tests/runtime_free_growth.coil.in").read_text().replace(
                "// STORE", store).replace("// INSERT", "\n".join(inserts))
        else:
            data = Path(f"tests/runtime_free_{name}.coil.in").read_text()
        if reject:
            # A conversion with another observable effect cannot be folded.
            data = data.replace("return match outcome", "exit(7); return match outcome")
        src.write_text(data)
        exe = base / (name + "-" + mode + ("-reject" if reject else ""))
        archive = build / "libcoil.a" if mode == "host" else base / "missing.a"
        env = dict(os.environ, COIL_RT_LIB=str(archive))
        if mode == "probe":
            env.update(faults)
        link = exe.with_suffix(".map")
        p = sp.run([build / "coil", "package", "--allow-exit", "--no-build-cache",
                    "--root", stdlib, *flags, f"--link-arg=-Wl,-Map,{link}",
                    *([] if mode == "host" else ["--runtime-free"]), src, "-o", exe],
                   env=env, capture_output=True, timeout=300)
        if reject:
            assert p.returncode and b"E0900" in p.stderr and not exe.exists() and not link.exists(), p
            return
        assert not p.returncode, p.stderr
        assert ("libcoil.a" in link.read_text()) == (mode == "host")
        if mode != "host":
            audit(exe, threaded=False)
        return exe

    # Observe all 64 bits independently of process status or number formatting.
    obj = base / "observer.o"
    lib = base / "libobserver.a"
    sp.run(["cc", "-xc", "-c", "-", "-o", obj], check=True, input=b"""
#include <stdint.h>
#include <stdio.h>
void emit_word(int64_t v) { fwrite(&v, 1, sizeof v, stdout); }
""")
    sp.run(["ar", "rcs", lib, obj], check=True)
    host, free = [package("hash", m, "--allow-dload", "observer", "--dload-trusted",
                          "observer", "--link-static", f"observer={lib}") for m in ("host", "free")]
    for seed in ("0", "42", "+42", "  0X2a  ", "0x+2A", "18446744073709551615",
                 "0xF002F003F004F005", "\u2009+123\u2009"):
        a, b = [run(app, COIL_HASH_SEED=seed) for app in (host, free)]
        assert a == b and a[0] == 0 and len(a[1]) == 72 and not a[2], (seed, a, b)
        assert a[1][40:48] == a[1][-8:]
    for env in ({}, {"COIL_HASH_SEED": "oops"}, {"COIL_HASH_SEED": "18446744073709551616"}):
        status, data, err = run(free, **env)
        assert status == 0 and len(data) == 72 and data[40:48] == data[-8:] and not err
    print("8 configured seed comparisons and 3 process seed checks passed")

    def probe(app, n, *args):
        return run(app, *args, RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT=str(n))

    host, free, watched = [package("literal_panic", m) for m in ("host", "free", "probe")]
    assert run(host, "ok") == run(free, "ok") == (0, b"", b"")
    error = run(host, "fail")
    assert error[0] == 1 and b"invalid %s argument" in error[2]
    assert error == run(free, "fail") == probe(watched, 0, "fail") == probe(watched, 2, "fail")
    assert probe(watched, 1, "fail") == (1, b"", b"")
    print("literal panic, owned caller and allocation failure passed")

    for name, count in (("word_write", 2), ("growth", 119)):
        host, free, watched = [package(name, m) for m in ("host", "free", "probe")]
        for seed in ("0", "1", "42", "127", "18446744073709551615"):
            assert run(host, COIL_HASH_SEED=seed) == run(free, COIL_HASH_SEED=seed) == (0, b"", b"")
        for n in range(count + 2):
            assert probe(watched, n) == (int(0 < n <= count), b"", b""), (name, n)
        print(name, "5 seeds and", count, "allocation failures passed")

    for opts in ([], ["--clone-budget", "0"]):
        host, free, watched = [package("lift", m, *opts) for m in ("host", "free", "probe")]
        assert run(host) == run(free) == (0, b"", b"")
        for n in range(4):
            assert probe(watched, n) == (int(n in (1, 2)), b"", b""), n
        print("structured propagation and two allocation failures passed", opts)
    package("lift", "free", "--clone-budget", "0", reject=True)
    print("effectful boxed conversion rejected before link")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        check(Path(tmp), Path(sys.argv[1]).resolve(), Path(sys.argv[2]).resolve())

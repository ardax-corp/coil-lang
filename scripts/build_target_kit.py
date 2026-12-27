#!/usr/bin/env python3
"""Pack the link kit for one target: what `coil package --target TRIPLE` links
an executable with, on any host, through lld and no C compiler.

    scripts/build_target_kit.py --triple TRIPLE --coil BIN_DIR/coil \
        --runtime libcoil.a --load libcoil_load.a --embed coil-embed \
        --out dist

Writes dist/coil-target-TRIPLE.tar.gz, rooted at TRIPLE/ (the layout is the
docs/internals/link-kits.md):

    TRIPLE/kit.toml          triple, coil build id, lld flavour, link inputs
    TRIPLE/libcoil.a         the runtime
    TRIPLE/libcoil_load.a    the JIT-loading embedding library
    TRIPLE/coil-embed[.exe]  the JIT runner (`--no-aot`)
    (wasm32-wasip1: coil-embed.wasm, and coil-embed.o crt1-command.o libc.a
    libcompiler_builtins.a beside it, which a program that calls C links
    the runner again from; wasm32-unknown-emscripten: coil-embed.wasm and
    the coil-embed.js emcc wrote with it, and coil-embed.o
    libcompiler_builtins.a emcc-flags.txt, which emcc links it again from)
    + the target's own link inputs:
      *-linux-musl    crt1.o crti.o crtbegin.o crtend.o crtn.o libc.a, from
                      Rust's self-contained musl set, and the runner gcc's
                      libgcc.a (for libffi's C code; the runtime is built
                      panic = "abort" with std rebuilt: it needs no unwinder)
      *-windows-gnu   crt2.o crtbegin.o crtend.o and every library the
                      MinGW gcc of this runner links a program with (its
                      `-v` link line): the MinGW CRT, UCRT, libgcc and
                      libgcc_eh (the unwinder), the import libraries
      *-apple-darwin  libSystem.tbd: a text stub that names the symbols the
                      runtime imports and the C functions the runtime written
                      in Coil declares, plus Cranelift's libcalls and
                      dyld_stub_binder, regenerated from this runtime (no
                      Apple file is copied)
      *-linux-android libc.so libm.so libdl.so liblog.so: stub shared
                      libraries lld links a `--emit shared` library against,
                      naming what bionic exports at API level 28 and below,
                      read from bionic's symbol maps (Apache 2.0, pinned
                      below) and linked here with lld (no NDK file is
                      copied). An Android kit has no Rust runtime and no
                      JIT runner: `--runtime coil` and `--emit shared` only.

Runs on the runner that built the runtime for TRIPLE (the release matrix);
an Android kit on any host with lld (`--lld`).
"""

from __future__ import annotations

import argparse
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.request
from pathlib import Path

KIT_FORMAT = 1

# What the wasm32-wasip1 kit holds beside its runner, for a program that
# links C (#3515): the runner as an object, wasi-libc's start file and C
# library, and compiler_builtins.
WASM_LINK_INPUTS = ["coil-embed.o", "crt1-command.o", "libc.a", "libcompiler_builtins.a"]
# The same for wasm32-unknown-emscripten, which emcc links with its own C
# library, with the flags rustc gave it.
EMSCRIPTEN_LINK_INPUTS = ["coil-embed.o", "libcompiler_builtins.a", "emcc-flags.txt"]

# The C library calls Cranelift may emit in a program's object on its own
# (`ir::LibCall`): a program's object can import them even when the runtime
# does not.
CRANELIFT_LIBCALLS = [
    "ceil", "ceilf", "floor", "floorf", "trunc", "truncf", "nearbyint",
    "nearbyintf", "fma", "fmaf", "memcpy", "memset", "memmove", "memcmp",
]


def run(cmd: list[str], **kw) -> str:
    return subprocess.run(cmd, check=True, capture_output=True, text=True, **kw).stdout


def build_id(coil: Path) -> str:
    """`coil targets --build-id`, or the id string in the binary (a coil from
    before that flag): a hash of the sources, the same on every runner."""
    try:
        out = run([str(coil), "targets", "--build-id"]).strip()
        if re.fullmatch(r"\d+\.\d+\.\d+-[0-9a-f]{32}", out):
            return out
    except (subprocess.CalledProcessError, OSError):
        pass
    ids = set(re.findall(rb"\d+\.\d+\.\d+-[0-9a-f]{32}", coil.read_bytes()))
    if len(ids) != 1:
        sys.exit(f"error: cannot read the build id of {coil} (found {len(ids)})")
    return ids.pop().decode()


def rust_self_contained(triple: str) -> Path:
    sysroot = Path(run(["rustc", "--print", "sysroot"]).strip())
    d = sysroot / "lib" / "rustlib" / triple / "lib" / "self-contained"
    if not d.is_dir():
        sys.exit(f"error: {d} is missing (rustup target add {triple})")
    return d


def musl_inputs(triple: str, kit: Path) -> dict:
    sc = rust_self_contained(triple)
    for f in ["crt1.o", "crti.o", "crtbegin.o", "crtend.o", "crtn.o", "libc.a"]:
        shutil.copy2(sc / f, kit / f)
    # The C code in the runtime (libffi, built by the runner's gcc) calls
    # libgcc's helpers: on aarch64 the outline atomics (__aarch64_swp4_sync...).
    libgcc = Path(run(["gcc", "-print-libgcc-file-name"]).strip())
    shutil.copy2(libgcc, kit / "libgcc.a")
    return {
        "lld_flavor": "elf",
        "pre": ["crt1.o", "crti.o", "crtbegin.o"],
        "libs": ["libcoil.a", "libgcc.a", "libc.a"],
        "post": ["crtend.o", "crtn.o"],
        "system": [],
    }


# The libraries `coil package` names on windows-gnu (package_app.rs,
# system_libs) and the ones the runtime's dependencies import; gcc adds its
# own CRT set after them.
MINGW_LIBS = ["kernel32", "ntdll", "userenv", "ws2_32", "dbghelp", "advapi32", "bcrypt", "shell32", "user32", "ole32", "oleaut32"]


def mingw_link_line(cc: str) -> tuple[list[str], str]:
    """The linker command gcc runs for a console program (`gcc -v`)."""
    with tempfile.TemporaryDirectory() as tmp:
        src = Path(tmp) / "t.c"
        src.write_text("int main(void) { return 0; }\n")
        obj = Path(tmp) / "t.o"
        run([cc, "-c", str(src), "-o", str(obj)])
        res = subprocess.run(
            [cc, "-v", str(obj), "-o", str(Path(tmp) / "t.exe")] + [f"-l{l}" for l in MINGW_LIBS],
            capture_output=True, text=True,
        )
        if res.returncode != 0:
            sys.exit(f"error: {cc} cannot link a test program:\n{res.stderr}")
        for line in res.stderr.splitlines():
            words = line.split()
            if words and re.search(r"(collect2|ld)(\.exe)?$", words[0]):
                return words[1:], str(obj)
    sys.exit(f"error: no link line in `{cc} -v` output")


def mingw_inputs(kit: Path, cc: str) -> dict:
    words, own = mingw_link_line(cc)
    search: list[Path] = []
    files: list[str] = []  # objects and -l names, in link order
    i = 0
    while i < len(words):
        w = words[i]
        if w in ("-o", "-m", "-plugin", "-e", "--sysroot"):
            i += 2
            continue
        if w.startswith("-L"):
            search.append(Path(w[2:] or words[i + 1]))
        elif w.startswith("-l"):
            files.append(w)
        elif w.endswith(".o") and w != own:
            files.append(w)
        i += 1

    def resolve(name: str) -> Path:
        # GNU ld's MinGW order, import libraries first.
        for d in search:
            for cand in (f"lib{name}.dll.a", f"{name}.dll.a", f"lib{name}.a", f"{name}.lib"):
                if (d / cand).is_file():
                    return d / cand
        sys.exit(f"error: -l{name} not found in {', '.join(map(str, search))}")

    pre: list[str] = []
    libs: list[str] = ["libcoil.a"]
    post: list[str] = []
    seen_lib = False
    for f in files:
        if f.startswith("-l"):
            seen_lib = True
            p = resolve(f[2:])
            name = p.name if p.name.startswith("lib") else f"lib{p.name}"
            if name not in libs:
                shutil.copy2(p, kit / name)
                libs.append(name)
        else:
            p = Path(f)
            shutil.copy2(p, kit / p.name)
            (post if seen_lib else pre).append(p.name)
    return {"lld_flavor": "mingw", "pre": pre, "libs": libs, "post": post, "system": []}


def undefined_symbols(archive: Path) -> list[str]:
    """Symbols the archive's members import from outside it."""
    # Apple's nm exits 1 on an archive member it cannot read (and says so on
    # stderr) but still lists the rest; an empty listing is the failure.
    res = subprocess.run(["nm", "-g", "-P", str(archive)], capture_output=True, text=True)
    if res.stderr.strip():
        print(f"nm: {res.stderr.strip()[:2000]}", file=sys.stderr)
    out = res.stdout
    if not out.strip():
        sys.exit(f"error: nm listed no symbols in {archive} (exit {res.returncode})")
    defined: set[str] = set()
    undefined: set[str] = set()
    for line in out.splitlines():
        parts = line.split()
        if len(parts) < 2 or parts[0].endswith(":") or line.endswith(":"):
            continue
        name, kind = parts[0], parts[1]
        if kind == "U":
            undefined.add(name)
        elif kind not in ("u", "v", "w", "?"):
            defined.add(name)
    return sorted(undefined - defined)


def tbd(install_name: str, symbols: list[str]) -> str:
    syms = ", ".join(symbols)
    return (
        "--- !tapi-tbd\n"
        "tbd-version: 4\n"
        "targets: [ arm64-macos, x86_64-macos ]\n"
        f"install-name: '{install_name}'\n"
        "current-version: 1\n"
        "exports:\n"
        "  - targets: [ arm64-macos, x86_64-macos ]\n"
        f"    symbols: [ {syms} ]\n"
        "...\n"
    )


def coil_runtime_externs() -> set[str]:
    """The C functions the runtime written in Coil declares, on any system: a
    stub may name one macOS lacks, as only a program that calls it fails."""
    text = (Path(__file__).resolve().parent.parent / "compiler/src/prelude/rt.coil").read_text(encoding="utf-8")
    text = re.sub(r"//[^\n]*", "", text)
    names: set[str] = {"environ"}
    for block in re.findall(r'\bextern\s+"c"\s*\{([^}]*)\}', text):
        for symbol, name in re.findall(r'(?:#\[symbol\("([^"]+)"\)\]\s*)?\bfn\s+(\w+)\s*\(', block):
            names.add(symbol or name)
    if len(names) == 1:
        sys.exit("error: no extern \"c\" functions found in rt.coil")
    return names


def darwin_inputs(kit: Path) -> dict:
    syms = set(undefined_symbols(kit / "libcoil.a"))
    syms.update("_" + s for s in coil_runtime_externs())
    syms.update("_" + s for s in CRANELIFT_LIBCALLS)
    # libiconv is its own dylib; everything else the runtime imports is in
    # libSystem (libc, libm, pthread, libunwind, dyld, libdispatch).
    iconv = sorted(s for s in syms if s.startswith(("_iconv", "_libiconv")))
    system = sorted(syms - set(iconv)) + ["dyld_stub_binder"]
    (kit / "libSystem.tbd").write_text(tbd("/usr/lib/libSystem.B.dylib", system))
    names = ["System"]
    if iconv:
        (kit / "libiconv.tbd").write_text(tbd("/usr/lib/libiconv.2.dylib", iconv))
        names.append("iconv")
    return {"lld_flavor": "macho", "pre": [], "libs": ["libcoil.a"], "post": [], "system": names}


# The Android API level the kits link for: the oldest system whose C library
# has everything the runtime written in Coil calls (`posix_spawn`,
# `getentropy`). docs/internals/android.md.
ANDROID_API = 28

# bionic's symbol maps, from an Android release, with their hashes.
BIONIC_TAG = "android-15.0.0_r1"
BIONIC_MAPS = {
    "libc": ("libc/libc.map.txt", "cc1b205339a2e568922a2e2bf0aaa4bcedf6588e20bebb5279b6f335bea6bddb"),
    "libm": ("libm/libm.map.txt", "253aa26941f7cd37517da06c24c215e55475506d5de98b4373739812eb660949"),
    "libdl": ("libdl/libdl.map.txt", "66f84b25cbf6548d0bf27eec414e872d51709be9a478281c49d54ded9d7f0823"),
}

# liblog's NDK functions of API 21 (the runtime writes a panic to logcat).
LIBLOG = ["__android_log_assert", "__android_log_buf_write", "__android_log_print", "__android_log_vprint", "__android_log_write"]

ANDROID_LEVELS = {"O": 26, "P": 28, "Q": 29, "R": 30, "S": 31, "Tiramisu": 33, "UpsideDownCake": 34, "VanillaIceCream": 35}

# Version nodes that are not the NDK's.
ANDROID_PRIVATE_NODES = {"LIBC_PRIVATE", "LIBC_PLATFORM", "LIBC_DEPRECATED"}

# Tags that keep a symbol out of the NDK.
ANDROID_NOT_NDK = {"platform-only", "apex", "systemapi", "llndk"}


def download(url: str, tries: int = 6) -> bytes:
    """The bytes at `url`. A server's 5xx (or 429) and a lost connection
    pass: up to `tries` tries, 2 s apart and then twice as long each time."""
    for left in reversed(range(tries)):
        try:
            with urllib.request.urlopen(url, timeout=60) as r:
                return r.read()
        except OSError as e:
            code = getattr(e, "code", None)
            if left == 0 or (code is not None and code < 500 and code != 429):
                raise
            wait = 2 ** (tries - left)
            print(f"{url}: {e}; trying again in {wait} s", file=sys.stderr)
            time.sleep(wait)
    raise AssertionError("no tries")


def bionic_map(lib: str, cache: Path | None) -> str:
    path, sha = BIONIC_MAPS[lib]
    if cache is not None and (cache / Path(path).name).is_file():
        data = (cache / Path(path).name).read_bytes()
    else:
        url = f"https://raw.githubusercontent.com/aosp-mirror/platform_bionic/{BIONIC_TAG}/{path}"
        data = download(url)
    if hashlib.sha256(data).hexdigest() != sha:
        sys.exit(f"error: {path} of {BIONIC_TAG} does not have the pinned hash")
    return data.decode()


def android_level(tag: str) -> int | None:
    v = tag.split("=", 1)[1]
    return int(v) if v.isdigit() else ANDROID_LEVELS.get(v)


def ndk_symbols(text: str, arch: str, api: int) -> list[str]:
    """The symbols of a bionic `.map.txt` an NDK app of `api` may link on
    `arch` (`arm64`, `x86_64`)."""
    out: list[str] = []
    node, node_tags = None, []
    for line in text.splitlines():
        line = line.split("//")[0]
        m = re.match(r"\s*(\w+)\s*\{(.*)$", line)
        if m:
            node, node_tags = m.group(1), m.group(2).replace("#", " ").split()
            continue
        if re.match(r"\s*\}", line):
            node = None
            continue
        m = re.match(r"\s*([\w.$]+)\s*;\s*(?:#(.*))?$", line)
        if not m or node is None or node in ANDROID_PRIVATE_NODES:
            continue
        tags = node_tags + (m.group(2) or "").split()
        archs = [t for t in tags if t in ("arm", "arm64", "x86", "x86_64", "riscv64")]
        if archs and arch not in archs:
            continue
        if ANDROID_NOT_NDK & set(tags):
            continue
        level = 21
        for t in tags:
            if t.startswith("introduced="):
                level = android_level(t) or 99
        for t in tags:
            if t.startswith(f"introduced-{arch}="):
                level = android_level(t) or 99
        if level <= api:
            out.append(m.group(1))
    return sorted(set(out))


def stub_library(lld: str, arch: str, soname: str, symbols: list[str], out: Path) -> None:
    """A shared library named `soname` that defines `symbols` and holds no
    code: lld links a library against it, and the device's own is loaded."""
    emulation = {"arm64": "aarch64linux", "x86_64": "elf_x86_64"}[arch]
    with tempfile.TemporaryDirectory() as d:
        script = Path(d) / "empty.ld"
        script.write_text("SECTIONS { }\n")
        defs = Path(d) / "defs.rsp"
        defs.write_text("\n".join(f"--defsym={s}=0" for s in symbols) + "\n")
        run([lld, "-flavor", "gnu", "-m", emulation, "-shared", "-z", "max-page-size=4096", "--hash-style=both", "-soname", soname, str(script), f"@{defs}", "-o", str(out)])


def android_inputs(triple: str, kit: Path, lld: str, maps: Path | None) -> dict:
    arch = {"aarch64": "arm64", "x86_64": "x86_64"}[triple.split("-")[0]]
    for lib in BIONIC_MAPS:
        stub_library(lld, arch, f"{lib}.so", ndk_symbols(bionic_map(lib, maps), arch, ANDROID_API), kit / f"{lib}.so")
    stub_library(lld, arch, "liblog.so", LIBLOG, kit / "liblog.so")
    return {"lld_flavor": "elf", "pre": [], "libs": [], "post": [], "system": ["c", "m", "dl", "log"]}


def toml_list(xs: list[str]) -> str:
    return "[" + ", ".join(f'"{x}"' for x in xs) + "]"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--triple", required=True)
    ap.add_argument("--coil", required=True, type=Path, help="the coil binary these were built with")
    ap.add_argument("--runtime", type=Path, help="libcoil.a (not for wasm)")
    ap.add_argument("--load", type=Path, help="libcoil_load.a (not for wasm)")
    ap.add_argument("--embed-threads", type=Path, help="wasm32-unknown-emscripten: the runner with threads, coil-embed-threads.wasm")
    ap.add_argument("--embed", type=Path, help="the JIT runner (not for Android)")
    ap.add_argument("--lld", default=os.environ.get("COIL_LLD", "ld.lld"), help="lld, for an Android kit's stubs")
    ap.add_argument("--bionic-maps", type=Path, help="a directory with bionic's libc/libm/libdl .map.txt (else downloaded)")
    ap.add_argument("--cc", default=os.environ.get("CC", "gcc"), help="MinGW gcc (windows-gnu)")
    ap.add_argument("--out", required=True, type=Path)
    a = ap.parse_args()

    bid = build_id(a.coil)
    android = a.triple.endswith("-linux-android")
    wasm = a.triple.startswith("wasm32-")
    if not android and a.embed is None:
        sys.exit("error: --embed is needed for this kit")
    if not wasm and not android:
        if a.runtime is None or a.load is None:
            sys.exit("error: --runtime and --load are needed for a native kit")
        runtime = a.runtime.read_bytes()
        if b"coil-rt profile: release;" not in runtime:
            sys.exit(f"error: {a.runtime} is not a release build of the runtime")
        # Only these archives carry coil-rt's DESKTOP_BUILD_ID. Kit::load
        # checks the manifest, so verify its ID against the bytes we pack.
        if a.triple in ("aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-gnu"):
            if bid.encode() not in runtime:
                sys.exit(f"error: {a.runtime} lacks the CLI build ID {bid}; "
                         "rebuild coil and coil-rt from the same sources with matching COIL_DESKTOP_MEMORY")

    stage = Path(tempfile.mkdtemp())
    kit = stage / a.triple
    kit.mkdir()
    if a.triple == "wasm32-wasip1":
        # `coil package --target wasm32-wasip1` appends the program to this
        # runner (docs/internals/wasm.md); a program that calls C links the
        # runner again from its object with lld first ("Linking C"):
        # scripts/wasm/build_runner_object.py writes those beside it.
        shutil.copy2(a.embed, kit / "coil-embed.wasm")
        for name in WASM_LINK_INPUTS:
            src = a.embed.parent / name
            if not src.is_file():
                sys.exit(f"error: no {src}: run scripts/wasm/build_runner_object.py after building coil-embed.wasm")
            shutil.copy2(src, kit / name)
    elif a.triple == "wasm32-wasip1-threads":
        # WASI with threads (#3519): the runner alone; C is not linked into
        # this target yet.
        shutil.copy2(a.embed, kit / "coil-embed.wasm")
    elif a.triple == "wasm32-unknown-emscripten":
        # emcc writes the runner (coil_embed.wasm) and the script that loads
        # it (coil-embed.js); packaging copies the script beside the program
        # and points it at the program's module.
        shutil.copy2(a.embed, kit / "coil-embed.wasm")
        script = a.embed.with_name("coil-embed.js")
        if not script.is_file():
            sys.exit(f"error: no {script} beside {a.embed}")
        shutil.copy2(script, kit / "coil-embed.js")
        for name in EMSCRIPTEN_LINK_INPUTS:
            src = a.embed.parent / name
            if not src.is_file():
                sys.exit(f"error: no {src}: run scripts/wasm/build_runner_object.py --triple wasm32-unknown-emscripten")
            shutil.copy2(src, kit / name)
        # The runner with threads (`coil package --threads`, #3519) and its
        # script, when built (scripts/wasm/build_emscripten_threads.sh).
        if a.embed_threads is not None:
            script = a.embed_threads.with_suffix(".js")
            if not script.is_file():
                sys.exit(f"error: no {script} beside {a.embed_threads}")
            shutil.copy2(a.embed_threads, kit / "coil-embed-threads.wasm")
            shutil.copy2(script, kit / "coil-embed-threads.js")
    elif not android:
        (kit / "libcoil.a").write_bytes(runtime)
        shutil.copystat(a.runtime, kit / "libcoil.a")
        del runtime
        shutil.copy2(a.load, kit / "libcoil_load.a")
        exe = ".exe" if "windows" in a.triple else ""
        shutil.copy2(a.embed, kit / f"coil-embed{exe}")

    if wasm:
        inputs = {"lld_flavor": "none", "pre": [], "libs": [], "post": [], "system": []}
    elif a.triple.endswith("-linux-musl"):
        inputs = musl_inputs(a.triple, kit)
    elif a.triple.endswith("-windows-gnu"):
        inputs = mingw_inputs(kit, a.cc)
    elif a.triple.endswith("-apple-darwin"):
        inputs = darwin_inputs(kit)
    elif android:
        inputs = android_inputs(a.triple, kit, a.lld, a.bionic_maps)
    else:
        sys.exit(f"error: no link kit for {a.triple} (glibc targets link with the host's cc)")

    (kit / "kit.toml").write_text(
        "# Link kit for `coil package --target`: coil runs lld with these inputs.\n"
        f"format = {KIT_FORMAT}\n"
        f'triple = "{a.triple}"\n'
        f'coil_build_id = "{bid}"\n'
        f'lld_flavor = "{inputs["lld_flavor"]}"\n'
        "# Before the program's objects.\n"
        f"pre = {toml_list(inputs['pre'])}\n"
        "# After the program's objects and static libraries (one group on ELF and MinGW).\n"
        f"libs = {toml_list(inputs['libs'])}\n"
        f"post = {toml_list(inputs['post'])}\n"
        "# -l names found in this directory.\n"
        f"system = {toml_list(inputs['system'])}\n"
    )
    for f in inputs["pre"] + inputs["libs"] + inputs["post"]:
        if not (kit / f).is_file():
            sys.exit(f"error: kit.toml names {f}, which is not in the kit")

    a.out.mkdir(parents=True, exist_ok=True)
    archive = a.out / f"coil-target-{a.triple}.tar.gz"
    with tarfile.open(archive, "w:gz") as tar:
        for p in sorted(kit.iterdir()):
            info = tar.gettarinfo(str(p), f"{a.triple}/{p.name}")
            info.mode = 0o755 if p.name.startswith("coil-embed") and p.suffix not in (".wasm", ".js") else 0o644
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            with open(p, "rb") as fh:
                tar.addfile(info, fh)
    shutil.rmtree(stage)
    print(f"wrote {archive} ({archive.stat().st_size} bytes, build {bid})")


if __name__ == "__main__":
    main()

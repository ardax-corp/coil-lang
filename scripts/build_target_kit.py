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

Runs on the runner that built the runtime for TRIPLE (the release matrix).
"""

from __future__ import annotations

import argparse
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

KIT_FORMAT = 1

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


def toml_list(xs: list[str]) -> str:
    return "[" + ", ".join(f'"{x}"' for x in xs) + "]"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--triple", required=True)
    ap.add_argument("--coil", required=True, type=Path, help="the coil binary these were built with")
    ap.add_argument("--runtime", type=Path, help="libcoil.a (not for wasm32-wasip1)")
    ap.add_argument("--load", type=Path, help="libcoil_load.a (not for wasm32-wasip1)")
    ap.add_argument("--embed", required=True, type=Path)
    ap.add_argument("--cc", default=os.environ.get("CC", "gcc"), help="MinGW gcc (windows-gnu)")
    ap.add_argument("--out", required=True, type=Path)
    a = ap.parse_args()

    bid = build_id(a.coil)
    if a.triple != "wasm32-wasip1":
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
        # No link: `coil package --target wasm32-wasip1` appends the program
        # to this runner (docs/internals/wasm.md).
        shutil.copy2(a.embed, kit / "coil-embed.wasm")
    else:
        (kit / "libcoil.a").write_bytes(runtime)
        shutil.copystat(a.runtime, kit / "libcoil.a")
        del runtime
        shutil.copy2(a.load, kit / "libcoil_load.a")
        exe = ".exe" if "windows" in a.triple else ""
        shutil.copy2(a.embed, kit / f"coil-embed{exe}")

    if a.triple == "wasm32-wasip1":
        inputs = {"lld_flavor": "none", "pre": [], "libs": [], "post": [], "system": []}
    elif a.triple.endswith("-linux-musl"):
        inputs = musl_inputs(a.triple, kit)
    elif a.triple.endswith("-windows-gnu"):
        inputs = mingw_inputs(kit, a.cc)
    elif a.triple.endswith("-apple-darwin"):
        inputs = darwin_inputs(kit)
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
            info.mode = 0o755 if p.name.startswith("coil-embed") and p.suffix != ".wasm" else 0o644
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            with open(p, "rb") as fh:
                tar.addfile(info, fh)
    shutil.rmtree(stage)
    print(f"wrote {archive} ({archive.stat().st_size} bytes, build {bid})")


if __name__ == "__main__":
    main()

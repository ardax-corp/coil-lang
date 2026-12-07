#!/bin/sh
# Build the lld that `coil package --target` links with: one multi-call
# binary (coil runs it with `-flavor gnu` for ELF and MinGW, `-flavor
# darwin` for Mach-O), from an LLVM release source tarball, with the X86 and
# AArch64 targets only (lld's LTO needs a code generator per target).
#
#   scripts/build_lld.sh SRC_TARBALL OUT_DIR
#
# Writes OUT_DIR/lld (lld.exe on Windows), stripped. Linked statically where
# the host allows it: on Linux build it inside Alpine and the binary runs on
# any distro, glibc or musl; on windows-gnu (MSYS2) it takes no MinGW DLL.
# macOS links only system libraries (libSystem, libc++, libz).
#
# Needs cmake, ninja and a C++ compiler. About 2000 files: half an hour on a
# 4-core runner; CI caches the result by LLVM version (.github/workflows/lld.yml).
set -eu

src="$1"
out="$2"
work="${LLD_WORK:-$(mktemp -d)}"

mkdir -p "$work" "$out"
if [ ! -d "$work/llvm-project/llvm" ]; then
  mkdir -p "$work/llvm-project"
  # Only what an lld build reads (GNU tar; bsdtar on macOS takes it all).
  if tar --version 2>/dev/null | grep -q GNU; then
    # No tests, docs or the three symlinks in mlgo-utils: MSYS2 tar
    # cannot make on Windows, and lld needs none of them.
    tar -xJf "$src" -C "$work/llvm-project" --strip-components=1 \
      --exclude='*/llvm/test/*' --exclude='*/lld/test/*' --exclude='*/llvm/docs/*' \
      --exclude='*/mlgo-utils/combine_training_corpus.py' \
      --exclude='*/mlgo-utils/extract_ir.py' --exclude='*/mlgo-utils/make_corpus.py' \
      --wildcards '*/llvm/*' '*/lld/*' '*/cmake/*' '*/libunwind/include/*' '*/third-party/*'
  else
    tar -xJf "$src" -C "$work/llvm-project" --strip-components=1
  fi
fi

# zlib, static where the binary is: a C compiler may compress debug sections
# with it (Alpine's gcc does, in libffi's objects in libcoil.a), and lld
# refuses compressed input it cannot read.
exe=""
static_flags=""
pic=ON
zlib_static=OFF
case "$(uname -s)" in
  Linux)
    static_flags="-static"
    pic=OFF
    zlib_static=ON
    ;;
  MINGW* | MSYS* | CYGWIN*)
    exe=".exe"
    static_flags="-static"
    zlib_static=ON
    ;;
esac

cmake -S "$work/llvm-project/llvm" -B "$work/build" -G Ninja \
  -DCMAKE_BUILD_TYPE=MinSizeRel \
  -DLLVM_ENABLE_PROJECTS=lld \
  -DLLVM_TARGETS_TO_BUILD="X86;AArch64" \
  -DLLVM_ENABLE_ASSERTIONS=OFF \
  -DLLVM_ENABLE_ZLIB=FORCE_ON \
  -DZLIB_USE_STATIC_LIBS="$zlib_static" \
  -DLLVM_ENABLE_ZSTD=OFF \
  -DLLVM_ENABLE_LIBXML2=OFF \
  -DLLVM_ENABLE_TERMINFO=OFF \
  -DLLVM_ENABLE_LIBEDIT=OFF \
  -DLLVM_ENABLE_LIBPFM=OFF \
  -DLLVM_ENABLE_PIC="$pic" \
  -DLLVM_INCLUDE_TESTS=OFF \
  -DLLVM_INCLUDE_BENCHMARKS=OFF \
  -DLLVM_INCLUDE_EXAMPLES=OFF \
  -DLLVM_INCLUDE_DOCS=OFF \
  -DLLVM_BUILD_TOOLS=OFF \
  -DCMAKE_EXE_LINKER_FLAGS="$static_flags"

cmake --build "$work/build" --target lld

cp "$work/build/bin/lld$exe" "$out/lld$exe"
strip "$out/lld$exe" 2>/dev/null || strip -x "$out/lld$exe" || true
"$out/lld$exe" -flavor gnu --version
ls -la "$out/lld$exe"

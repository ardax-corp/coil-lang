#!/bin/sh
# Check a packed link kit before it ships: unpack dist/coil-target-TRIPLE.tar.gz,
# compile scripts/kit_hello.coil to an object with COIL, link it with the kit
# and LLD alone (scripts/kit_link.py, no C compiler), run it, and compare what
# it prints. Run on a host that can execute TRIPLE (the release job of TRIPLE).
#
#   scripts/check_target_kit.sh TRIPLE COIL LLD
#
# Needs coil-stdlib at .deps/coil-stdlib (the program imports io::sync).
set -eu

triple="$1"
coil="$2"
lld="$3"
work="kit-check"
py="$(command -v python3 || command -v python)"
ext=""
case "$triple" in *-windows-*) ext=".exe" ;; esac

rm -rf "$work"
mkdir -p "$work"
tar -xzf "dist/coil-target-$triple.tar.gz" -C "$work"
kit="$work/$triple"
cat "$kit/kit.toml"

want="hello from coil: fib(20)=6765 words=2 f=7.25"
# On both runtimes: the one in the program's object and the kit's `libcoil.a`.
for runtime in coil rust; do
  hello="$work/hello-$runtime"
  "$coil" package --runtime "$runtime" --root .deps/coil-stdlib/src \
    scripts/kit_hello.coil --emit obj -o "$hello.o"
  "$py" scripts/kit_link.py --kit "$kit" --lld "$lld" -o "$hello$ext" "$hello.o"
  ls -l "$hello$ext"

  got="$("$hello$ext" | tr -d '\r')"
  if [ "$got" != "$want" ]; then
    echo "error: the kit's hello world ($runtime runtime) printed:" >&2
    echo "$got" >&2
    echo "expected: $want" >&2
    exit 1
  fi
done
echo "kit $triple: linked with lld alone and ran"

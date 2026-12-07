#!/usr/bin/env bash
# `coil package --target wasm32-wasip1` end to end: package examples with the
# wasm32-wasip1 `coil-embed`, run each module under Node's WASI and compare
# its stdout and exit code with the same program run by native `coil`.
#
#   scripts/wasm_package_smoke.sh COIL RUNNER_WASM STDLIB_ROOT
#
# CI's `wasm` job runs it (docs/internals/wasm.md, "Packaged programs").
set -euo pipefail

coil=$(realpath "$1")
runner=$(realpath "$2")
stdlib=$(realpath "$3")
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A cross-section: loops and calls, collections, classes, generators,
# threads (run on one thread), strings, raise and panic, files.
examples=(fib vec tree collections_map coro_gen coro_send thread_join thread_channel string_fmt option result raise_try panic io_file)

node_run() {
  node --no-warnings --no-turbo-fast-api-calls "$root/scripts/wasi_coil.mjs" "$@"
}

failed=0
cd "$work"
for name in "${examples[@]}"; do
  src="$root/examples/$name.coil"
  "$coil" package -A --root "$stdlib" --target wasm32-wasip1 --runner "$runner" -o "$name.wasm" "$src" 2> "$name.package.log" || {
    echo "FAIL $name: packaging failed"; cat "$name.package.log"; failed=1; continue
  }
  set +e
  "$coil" -A --root "$stdlib" "$src" > "$name.want" 2> /dev/null
  want=$?
  node_run "$name.wasm" > "$name.got" 2> "$name.err"
  got=$?
  set -e
  if [[ $want != "$got" ]] || ! cmp -s "$name.want" "$name.got"; then
    echo "FAIL $name: exit $got (native $want)"
    diff "$name.want" "$name.got" | head -20 || true
    head -20 "$name.err"
    failed=1
  else
    echo "ok   $name ($(stat -c %s "$name.wasm") bytes, exit $got)"
  fi
done

# A runner that is not the wasm32-wasip1 coil-embed is refused.
printf 'fn main() {\n}\n' > empty.coil
if "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$coil" -o bad.wasm empty.coil 2> bad.log; then
  echo "FAIL: packaging with a native runner succeeded"; failed=1
elif ! grep -q 'not an unpackaged `coil-embed` built for wasm32-wasip1' bad.log; then
  echo "FAIL: unexpected error for a native runner:"; cat bad.log; failed=1
else
  echo "ok   a native runner is refused"
fi
exit $failed

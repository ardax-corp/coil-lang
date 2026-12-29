#!/usr/bin/env bash
# `coil package --target wasm32-wasip1` end to end: package examples, run
# each module under Node's WASI and compare its stdout and exit code with the
# same program run by native `coil`, then exports, a frame loop and C calls.
#
#   scripts/wasm_package_smoke.sh COIL STDLIB_ROOT
#
# The C calls need clang with the wasm32 target, and Rust's wasm32-wasip1
# target for the link kit (scripts/build_target_kit.py).
#
# CI's `wasm codegen parity` job runs it (docs/internals/wasm.md, "Packaged
# programs").
set -euo pipefail

coil=$(realpath "$1")
stdlib=$(realpath "$2")
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A cross-section: loops and calls, collections, classes, generators,
# threads (run on one thread), strings, raise and panic, files, and
# recursion deeper than compiled code's stack budget.
examples=(fib vec tree collections_map coro_gen coro_send thread_join thread_channel string_fmt option result raise_try panic io_file)

failed=0
cd "$work"

# package OUT SOURCE [flags]
package() {
  local out=$1 src=$2
  shift 2
  "$coil" package --root "$stdlib" --target wasm32-wasip1 "$@" -o "$out" "$src" 2> "$out.log" && return
  echo "FAIL $(basename "$src"): packaging failed"
  cat "$out.log"
  failed=1
  return 1
}

# told NAME GOT WANT: whether a run printed what it should.
told() {
  if [[ $2 == "$3" ]]; then
    echo "ok   $1"
  else
    echo "FAIL $1:"
    diff <(echo "$3") <(echo "$2") | head -20 || true
    failed=1
  fi
}

node_plain() {
  node --no-warnings --no-turbo-fast-api-calls "$@"
}

node_run() {
  node_plain "$root/scripts/wasi_coil.mjs" "$@"
}

for name in "${examples[@]}"; do
  src="$root/examples/$name.coil"
  for level in 2 0; do
    package "$name.wasm" "$src" -A -O"$level" || continue
    set +e
    want=$("$coil" -A --root "$stdlib" "$src" 2> /dev/null; echo "exit $?")
    got=$(node_run "$name.wasm" 2> /dev/null; echo "exit $?")
    set -e
    told "$name (-O$level, $(stat -c %s "$name.wasm") bytes)" "$got" "$want"
  done
done

# A program's own memory strategies.
for strategy in bump recycle; do
  action="advanced cursor"
  [[ $strategy == recycle ]] && action="reused slots"
  package "$strategy.wasm" "$root/examples/memory-demo/custom.coil" --allow-memory --memory "$strategy" --fold-calls off || continue
  told "--memory $strategy" "$(node_run "$strategy.wasm" 2>&1)" $'sum 16129\nreleased slots available\nsecond list '"$action"
done

# Relative paths where the host gives only `/`, as a page does.
cat > relative.coil <<'COIL'
use io::file::{read_text, write_text};
use io::sync::println;

fn main() {
    write_text("note.txt", "kept")?;
    println(read_text("note.txt")? + " " + read_text("/note.txt")?)?;
}
COIL
if package relative.wasm relative.coil --allow-read --allow-write; then
  told "relative paths under /" "$(WASI_ROOT=1 node_run relative.wasm 2>&1)" "kept kept"
fi

# Exported `extern fn`s (#3516): `main` runs, then the host calls them by
# their C names.
if package exports.wasm "$root/scripts/wasm/exports.coil"; then
  got=$(node_plain "$root/scripts/wasm/exports_host.mjs" exports.wasm 2>&1) || true
  told "exports" "$got" $'started\ntotal 6\nscale 2.5 1.25\nhello, page\nsaid from coil'
fi

# A `main` loop the page drives frame by frame (#3516): `_start` returns at
# the first `task::next_frame()`, and each `coil_wasm_frame` runs one turn.
if package frames.wasm "$root/scripts/wasm/frames.coil"; then
  got=$(node_plain "$root/scripts/wasm/frames_host.mjs" frames.wasm 2>&1) || true
  told "frames" "$got" $'started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\npage: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)'
fi

# C linked into the module (#3515): the C library of the link kit and a
# static library, with an lld at least as new as the Rust toolchain's (its
# own, unless COIL_LLD names one).
if [[ -z ${COIL_LLD:-} ]]; then
  host=$(rustc -vV | sed -n 's/^host: //p')
  export COIL_LLD="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
fi
if ! clang --target=wasm32-wasip1 -O2 -c "$root/scripts/wasm/c_lib.c" -o c_lib.o 2> c_lib.log; then
  echo "FAIL C calls: clang cannot build for wasm32-wasip1"
  cat c_lib.log
  failed=1
else
  ar rcs libgeo.a c_lib.o
  python3 "$root/scripts/build_target_kit.py" --triple wasm32-wasip1 --coil "$coil" --out kit
  tar xzf kit/coil-target-wasm32-wasip1.tar.gz -C kit
  export COIL_TARGETS_DIR=$PWD/kit
  c=(--allow-libc --allow-dload geo --link-static geo=libgeo.a)
  if package c_calls.wasm "$root/scripts/wasm/c_calls.coil" "${c[@]}"; then
    told "C calls" "$(node_run c_calls.wasm 2>&1)" $'abs = 5\nstrlen = 5\nprintf 7 seven 7.25\ntwice = 42\nadd = 11 22\nwrap = 3.0\napply = 27 41\neach = 60\nwith_text = 8\nhalve = 2.0\nitem = 15\npointers = 8 30 5\ndeclared twice = -42 -8 true'
  fi
  if package c_waits.wasm "$root/scripts/wasm/c_waits.coil" "${c[@]}"; then
    told "a wait in a callback" "$(node_run c_waits.wasm 2>&1)" 12
  fi
fi

# There is no runner to put a program into.
printf 'fn main() {\n}\n' > empty.coil
if "$coil" package --root "$stdlib" --target wasm32-wasip1 --no-aot -o bad.wasm empty.coil 2> bad.log; then
  echo "FAIL: \`--no-aot\` for wasm succeeded"
  failed=1
else
  echo "ok   \`--no-aot\` is refused"
fi
exit $failed

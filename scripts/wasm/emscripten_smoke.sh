#!/usr/bin/env bash
# `coil package --target wasm32-unknown-emscripten` end to end: package
# examples, without threads and with `--threads`, run each under Node and
# compare its stdout and exit code with the same program run by native
# `coil`, then drive a frame loop as the packaged page does and call C.
#
#   scripts/wasm/emscripten_smoke.sh COIL STDLIB_ROOT
#
# COIL_TARGETS_DIR has the files of scripts/wasm/build_web_base.sh for the
# target, and emcc is on PATH for the C calls. CI's `wasm codegen parity`
# job runs it (docs/internals/wasm.md, "Emscripten").
set -euo pipefail

coil=$(realpath "$1")
stdlib=$(realpath "$2")
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A cross-section: loops and calls, collections, classes, generators,
# threads (run on one thread without `--threads`), strings, raise and panic,
# and recursion deeper than compiled code's stack budget.
examples=(fib vec tree collections_map coro_gen coro_send thread_join thread_channel string_fmt option result raise_try panic)

failed=0
cd "$work"

# package MODE OUT SOURCE [flags]: `plain`, or `threads` with `--threads`.
package() {
  local mode=$1 out=$2 src=$3
  shift 3
  [[ $mode == threads ]] && set -- "$@" --threads
  "$coil" package --root "$stdlib" --target wasm32-unknown-emscripten "$@" -o "$out" "$src" 2> "$out.log" && return
  echo "FAIL $(basename "$src") ($mode): packaging failed"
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
    diff <(echo "$3") <(echo "$2") | head -30 || true
    failed=1
  fi
}

for name in "${examples[@]}"; do
  src="$root/examples/$name.coil"
  set +e
  "$coil" -A --root "$stdlib" "$src" > "$name.want" 2> /dev/null
  want=$?
  set -e
  # Emscripten prints whole lines: a last one without its newline gets one.
  [[ -s $name.want && $(tail -c1 "$name.want") != "" ]] && echo >> "$name.want"
  for mode in plain threads; do
    out="$name.$mode"
    package "$mode" "$out.js" "$src" -A || continue
    set +e
    timeout 120 node "$out.js" > "$out.got" 2> "$out.err"
    got=$?
    set -e
    if [[ $want != "$got" ]] || ! cmp -s "$name.want" "$out.got"; then
      echo "FAIL $name ($mode): exit $got (native $want)"
      diff "$name.want" "$out.got" | head -20 || true
      head -20 "$out.err"
      failed=1
    else
      echo "ok   $name ($mode, $(stat -c %s "$out.wasm") bytes, exit $got)"
    fi
  done
done

# A `main` loop the page drives frame by frame (#3516), with an exported
# `extern fn` the page calls between frames; `-o X.html` writes the page.
want_frames=$'started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\npage: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)'
for mode in plain threads; do
  out="frames.$mode"
  package "$mode" "$out.html" "$root/scripts/wasm/frames.coil" || continue
  if ! grep -q "src=\"$out.js\"" "$out.html" || [[ ! -f $out.wasm ]]; then
    echo "FAIL frames ($mode): no page loading $out.js beside $out.wasm"; failed=1; continue
  fi
  if [[ $mode == threads ]] && ! grep -q crossOriginIsolated "$out.html"; then
    echo "FAIL frames (threads): the page does not check cross-origin isolation"; failed=1; continue
  fi
  told "frames ($mode)" "$(timeout 120 node "$root/scripts/wasm/emscripten_frames.cjs" "$out.js" 2>&1)" "$want_frames"
done

# C called from Coil (#3515): Emscripten's C library and a static library
# emcc builds, linked by emcc.
want_c=$'abs = 5\nstrlen = 5\nprintf 7 seven 7.25\ntwice = 42\nadd = 11 22\nwrap = 3.0\napply = 27 41\neach = 60\nwith_text = 8\nhalve = 2.0\nitem = 15\npointers = 8 30 5\ndeclared twice = -42 -8 true'
for mode in plain threads; do
  flags=()
  [[ $mode == threads ]] && flags=(-pthread)
  out="c_calls.$mode"
  if ! emcc -O2 "${flags[@]}" -c "$root/scripts/wasm/c_lib.c" -o "$out.o" || ! emar rcs "$out.a" "$out.o"; then
    echo "FAIL c calls ($mode): emcc cannot build the library"; failed=1; continue
  fi
  package "$mode" "$out.js" "$root/scripts/wasm/c_calls.coil" --allow-libc --allow-dload geo --link-static "geo=$out.a" || continue
  told "c calls ($mode)" "$(timeout 120 node "$out.js" 2>&1)" "$want_c"
done

# A C function a program declares and never calls need not be linked.
cat > uncalled.coil <<'COIL'
use io::sync::println;

extern "missing" {
    fn missing_thing(int x) -> int;
}

fn unused() -> int {
    return missing_thing(1);
}

fn main() {
    println("up");
}
COIL
if package plain uncalled.js uncalled.coil --allow-dload missing --link-arg -sASSERTIONS=0; then
  told "uncalled C function" "$(node uncalled.js 2>&1)" up
fi

# The tests that need threads running at the same time (#3519).
for name in collect_beside_running_threads thread_channel_pair_by_pointer; do
  package threads "$name.js" "$root/tests/tasks/$name.coil" --include-tests -A || continue
  if got=$(timeout 120 node "$name.js" 2>&1); then
    echo "ok   $name (threads)"
  else
    echo "FAIL $name (threads):"; echo "$got" | head -20; failed=1
  fi
done

exit $failed

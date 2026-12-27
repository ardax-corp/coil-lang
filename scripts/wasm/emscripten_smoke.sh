#!/usr/bin/env bash
# `coil package --target wasm32-unknown-emscripten` end to end: package
# examples with the Emscripten `coil-embed`, run each under Node and compare
# its stdout and exit code with the same program run by native `coil`, then
# drive a frame loop as the packaged page does.
#
#   scripts/wasm/emscripten_smoke.sh COIL RUNNER_WASM STDLIB_ROOT [THREADS_RUNNER_WASM]
#
# THREADS_RUNNER_WASM, the runner built with threads (#3519, `coil package
# --threads`; docs/internals/wasm.md, "Threads"), runs the examples, the
# tests that need threads at the same time and the frame loop again on it.
#
# RUNNER_WASM is target/wasm32-unknown-emscripten/release/coil_embed.wasm,
# with the coil-embed.js emcc wrote beside it, and for the C calls the
# runner's object (scripts/wasm/build_runner_object.py --triple
# wasm32-unknown-emscripten) and emcc on PATH. CI's `wasm codegen parity`
# job runs it (docs/internals/wasm.md, "Emscripten").
set -euo pipefail

coil=$(realpath "$1")
runner=$(realpath "$2")
stdlib=$(realpath "$3")
threads_runner=${4:+$(realpath "$4")}
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A cross-section: loops and calls, collections, classes, generators,
# threads (run on one thread), strings, raise and panic, and recursion
# deeper than compiled code's stack budget.
examples=(fib vec tree collections_map coro_gen coro_send thread_join thread_channel string_fmt option result raise_try panic wasm_deep_recursion)

failed=0
cd "$work"
for codegen in 0 1; do
  for name in "${examples[@]}"; do
    src="$root/examples/$name.coil"
    out="$name.$codegen"
    COIL_WASM_CODEGEN=$codegen "$coil" package -A --root "$stdlib" --target wasm32-unknown-emscripten \
      --runner "$runner" -o "$out.js" "$src" 2> "$out.package.log" || {
      echo "FAIL $name (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
    }
    set +e
    "$coil" -A --root "$stdlib" "$src" > "$name.want" 2> /dev/null
    want=$?
    # Emscripten prints whole lines: a last one without its newline gets one.
    [[ -s $name.want && $(tail -c1 "$name.want") != "" ]] && echo >> "$name.want"
    node "$out.js" > "$out.got" 2> "$out.err"
    got=$?
    set -e
    if [[ $want != "$got" ]] || ! cmp -s "$name.want" "$out.got"; then
      echo "FAIL $name (codegen $codegen): exit $got (native $want)"
      diff "$name.want" "$out.got" | head -20 || true
      head -20 "$out.err"
      failed=1
    else
      echo "ok   $name (codegen $codegen, $(stat -c %s "$out.wasm") bytes, exit $got)"
    fi
  done
done

# A `main` loop the page drives frame by frame (#3516), with an exported
# `extern fn` the page calls between frames; `-o X.html` writes the page.
want_frames=$'started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\npage: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)'
for codegen in 0 1; do
  out="frames.$codegen"
  if ! COIL_WASM_CODEGEN=$codegen "$coil" package --root "$stdlib" --target wasm32-unknown-emscripten \
      --runner "$runner" -o "$out.html" "$root/scripts/wasm/frames.coil" 2> "$out.package.log"; then
    echo "FAIL frames (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
  fi
  if ! grep -q "src=\"$out.js\"" "$out.html" || [[ ! -f $out.wasm ]]; then
    echo "FAIL frames (codegen $codegen): no page loading $out.js beside $out.wasm"; failed=1; continue
  fi
  got=$(node "$root/scripts/wasm/emscripten_frames.cjs" "$out.js" 2>&1) || true
  if [[ $got != "$want_frames" ]]; then
    echo "FAIL frames (codegen $codegen):"; echo "$got"; failed=1
  else
    echo "ok   frames (codegen $codegen)"
  fi
done

# C called from Coil (#3515): Emscripten's C library and a static library
# emcc builds, linked into the runner again by emcc.
want_c=$'abs = 5\nstrlen = 5\nprintf 7 seven 7.25\ntwice = 42\nadd = 11 22\nwrap = 3.0\napply = 27 41\neach = 60\nwith_text = 8\nhalve = 2.0\nitem = 15\npointers = 8 30 5'
if ! emcc -O2 -c "$root/scripts/wasm/c_lib.c" -o c_lib.o 2>c_lib.log || ! emar rcs libgeo.a c_lib.o 2>>c_lib.log; then
  echo "FAIL c calls: emcc cannot build the library"; cat c_lib.log; failed=1
else
  for codegen in 0 1; do
    out="c_calls.$codegen"
    if ! COIL_WASM_CODEGEN=$codegen "$coil" package --allow-libc --allow-dload geo --root "$stdlib" \
      --target wasm32-unknown-emscripten --runner "$runner" --link-static geo=libgeo.a \
      -o "$out.js" "$root/scripts/wasm/c_calls.coil" 2>"$out.package.log"; then
      echo "FAIL c calls (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
    fi
    got=$(node "$out.js" 2>&1) || true
    if [[ $got != "$want_c" ]]; then
      echo "FAIL c calls (codegen $codegen):"; echo "$got"; failed=1
    else
      echo "ok   c calls (codegen $codegen)"
    fi
  done
fi

# The runner with threads (#3519): the same examples (threads on web
# workers now), the tests that need threads running at the same time, and
# the frame loop.
if [[ -n $threads_runner ]]; then
  for name in "${examples[@]}"; do
    src="$root/examples/$name.coil"
    out="$name.threads"
    "$coil" package -A --root "$stdlib" --target wasm32-unknown-emscripten --threads \
      --runner "$threads_runner" -o "$out.js" "$src" 2> "$out.package.log" || {
      echo "FAIL $name (threads): packaging failed"; cat "$out.package.log"; failed=1; continue
    }
    set +e
    node "$out.js" > "$out.got" 2> "$out.err"
    got=$?
    "$coil" -A --root "$stdlib" "$src" > /dev/null 2>&1
    want=$?
    set -e
    if [[ $want != "$got" ]] || ! cmp -s "$name.want" "$out.got"; then
      echo "FAIL $name (threads): exit $got (native $want)"
      diff "$name.want" "$out.got" | head -20 || true
      head -20 "$out.err"
      failed=1
    else
      echo "ok   $name (threads, exit $got)"
    fi
  done
  for src in "$root"/tests/tasks/collect_beside_running_threads.coil "$root"/tests/tasks/thread_channel_pair_by_pointer.coil; do
    name=$(basename "$src" .coil)
    "$coil" package --include-tests -A --root "$stdlib" --target wasm32-unknown-emscripten --threads \
      --runner "$threads_runner" -o "$name.js" "$src" 2> "$name.package.log" || {
      echo "FAIL $name (threads): packaging failed"; cat "$name.package.log"; failed=1; continue
    }
    if got=$(timeout 120 node "$name.js" 2>&1); then
      echo "ok   $name (threads)"
    else
      echo "FAIL $name (threads):"; echo "$got" | head -20; failed=1
    fi
  done
  out="frames.threads"
  if ! "$coil" package --root "$stdlib" --target wasm32-unknown-emscripten --threads \
      --runner "$threads_runner" -o "$out.html" "$root/scripts/wasm/frames.coil" 2> "$out.package.log"; then
    echo "FAIL frames (threads): packaging failed"; cat "$out.package.log"; failed=1
  else
    got=$(node "$root/scripts/wasm/emscripten_frames.cjs" "$out.js" 2>&1) || true
    if [[ $got != "$want_frames" ]]; then
      echo "FAIL frames (threads):"; echo "$got"; failed=1
    elif ! grep -q crossOriginIsolated "$out.html"; then
      echo "FAIL frames (threads): the page does not check cross-origin isolation"; failed=1
    else
      echo "ok   frames (threads)"
    fi
  fi
fi

exit $failed

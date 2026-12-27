#!/usr/bin/env bash
# `coil package --target wasm32-wasip1` end to end: package examples with the
# wasm32-wasip1 `coil-embed`, run each module under Node's WASI and compare
# its stdout and exit code with the same program run by native `coil`.
#
#   scripts/wasm_package_smoke.sh COIL RUNNER_WASM STDLIB_ROOT
#
# The C calls need the runner's object beside RUNNER_WASM
# (scripts/wasm/build_runner_object.py) and clang with the wasm32 target.
#
# CI's `wasm` job runs it (docs/internals/wasm.md, "Packaged programs").
set -euo pipefail
# The mixed-package cases below lean on `$words` call twins, which a wasm
# package leaves out by default, to put bodies on the interpreter.
export COIL_WASM_WIDE_TWINS=1

coil=$(realpath "$1")
runner=$(realpath "$2")
stdlib=$(realpath "$3")
root=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# A cross-section: loops and calls, collections, classes, generators,
# threads (run on one thread), strings, raise and panic, files, and
# recursion deeper than compiled code's stack budget.
examples=(fib vec tree collections_map coro_gen coro_send thread_join thread_channel string_fmt option result raise_try panic io_file wasm_deep_recursion)

node_run() {
  node --no-warnings --no-turbo-fast-api-calls "$root/scripts/wasi_coil.mjs" "$@"
}

failed=0
cd "$work"
# Each twice: on the MIR interpreter, and compiled to wasm
# (the default; `COIL_WASM_CODEGEN=0` for the interpreter alone,
# docs/internals/wasm.md, "Compiled code").
for mode in interp compiled; do
  codegen=0
  [[ $mode == compiled ]] && codegen=1
  for level in 0 2; do
    out="closure_roots.$mode.$level"
    COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc -O"$level" \
      --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm_closure_roots.coil" 2>"$out.package.log"
    if [[ $mode == compiled ]]; then
      grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    fi
    [[ $(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace") == 't7:0,t7:1,t7:2,' ]]
    [[ $(grep -c "^coil roots: wasi $mode apply frames=3 " "$out.trace") == 3 ]]
    [[ $(grep -c 'gc complete source=snapshot' "$out.trace") == 3 ]]
    words=$(awk '/apply frames=3 / {split($7,a,"=");print a[2];exit}' "$out.trace")
    [[ $words -gt 0 ]]
    [[ $(COIL_ROOT_SNAPSHOT_MAX=$((words-1)) node_run "$out.wasm") == 't7:10,t7:11,t7:12,' ]]
    [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == 't7:10,t7:11,t7:12,' ]]
  done
  if [[ $mode == compiled ]]; then
    for level in 0 2; do
      out="mixed_closure.$level"
      COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=1 "$coil" package --no-build-cache --memory gc -O"$level" --include-tests \
        --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
        -o "$out.wasm" "$root/scripts/wasm_mixed_closure.coil" 2>"$out.package.log"
      grep -q '^note: `main` runs on the interpreter:' "$out.package.log"
      [[ $(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace") == 'held73t7:0,t7:1,t7:2,' ]]
      [[ $(grep -c '^coil roots: wasi mixed-apply frames=4 ' "$out.trace") == 3 ]]
      [[ $(grep -c 'gc complete source=snapshot' "$out.trace") == 3 ]]
      words=$(awk '/mixed-apply frames=4 / {split($6,a,"=");print a[2];exit}' "$out.trace")
      [[ $words -gt 0 ]]
      [[ $(COIL_ROOT_SNAPSHOT_MAX=$((words-1)) node_run "$out.wasm") == 'held73t7:10,t7:11,t7:12,' ]]
    done
  fi
  # Recursive main retains. A direct callee and main can each collect.
  out="roots.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_roots.coil" 2> "$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  retained='0 0 11 23 11 37'
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  [[ $(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace") == '1 1 11 0 11 37' ]]
  grep -q '^coil roots: gc complete .*static=[1-9][0-9]* .*parity=ok' "$out.trace"
  if [[ $mode == compiled ]]; then
    [[ $(grep -c '^coil roots: wasi compiled main words=' "$out.trace") == 1 ]]
  fi
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == "$retained" ]]
  echo "ok   roots ($mode)"

  out="caller.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_caller.coil" 2> "$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  expected="101 100 100 11 11 1 0 1 0 0"
  [[ $(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace") == "$expected" ]]
  for frames in 3 2 9 8; do
    [[ $(grep -c "^coil roots: wasi $mode chain frames=$frames " "$out.trace") == 1 ]]
  done
  [[ $(grep -c "^coil roots: wasi $mode apply frames=3 " "$out.trace") == 1 ]]
  [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 5 ]]
  [[ $(grep -c '^coil roots: gc incomplete source=wasm retain-all' "$out.trace") == 0 ]]
  [[ $(grep -c 'storage refused' "$out.trace") == 0 ]]
  # A refused nine-frame snapshot must not poison the next eight-frame call.
  eight=$(awk -v mode="$mode" '$4 == mode && $6 == "frames=8" {split($7,a,"=");print a[2]}' "$out.trace")
  [[ $eight -gt 0 ]]
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$eight COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.eight") == "101 100 100 11 11 0 31 1 0 0" ]]
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == '24 23 23 11 11 0 31 0 31 32' ]]
  echo "ok   caller ($mode)"
  # The direct MIR yield publishes a fresh snapshot on each park.
  # The compiled route must publish the actual completed park record.
  out="yield.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_yield_roots.coil" 2> "$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  retained=$'0 11 23\n0 11 42 27\n53 0 11 42'
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    [[ $(grep -c '^coil roots: wasi compiled main words=' "$out.trace") == 3 ]]
    [[ $(grep -c '^coil roots: wasi compiled park yield ' "$out.trace") == 2 ]]
  fi
  [[ $actual == $'1 11 0\n1 11 42 0\n53 1 0 0' ]]
  [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 3 ]]
  [[ $(awk '/^coil roots: wasi yield / {print $5}' "$out.trace") == $'generation=1\ngeneration=2' ]]
  # Only the active frame fits. Both parks must retain everything.
  total=$(awk '/^coil roots: wasi yield / {split($7,a,"="); print a[2]; exit}' "$out.trace")
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) node_run "$out.wasm") == $'0 11 23\n0 11 42 27\n53 1 0 0' ]]
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == "$retained" ]]
  if [[ $mode == interp ]]; then
    # At -O0 main releases the completed generator before collecting.
    COIL_WASM_CODEGEN=0 "$coil" package --memory gc -O0 --fold-calls off \
      --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.unopt.wasm" "$root/scripts/wasm_yield_roots.coil"
    [[ $(node_run "$out.unopt.wasm") == "$actual" ]]
  fi
  echo "ok   yield ($mode)"
  # Two frames may alias a managed object. Only continuation identities
  # must be unique. At O0 the abandoned generator closes before check.
  for opt in 0 2; do
    out="census.$mode.O$opt"
    COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc "-O$opt" --fold-calls off \
      --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm_yield_census.coil" 2> "$out.package.log" || {
        cat "$out.package.log" >&2; exit 1
      }
    if [[ $mode == compiled ]]; then
      grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    fi
    actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
    parked=$(awk '/^coil roots: wasi census / {print $5}' "$out.trace")
    if [[ $opt == 0 ]]; then
      [[ $actual == $'1 11 42 0\n1 0 42 0\nclosed 77\n1 0 42 0\n1 0 42 0\n111 142' ]]
      [[ $parked == $'parked=2\nparked=1\nparked=1\nparked=1' ]]
    else
      [[ $actual == $'1 11 42 0\n1 0 42 0\n1 77 42 0\nclosed 77\n1 0 42 0\n111 142' ]]
      [[ $parked == $'parked=2\nparked=1\nparked=2\nparked=1' ]]
    fi
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 4 ]]
    # The first view fits. Missing the second must reject the entire pass.
    total=$(awk '/^coil roots: wasi census / {split($6,a,"="); print a[2]; exit}' "$out.trace")
    limited=$(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) node_run "$out.wasm")
    [[ ${limited%%$'\n'*} == '0 11 42 23' ]]
    COIL_ROOT_SNAPSHOT_MAX=0 COIL_ROOT_PARITY=report node_run "$out.wasm" >"$out.zero" 2>"$out.zero.trace"
    [[ $(grep -c '^coil roots: gc incomplete .*retain-all' "$out.zero.trace") == 4 ]]
    [[ $(grep -c '^closed 77$' "$out.zero") == 1 && $(tail -1 "$out.zero") == '111 142' ]]
    echo "ok   census ($mode O$opt)"
  done

  # A direct condition wait may publish only while the task is blocked.
  # After notification it is queued, even though the same call is parked.
  out="wait.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package --memory gc -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_wait_roots.coil" 2> "$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  retained=$'0 23 0\n0 27 0\n0 31 84\n22 274 0'
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    [[ $(grep -c '^coil roots: wasi compiled park wait ' "$out.trace") == 2 ]]
  fi
  [[ $actual == $'1 0 0\n0 27 0\n1 0 84\n22 274 0' ]]
  [[ $(awk '/^coil roots: wasi wait / {print $5}' "$out.trace") == $'generation=1\ngeneration=2' ]]
  [[ $(grep -c '^coil roots: gc complete .*task=1 .*parity=ok' "$out.trace") == 2 ]]
  total=$(awk '/^coil roots: wasi wait / {split($7,a,"="); print a[2]; exit}' "$out.trace")
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) node_run "$out.wasm") == "$retained" ]]
  echo "ok   wait ($mode)"

  # Only allocation pressure can collect in this loop. The explicit
  # collection fixture above must never be reported as a pressure pass.
  [[ $(grep -c '^coil roots: wasi pressure ' "roots.$mode.trace") == 0 ]]
  out="pressure.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure.coil" 2> "$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  retained='11 23 11 499'
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == '11 0 11 499' ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace")
  [[ $passes -gt 0 && $(grep -c '^coil roots: gc complete .*static=1 .*parity=ok' "$out.trace") == "$passes" ]]
  words=$(awk '/^coil roots: wasi pressure header / {split($6,a,"="); print a[2]; exit}' "$out.trace")
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((words-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: wasi pressure ' "$out.short") == 0 ]]
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    [[ $(grep -c '^coil roots: wasi compiled poll ' "$out.trace") == "$passes" ]]
  fi
  echo "ok   pressure ($mode)"

  # A direct caller still owns a live object while its callee polls.
  out="pressure_chain.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure_chain.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  retained=$'11 23 11 499\n71 71'
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  route=interp
  if [[ $mode == compiled ]]; then
    route=compiled
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  [[ $actual == $'11 0 11 499\n71 71' ]]
  # Formatting the final output can itself poll in a different chain
  # after returning. Isolate the two-frame loop with its exact limit.
  words=$(awk -v route="$route" '$4 == route && $5 == "pressure" && $6 == "frames=2" {split($7,a,"="); print a[2]; exit}' "$out.trace")
  [[ -n $words ]]
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$words COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.fit") == "$actual" ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.fit")
  [[ $passes -gt 0 && $(grep -c "^coil roots: wasi $route pressure frames=2 " "$out.fit") == "$passes" ]]
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((words-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   pressure_chain ($mode)"
  # Expand independent live owners in the caller and the polling child.
  # Each individual spill must exceed the v1 generation slot.
  if [[ $mode == compiled ]]; then
    out=wide_spill
    {
      sed '/^static let saved/q' "$root/scripts/wasm_active_census.coil"
      for body in wide main; do
        if [[ $body == main ]]; then
          echo '#[allocator(MarkSweep, gc_threshold = 8192)]'
        else
          echo '#[inline(never)]'
        fi
        echo "fn $body() {"
        for i in {1..40}; do
          echo "let owner$i = new Item($i, 2, 3, 4, 5); let w$i = weak(owner$i);"
        done
        if [[ $body == main ]]; then
          echo 'wide();'
        else
          echo 'let lost = expired(21); let i = 0;'
          echo 'while i < 500 { saved = Some(new Item(i, 2, 3, 4, 5)); i += 1; }'
          echo 'let _ = set_auto_collect(false); let _ = println(format("%i", read(lost)));'
        fi
        echo 'let dead = expired(23); collect(); let sum = 0;'
        for i in {1..40}; do
          echo "sum += owner$i.n + read(w$i);"
        done
        echo 'let _ = println(format("%i %i", read(dead), sum)); }'
      done
    } >"$out.coil"
    for level in 0 2; do
      COIL_WASM_CODEGEN=1 "$coil" package -O"$level" --fold-calls off \
        --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
        -o "$out.wasm" "$out.coil" 2>"$out.package.log" || {
          cat "$out.package.log" >&2; exit 1
        }
      grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
      actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
      [[ $actual == $'0\n0 1640\n0 1640' ]]
      main=$(awk '/^coil roots: wasi compiled main / {split($6,a,"=");print a[2]}' "$out.trace")
      total=$(awk '/^coil roots: wasi compiled chain frames=2 / {split($7,a,"=");print a[2]}' "$out.trace")
      [[ $main -gt 555 && $((total-main)) -gt 555 ]]
      grep -q "^coil roots: wasi compiled pressure frames=2 words=$total$" "$out.trace"
      grep -q '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace"
      [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") -ge 3 ]]
      [[ $(COIL_ROOT_SNAPSHOT_MAX=$total node_run "$out.wasm") == "$actual" ]]
      [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) node_run "$out.wasm") == $'21\n23 1640\n0 1640' ]]
      [[ $(COIL_ROOT_SNAPSHOT_MAX=512 COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.low") == $'21\n23 1640\n23 1640' ]]
      [[ $(grep -c '^coil roots: gc complete' "$out.low") == 0 ]]
      grep -q '^coil roots: wasi wide storage refused reason=budget$' "$out.low"
      echo "ok   wide_spill (compiled, O$level)"
    done
  fi


  # Each caller owns a live object across a pressure poll and a later
  # explicit collection. The combined spill exceeds the v1 frame scratch.
  for level in 0 2; do
    out="active_census.$mode.$level"
    COIL_WASM_CODEGEN=$codegen "$coil" package -O"$level" --fold-calls off \
      --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm_active_census.coil" 2>"$out.package.log" || {
        cat "$out.package.log" >&2; exit 1
      }
    if [[ $mode == compiled ]]; then
      grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
    fi
    actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
    [[ $actual == $'0 0\n0 0\n2756' ]]
    words=$(awk -v mode="$mode" '$4 == mode && /^coil roots: wasi [a-z]+ chain frames=14 / {split($7,a,"="); print a[2]; exit}' "$out.trace")
    # Back edges can also own parallel-move scratch. At a budget that
    # fits only the explicit snapshot, pressure must retain everything.
    poll=$(awk -v mode="$mode" '$4 == mode && /^coil roots: wasi [a-z]+ pressure frames=14 / {split($7,a,"="); print a[2]; exit}' "$out.trace")
    [[ $words -gt 512 && $poll -ge $words ]]
    if [[ $poll -gt $words ]]; then
      [[ $(COIL_ROOT_SNAPSHOT_MAX=$words COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.explicit") == $'21 22\n0 0\n2756' ]]
      [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.explicit") == 1 ]]
      [[ $(grep -c '^coil roots: wasi pressure header' "$out.explicit") == 0 ]]
    fi
    [[ $(COIL_ROOT_SNAPSHOT_MAX=$poll COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.fit") == "$actual" ]]
    grep -q "^coil roots: wasi $mode pressure frames=14 words=$poll$" "$out.fit"
    grep -q '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.fit"
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.fit") -ge 2 ]]
    [[ $(COIL_ROOT_SNAPSHOT_MAX=$((words-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == $'21 22\n23 24\n2756' ]]
    [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
    grep -q '^coil roots: wasi active storage refused reason=budget$' "$out.short"
    if [[ $mode == compiled ]]; then
      [[ $(COIL_ROOT_SNAPSHOT_MAX=512 COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.partial") == $'21 22\n23 24\n2756' ]]
      grep -q '^coil roots: wasi caller storage refused reason=budget$' "$out.partial"
      [[ $(grep -c '^coil roots: gc complete' "$out.partial") == 0 ]]
    fi
    echo "ok   active_census ($mode, O$level)"
  done

  # Two successive direct yields across allocation pressure in a callee.
  out="pressure_yield.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure_yield.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'11 0 11 499\n11 0 11 499\n11 42 53\n71 71' ]]
  [[ $(awk '/^coil roots: wasi yield / {print $5}' "$out.trace" | uniq) == $'generation=1\ngeneration=2' ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace")
  [[ $passes -gt 1 && $(grep -c '^coil roots: wasi census parked=1 ' "$out.trace") == "$passes" ]]
  [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == "$passes" ]]
  # A partial snapshot cannot clear even the dead weak reference.
  total=$(awk '/^coil roots: wasi census parked=1 / {split($6,a,"="); if(!n || a[2]<n)n=a[2]} END{print n}' "$out.trace")
  [[ -n $total ]]
  retained=$'11 23 11 499\n11 23 11 499\n11 42 53\n71 71'
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: wasi census ' "$out.short") == 0 ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   pressure_yield ($mode)"

  # Pressure in a callee while a task waits, then queues, then waits again.
  out="pressure_wait.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure_wait.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'11 0 11 499\n11 23 11 499\n11 0 11 499\n142 274 0' ]]
  [[ $(awk '/^coil roots: wasi wait / {print $5}' "$out.trace" | uniq) == $'generation=1\ngeneration=2' ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace")
  [[ $passes -gt 1 && $(grep -c '^coil roots: wasi blocked pressure frames=2 ' "$out.trace") == "$passes" ]]
  [[ $(grep -c '^coil roots: gc complete .*task=1 .*parity=ok' "$out.trace") == "$passes" ]]
  total=$(awk '/^coil roots: wasi blocked pressure / {split($7,a,"="); if(!n || a[2]<n)n=a[2]} END{print n}' "$out.trace")
  [[ -n $total ]]
  retained=$'11 23 11 499\n11 23 11 499\n11 23 11 499\n142 274 0'
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   pressure_wait ($mode)"

  out="pressure_waiters.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure_waiters.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'11 0 11 499\n11 23 11 499\n142 566 0' ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace")
  [[ $passes -gt 1 && $(grep -c '^coil roots: wasi blocked pressure frames=2 ' "$out.trace") == "$passes" ]]
  [[ $(grep -c '^coil roots: gc complete .*task=2 .*parity=ok' "$out.trace") == "$passes" ]]
  total=$(awk '/^coil roots: wasi blocked pressure / {split($7,a,"="); if(!n || a[2]<n)n=a[2]} END{print n}' "$out.trace")
  [[ -n $total ]]
  retained=$'11 23 11 499\n11 23 11 499\n142 566 0'
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   pressure_waiters ($mode)"

  out="pressure_join.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_pressure_join.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'11 0 11 499\n82\n11 23 11 499\n142 188 0' ]]
  [[ $(grep -c '^coil roots: wasi blocked join ' "$out.trace") -gt 1 ]]
  passes=$(grep -c '^coil roots: wasi pressure header .*reclaimed=[1-9]' "$out.trace")
  [[ $passes -gt 1 && $(grep -c '^coil roots: wasi blocked pressure frames=2 ' "$out.trace") == "$passes" ]]
  [[ $(grep -c '^coil roots: gc complete .*task=2 .*parity=ok' "$out.trace") == "$passes" ]]
  total=$(awk '/^coil roots: wasi blocked pressure / {split($7,a,"="); if(!n || a[2]<n)n=a[2]} END{print n}' "$out.trace")
  [[ -n $total ]]
  retained=$'11 23 11 499\n82\n11 23 11 499\n142 188 0'
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   pressure_join ($mode)"

  # A complete active chain can lend its depth to the parked census.
  # The second call follows target completion and has no such proof.
  out="nested_join.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_nested_join.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  if [[ $mode == compiled ]]; then
    grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"
  fi
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'1 11 0 11\n82\n0 11 23 11\n142 188 0' ]]
  [[ $(grep -c "^coil roots: wasi $mode chain frames=2 " "$out.trace") == 2 ]]
  [[ $(grep -c '^coil roots: wasi blocked join ' "$out.trace") == 1 ]]
  [[ $(grep -c '^coil roots: gc complete .*task=2 .*parity=ok' "$out.trace") == 1 ]]
  total=$(awk '/^coil roots: wasi wait / {split($7,a,"="); n=a[2]} END{print n}' "$out.trace")
  [[ -n $total ]]
  retained=$'0 11 23 11\n82\n0 11 23 11\n142 188 0'
  [[ $(COIL_ROOT_SNAPSHOT_MAX=$((total-1)) COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.short") == "$retained" ]]
  [[ $(grep -c '^coil roots: gc complete' "$out.short") == 0 ]]
  echo "ok   nested_join ($mode)"

  # The managed argument is a temporary. Both the compiled caller and
  # the interpreted callee also own an item across the explicit call.
  pair_ok=$'\npair 1 12 12 53 63\n222 71 71 0\npair 1 12 12 54 54\n216 71 71 0\ntyped 1 12 12 55 63\nnumber 7000001\n228 71 71 0\ntyped 1 12 12 56 56\nnumber 7000001\n224 71 71 0'
  pair_retained=$'\npair 0 12 12 53 63\n222 71 71 25\npair 0 12 12 54 54\n216 71 71 26\ntyped 0 12 12 55 63\nnumber 7000001\n228 71 71 27\ntyped 0 12 12 56 56\nnumber 7000001\n224 71 71 28'
  out="mixed_call.$mode"
  COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_mixed_call.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  [[ $actual == $'1 11 11 41\n167 71 71 0\n1 11 11 42\n171 71 71 0'"$pair_ok" ]]
  [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 6 ]]
  if [[ $mode == compiled ]]; then
    grep -q '^note: `probe` runs on the interpreter:' "$out.package.log"
    [[ $(awk '/^coil roots: wasi mixed / {print $5}' "$out.trace") == $'generation=1\ngeneration=2\ngeneration=3\ngeneration=4\ngeneration=5\ngeneration=6' ]]
    [[ $(awk '/^coil roots: wasi mixed .* args=2 / {print $NF}' "$out.trace") == $'aliases=false\naliases=true' ]]
    [[ $(awk '/^coil roots: wasi mixed .* args=3 scalars=1 / {print $NF}' "$out.trace") == $'aliases=false\naliases=true' ]]
  fi
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == $'0 11 11 41\n167 71 71 23\n0 11 11 42\n171 71 71 24'"$pair_retained" ]]
  echo "ok   mixed_call ($mode)"

  # The same owners in the opposite direction. Only main needs MIR.
  out="mir_caller.$mode"
  COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_mir_caller.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  if [[ $mode == compiled ]]; then
    grep -q '^note: `main` runs on the interpreter:' "$out.package.log"
    [[ $(awk '/^coil roots: wasi reverse / {print $5}' "$out.trace") == $'generation=1\ngeneration=2\ngeneration=3\ngeneration=4\ngeneration=5\ngeneration=6' ]]
    [[ $(awk '/^coil roots: wasi reverse .* args=2 / {print $NF}' "$out.trace") == $'aliases=false\naliases=true' ]]
    [[ $(awk '/^coil roots: wasi reverse .* args=3 scalars=1 / {print $NF}' "$out.trace") == $'aliases=false\naliases=true' ]]
    # The same child cannot reuse the ticket for its second collection.
    [[ $actual == $'second 0 29\n1 11 11 41\n167 71 71 0\nsecond 0 29\n1 11 11 42\n171 71 71 0'"$pair_ok" ]]
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 6 ]]
  else
    [[ $actual == $'second 1 0\n1 11 11 41\n167 71 71 0\nsecond 1 0\n1 11 11 42\n171 71 71 0'"$pair_ok" ]]
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 8 ]]
  fi
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == $'second 0 29\n0 11 11 41\n167 71 71 23\nsecond 0 29\n0 11 11 42\n171 71 71 24'"$pair_retained" ]]
  echo "ok   mir_caller ($mode)"

  # Compiled helpers have already returned when interpreted main collects.
  out="list_churn.$mode"
  COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_list_churn.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  expected=$(awk 'BEGIN{for(n=100;n<107;n++) print n,n*(n-1)/2,n-1,1,1,71,71}')
  [[ $actual == "$expected" ]]
  [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 7 ]]
  if [[ $mode == compiled ]]; then
    grep -q '^note: `main` runs on the interpreter:' "$out.package.log"
    [[ $(grep -c '^coil roots: wasi active MIR frames=1 ' "$out.trace") == 7 ]]
  fi
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == "${expected// 1 1 71 71/ 0 0 71 71}" ]]
  echo "ok   list_churn ($mode)"
  # Explicit collections on a wholly compiled stack before and after
  # a wide return. The active wide call itself lacks a checked handoff.
  out="compiled_calls.$mode"
  COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=$codegen "$coil" package -O2 --fold-calls off \
    --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_compiled_calls.coil" 2>"$out.package.log" || {
      cat "$out.package.log" >&2; exit 1
    }
  actual=$(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace")
  if [[ $mode == compiled ]]; then
    grep -q '^note: `wide` runs on the interpreter:' "$out.package.log"
    [[ $actual == '11 29 19 0 71' ]]
    [[ $(grep -c '^coil roots: wasi compiled chain frames=2 ' "$out.trace") == 2 ]]
    [[ $(grep -c '^coil roots: wasi compiled main ' "$out.trace") == 1 ]]
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 3 ]]
  else
    [[ $actual == '11 6 19 0 71' ]]
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 4 ]]
  fi
  [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == '40 29 48 33 71' ]]
  echo "ok   compiled_calls ($mode)"

  # The internal three-word return has completed before collection.
  # The outer zero-argument call has no outstanding result words.
  for level in 0 2; do
    out="tuple_call.$mode.$level"
    COIL_WASM_REFUSALS=1 COIL_WASM_CODEGEN=$codegen "$coil" package -O"$level" --fold-calls off \
      --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm_tuple_call.coil" 2>"$out.package.log" || {
        cat "$out.package.log" >&2; exit 1
      }
    [[ $(COIL_ROOT_PARITY=report node_run "$out.wasm" 2>"$out.trace") == '0 71' ]]
    [[ $(grep -c '^coil roots: gc complete .*parity=ok' "$out.trace") == 1 ]]
    if [[ $mode == compiled ]]; then
      grep -q '^note: `exercise_tuple` runs on the interpreter:' "$out.package.log"
      grep -q '^coil roots: wasi mixed .* args=0 ' "$out.trace"
    fi
    [[ $(COIL_ROOT_SNAPSHOT_MAX=0 node_run "$out.wasm") == '23 71' ]]
  done
  echo "ok   tuple_call ($mode)"

  # Both classes use Counting. A hard-coded nursery bump produces the
  # correct sum for Recycle but advances the cursor on the second list.
  for strategy in bump recycle; do
    out="$strategy.$mode"
    action="advanced cursor"
    [[ $strategy == recycle ]] && action="reused slots"
    printf 'sum 16129\nreleased slots available\nsecond list %s\n' "$action" > "$out.want"
    COIL_WASM_CODEGEN=$codegen "$coil" package --allow-memory --memory "$strategy" \
      --fold-calls off --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/examples/memory-demo/custom.coil" 2> "$out.package.log" || {
        cat "$out.package.log"; exit 1
      }
    if [[ $mode == compiled ]] && ! grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"; then
      echo "FAIL $strategy: expected all application bodies to compile"
      cat "$out.package.log"; exit 1
    fi
    node_run "$out.wasm" > "$out.got"
    diff -u "$out.want" "$out.got"
    echo "ok   $strategy ($mode)"
  done
  # Exercise both the first claim and the skipped call in the same caller.
  out="finalizer.$mode"
  COIL_WASM_CODEGEN=$codegen "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/tests/memory/gc_finalizer_once_explicit_drop.coil" 2> "$out.package.log" || {
      cat "$out.package.log"; exit 1
    }
  if [[ $mode == compiled ]] && ! grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"; then
    echo "FAIL $out: expected the explicit finalizer caller to compile"
    cat "$out.package.log"; exit 1
  fi
  node_run "$out.wasm" > "$out.got"
  printf '1' | diff -u - "$out.got"
  echo "ok   $out"
  for name in "${examples[@]}"; do
    src="$root/examples/$name.coil"
    out="$name.$mode"
    COIL_WASM_CODEGEN=$codegen "$coil" package -A --root "$stdlib" --target wasm32-wasip1 --runner "$runner" -o "$out.wasm" "$src" 2> "$out.package.log" || {
      echo "FAIL $name ($mode): packaging failed"; cat "$out.package.log"; failed=1; continue
    }
    set +e
    "$coil" -A --root "$stdlib" "$src" > "$name.want" 2> /dev/null
    want=$?
    node_run "$out.wasm" > "$out.got" 2> "$out.err"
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

# Exported `extern fn`s (#3516): `main` runs, then the host calls them by
# their C names, compiled and interpreted.
want_exports=$'started\ntotal 6\nscale 2.5 1.25\nhello, page\nsaid from coil'
for codegen in 0 1; do
  out="exports.$codegen"
  if ! COIL_WASM_CODEGEN=$codegen "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm/exports.coil" 2> "$out.package.log"; then
    echo "FAIL exports (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
  fi
  got=$(node --no-warnings --no-turbo-fast-api-calls "$root/scripts/wasm/exports_host.mjs" "$out.wasm" 2>&1) || true
  if [[ $got != "$want_exports" ]]; then
    echo "FAIL exports (codegen $codegen):"; echo "$got"; failed=1
  else
    echo "ok   exports (codegen $codegen)"
  fi
done

# A `main` loop the page drives frame by frame (#3516): `_start` returns at
# the first `task::next_frame()`, and each `coil_wasm_frame` runs one turn.
want_frames=$'started\nturn 1\nhelper 0\npage: started\nturn 2\nhelper 1\npage: frame 1 -> 1 (turns 2)\nturn 3\npage: frame 2 -> 1 (turns 3)\ndone\npage: frame 3 -> 0 (turns 3)'
for codegen in 0 1; do
  out="frames.$codegen"
  if ! COIL_WASM_CODEGEN=$codegen "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
      -o "$out.wasm" "$root/scripts/wasm/frames.coil" 2> "$out.package.log"; then
    echo "FAIL frames (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
  fi
  got=$(node --no-warnings --no-turbo-fast-api-calls "$root/scripts/wasm/frames_host.mjs" "$out.wasm" 2>&1) || true
  if [[ $got != "$want_frames" ]]; then
    echo "FAIL frames (codegen $codegen):"; echo "$got"; failed=1
  else
    echo "ok   frames (codegen $codegen)"
  fi
done

# Functions that pass small tuples as words in native code (`$words` call
# twins): a wasm package compiles every body, none left to the interpreter.
out="wide_calls"
if ! COIL_WASM_WIDE_TWINS=0 COIL_WASM_REFUSALS=1 "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_wide_calls.coil" 2> "$out.package.log"; then
  echo "FAIL wide calls: packaging failed"; cat "$out.package.log"; failed=1
elif ! grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"; then
  echo "FAIL wide calls: bodies left to the interpreter:"; cat "$out.package.log"; failed=1
elif [[ $(node_run "$out.wasm") != 270 ]]; then
  echo "FAIL wide calls: wrong output"; failed=1
else
  echo "ok   wide calls compile"
fi

# Bodies that own their parameters in native code (`$own` call twins):
# each one a call enters has an entry id, so none is left to the
# interpreter, a task's two-word `join` included.
out="own_twins"
if ! COIL_WASM_REFUSALS=1 "$coil" package --root "$stdlib" --target wasm32-wasip1 --runner "$runner" \
    -o "$out.wasm" "$root/scripts/wasm_own_twins.coil" 2> "$out.package.log"; then
  echo "FAIL own twins: packaging failed"; cat "$out.package.log"; failed=1
elif ! grep -Eq '^compiled [1-9][0-9]* bodies to wasm; 0 run on the interpreter$' "$out.package.log"; then
  echo "FAIL own twins: bodies left to the interpreter:"; cat "$out.package.log"; failed=1
elif [[ $(node_run "$out.wasm") != "3 3 4 40" ]]; then
  echo "FAIL own twins: wrong output"; failed=1
else
  echo "ok   own twins compile"
fi

# C linked into the module (#3515): the C library and a static library,
# with the runner's object beside the runner
# (scripts/wasm/build_runner_object.py) and an lld at least as new as the
# Rust toolchain's (its own, unless COIL_LLD names one).
if [[ -z ${COIL_LLD:-} ]]; then
  host=$(rustc -vV | sed -n 's/^host: //p')
  export COIL_LLD="$(rustc --print sysroot)/lib/rustlib/$host/bin/rust-lld"
fi
want_c=$'abs = 5\nstrlen = 5\nprintf 7 seven 7.25\ntwice = 42\nadd = 11 22\nwrap = 3.0\napply = 27 41\neach = 60\nwith_text = 8\nhalve = 2.0\nitem = 15\npointers = 8 30 5'
if ! clang --target=wasm32-wasip1 -O2 -c "$root/scripts/wasm/c_lib.c" -o c_lib.o 2>c_lib.log; then
  echo "FAIL c calls: clang cannot build for wasm32-wasip1"; cat c_lib.log; failed=1
else
  ar rcs libgeo.a c_lib.o
  for codegen in 0 1; do
    out="c_calls.$codegen"
    if ! COIL_WASM_CODEGEN=$codegen "$coil" package --allow-libc --allow-dload geo --root "$stdlib" --target wasm32-wasip1 \
      --runner "$runner" --link-static geo=libgeo.a -o "$out.wasm" "$root/scripts/wasm/c_calls.coil" 2>"$out.package.log"; then
      echo "FAIL c calls (codegen $codegen): packaging failed"; cat "$out.package.log"; failed=1; continue
    fi
    got=$(node_run "$out.wasm" 2>&1) || true
    if [[ $got != "$want_c" ]]; then
      echo "FAIL c calls (codegen $codegen):"; echo "$got"; failed=1
    else
      echo "ok   c calls (codegen $codegen)"
    fi
  done
  # On the runtime written in Coil, with the C library of the kit.
  mkdir -p kits && ln -sfn "$(cd "$(dirname "$runner")" && pwd)" kits/wasm32-wasip1
  for program in c_calls c_waits; do
    want=$want_c
    [[ $program == c_waits ]] && want=12
    out="$program.coil"
    if ! COIL_TARGETS_DIR=$PWD/kits "$coil" package --allow-libc --allow-dload geo --root "$stdlib" --target wasm32-wasip1 \
      --runtime coil --link-static geo=libgeo.a -o "$out.wasm" "$root/scripts/wasm/$program.coil" 2>"$out.package.log"; then
      echo "FAIL $program (Coil runtime): packaging failed"; cat "$out.package.log"; failed=1; continue
    fi
    got=$(node_run "$out.wasm" 2>&1) || true
    if [[ $got != "$want" ]]; then
      echo "FAIL $program (Coil runtime):"; echo "$got"; failed=1
    else
      echo "ok   $program (Coil runtime)"
    fi
  done
fi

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

#!/usr/bin/env bash
# One `.coil` harness cell of CI: every corpus under one compiler / engine
# setting (`scripts/test_corpora.py`), with the binaries a `harness build`
# job left in harness-bin/ (coil, coil-test).
#
#   scripts/ci_harness.sh VARIANT
#
# VARIANT is one of the cells below. FLAGS holds the grants and module roots
# (CI sets it; the default is the same). Runs the same locally once
# harness-bin/ holds a build (scripts/ci_harness_build.sh).
set -uo pipefail

variant="${1:?usage: scripts/ci_harness.sh VARIANT}"
FLAGS="${FLAGS:---allow-read --allow-write --allow-net --allow-env --root examples/src --root .deps/coil-stdlib/src --root ../coil-stdlib/src}"
find harness-bin -type f -exec chmod +x {} +
run="python3 scripts/test_corpora.py --bin harness-bin"

# shellcheck disable=SC2086 # FLAGS is a word list
cell() {
  set -e
  case "$variant" in
    # As users run it: native code, each case a process of its own. In
    # release each function's register spills and reloads also go to
    # target/spills.tsv (`scripts/spill_report.py` compares them with
    # main's, advisory).
    default)
      if [ "${MODE:-release}" = release ]; then
        mkdir -p target && rm -f target/spills.tsv
        export COIL_NATIVE_SPILLS="$PWD/target/spills.tsv"
      fi
      $run -- $FLAGS ;;
    # Optimizations hide codegen bugs (LICM materializes invariants,
    # inlining drops CALL targets); run the unoptimized pipeline too.
    O0) $run -- --engine native -O 0 $FLAGS ;;
    # Each case's program says what its counts left in the heap at the end
    # (`LEAK_CHECK` in `rt.coil`), and a case that left something fails.
    # `--cell leak-smoke` keeps out files whose `// @skip leak-smoke` says
    # what they leave and why.
    leak-smoke) COIL_RC_LEAKS=1 $run -- --cell leak-smoke $FLAGS ;;
    # The runtime's own check at each case's end (`COUNT_CHECK` in
    # `rt.coil`): every live object's count is in its range. Its cycle
    # collector also runs every 64 KiB, so a count that is too low shows as
    # an object freed while in use. The memory corpus also at -O0: without
    # inlining, a call's result reaches its consumer as a call result
    # instead of a local, so the counts rc_insert places differ from the
    # default level. Generics too: uninlined calls through `forall`
    # parameters pass dictionaries the default level folds away. `--cell
    # rc-check` keeps out files whose `// @skip rc-check` says why they
    # cannot run there.
    rc-check)
      export COIL_RT_COUNT_CHECK=1
      $run -- --cell rc-check $FLAGS
      $run memory generics -- -O 0 --cell rc-check $FLAGS ;;
    # The count check under the other strategies that count resource
    # objects. Both cells' `// @skip` and `// @xfail` lines apply.
    rc-check-gc) COIL_RT_COUNT_CHECK=1 $run -- --memory gc --cell rc-check,memory-gc $FLAGS ;;
    rc-check-arena) COIL_RT_COUNT_CHECK=1 $run -- --memory arena --cell rc-check,memory-arena $FLAGS ;;
    # Every corpus compiled to wasm and run by coil's own wasm engine
    # (`docs/internals/wasm-interp.md`): raw MIR at `-O 0`, what `comptime`
    # runs and the reference native code is compared against.
    wasm) $run -- --engine wasm $FLAGS ;;
    # Each level the other cells do not run, with the MIR verifier on after
    # every pass (see `mir-verify`): it costs about 1% and names the pass.
    mir-opt) for level in 1 3 s; do COIL_MIR_VERIFY=1 $run -- -O $level --cell mir-verify $FLAGS; done ;;
    # No per-type clones: every generic call takes its shared body
    # (dictionaries, boxed words), which the default cells reach
    # only past the clone budget. A file's own
    # `// @flags --clone-budget N` still wins. `--cell` names the
    # run for the `// @xfail clone-budget-0 #issue` header lines:
    # those files must fail, and one that passes fails the cell.
    # The MIR verifier (`MirFunc::verify`, `verify_dominance`) on every
    # body as lowered and after each MIR pass, which only debug
    # builds run otherwise: a pass that breaks SSA is a hang or a
    # wrong value in a release build (#2422). A violation panics,
    # naming the pass, the function and the file, and ends that
    # corpus's process, so a file with a filed violation is kept out
    # with `// @skip mir-verify #issue`. `mir-opt` runs the other
    # levels this way.
    mir-verify) for level in 0 2; do COIL_MIR_VERIFY=1 $run -- -O $level --cell mir-verify $FLAGS; done ;;
    # Every program with a `main` (corpus, examples, perf benches)
    # as its own process with `--auto-par on` and `--auto-par off`,
    # on 8 workers: stdout, stderr and the exit
    # code must be the same. `// @skip auto-par <why>` keeps out a
    # program whose output depends on time or scheduling, and
    # `// @xfail auto-par #issue` lists a known difference.
    auto-par) python3 scripts/auto_par_diff.py --bin harness-bin -- $FLAGS ;;
    # Every program, packaged on the runtime written in Coil
    # (docs/internals/coil-runtime-aot.md) and run: it must do what the wasm
    # engine does. `// @skip coil-runtime <why>` and
    # `// @xfail coil-runtime #issue` as for the cells above. In quarters.
    coil-runtime-[1-4])
      python3 scripts/coil_runtime_parity.py harness-bin/coil tests examples \
        --shard "${variant##*-}/4" --max-refused 0 -- -A --allow-libc --allow-memory $FLAGS ;;
    # Every corpus in a program of the `Arena` strategy
    # (`docs/internals/memory-strategy.md`): only resource objects are
    # counted and the rest goes at heap end. A file about counting
    # (weaks, frees, the cycle collector) says why on its
    # `// @skip memory-arena <why>` line.
    memory-arena)
      for engine in native wasm; do
        $run -- --engine $engine --memory arena --cell memory-arena $FLAGS
      done ;;
    # Every corpus in a program of the `MarkSweep` strategy: only resource
    # objects are counted, and the tracing collector frees the rest, reading
    # stacks conservatively. A file about counting (weaks that clear at a
    # given collect, memory given back at once, the cycle collector) says
    # why on its `// @skip memory-gc <why>` line.
    memory-gc)
      for engine in native wasm; do
        $run -- --engine $engine --memory gc --cell memory-gc $FLAGS
      done ;;
    clone-budget-0)
      for engine in native wasm; do
        $run -- --engine $engine --clone-budget 0 --cell clone-budget-0 $FLAGS
      done ;;
    *) echo "scripts/ci_harness.sh: unknown cell $variant" >&2; exit 2 ;;
  esac
}

( cell )
status=$?

# A packaged program builds.
if [ "$variant" = default ]; then
  mkdir -p target/native-hello
  printf 'use io::sync::println;\nfn main() {\n    let _ = println("hello");\n}\n' > target/native-hello/hello.coil
  harness-bin/coil package --root .deps/coil-stdlib/src target/native-hello/hello.coil -o target/native-hello/hello || status=1
  ls -l target/native-hello/hello || status=1
  if [ "${MODE:-release}" = release ] && [ "$(uname -s)" = Linux ]; then
    # Every C function the runtime written in Coil imports is in a group of
    # scripts/platform/runtime_imports.txt (#3518).
    python3 scripts/platform/runtime_imports.py harness-bin/coil --check || status=1
    # An OS the runtime has no layer for reaches it only through
    # coil_platform.h: Linux described so, its programs agree with Linux's.
    python3 scripts/platform/freestanding.py harness-bin/coil --root examples/src --root .deps/coil-stdlib/src \
      tests/tasks tests/memory || status=1
  fi
fi

# The examples in the builtin doc stubs (compiler/src/builtin_docs/) and the
# embedded modules (compiler/src/prelude/, such as `task`), which no test file
# imports. `-A`: they show exit and FFI too.
if [ "$status" -eq 0 ] && { [ "$variant" = default ] || [ "$variant" = O0 ]; }; then
  opt=()
  if [ "$variant" = O0 ]; then opt=(-O 0); fi
  for docs in compiler/src/builtin_docs compiler/src/prelude; do
    harness-bin/coil test --doc-tests-only -A ${opt[@]+"${opt[@]}"} \
      --root examples/src --root .deps/coil-stdlib/src "$docs" || { status=1; break; }
  done
fi

exit "$status"

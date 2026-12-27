#!/usr/bin/env bash
# One `.coil` harness cell of CI: every corpus under one compiler / engine
# setting (`scripts/test_corpora.py`), with the binaries a `harness build`
# job left in harness-bin/ (coil, coil-test, libcoil.a; rc-check/coil-test
# for the count check).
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
    # Each function's register spills and reloads go to target/spills.tsv
    # (`scripts/spill_report.py` compares them with main's, advisory).
    default) mkdir -p target && rm -f target/spills.tsv && COIL_NATIVE_SPILLS="$PWD/target/spills.tsv" $run -- --engine native $FLAGS ;;
    # Optimizations hide codegen bugs (LICM materializes invariants,
    # inlining drops CALL targets); run the unoptimized pipeline too.
    O0) $run -- --engine native -O 0 $FLAGS ;;
    leak-smoke)
      # Each corpus process gets 320 MiB of address space above the
      # harness's own code, one job and one malloc arena: a thread's
      # own arena reserves 64 MiB of address space, so whether a deep
      # test fits would depend on the order of the files. A leak
      # grows far past this; a million-frame recursion on the
      # interpreter takes about 128 MiB.
      # 64 of the 320 MiB are for the reactor's threads: each reserves
      # an 8 MiB stack, and how many are alive (up to eight were) is a
      # matter of timing (#3543).
      # Parked frames, because a fiber's reserved stack counts as
      # address space with nothing behind it.
      code_kb=$(( $(size -d harness-bin/coil-test | awk 'NR==2 {print $4}') / 1024 ))
      MALLOC_ARENA_MAX=1 COIL_NO_FIBERS=1 $run -j 1 --limit-as-kb $(( code_kb + 327680 )) -- --engine mir --cell leak-smoke $FLAGS ;;
    # The cycle collector at every safepoint, after a check that
    # no heap word names a freed object and no count is below the
    # heap words that own it (`Heap::rc_check`). The memory corpus
    # also at -O0: without inlining, a call's result reaches its
    # consumer as a call result instead of a local, so the counts
    # rc_insert places differ from the default level. Generics too:
    # uninlined calls through `forall` parameters pass dictionaries
    # the default level folds away. A walk of the heap per safepoint
    # costs time quadratic in what a case keeps live, so a case holds
    # thousands of objects, not hundreds of thousands. The per-case
    # wall limit is wider than the default 600 s for slow runners.
    # `--cell rc-check` keeps out files whose `// @skip rc-check`
    # says why they cannot run there.
    rc-check)
      $run --harness harness-bin/rc-check/coil-test -- --engine native --wall-timeout 1200 --cell rc-check $FLAGS
      $run --harness harness-bin/rc-check/coil-test memory generics -- --engine native -O 0 --wall-timeout 1200 --cell rc-check $FLAGS
      COIL_CODE_IMAGE_CHECK=1 $run --harness harness-bin/rc-check/coil-test memory -- --engine native --wall-timeout 1200 --cell rc-check $FLAGS
      $run --harness harness-bin/rc-check/coil-test -- --engine mir --wall-timeout 1200 --cell rc-check $FLAGS
      # And the frames parked on the heap, as on wasm.
      COIL_NO_FIBERS=1 $run --harness harness-bin/rc-check/coil-test -- --engine mir --wall-timeout 1200 --cell rc-check $FLAGS ;;
    # The count check under the other strategies that count resource
    # objects: after each tracing sweep (the collector runs after every 64 KiB
    # allocated) and at each region's exit, no object names one they freed.
    # Both cells' `// @skip` and `// @xfail` lines apply.
    rc-check-gc)
      $run --harness harness-bin/rc-check/coil-test -- --engine native --wall-timeout 1200 --memory gc --cell rc-check,memory-gc $FLAGS ;;
    rc-check-arena)
      $run --harness harness-bin/rc-check/coil-test -- --engine native --wall-timeout 1200 --memory arena --cell rc-check,memory-arena $FLAGS ;;
    # Every corpus on native code (`docs/internals/native.md`). Each
    # run also records the bodies native code refused
    # (`scripts/native_inventory.py`, next step). Every program goes
    # through a code image and runs from the copy, as a code cache
    # hit would: the `default` cells run compiled code as it is.
    native) mkdir -p target && COIL_CODE_IMAGE_CHECK=1 COIL_NATIVE_INVENTORY="$PWD/target/native-inventory.tsv" $run -- --engine native $FLAGS ;;
    # Every corpus on the MIR interpreter: raw MIR at `-O 0`, the
    # reference the optimized engines are compared against
    # (`docs/internals/mir-interp.md`).
    # Every body also goes through the MIR archive format and must
    # come back equal: the run uses the copy.
    mir) COIL_MIR_ARCHIVE_CHECK=1 $run -- --engine mir $FLAGS ;;
    # And each level above it, on the MIR native code compiles: a
    # failure here and not in `mir` is a pass's.
    # With the MIR verifier on after every pass (see `mir-verify`):
    # it costs about 1% and names the pass.
    mir-opt) for level in 1 2 3 s; do COIL_MIR_VERIFY=1 $run -- --engine mir -O $level --cell mir-verify $FLAGS; done ;;
    # Generators and tasks parked on the heap instead of on fibers:
    # what wasm runs, where a failure is harder to read.
    mir-parked) COIL_NO_FIBERS=1 $run -- --engine mir $FLAGS ;;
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
    mir-verify)
      for engine in native mir; do
        COIL_MIR_VERIFY=1 $run -- --engine $engine --cell mir-verify $FLAGS
      done ;;
    # Every program with a `main` (corpus, examples, perf benches)
    # as its own process with `--auto-par on` and `--auto-par off`,
    # on 8 workers and both engines: stdout, stderr and the exit
    # code must be the same. `// @skip auto-par <why>` keeps out a
    # program whose output depends on time or scheduling, and
    # `// @xfail auto-par #issue` lists a known difference.
    auto-par) python3 scripts/auto_par_diff.py --bin harness-bin -- $FLAGS ;;
    # Every program, packaged on both runtimes and run: the one written in
    # Coil (the default, docs/internals/coil-runtime-aot.md) must do what
    # the Rust one (`--runtime rust`) does. `// @skip coil-runtime <why>` and
    # `// @xfail coil-runtime #issue` as for the cells above. In quarters, as
    # each program is linked twice.
    coil-runtime-[1-4])
      python3 scripts/coil_runtime_parity.py harness-bin/coil tests examples \
        --shard "${variant##*-}/4" --max-refused 0 -- -A --allow-libc --allow-memory $FLAGS ;;
    # Every corpus in a program of the `Arena` strategy
    # (`docs/internals/memory-strategy.md`): only resource objects are
    # counted and the rest goes at heap end. A file about counting
    # (weaks, frees, the cycle collector) says why on its
    # `// @skip memory-arena <why>` line.
    memory-arena)
      for engine in native mir; do
        $run -- --engine $engine --memory arena --cell memory-arena $FLAGS
      done ;;
    # Every corpus in a program of the `MarkSweep` strategy: only resource
    # objects are counted, and the tracing collector frees the rest, reading
    # stacks conservatively. A file about counting (weaks that clear at a
    # given collect, memory given back at once, the cycle collector) says
    # why on its `// @skip memory-gc <why>` line.
    memory-gc)
      for engine in native mir; do
        $run -- --engine $engine --memory gc --cell memory-gc $FLAGS
      done ;;
    clone-budget-0)
      for engine in native mir; do
        $run -- --engine $engine --clone-budget 0 --cell clone-budget-0 $FLAGS
      done ;;
    *) echo "scripts/ci_harness.sh: unknown cell $variant" >&2; exit 2 ;;
  esac
}

( cell )
status=$?

# Native code takes every body, and a packaged program builds. Also after a
# failed run: the inventory says which bodies native code refused.
if [ "$variant" = native ]; then
  mkdir -p target/native-hello
  printf 'use io::sync::println;\nfn main() {\n    let _ = println("hello");\n}\n' > target/native-hello/hello.coil
  for runtime in coil rust; do
    COIL_RT_LIB=harness-bin/libcoil.a harness-bin/coil package --runtime "$runtime" --root .deps/coil-stdlib/src \
      target/native-hello/hello.coil -o "target/native-hello/hello-$runtime" || status=1
    ls -l "target/native-hello/hello-$runtime" || status=1
  done
  python3 scripts/native_inventory.py target/native-inventory.tsv --max refused=0 --max failed=0 || status=1
  # Every C function the runtime written in Coil imports is in a group of
  # scripts/platform/runtime_imports.txt (#3518).
  python3 scripts/platform/runtime_imports.py harness-bin/coil --check || status=1
  # An OS the runtime has no layer for reaches it only through
  # coil_platform.h: Linux described so, its programs agree with Linux's.
  python3 scripts/platform/freestanding.py harness-bin/coil --root examples/src --root .deps/coil-stdlib/src \
    tests/tasks tests/memory || status=1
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

---
name: coil-testing
description: >-
  Write or run focused Coil tests, regression reproducers, compile_fail
  diagnostics, stdout fixtures, contract tests and doc tests. Use for coil test
  failures, flaky cases and native versus MIR differences.
---

# Test Coil behavior

Find a neighboring case in [the corpus map](../../../tests/README.md).
For a bug, reproduce the failure on unchanged code first. In coil-lang,
commit the reproducer separately before the fix. Keep the smallest input
that reaches the failing operation, including any relevant types and imports.

## Choose the observable result

- **Value or error** — use `test("…")` cases. Import `tests::assert` from
  coil-stdlib. A file with cases cannot define `main`. `#[test] fn` is E0119.
- **Program output** — use a standalone `fn main()` with a leading
  `// @output 42\n` for exactly `42` and a newline. Without that header
  a successful run can pass with wrong output. See `examples/modules.coil`.
- **Rejected source** — place the file under `tests/<domain>/compile_fail/`.
  Start with `// @expected E0102 — why` using the intended diagnostic.
  Check the location and message too. A missing import can mask the bug.
  Use an ordinary positive case for the nearest valid program.
- **CLI status, stderr or helper dispatch** — follow `tests/main_result_err_cli.rs`
  or another `tests/*_cli.rs` test. Avoid pinning emitted MIR text.

This case needs only the stdlib root. A failed assertion returns an `Err`
from the enclosing function. A bare call to a helper can silently discard it.

```coil
use tests::assert;

fn check_total(int n) {
    assert!(n == 42);
}

test("propagate the helper failure") {
    check_total(40 + 2)?;
}
```

## Run and narrow

From coil-lang with the sibling stdlib layout (see [coil-project](../coil-project/SKILL.md)),
replace the file with the reproducer and preserve any extra roots and grants.

```bash
stdlib=../coil-stdlib/src
file=tests/testing/helper_assert_propagation.coil
coil test --root "$stdlib" "$file"
coil test --root "$stdlib" --engine wasm "$file"
coil test --root "$stdlib" --engine native -O0 "$file"
```

- Check that the intended case ran. Make a new assertion fail once to
  confirm it reaches the harness. Rerun the original command after the fix.
- For a flaky failure, replay the printed `--seed` with the same paths,
  flags and worker count. Then try `-j 1` or `--no-shuffle` separately.
  Use `--wall-timeout` to bound a hang. A seed cannot fix thread scheduling.
- For an engine difference, compare both engines at the same optimization
  level, then vary only `-O`. Record values, build ID, seed and command.
  [coil-debug](../coil-debug/SKILL.md) observes raw MIR. Route backend
  differences to [coil-contributor](../coil-contributor/SKILL.md).
- For generated cases, inspect `requires` / `ensures` and `///` examples.
  Use `--contract-runs N` or `--doc-tests-only` to isolate them. See
  [test runner](../../../docs/internals/test-runner.md) for header flags
  and CI cells. Edit `scripts/gen_rep_matrix.py` for generated representation
  cases. Leave the full corpus and leak checks to CI.

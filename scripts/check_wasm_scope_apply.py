"""Run from the repo with COIL RUNNER STDLIB. Check one-shot publication and renewal after complete reconciliation."""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def check(coil, runner, std, directory, level, fixture, expected):
    wasm = Path(directory) / "scope.wasm"
    subprocess.run(
        [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
         "--target", "wasm32-wasip1", "--runner", runner, f"-O{level}",
         f"scripts/{fixture}.coil", "-o", wasm],
        env=dict(os.environ, COIL_WASM_CODEGEN="1"), check=True,
    )
    for short in (False, True):
        env = dict(os.environ, COIL_ROOT_PARITY="report")
        if short:
            env["COIL_ROOT_SNAPSHOT_MAX"] = "1"
        result = subprocess.run(
            ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
            env=env, capture_output=True, text=True, check=True,
        )
        log = result.stderr
        waiter = fixture == "wasm_wait_pair"
        swept = waiter and not short
        assert result.stdout.strip() == ("1 0 11\n1 0 22\n428360" if swept else expected), result.stdout
        # An active offer is single use. In particular, the second
        # collection after repark must never reuse the first offer.
        offers = re.findall(r"wasi resolved-mir generation=([1-9]\d*) child=\d+ words=\d+ args=2 scalars=0 aliases=false", log)
        assert len(offers) == int(not short) + int(swept), log
        assert len(set(offers)) == len(offers), log
        assert log.count("gc complete") == 2 * swept, log
        assert log.count("gc incomplete") == 1 + waiter - 2 * swept, log


with tempfile.TemporaryDirectory() as tmp:
    for opt in (0, 2):
        check(*sys.argv[1:], tmp, opt, "wasm_scope_apply", "73 73 33")
        check(*sys.argv[1:], tmp, opt, "wasm_wait_pair", "0 23 11\n0 27 22\n428360")

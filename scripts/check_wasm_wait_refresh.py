"""Check a withdrawn wait followed by a fresh pair. Pass COIL RUNNER STDLIB."""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def check(coil, runner, std, mode, level, directory):
    wasm = str(Path(directory) / "refresh.wasm")
    subprocess.run(
        [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
         "--target", "wasm32-wasip1", "--runner", runner, f"-O{level}",
         "scripts/wasm_wait_refresh.coil", "-o", wasm],
        env=dict(os.environ, COIL_WASM_CODEGEN=str(mode)), check=True,
    )
    for report in (True, False):
        env = os.environ.copy()
        env.pop("COIL_ROOT_PARITY", None)
        env.pop("COIL_ROOT_SNAPSHOT_MAX", None)
        if report:
            env["COIL_ROOT_PARITY"] = "report"
        run = subprocess.run(
            ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
            env=env, capture_output=True, text=True, check=True,
        )
        assert run.stdout.splitlines() == ["0 0 0 17", "1 0 11 0", "0 19", "1 0 36", "429560"], run
        if not report:
            continue
        log = run.stderr
        assert re.findall(r"gc (complete|incomplete)", log) == ["incomplete"] * 3 + ["complete", "incomplete", "complete"], log
        parked = re.findall(r"below parked task=\d+ owner=(.*)", log)
        assert len(parked) == 2, log
        ids = [int(i) for pair in parked for i in re.findall(r"\d+", pair)]
        assert len(ids) == 4 and ids == sorted(set(ids)) and ids[0] > 0, log
        pairs = re.findall(r"parked pair (\d+)/(\d+) ", log)
        assert [int(x) for pair in pairs for x in pair] == ids, log
        outcomes = re.findall(r"parked reconciliation (Ok|Err)", log)
        assert outcomes == ["Err"] * 3 + ["Ok", "Err", "Ok"], log
        if mode:
            offers = list(map(int, re.findall(r"wasi resolved-mir generation=(\d+)", log)))
            assert len(offers) == 6 and offers == sorted(set(offers)), log
    print(f"refresh passed codegen={mode} O{level}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for mode in (0, 1):
            for level in (0, 2):
                check(*sys.argv[1:], mode, level, directory)

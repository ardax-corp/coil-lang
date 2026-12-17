"""Check WASI parked ownership and explicit collection. Run from the repo with COIL RUNNER STDLIB."""
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def check(coil, runner, std, mode, level, directory):
    def trace(path, **env):
        wasm = str(Path(directory) / "owner.wasm")
        subprocess.run(
            [coil, "package", "--no-build-cache", "--memory", "gc", "--include-tests",
             "--root", std, "--target", "wasm32-wasip1", "--runner", runner,
             f"-O{level}", path, "-o", wasm],
            env=dict(os.environ, COIL_WASM_CODEGEN=str(mode)), check=True,
        )
        result = subprocess.run(
            ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
            env=dict(os.environ, COIL_ROOT_PARITY="report", **env), stderr=subprocess.PIPE, text=True,
        )
        log = result.stderr
        assert result.returncode == 0, log
        # The generator is already blocked, but the task has not yet
        # installed the outer activation. Every such observation must fail.
        before = re.findall(r"below before task=\d+ owner=(.*)", log)
        parked = re.findall(r"below parked task=\d+ owner=(.*)", log)
        assert before and before == ["None"] * len(parked), log
        assert "held=true" not in log and log.count("held=false") == len(parked), log
        return log, parked

    log, parked = trace("tests/mem/marksweep_task_wait.coil")
    assert len(parked) == 2, log
    ids = [int(i) for pair in parked for i in re.findall(r"\d+", pair)]
    assert len(ids) == 4 and 0 < ids[0] < ids[1] < ids[2] < ids[3], log
    assert log.count("gc incomplete") == 4 * mode, log
    assert log.count("gc complete") == 4 * (1 - mode), log
    assert log.count("wasi applied wait active=4") == 4 * (1 - mode), log

    # Inspect only the production decision. Without an active snapshot
    # the runner must retain all before inspecting suspended frames.
    rows = re.findall(r"parked pair (\d+)/(\d+) (.*)", log)
    checks = re.findall(r"parked reconciliation (.*)", log)
    if mode:
        assert not rows and not checks and log.count("source=wasm retain-all") == 4, log
    else:
        assert len(rows) == len(checks) == 4 and log.count("parity=ok") >= 4, log
        frames, words = (4, 73) if level == 0 else (3, 62)
        for i, (task, gen, row) in enumerate(rows):
            which = int(i == 3)
            assert [int(task), int(gen)] == ids[2 * which:2 * which + 2], log
            n = 121 + which
            assert checks[i] == f"Ok(({frames + 2}, {n + words}))", log
            assert row == f"task=2/{n} generator={frames}/{words}", log
        for limit in (121 + words, 121):
            limited, _ = trace("tests/mem/marksweep_task_wait.coil", COIL_ROOT_SNAPSHOT_MAX=str(limit))
            assert limited.count("gc incomplete source=wasm retain-all") == 4, limited
            assert "gc complete" not in limited and "wasi applied wait" not in limited, limited

    log, parked = trace("scripts/wasm_wait_owner.coil")
    assert len(parked) == 1 and parked[0] != "None", log
    assert log.count("gc incomplete") == 1 + mode, log
    assert log.count("gc complete") == 1 - mode, log

    if not mode:
        assert 'parked reconciliation Err("scheduler")' in log, log
        assert log.count("parked reconciliation Ok") == 1, log
        log, _ = trace("scripts/wasm_wait_extra_owner.coil")
        assert 'parked reconciliation Err("foreign")' in log, log
        assert "wasi applied wait" not in log, log
        assert log.count("gc incomplete") == 1 and "gc complete" not in log, log

    log, parked = trace("tests/tasks/wait_in_generator.coil")
    # Two direct waits, two yield-from chains, no-yield, closure, cancellation.
    assert [p != "None" for p in parked] == [True, True, False, False, False, True, True], log
    assert log.count("cancel=true held=false") == 1, log
    # Normal entry, including a run with no parity instrumentation.
    wasm = str(Path(directory) / "pair.wasm")
    subprocess.run(
        [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
         "--target", "wasm32-wasip1", "--runner", runner, f"-O{level}",
         "scripts/wasm_wait_pair.coil", "-o", wasm],
        env=dict(os.environ, COIL_WASM_CODEGEN=str(mode)), check=True,
    )

    def pair(expected, passes, report=True, limit=None):
        env = os.environ.copy()
        env.pop("COIL_ROOT_PARITY", None)
        env.pop("COIL_ROOT_SNAPSHOT_MAX", None)
        if report:
            env["COIL_ROOT_PARITY"] = "report"
        if limit is not None:
            env["COIL_ROOT_SNAPSHOT_MAX"] = str(limit)
        result = subprocess.run(
            ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
            env=env, capture_output=True, text=True, check=True,
        )
        assert result.stdout.splitlines() == [*expected, "428360"], result
        if report:
            assert result.stderr.count("wasi applied wait active=3") == passes, result
            assert result.stderr.count("gc complete") == passes, result
            assert result.stderr.count("gc incomplete") == 2 - passes, result
        return result.stderr

    kept = ["0 23 11", "0 27 22"]
    swept = ["1 0 11", "1 0 22"]
    expected = kept if mode else swept
    report = pair(expected, 2 * (1 - mode))
    pair(expected, 2 * (1 - mode), report=False)
    if not mode:
        first, second = map(int, re.findall(r"wasi applied wait .* words=(\d+)", report))
        assert second == first + 1, report
        pair(kept, 0, limit=first - 1)
        pair([swept[0], kept[1]], 1, limit=first)
        pair(swept, 2, limit=second)
    print(f"owner checks passed codegen={mode} O{level}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for mode in (0, 1):
            for level in (0, 2):
                check(*sys.argv[1:], mode, level, directory)

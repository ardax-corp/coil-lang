"""Run from the repo with COIL RUNNER STDLIB to check automatic WASI channel collection."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def check(coil, runner, std, directory, level, mode):
    wasm = directory / "channel.wasm"
    source = Path("scripts/wasm_pressure_channel.coil").read_text()

    def package(text):
        path = directory / "main.coil"
        path.write_text(text)
        build = subprocess.run(
            [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
             "--target", "wasm32-wasip1", "--runner", runner, f"-O{level}", path, "-o", wasm],
            env=dict(os.environ, COIL_WASM_CODEGEN=str(mode), COIL_WASM_REFUSALS="1", COIL_WASM_WIDE_TWINS="1"),
            check=True, text=True, capture_output=True,
        )

        if mode:
            assert re.search(r"compiled [1-9]\d* bodies", build.stderr), build.stderr
            assert "main::<lambda" in build.stderr, build.stderr

    def run(expected, report=True, limit=None):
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
        first, last = expected
        assert result.stdout.splitlines() == [
            f"{first} 22 14 159", "24 22 16 159", f"{last} 22 18 159", "429560",
        ], result.stdout
        if expected == retained:
            assert "gc complete" not in result.stderr and "pressure header" not in result.stderr
        return result.stderr

    retained = (23, 25)
    swept_both = (0, 0)
    package(source)
    log = run(swept_both)
    run(swept_both, report=False)
    parked = re.findall(r"below parked task=\d+ owner=(.*)", log)
    ids = [int(i) for pair in parked for i in re.findall(r"\d+", pair)]
    assert len(parked) == 2 and len(ids) == 4 and ids == sorted(set(ids)) and ids[0] > 0
    assert log.count("cancel=false held=false") == 2
    # Attribute each completed pressure pass to its independently observed pair.
    owner = pair = None
    pending = reconciled = False
    widths = []
    swept = []
    refused = False
    for line in log.splitlines():
        if "below parked task=" in line:
            owner = line.split("owner=")[1]
            pending = False
        if "below resume task=" in line:
            owner = None
        # Use the same census that authorized this sweep. Do not run
        # another owner lookup just for diagnostics.
        if match := re.search(r"parked pair (\d+)/(\d+) ", line):
            assert not pending and pair is None
            pair = f"Some(({match[1]}, {match[2]}))"
            assert pair == owner
        if "parked reconciliation Ok" in line:
            assert pair is not None
            reconciled = True
        if 'parked reconciliation Err("scheduler")' in line:
            assert owner == parked[0] and not reconciled
            pending = True
        if "gc incomplete" in line and pending:
            refused = True
        if "wasi applied wait pressure active=" in line:
            if mode:
                assert "active=3 " in line
            widths.append(int(line.split("words=")[1]))
        if "wasi pressure header" in line:
            assert reconciled and not pending and pair == owner
            assert owner in parked and int(line.split("reclaimed=")[1]) > 0
            swept.append(owner)
            pair = None
            reconciled = False
    assert refused and set(swept) == set(parked)
    assert swept == sorted(swept, key=parked.index)
    assert len(swept) == len(widths) == log.count("gc complete")
    assert "gc incomplete" in run(retained, limit=min(widths) - 1)
    # The resumed task has one more scratch word. A fit before wake
    # must never authorize a truncated copy after repark.
    if mode:
        offers = [int(g) for g in re.findall(r"resolved-mir-pressure generation=(\d+)", log)]
        assert len(offers) > len(swept) and offers == sorted(set(offers))
    else:
        assert widths[-1] == widths[0] + 1
    # A short first repark offer also withdraws the mixed lease.
    # Later narrower offers cannot resurrect it.
    assert max(widths) == widths[0] + 1
    short = run((0, 25), limit=widths[0])
    assert short.count("gc complete") == swept.count(parked[0])
    run(swept_both, limit=max(widths))
    package(source.replace("gc_threshold = 8192", "gc_threshold = 8388608"))
    assert "gc incomplete" not in run(retained)
    # A third coroutine cannot be hidden by the known task/generator pair.
    package(source.replace("#[allocator", """gen fn spare() -> coroutine<int, unit, int> {
    let item = new Item(43, 2, 3, 4, 5);
    yield item.n;
    return item.n;
}

#[allocator""").replace("        let t = s.spawn", """        let extra = spare();
        let start = (resume extra).expect_yield();
        let t = s.spawn""").replace("        match t.join()", """        let end = (resume extra).expect_return();
        if start != 43 || end != 43 { panic "extra"; }
        match t.join()"""))
    assert 'Err("foreign")' in run(retained)
    print(f"mode={mode} O{level} passed with {len(swept)} sweeps, words {min(widths)}..{max(widths)}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        for opt in (0, 2):
            for codegen in (0, 1):
                check(*sys.argv[1:], Path(tmp), opt, codegen)

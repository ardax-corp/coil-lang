"""Run from the repository with COIL RUNNER STDLIB. No explicit collection."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def check(coil, runner, std, directory, level, mode):
    def package(source):
        path = directory / "main.coil"
        path.write_text(source)
        built = subprocess.run(
            [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
             "--target", "wasm32-wasip1", "--runner", runner, f"-O{level}",
             path, "-o", wasm],
            env=dict(os.environ, COIL_WASM_CODEGEN=str(mode)), check=True, capture_output=True, text=True,
        )
        if mode:
            assert re.search(r"compiled [1-9]\d* bodies to wasm; 0 run on the interpreter", built.stderr), built.stderr

    def run(dead, limit=None, report=True):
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
        assert result.stdout.splitlines() == [f"{dead} 17 11 500", "71 71", "82"], result.stdout
        if dead:
            assert "gc complete" not in result.stderr and "pressure header" not in result.stderr
        return result.stderr

    wasm = directory / "closure.wasm"
    source = Path("scripts/wasm_pressure_closure.coil").read_text()
    package(source)
    log = run(0)
    run(0, report=False)
    engine = "compiled" if mode else "interp"
    widths = re.findall(rf"wasi {engine} apply pressure frames=3 words=(\d+)", log)
    passes = re.findall(r"wasi pressure header words=(\d+) reclaimed=([1-9]\d*)", log)
    assert len(passes) > 1 and widths == [w for w, _ in passes], log
    assert "gc incomplete" not in log and log.count("gc complete") == len(passes), log
    minimum = min(map(int, widths))
    short = run(23, minimum - 1)
    assert "storage refused reason=budget" in short, short
    assert "gc complete" in run(0, max(map(int, widths)))
    package(source.replace("gc_threshold = 8192", "gc_threshold = 8388608"))
    assert "gc incomplete" not in run(23)
    # The same closure cannot publish for a separate suspended generator.
    parked = source.replace("#[allocator", """gen fn hold() -> coroutine<int, unit, int> {
    let owner = new Item(37, 2, 3, 4, 5);
    yield owner.n;
    return owner.n;
}

#[allocator""").replace("    let answer = run_loop", """    let g = hold();
    let first = (resume g).expect_yield();
    let answer = run_loop""").replace("    let _ = println(answer.show());", """    let last = (resume g).expect_return();
    if first != 37 || last != 37 { panic "lost generator owner"; }
    let _ = println(answer.show());""")
    package(parked)
    assert "gc incomplete" in run(23)
    print(f"codegen={mode} O{level} passed with {len(passes)} sweeps and {sum(int(n) for _, n in passes)} reclaimed")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        for mode in (1, 0):
            for opt in (0, 2):
                check(*sys.argv[1:], Path(tmp), opt, mode)

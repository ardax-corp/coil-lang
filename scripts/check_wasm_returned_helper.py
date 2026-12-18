"""A returned MIR helper must not disqualify a compiled direct yield."""
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def check(coil, runner, std, directory, level, mode):
    wasm = str(Path(directory) / "returned.wasm")
    env = dict(os.environ, COIL_WASM_CODEGEN=str(mode), COIL_WASM_REFUSALS="1")
    source = Path("scripts/wasm_returned_helper.coil").read_text()
    path = Path(directory) / "case.coil"

    def package(program):
        path.write_text(program)
        return subprocess.run(
            [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
             "--fold-calls", "off", "--target", "wasm32-wasip1", "--runner", runner,
             f"-O{level}", str(path), "-o", wasm],
            env=env, capture_output=True, text=True, check=True,
        )

    pkg = package(source)
    if mode:
        assert re.search(r"compiled [1-9]\d* bodies to wasm; 2 run on the interpreter", pkg.stderr), pkg
        assert "note: `seed` runs on the interpreter" in pkg.stderr, pkg

    def run(limit=None):
        env.pop("COIL_ROOT_SNAPSHOT_MAX", None)
        if limit is not None:
            env["COIL_ROOT_SNAPSHOT_MAX"] = str(limit)
        return subprocess.run(
            ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
            env=dict(env, COIL_ROOT_PARITY="report"), capture_output=True, text=True, check=True,
        )

    result = run()
    assert result.stdout.splitlines() == ["before 0", "1 11 0", "1 11 42 0", "53 1 0 0 0"], result
    assert result.stderr.count("parity=ok") == 4, result
    if mode:
        assert result.stderr.count("wasi compiled park yield") == 2, result
    sizes = re.findall(r"wasi census parked=1 total=(\d+)", result.stderr)
    assert len(sizes) == 2, result
    short = run(min(map(int, sizes)) - 1)
    assert short.stderr.count("retain-all") >= 2, short
    assert short.stdout.splitlines()[1:3] == ["0 11 23", "0 11 42 27"], short
    if mode:
        # Move the same three-word call into a live caller or a suspended
        # generator. Neither may be mistaken for a returned helper.
        for owner, case in [
            ("main", source.replace("let arg = seed(10);",
                                    "let (x, y, z) = split3(10); let arg = x + z - y;")),
            ("keep", source.replace("let a = new Item(number,",
                                    "let (x, y, z) = split3(number); let a = new Item(x + z - y - 1,")),
        ]:
            diagnostic = package(case).stderr
            assert f"note: `{owner}` runs on the interpreter" in diagnostic, diagnostic
            paused = run()
            if owner == "main":
                assert paused.stdout.splitlines()[1:3] == ["0 11 23", "0 11 42 27"], paused
                assert re.findall(r"gc (complete|incomplete)", paused.stderr)[1:3] == ["incomplete"] * 2, paused
                continue
            assert paused.stdout == result.stdout, paused
            assert paused.stderr.count("wasi compiled main") == 4, paused
            assert paused.stderr.count("parity=ok") == 4, paused
            assert "compiled park yield" not in paused.stderr, paused
            generations = re.findall(r"wasi yield generation=(\d+)", paused.stderr)
            assert len(set(generations)) == 2, paused
            sizes = re.findall(r"wasi census parked=1 total=(\d+)", paused.stderr)
            assert len(sizes) == 2, paused
            short = run(min(map(int, sizes)) - 1)
            assert short.stderr.count("retain-all") >= 2, short
            assert short.stdout.splitlines()[1:3] == ["0 11 23", "0 11 42 27"], short
    print(f"returned helper passed codegen={mode} O{level}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for mode in (0, 1):
            for level in (0, 2):
                check(*sys.argv[1:], directory, level, mode)

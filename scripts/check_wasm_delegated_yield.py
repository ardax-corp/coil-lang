"""One compiled delegator and an independently parked MIR child."""
from pathlib import Path
import os
import re
import subprocess
import sys
import tempfile


def check(coil, runner, std, directory, level):
    source = Path("scripts/wasm_returned_helper.coil").read_text().split("fn main() {")[0] + """
gen fn child(int n) -> coroutine<Weak<Item>, int, int> {
    let (x, y, z) = split3(n);
    let item = new Item(x + z - y - 1, 2, 3, 4, 5);
    yield weak(item);
    return item.n;
}

gen fn other(int n) -> coroutine<Weak<Item>, int, int> {
    yield from child(n);
    return n;
}

fn main() {
    let h = keep(seed(10));
    let a = (resume h).expect_yield();
    let j = other(22);
    let b = (resume j).expect_yield();
    let d = expired(23);
    let f = if collect() > 0 { 1 } else { 0 };
    let _ = println(format("%i %i %i %i", f, read(a), read(b), read(d)));
    let x = (resume j).expect_return();
    let c = (resume h).expect_yield();
    let e = expired(27);
    let g = if collect() > 0 { 1 } else { 0 };
    let _ = println(format("%i %i %i %i", g, read(a), read(c), read(e)));
    let y = (resume h).expect_return();
    let _ = println(format("%i %i", x, y));
}
"""
    path = Path(directory) / "case.coil"
    wasm = str(path.with_suffix(".wasm"))
    path.write_text(source)

    def package(mode):
        pkg = subprocess.run(
            [coil, "package", "--no-build-cache", "--memory", "gc", "--root", std,
             "--fold-calls", "off", "--target", "wasm32-wasip1", "--runner", runner,
             f"-O{level}", str(path), "-o", wasm],
            env=dict(os.environ, COIL_WASM_CODEGEN=str(mode), COIL_WASM_REFUSALS="1", COIL_WASM_WIDE_TWINS="1"),
            capture_output=True, text=True, check=True,
        )
        if mode:
            assert "note: `child` runs on the interpreter" in pkg.stderr, pkg
            assert "note: `other` runs on the interpreter" not in pkg.stderr, pkg

    for mode in (0, 1):
        package(mode)

        def run(limit=None):
            env = dict(os.environ, COIL_ROOT_PARITY="report")
            env.pop("COIL_ROOT_SNAPSHOT_MAX", None)
            if limit is not None:
                env["COIL_ROOT_SNAPSHOT_MAX"] = str(limit)
            return subprocess.run(
                ["node", "--no-warnings", "--no-turbo-fast-api-calls", "scripts/wasi_coil.mjs", wasm],
                env=env, capture_output=True, text=True, check=True,
            )

        deferred = ["0 11 22 23", "1 11 42 0", "22 53"]
        result = run()
        if not mode:
            assert result.stdout.splitlines() == deferred and result.stderr.count("retain-all") == 1, result
            continue
        assert result.stdout.splitlines() == ["1 11 22 0", *deferred[1:]], result
        assert result.stderr.count("parity=ok") == 2, result
        sizes = re.findall(r"wasi census parked=3 total=(\d+)", result.stderr)
        assert len(sizes) == 1, result
        short = run(int(sizes[0]) - 1)
        assert short.stdout.splitlines() == deferred and short.stderr.count("retain-all") == 1, short
        # Both the vector and the generator have independent active
        # witnesses. Resume through the second alias, then collect again
        # while the vector still holds the completed handle.
        path.write_text(source.replace("let d = expired(23);", """
    let copies = Vec::from([j, j]);
    let d = expired(23);""").replace("let x = (resume j)", """
    let copy = copies[1];
    let x = (resume copy)"""))
        package(mode)
        rooted = run()
        assert rooted.stdout.splitlines() == ["1 11 22 0", *deferred[1:]], rooted
        assert rooted.stderr.count("parity=ok") == 2, rooted
        sizes = re.findall(r"wasi census parked=3 total=(\d+)", rooted.stderr)
        assert len(sizes) == 1, rooted
        short = run(int(sizes[0]) - 1)
        assert short.stdout.splitlines() == deferred and short.stderr.count("retain-all") == 1, short

        # An independently parked handle does not keep a temporary
        # vector alive after its creating frame returns.
        path.write_text(source.replace("fn main() {", """
#[inline(never)]
fn temporary_vec(coroutine<Weak<Item>, int, int> item) -> coroutine<Weak<Item>, int, int> {
    let v = Vec::from([item]);
    return v[0];
}

fn main() {""").replace("let d = expired(23);", """
    let copy = temporary_vec(j);
    let d = expired(23);""").replace("let x = (resume j)", "let x = (resume copy)"))
        package(mode)
        absent = run()
        assert absent.stdout.splitlines() == [deferred[0], "0 11 42 27", "22 53"], absent
        assert absent.stderr.count("retained coroutine edge") == 2, absent
        assert absent.stderr.count("retain-all") == 2, absent

        # A second resume through an alias invalidates the original
        # delegation even when the new child spill has exactly the same size.
        alias = source.split("fn main() {")[0].replace(
            "yield weak(item);", "yield weak(item); yield weak(item);"
        ).replace("other(int n)", "other(coroutine<Weak<Item>, int, int> inner, int n)").replace(
            "yield from child(n);", "yield from inner;"
        )
        path.write_text(alias + """
fn main() {
    let aliased = child(22);
    let j = other(aliased, 22);
    let b = (resume j).expect_yield();
    let d = expired(23);
    let f = if collect() > 0 { 1 } else { 0 };
    let _ = println(format("%i %i %i", f, read(b), read(d)));
    let second = (resume aliased).expect_yield();
    let e = expired(27);
    let g = if collect() > 0 { 1 } else { 0 };
    let _ = println(format("%i %i %i", g, read(second), read(e)));
    let x = (resume j).expect_return();
    let _ = println(format("%i", x));
}
""")
        package(mode)
        stale = run()
        assert stale.stdout.splitlines() == ["1 22 0", "0 22 27", "22"], stale
        assert re.findall(r"gc (complete|incomplete)", stale.stderr) == ["complete", "incomplete"], stale
        assert stale.stderr.count("wasi yield generation=") == 4, stale
        print(f"delegated yield passed O{level}")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as directory:
        for level in (0, 2):
            check(*sys.argv[1:], directory, level)

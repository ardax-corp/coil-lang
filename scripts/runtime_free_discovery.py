"""Linux GNU x64. Build and run Spool's discovery, manifest read and run_in.

Usage: python3 scripts/runtime_free_discovery.py BUILD SPOOL_SOURCE DEPS HOSTED_SPOOL
DEPS contains pinned git checkouts. The child build uses hosted Spool and sh.
"""
import hashlib
import json
import os
import pty
from pathlib import Path
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit
from runtime_free_spool import SPOOL

HOST = "x86_64-unknown-linux-gnu"
REV = "3b19c4041f6878cba18a96b9eea3d4ea518e594e"
PINS = {
    "cli": "b1f3e28841c0638cbce72f1c7a1d7f71630bbb20",
    "deflate": "af98427aa6044ce39666ced7f53d627838b6772b",
    "gzip": "17b75a04e78ab627f2552b323ab84aaeeeea3944",
    "http": "aa2ead6d2fd3e827f5346ed3a4f2d6b95f78db2a",
    "json": "08aaef4ced0cbc74105e1ec6a371a670e95cb56c",
    "stdlib": "597d093c9d316048b9e3587e828ef391006555b1",
    "tls": "ed7b96c76730b504c04588e77ab0d32670345359",
    "toml": "ab540479e25b092e5b90ae66a174946e6c7836c4",
    "tui": "f56a1ab057717d0abac9c125e296911dc2ac61f2",
}


def check(path, expected):
    def git(*args):
        return subprocess.check_output(["git", "-C", path, *args], text=True).strip()
    assert git("rev-parse", "HEAD") == expected and not git("status", "--porcelain"), path


def gate(base, build, spool, deps, hosted):
    assert f"host: {HOST}" in subprocess.check_output(["rustc", "-vV"], text=True)
    assert hashlib.sha256(hosted.read_bytes()).hexdigest() == SPOOL[HOST]
    check(spool, REV)
    roots = ["--root", spool / "src"]
    for name, revision in PINS.items():
        check(deps / name, revision)
        roots.extend(["--root", deps / name / "src"])
    check_remove_tree(base, build, deps)
    check_store(base, build, deps)
    # Keep the exact bodies from the pinned executable entry. These two
    # private helpers have no importable library module.
    original = (spool / "spool.coil").read_text()
    functions = []
    for name in ("current_dir", "find_project"):
        start = original.index(f"fn {name}()")
        functions.append(original[start:original.index("\n}", start) + 2])
    src = base / "main.coil"
    template = Path("tests/runtime_free_discovery.coil.in").read_text()
    src.write_text(template.replace("// SPOOL_PROJECT_HELPERS", "\n".join(functions)))
    cli = build / "coil"
    common = [cli, "package", *roots, "--no-build-cache", "--allow-env", "--allow-exit",
              "--allow-read", "--allow-exec", "--allow-write", "--allow-dload", "tls",
              "--dload-trusted", "tls", "--allow-net", src]
    check_capture(base, build, common, src)
    frames = base / "frames.coil"
    frames.write_bytes(Path("tests/runtime_free_frames.coil.in").read_bytes())
    check_allocations(base, build, deps, frames, 17, extra=("--root", deps / "cli/src"))
    for strict in (False, True):
        launcher = base / ("strict" if strict else "normal")
        archive = base / "missing.a" if strict else build / "libcoil.a"
        subprocess.run([*common, *(["--runtime-free"] if strict else []), "-o", launcher],
                       check=True, env=dict(os.environ, COIL_RT_LIB=str(archive)))
        if strict:
            audit(launcher, threaded=False)
        exercise(launcher, cli, hosted, deps / "stdlib", base / (launcher.name + " tree π"))


def check_remove_tree(base, build, deps):
    source = base / "remove_tree.coil"
    source.write_bytes(Path("tests/runtime_free_remove_tree.coil.in").read_bytes())
    for strict in (False, True):
        app = base / ("remove-strict" if strict else "remove-host")
        archive = base / "missing.a" if strict else build / "libcoil.a"
        subprocess.run([build / "coil", "package", "--root", deps / "stdlib/src",
                        "--allow-env", "--allow-exit", "--allow-write", "--no-build-cache",
                        *(["--runtime-free"] if strict else []), source, "-o", app],
                       env=dict(os.environ, COIL_RT_LIB=str(archive)), check=True)
        if strict:
            audit(app, threaded=False)
        with tempfile.TemporaryDirectory(dir=base) as tmp:
            root = Path(tmp)
            outside = root / "sentinel"
            outside.mkdir()
            marker = outside / "keep"
            marker.write_bytes(b"untouched")

            def check(name, status):
                r = subprocess.run([app, name], cwd=root, env={}, timeout=15, capture_output=True)
                assert (r.returncode, r.stdout, r.stderr) == (status, b"", b""), r
                assert marker.read_bytes() == b"untouched"

            tree = root / "checkout π"
            nested = tree / "sub" / "deep"
            nested.mkdir(parents=True)
            (nested / "file").write_bytes(b"content")
            (nested / "outside").symlink_to(outside)
            (nested / "cycle").symlink_to(tree)
            (tree / "dangling").symlink_to("missing")
            (tree / "link").symlink_to(marker)
            os.link(marker, tree / "hardlink")
            os.mkfifo(tree / "fifo")
            check(tree, 0)
            assert not tree.exists()
            check(tree, 23)
            check("missing", 23)
            check("sentinel/keep", 23)
            tree.mkdir()
            check("checkout π/", 0)
            assert not tree.exists()
            tree.symlink_to(outside)
            if strict:
                # A trailing slash must not turn a link into a directory
                # traversal. The hosted library follows it before failing.
                check("checkout π/", 23)
                assert tree.is_symlink()
            check("checkout π", 0)
            assert not tree.is_symlink()
            tree.symlink_to("missing")
            check(tree, 0)
            assert not tree.is_symlink()
    print("Isolated remove_dir_all status and link boundaries passed")


def check_capture(base, build, command, entry):
    source = base / "shell.coil"
    source.write_bytes(Path("tests/runtime_free_shell.coil.in").read_bytes())
    home = base / "capture home π"
    home.mkdir()
    for strict in (False, True):
        app = base / ("shell-strict" if strict else "shell-host")
        archive = base / "missing.a" if strict else build / "libcoil.a"
        args = [source if arg == entry else arg for arg in command]
        subprocess.run([*args, *(["--runtime-free"] if strict else []), "-o", app],
                       env=dict(os.environ, COIL_RT_LIB=str(archive)), check=True)
        if strict:
            audit(app, threaded=False)
        for path, tty, progress, expected in [
            ("/usr/bin", False, "1", 0), ("/usr/bin", True, "1", 7),
            ("/usr/bin", True, "0", 0), (str(home / "absent"), False, "1", 3)
        ]:
            master, slave = pty.openpty()
            try:
                result = subprocess.run([app], cwd=home, timeout=10,
                                        env=dict(HOME=str(home), PATH=path, SPOOL_PROGRESS=progress),
                                        stdout=subprocess.PIPE, stderr=slave if tty else subprocess.PIPE)
                assert result.returncode == expected and not result.stdout and not result.stderr, result
                assert not any(p.is_file() for p in home.rglob("*"))
            finally:
                os.close(slave)
                os.close(master)


    # Use the real background sh path. It atomically renames a status
    # file. The foreground path must still work with redirected stderr.
    source.write_bytes(Path("tests/runtime_free_spinning.coil.in").read_bytes())
    for strict in (False, True):
        app = base / ("spinning-strict" if strict else "spinning-host")
        archive = base / "missing.a" if strict else build / "libcoil.a"
        subprocess.run([*args, *(["--runtime-free"] if strict else []), "-o", app],
                       env=dict(os.environ, COIL_RT_LIB=str(archive)), check=True)
        if strict:
            audit(app, threaded=False)
        for tty, enabled in [(True, True), (True, False), (False, True)]:
            master, slave = pty.openpty()
            try:
                result = subprocess.run([app], cwd=home, timeout=10, check=True,
                                        env=dict(HOME=str(home), PATH="/usr/bin", SPOOL_PROGRESS=str(int(enabled))),
                                        stdout=subprocess.PIPE, stderr=slave if tty else subprocess.PIPE)
                assert not result.stdout and not result.stderr, result
                written = home / "writer π"
                assert written.read_bytes() == b"literal"
                written.unlink()
                os.set_blocking(master, False)
                try:
                    shown = os.read(master, 4096)
                except BlockingIOError:
                    shown = b""
                if tty and enabled:
                    assert "⠋ testing".encode() in shown and shown.endswith(b"\r\033[K"), shown
                else:
                    assert not shown, shown
                assert not any(p.is_file() for p in home.rglob("*"))
            finally:
                os.close(slave)
                os.close(master)

    source.write_text("""use task::{scope, Scope, sleep};
use env::exit;
fn main() {
    let n = scope(fn (Scope s) { sleep(5); return 0; });
    match n { Result::Ok(_) => exit(0), Result::Err(_) => exit(1), };
}
""")
    scoped = base / "requires-scheduler"
    deny = subprocess.run([*args, "--runtime-free", "-o", scoped], capture_output=True,
                          env=dict(os.environ, COIL_RT_LIB=str(base / "missing.a")))
    assert deny.returncode and b"E0900" in deny.stderr and b"scope" in deny.stderr and not scoped.exists(), deny


def check_store(base, build, deps):
    # Exercise the pinned initializer and insertion method without compiling or
    # editing the rest of the parser. Extra methods observe private slots.
    text = (deps / "toml/src/toml.coil").read_text()
    fields = text[text.index("class Store {"):text.index("    fn slot_of(")]
    template = Path("tests/runtime_free_store.coil.in").read_text()
    src = base / "store.coil"
    src.write_text(template.replace("// STORE_AND_INITIALIZERS", fields))
    check_allocations(base, build, deps, src, 24)
    for name, count in (("structured", 2), ("structured_text", 3), ("structured_utf8", 5),
                        ("rows_result", 50), ("scalar_record", 2), ("word_record", 2)):
        structured = base / (name + ".coil")
        structured.write_bytes(Path(f"tests/runtime_free_{name}.coil.in").read_bytes())
        check_allocations(base, build, deps, structured, count)

    # An existing backing store is outside the fresh-place proof.
    populated = base / "populated.coil"
    rows = (base / "rows_result.coil").read_text()
    populated.write_text(rows.replace("Vec::new();", 'Vec::new(); keys.push("existing");'))
    exe = base / "populated"
    result = subprocess.run([build / "coil", "package", "--allow-exit", "--no-build-cache",
                             "--root", deps / "stdlib/src", populated, "-o", exe, "--runtime-free"],
                            env=dict(os.environ, COIL_RT_LIB=str(base / "missing.a")), capture_output=True)
    assert result.returncode and b"--runtime-free:" in result.stderr and not exe.exists(), result

    # Keep the real code point and error paths, including both helper calls.
    def part(start, end):
        i = text.index(start)
        return text[i:text.index(end, i + 1)]
    parser = (part("enum TomlError {", "/// A TOML value:") +
              fields + "}\n" + part("class Parser {", "impl TomlValue") +
              part("impl Parser {", "    // Appends the run") +
              part("    fn cur()", "    fn bytes_to_str("))
    escape = base / "escape.coil"
    template = Path("tests/runtime_free_escape.coil.in").read_text()
    escape.write_text(template.replace("// PARSER", parser))
    check_allocations(base, build, deps, escape, 18)

    # Keep the pinned string decoders and dotted key loop together.
    key_parser = (part("enum TomlError {", "/// A TOML value:") +
                  fields + "}\n" + part("class Parser {", "impl TomlValue") +
                  part("impl Parser {", "    fn count_quote(") +
                  part("    fn is_bare_start(", "    fn starts_with("))
    keys = base / "keys.coil"
    template = Path("tests/runtime_free_keys.coil.in").read_text()
    keys.write_text(template.replace("// PARSER", key_parser))
    check_allocations(base, build, deps, keys, 22)


def check_allocations(base, build, deps, src, count, *, extra=()):
    for strict in (False, True):
        exe = base / (src.stem + ("-free" if strict else "-host"))
        archive = base / "missing.a" if strict else build / "libcoil.a"
        subprocess.run([build / "coil", "package", "--allow-exit", "--no-build-cache",
                        "--root", deps / "stdlib/src", *extra, src, "-o", exe,
                        *(["--runtime-free"] if strict else [])],
                       check=True, env=dict(os.environ, COIL_RT_LIB=str(archive)))
        if strict:
            audit(exe, threaded=False)
        subprocess.run([exe], env={}, cwd=base, check=True, timeout=10)
    # Interpose only the generated object's allocator imports. The explicit
    # exit witness requires all views and watched strings to drain first.
    cc = base / (src.stem + "-cc")
    subprocess.run(["rustc", "tests/support/runtime_free_cc.rs", "-o", cc], check=True)
    env = dict(os.environ, COIL_RT_LIB=str(base / "missing.a"),
               CC_x86_64_unknown_linux_gnu=str(cc), RF_OBJCOPY="objcopy",
               RF_HEADER=str(Path("tests/runtime_free_text_faults.h").resolve()))
    probe = base / (src.stem + "-probe")
    subprocess.run([build / "coil", "package", "--runtime-free", "--allow-exit", "--no-build-cache",
                    "--root", deps / "stdlib/src", *extra, src, "-o", probe], check=True, env=env)
    for n in range(count + 2):
        run = subprocess.run([probe], cwd=base, timeout=10, capture_output=True,
                             env=dict(RF_PARSE_CASE="1", RF_RECORD_EXIT="1", RF_FAULT=str(n)))
        assert (run.returncode, run.stdout, run.stderr) == (int(1 <= n <= count), b"", b""), (n, run)
    print(f"{src.stem} hosted/strict and {count} allocation failures passed")


def exercise(launcher, cli, hosted, stdlib, tree):
    import shutil
    shutil.copytree("scripts/fixtures/runtime_free_spool", tree)
    shutil.copytree(stdlib / "src", tree / "stdlib/src")
    shutil.copyfile(stdlib / "coil.toml", tree / "stdlib/coil.toml")
    outer = tree / "coil.toml"
    outer.write_text('[package]\nname="decoy"\nversion="1.0.0"\n')
    root = tree / "app"
    cwd = root / "nested space" / "test π"
    cwd.mkdir(parents=True)
    home = tree / "home"
    home.mkdir()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COIL", "SPOOL"))}
    env.update(HOME=str(home), COIL_HOME=str(home / ".coil"), XDG_CACHE_HOME=str(home / "cache"),
               SPOOL_IGNORE_SCRIPTS="1", COIL=str(cli), COIL_RT_LIB=str(cli.parent / "libcoil.a"))

    def child(*args, status=0, **extra):
        result = subprocess.run([launcher, *args], env={**env, **extra}, cwd=cwd,
                                timeout=180, capture_output=True)
        assert result.returncode == status, result
        return result.stdout

    args = ["a b", "π🍎", "$HOME", "; echo bad", "*.coil", "", '"quotes"']
    report = "import json,os,sys;print(json.dumps([os.getcwd(),sys.argv[1:]]))"
    for expected, override in [(root, {}), (tree, {"SPOOL_PROJECT": str(tree)})]:
        assert json.loads(child(sys.executable, "-c", report, *args, **override)) == [str(expected), args]
    output = tree / "nested result π"
    child(hosted, "install")
    child(hosted, "build", "--native", "-o", output)
    assert subprocess.check_output([output, "--version"], env={}, timeout=15) == b"label: 0.1.0\n"
    assert not (tree / ".spool").exists()
    manifest = root / "coil.toml"
    for bad in (b"", b"\xff"):
        manifest.write_bytes(bad)
        child("/bin/true", status=73)
    outer.unlink()
    manifest.unlink()
    child("/bin/true", status=71)
    print(launcher.name, "discovery, literal argv, manifest errors and hosted child build passed")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require assertions")
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), *(Path(p).resolve() for p in sys.argv[1:]))

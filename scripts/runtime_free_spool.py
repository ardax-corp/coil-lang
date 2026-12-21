"""Build a disposable path-dependent app with Spool and replay its native plan."""
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit

# Official standalone binaries from Spool 3b19c4041f6878cba18a96b9eea3d4ea518e594e.
# The edge URL moves. Fail closed before running a replacement.
SPOOL = {
    "x86_64-unknown-linux-gnu": "cd23f30a2ccf137ce6cc5c3810aa6f6dd848fb380db04efb23d03caba8f6f9e8",
    "x86_64-pc-windows-gnu": "63526a8a45305eb40a2c0387b7e71514b9f1f8c20d63e162e358f95a1e967a41",
    "x86_64-apple-darwin": "e7dd019a9d9ae6300101ebe510595f73b828a5a5d3c1e942db102f44dd05eaa6",
    "aarch64-apple-darwin": "095f1ad4a2b2b6c0417008370cf09d5b21e4eb043650ae68eca4f28095aa2e39",
}
WINDOWS = os.name == "nt"
EXT = ".exe" if WINDOWS else ""
STDLIB = "597d093c9d316048b9e3587e828ef391006555b1"


def check_link(report, app, host, *, threaded=True, defines=()):
    audit(app, threaded=threaded)
    args = (report / "link.argv").read_text(encoding="utf-8").split("\0")
    print("strict link argv", json.dumps(args))
    assert (report / "linked.bin").read_bytes() == app.read_bytes()
    # These are the only link inputs allowed before the test driver adds its map.
    assert args[-4:-1] == ["-Xlinker", "-map" if sys.platform == "darwin" else "-Map", "-Xlinker"]
    assert [Path(a).name for a in args[-8:-5]] == ["adapter.c", "program.o", "-o"]
    flags = ["-std=c11", "-O2", {
        "x86_64-unknown-linux-gnu": "-DRF_GNU",
        "x86_64-apple-darwin": "-DRF_INTEL",
        "aarch64-apple-darwin": "-DRF_ARM",
        "x86_64-pc-windows-gnu": "-DRF_WIN",
    }[host], *defines, *([] if threaded else ["-DRF_SINGLE"]), "-DRF_TEXT"]
    if WINDOWS:
        flags.append("-municode")
    elif sys.platform == "linux":
        flags.append("-pthread")
    assert args[:-8] == flags, args
    link = (report / "link.map").read_text(errors="replace")
    assert "program.o" in link and "coil_bootstrap_rf_main" in link
    forbidden = r"libcoil\.a|\.rlib\b|coil_rt_|__rust_|rust_eh_personality|rust_begin_unwind"
    if WINDOWS:
        forbidden += r"|winpthread"
    assert not re.search(forbidden, link, re.I), "unexpected runtime in link map"


def dependencies(app):
    if WINDOWS:
        cmd, token = ["objdump", "-p"], "DLL Name:"
    elif sys.platform == "darwin":
        cmd, token = ["otool", "-L"], "compatibility version"
    else:
        cmd, token = ["readelf", "-d"], "(NEEDED)"
    lines = subprocess.check_output([*cmd, app], text=True).splitlines()
    deps = [line.strip() for line in lines if token in line]
    assert deps
    print(app.name, app.stat().st_size, "bytes", json.dumps(deps))
    return deps


def gate(base, build, stdlib, spool, host):
    cli, archive = build / ("coil" + EXT), build / "libcoil.a"
    home, run_dir, report = base / "home", base / "run", base / "report"
    for path in (home, run_dir, report):
        path.mkdir()
    wrapper = base / ("link" + EXT)
    subprocess.run(["rustc", "--edition=2024", "tests/support/runtime_free_link.rs",
                    "-o", wrapper], check=True)
    tree = base / "project"
    shutil.copytree(Path(__file__).parent / "fixtures/runtime_free_spool", tree)
    shutil.copytree(stdlib / "src", tree / "stdlib/src")
    shutil.copyfile(stdlib / "coil.toml", tree / "stdlib/coil.toml")
    project = tree / "app"
    rules = tree / "display rules/src"
    env = {k: v for k, v in os.environ.items() if not k.startswith(("COIL", "SPOOL"))}
    env.update(HOME=str(home), USERPROFILE=str(home), COIL_HOME=str(home / ".coil"),
               XDG_CACHE_HOME=str(home / "cache"), SPOOL_IGNORE_SCRIPTS="1",
               COIL=str(cli), COIL_RT_LIB=str(archive))
    build_id = subprocess.check_output([cli, "targets", "--build-id"], env=env, text=True).strip()
    assert build_id and archive.is_file()
    # Only desktop archives retain the ID marker under release LTO.
    if WINDOWS or sys.platform == "darwin":
        assert build_id.encode() in archive.read_bytes()
    print("Coil", build_id, "stdlib", STDLIB, "Spool", SPOOL[host])
    subprocess.run([spool, "install"], cwd=project, env=env, check=True)
    raw = subprocess.check_output([spool, "flags", "--json", "--for", "build", "--native"],
                                  cwd=project, env=env)
    print("spool flags", raw.decode().strip())
    plan = json.loads(raw)
    root = Path(plan["root"])
    assert root.samefile(project) and Path(plan["coil"]).samefile(cli)
    assert (root / plan["entry"]).samefile(project / "src/main.coil")
    assert (plan["mode"], plan["kind"], plan["for"], plan["name"]) == ("native", "app", "build", "labeler")
    flags = plan["flags"] + plan["package"]
    roots = [Path(flags[i + 1]) for i, f in enumerate(flags) if f == "--root"]
    for expected in (rules, tree / "stdlib/src", project / "src"):
        assert expected.resolve() in [p.resolve() for p in roots], (expected, roots)
    assert "--allow-exit" in flags
    ordinary, hosted, strict, changed = [run_dir / (name + EXT) for name in
                                        ("ordinary", "hosted", "strict", "changed")]
    subprocess.run([spool, "build", "--native", "-o", ordinary], cwd=root, env=env, check=True)
    common = [plan["coil"], "package", *flags, "--no-build-cache"]
    missing = base / "absent.a"
    strict_env = dict(env, COIL_RT_LIB=str(missing), LINK_REPORT=str(report))
    strict_env["CC_" + host.replace("-", "_")] = str(wrapper)

    def package(out, runtime_free):
        cmd = [*common, *(["--runtime-free"] if runtime_free else []), "-o", str(out), plan["entry"]]
        print("package argv", json.dumps(cmd))
        subprocess.run(cmd, cwd=root, env=strict_env if runtime_free else env, check=True)
        if runtime_free:
            assert not missing.exists()
            check_link(report, out, host)

    package(hosted, False)
    package(strict, True)
    apps = (ordinary, hosted, strict)
    deps = {app: dependencies(app) for app in apps}

    def run(app, args, expected, status=0):
        result = subprocess.run([app, *args], cwd=run_dir, env={}, capture_output=True, timeout=20)
        assert (result.returncode, result.stdout, result.stderr) == (status, expected, b""), (
            app, ascii(args)[:48], result.returncode, result.stdout[:80], result.stderr[:200])

    for args in ([], ["a", "b"], [""], ["--version"], ["a b\"c"], ["π🍎"], ["worker"], ["x" * 2048]):
        expected = b"usage"
        if len(args) == 1:
            value = "0.1.0" if args[0] == "--version" else args[0]
            expected = b"label: " + value.encode() + b"\n"
        for app in apps:
            run(app, args, expected, 0 if len(args) == 1 else 64)
    if host == "x86_64-unknown-linux-gnu":
        # Native argument transport and wait through the ordinary Coil API.
        # Only the launcher is strict here. Spool and its normal build remain hosted.
        source = base / "launcher.coil"
        source.write_bytes(Path("tests/runtime_free_child.coil.in").read_bytes())
        launcher = run_dir / "launcher"
        subprocess.run([cli, "package", source, "--allow-env", "--allow-exit", "--allow-exec",
                        "--runtime-free", "--no-build-cache", "-o", launcher],
                       env=dict(env, COIL_RT_LIB=str(missing)), check=True)
        audit(launcher, threaded=False)
        nested = run_dir / "nested result π"
        subprocess.run([launcher, spool, "build", "--native", "-o", nested], cwd=root, env=env,
                       check=True, timeout=180)
        run(nested, ["--version"], b"label: 0.1.0\n", 0)
        print("Strict child launcher built path-dependent project using hosted Spool")
    # Change only the dependency, retain the same plan and prove it is live.
    source = rules / "rules.coil"
    source.write_text(source.read_text().replace("label: ", "changed: "))
    package(changed, True)
    run(changed, ["worker"], b"changed: worker\n")
    run(strict, ["worker"], b"label: worker\n")
    print(host, "8 three-way comparisons and dependency change passed")
    if summary := os.getenv("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as out:
            print(f"### Spool native replay on {host}", file=out)
            print("Eight three-way comparisons passed. Changed dependency output verified.", file=out)
            for app in apps:
                print(f"- {app.name} ({app.stat().st_size:,} bytes) {', '.join(deps[app])}", file=out)


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("checks require Python assertions")
    build, stdlib, spool = (Path(p).resolve() for p in sys.argv[1:])
    rust = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line[6:] for line in rust.splitlines() if line.startswith("host: "))
    assert hashlib.sha256(spool.read_bytes()).hexdigest() == SPOOL[host], "Spool asset changed"
    assert subprocess.check_output(["git", "-C", stdlib, "rev-parse", "HEAD"], text=True).strip() == STDLIB
    with tempfile.TemporaryDirectory() as tmp:
        gate(Path(tmp), build, stdlib, spool, host)

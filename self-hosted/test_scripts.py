#!/usr/bin/env python3
"""Tests of `bootstrap.py`, `across.py`, `check.py` and what `measure.py` reads, with programs in
place of the compiler that only say what it would. They take a second."""

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

sys.dont_write_bytecode = True

import bootstrap
import measure

HERE = Path(__file__).resolve().parent

# Makes itself of any source but the greeting, which it makes and runs as a shell would.
COMPILER = """#!/bin/sh
case "$1" in
  package)
    for a; do
      case "$a" in *hello.coil) hello=1 ;; esac
      out="$a"
    done
    if [ -n "$hello" ]; then printf '#!/bin/sh\\necho hello\\n' > "$out"; else cp "$0" "$out"; fi
    chmod +x "$out" ;;
  run) echo hello ;;
  *) exit 1 ;;
esac
"""


def program(path, text):
    path.write_text(text)
    path.chmod(0o755)
    return path


class Scripts(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)
        self.out = self.tmp / "out"
        (self.tmp / "lib/src").mkdir(parents=True)

    def script(self, name, *args):
        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1"}
        return subprocess.run([sys.executable, HERE / name, *args, "--armature", self.tmp / "lib", "--stdlib", self.tmp / "lib"],
                              capture_output=True, text=True, env=env)


class Bootstrap(Scripts):
    def bootstrap(self, *args):
        return self.script("bootstrap.py", "--out", self.out, *args)

    def files(self):
        return {str(p.relative_to(self.out)): p.read_bytes() for p in self.out.rglob("*") if p.is_file()}

    def seed(self):
        return program(self.tmp / "seed", COMPILER)

    def test_a_folder_of_others_stays_as_it_is(self):
        for name in ("work", "prelude", "runtime"):
            (self.out / name).mkdir(parents=True)
            (self.out / name / "keep.txt").write_text("keep")
        before = self.files()
        for seed in ("/bin/false", self.seed()):
            done = self.bootstrap("--seed", seed)
            self.assertEqual(done.returncode, 1, done.stdout)
            self.assertIn("is not empty", done.stderr)
            self.assertEqual(self.files(), before)

    def test_builds_again_with_its_last_result(self):
        done = self.bootstrap("--check", "--seed", self.seed())
        self.assertEqual(done.returncode, 0, done.stderr)
        made = {p.name for p in self.out.iterdir()}
        self.assertEqual(made, {".made-by-bootstrap", "builtin_docs", "coil", "prelude", "runtime"})
        (self.out / "runtime/old").write_text("of the last compiler")
        (self.tmp / "seed").unlink()
        done = self.bootstrap()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual({p.name for p in self.out.iterdir()}, made)
        self.assertFalse((self.out / "runtime/old").exists())

    def test_a_failure_keeps_the_last_result(self):
        self.assertEqual(self.bootstrap("--seed", self.seed()).returncode, 0)
        before = self.files()
        # It compiles, and what it makes does not run.
        broken = program(self.tmp / "broken", COMPILER.replace("echo hello", "exit 3"))
        for seed in ("/bin/false", broken):
            self.assertEqual(self.bootstrap("--seed", seed).returncode, 1)
            self.assertEqual(self.files(), before)
            self.assertEqual(list(self.out.glob("work-*")), [])

    def test_two_results_that_differ_are_kept(self):
        seed = program(self.tmp / "seed", COMPILER.replace('cp "$0" "$out"', '{ cat "$0"; echo "#"; } > "$out"'))
        done = self.bootstrap("--check", "--seed", seed)
        self.assertEqual(done.returncode, 1)
        self.assertFalse((self.out / "coil").exists())
        work, = self.out.glob("work-*")
        self.assertIn(str(work), done.stderr)
        self.assertTrue((work / "second").exists() and (work / "third").exists())


class Across(Scripts):
    def across(self, what, *args):
        return self.script("across.py", what, "x-y-z", "--folder", self.tmp / "across", "--out", self.out, *args)

    def test_links_what_was_made_elsewhere(self):
        coil = program(self.tmp / "coil", """#!/bin/sh
for a; do out="$a"; done
echo "$@" > "$out.o"
"$CC" -o "$out" "$out.o" -lfar -laway
rm "$out.o"
""")
        done = self.across("make", "--coil", coil)
        self.assertEqual(done.returncode, 0, done.stderr)
        made = self.tmp / "across/x-y-z"
        self.assertIn("--target x-y-z", (made / "coil.o").read_text())
        os.environ["CC"] = str(program(self.tmp / "cc", '#!/bin/sh\necho "$@" > "$2"\n'))
        self.addCleanup(os.environ.pop, "CC")
        done = self.across("link")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual((self.out / "coil").read_text(), f"-o {self.out / 'coil'} {made / 'coil.o'} -lfar -laway\n")
        self.assertTrue((self.out / "prelude/rt.coil").exists() and (self.out / "runtime").is_dir())


class Seed(unittest.TestCase):
    """What `bootstrap.py` does with `bootstrap.lock`, in a repository of its own, with a `curl`
    that has one file to give and writes down what it was asked for."""

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.tmp = Path(folder.name)
        self.repo = self.tmp / "repo"
        for part in bootstrap.PARTS:
            (self.repo / "self-hosted" / part / "src").mkdir(parents=True)
        (self.repo / "compiler/src/prelude").mkdir(parents=True)
        (self.repo / "compiler/src/builtin_docs").mkdir()
        (self.tmp / "lib/src").mkdir(parents=True)
        shutil.copy(HERE / "bootstrap.py", self.repo / "self-hosted")
        self.packed = self.pack("good", COMPILER)
        self.lock(self.packed)
        self.cached = self.repo / ".deps/self-hosted/seed/bootstrap-v9/seed.tar.xz"
        self.asked = self.tmp / "asked"
        (self.tmp / "bin").mkdir()
        program(self.tmp / "bin/curl", f"""#!/bin/sh
for a; do
  [ "$last" = -o ] && out="$a"
  last="$a"
done
echo "$last" >> {self.asked}
[ -e {self.tmp}/given ] || {{ echo 404 >&2; exit 22; }}
cp {self.tmp}/given "$out"
""")
        program(self.tmp / "bin/gh", f"""#!/bin/sh
echo "$@" >> {self.asked}
[ -e {self.tmp}/vouched ]
""")

    def pack(self, name, text):
        """A seed whose compiler is `text`."""
        folder = self.tmp / name / "seed"
        (folder / "prelude").mkdir(parents=True)
        program(folder / "coil", text)
        packed = self.tmp / name / "seed.tar.xz"
        with tarfile.open(packed, "w:xz") as tar:
            tar.add(folder, "seed")
        return packed

    def lock(self, packed, host="x86_64-linux"):
        seed = {"file": "seed.tar.xz", "sha256": hashlib.sha256(packed.read_bytes()).hexdigest()}
        (self.repo / "self-hosted/bootstrap.lock").write_text(json.dumps({"release": "bootstrap-v9", "branch": "main", "seeds": {host: seed}}))

    def give(self, packed):
        shutil.copy(packed, self.tmp / "given")

    def bootstrap(self, *args):
        env = {**os.environ, "PYTHONDONTWRITEBYTECODE": "1", "PATH": f"{self.tmp / 'bin'}:{os.environ['PATH']}"}
        return subprocess.run([sys.executable, self.repo / "self-hosted/bootstrap.py", *args,
                               "--armature", self.tmp / "lib", "--stdlib", self.tmp / "lib"], capture_output=True, text=True, env=env)

    def fails(self, *args):
        """What it says when it ends without a compiler, and without having run one."""
        done = self.bootstrap(*args)
        self.assertEqual(done.returncode, 1, done.stdout)
        self.assertNotIn("first, by", done.stdout)
        self.assertFalse((self.repo / "target/self-hosted/coil").exists())
        if self.asked.exists():
            self.assertNotIn("/edge/", self.asked.read_text())
        return done.stderr

    def test_begins_with_the_seed_and_then_with_its_result(self):
        self.give(self.packed)
        done = self.bootstrap()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("second, by", done.stdout)
        self.assertEqual(self.asked.read_text(), "https://github.com/ardax-corp/coil-lang/releases/download/bootstrap-v9/seed.tar.xz\n")
        # Not again, neither for a build with the last result nor for one from the start.
        (self.tmp / "given").unlink()
        done = self.bootstrap()
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn("second, by", done.stdout)
        self.assertEqual(self.bootstrap("--fresh", "--check").returncode, 0)
        self.assertEqual(len(self.asked.read_text().splitlines()), 1)

    def test_another_file_than_the_locked_one_does_not_run(self):
        self.give(self.pack("bad", COMPILER + "# of someone else\n"))
        self.assertIn("its checksum is", self.fails())
        self.assertFalse(self.cached.exists())

    def test_a_changed_file_from_before_does_not_run(self):
        self.give(self.packed)
        self.cached.parent.mkdir(parents=True)
        shutil.copy(self.pack("bad", COMPILER + "# of someone else\n"), self.cached)
        self.assertIn("Delete it", self.fails())
        self.assertFalse(self.asked.exists())

    def test_no_seed_for_this_system_or_none_to_be_had(self):
        self.assertIn("404", self.fails())
        self.lock(self.packed, "pdp11-unix")
        self.assertIn("no seed for x86_64-linux", self.fails())

    def test_provenance(self):
        self.give(self.packed)
        self.fails("--provenance")
        (self.tmp / "vouched").touch()
        done = self.bootstrap("--provenance")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("--source-ref refs/heads/main", self.asked.read_text())


class Check(Scripts):
    GOOD = "tests/strings/ansi_escape_literal.coil"
    KNOWN = "tests/types/compile_fail/readonly_rest_arg.coil"

    def check(self, files, end):
        """`check.py corpus` on a runner that tells of `files`, each with whether it passes, and ends so."""
        failed = sum(not ok for ok in files.values())
        events = [{"event": "file", "file": f, "ok": ok, "cases": []} for f, ok in files.items()]
        events.append({"event": "summary", "ok": not failed, "passed": len(files) - failed, "failed": failed, "total": len(files)})
        lines = "\n".join(map(json.dumps, events))
        coil = program(self.tmp / "coil", f"#!/bin/sh\ncat <<'END'\n{lines}\nEND\n{end}\n")
        return self.script("check.py", "corpus", "--coil", coil).returncode

    def test_passes(self):
        self.assertEqual(self.check({self.GOOD: True}, "exit 0"), 0)

    def test_known_failures_pass(self):
        self.assertEqual(self.check({self.GOOD: True, self.KNOWN: False}, "exit 1"), 0)

    def test_other_failures_and_mended_ones_do_not(self):
        self.assertEqual(self.check({self.GOOD: False}, "exit 1"), 1)
        self.assertEqual(self.check({self.KNOWN: True}, "exit 0"), 1)

    def test_an_end_that_does_not_fit_the_summary_fails(self):
        for end in ("exit 2", "exit 1", "kill -SEGV $$"):
            self.assertNotEqual(self.check({self.GOOD: True}, end), 0, end)
        for end in ("exit 2", "exit 0", "kill -KILL $$"):
            self.assertNotEqual(self.check({self.GOOD: True, self.KNOWN: False}, end), 0, end)


PROFILE = """events: Ir
ob=(1) /tmp/program
fn=(1) main
3 10
cfn=(2) part
calls=2 7
4 500
5 2
fn=(2)
7 480
+1 20
fn=(3) part'2
7 5
ob=(2) /lib/libc.so.6
fn=(4) part
0 30
"""


class Counts(unittest.TestCase):
    """What `measure.py` reads in a profile and makes of it."""

    def test_a_callee_counts_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "profile").write_text(PROFILE)
            self.assertEqual(measure.counted(Path(tmp) / "profile"), {
                ("/tmp/program", "main"): 12,
                # The part that recursion split off is the same function.
                ("/tmp/program", "part"): 505,
                ("/lib/libc.so.6", "part"): 30,
            })

    def test_the_memory_of_a_command_is_its_own(self):
        here = bytearray(200 << 20)
        status, said, _, _, _, memory = measure.measured([sys.executable, "-c", "print('hello'); raise SystemExit(3)"])
        self.assertEqual((status, said, len(here)), (3, b"hello\n", 200 << 20))
        self.assertLess(memory, 100 << 10)

    def test_without_what_starting_takes(self):
        self.assertEqual(measure.ratio({"all": 300}, {"all": 250}, "all", {"all": 100}, {"all": 150}), 2)
        # Too little is left to say anything, and a compiler that failed has no number.
        self.assertIsNone(measure.ratio({"all": 300}, {"all": 250}, "all", {"all": 100}, {"all": 150}, 1000))
        self.assertIsNone(measure.ratio({"failed": "no"}, {"all": 250}, "all", {}, {}))


if __name__ == "__main__":
    unittest.main()

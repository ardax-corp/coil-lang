"""Native CLI parity and failure checks. Supply the CLI directory, stdlib src and Spool src."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit


def tree_checks(apps):
    for app in apps:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / 'file').touch()
            (root / 'alias').symlink_to('dir')
            for name, ok in [('', True), ('dir/π space/leaf', True), ('dir/π space/leaf', True),
                             ('dir//b/', True), ('alias/sub', True), ('x/../y', True),
                             ('file/child', False), ('file', True)]:
                r = subprocess.run([app, name], cwd=root, env={}, timeout=15, capture_output=True)
                assert (r.returncode, r.stdout, r.stderr) == (
                    0 if ok else 22, b'' if ok else ('mkdir failed: ' + name).encode(), b''), r
                if ok and name != 'file':
                    assert (root / name).is_dir()
            assert (root / 'dir/sub').is_dir() and (root / 'file').is_file()


def process_checks(base, package):
    # Run after linking, from a directory unrelated to the project.
    work = base / "Sofia π 🍎"
    work.mkdir()
    work = work.resolve()

    def compare(apps, status, output=b"", args=(), env=None, cwd=work, deleted=False):
        for app in apps:
            if deleted:
                cwd.mkdir()
            run = subprocess.run([app, *args], cwd=cwd, env=env or {}, timeout=15,
                                 preexec_fn=cwd.rmdir if deleted else None, capture_output=True)
            assert (run.returncode, run.stdout, run.stderr) == (status, output, b""), run

    for level in ["requires", "all"]:
        contracts = package("contract", "--contracts", level)
        compare(contracts, 0, "β".encode(), ["  β "])
        if level == "requires":
            compare(contracts, 0, args=["   "])
        else:
            results = [subprocess.run([app, "   "], cwd=work, env={}, capture_output=True,
                                      timeout=15) for app in contracts]
            assert all(r.returncode == 1 and not r.stdout for r in results)
            assert results[0].stderr == results[1].stderr and results[0].stderr.startswith(
                b"panic: contract violated: ensures result.len() > 0 in checked at "), results
    options = package("option_env", "--allow-env")
    compare(options, 7)
    compare(options, 0, env={"SAMPLE": "π"})
    compare(options, 7, env={"SAMPLE": "empty"})
    env_apps = package("env", "--allow-env")
    path = str(work).encode()
    compare(env_apps, 0, path + b"ok", env={"COIL_PROBE": "ok"})
    compare(env_apps, 23, path)
    if os.name != "nt":
        compare(env_apps, 0, path, env={"COIL_PROBE": ""})
        compare(env_apps, 23, path, env={b"COIL_PROBE": b"\xff"})
    if sys.platform == "linux":
        raw = os.fsencode(work) + b"/\xe1\x80X\xed\xa0\x80"
        os.mkdir(raw)
        compare(env_apps, 23, raw.decode("utf8", "replace").encode(), cwd=raw)
        compare(env_apps, 22, b"cannot read the current directory", cwd=work / "gone", deleted=True)
    paths = package("paths")
    for name, status, expected in [("", 0, path), ("a π", 0, path + "/a π".encode()),
                                   ("/abs", 0, b"/abs"), ("bad", 22, b"usage"),
                                   ("fail", 22, b"fail: invalid")]:
        compare(paths, status, expected, [name])
    sub = package("sub")
    for name, status, expected in [("", 0, b""), ("abc", 0, b"a"), ("π", 22, b"utf8")]:
        compare(sub, status, expected, [name])
    valid = package("valid")
    for name in ["a", "Upper", "_", "a0-", "x" * 64]:
        compare(valid, 0, args=[name])
    for name in ["", "1", "a.b", "abπ", "x" * 65]:
        compare(valid, 2, args=[name])
    if os.name != "nt":
        metadata = package("metadata", "--allow-read")
        item = work / "item"
        compare(metadata, 0)
        item.touch()
        compare(metadata, 3)
        item.unlink()
        item.mkdir()
        compare(metadata, 5)
        item.rmdir()
        item.symlink_to("missing")
        compare(metadata, 8)
        (work / "missing").touch()
        compare(metadata, 11)
        item.unlink()
        item.symlink_to("item")
        compare(metadata, 64)
        tree_checks(package("tree", "--allow-read", "--allow-write"))
        writers = package("file", "--allow-read", "--allow-write", "--allow-env")
        for app in writers:
            dest = work / "output π"
            for data in ["x" * 60000, "abc", "", "🍎"]:
                compare([app], 0, args=[dest, data])
                assert dest.read_bytes() == data.encode()
            compare([app], 23, args=[dest / "child", "invalid parent"])
            compare([app], 23, args=[work, "directory"])
            if sys.platform == "linux":
                compare([app], 23, args=["/dev/full", "no space"])
    print("Matched cwd, variable, path, UTF-8 slice and supported metadata cases")


def main():
    build, stdlib, spool = (Path(p).resolve() for p in sys.argv[1:])
    windows = os.name == 'nt'
    ext = '.exe' if windows else ''
    rust = subprocess.check_output(['rustc', '-vV'], text=True)
    host = next(line[6:] for line in rust.splitlines() if line.startswith('host: '))
    key = 'CC_' + host.replace('-', '_')
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        src = base / 'cli.coil'
        src.write_bytes(Path('tests/runtime_free_cli.coil.in').read_bytes())
        normal, trial = base / ('normal' + ext), base / ('trial' + ext)
        cmd = [build / ('coil' + ext), 'package', '--allow-exit', '--no-build-cache',
               '--root', stdlib, '--root', spool, src]
        env = dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a'))
        subprocess.run([*cmd, '-o', normal], env=env, check=True)
        env['COIL_RT_LIB'] = str(base / 'missing.a')
        subprocess.run([*cmd, '--runtime-free', '-o', trial], env=env, check=True)
        audit(trial)
        syms = subprocess.check_output(['nm', trial], text=True)
        for suffix in ['rf_concat', 'rf_drop', 'rf_output', 'system_alloc', 'system_free']:
            assert 'coil_bootstrap_' + suffix in syms, suffix

        if windows:
            imports = subprocess.check_output(['objdump', '-p', trial], text=True)
            for name in ['HeapAlloc', 'HeapFree', 'WideCharToMultiByte', 'WriteFile']:
                assert name in imports, name

        def run(app, args):
            result = subprocess.run([app, *args], cwd=base, env={}, capture_output=True, timeout=20)
            return result.returncode, result.stdout, result.stderr

        for args in [[], ['a', 'b'], ['--version'], [''], ['worker'], ['π🍎'], ['a b"c'], ['x' * 2048]]:
            expected = run(normal, args)
            assert expected[0] == (0 if len(args) == 1 else 64) and not expected[2]
            if args == ['--version']:
                assert expected[1] == b'spool 0.2.0\n'
            elif len(args) == 1:
                assert expected[1] == b'spool ' + args[0].encode() + b'\n'
            else:
                assert expected[1] == b'usage'
            assert run(trial, args) == expected, str(args)[:40]
            print('matched', ascii(args)[:20], expected[0], len(expected[1]))
        # Windows has a 32767-unit command line and blocking anonymous pipes.
        # Drain those pipes concurrently. On Unix leave them full until exit.
        payload = 'x' * (24000 if windows else 98304)

        def long_output(app, pipe):
            if pipe and windows:
                return subprocess.check_output([app, payload], env={}, cwd=base, timeout=10)
            with tempfile.TemporaryFile() as sink:
                with subprocess.Popen([app, payload], env={}, cwd=base,
                                      stdout=subprocess.PIPE if pipe else sink) as child:
                    assert child.wait(timeout=10) == 0
                    if pipe:
                        return child.stdout.read()
                    sink.seek(0)
                    return sink.read()
        full = b'spool ' + payload.encode() + b'\n'
        for pipe in [False, True]:
            expected = long_output(normal, pipe)
            assert full.startswith(expected) and expected
            assert (pipe and not windows) or expected == full
            assert long_output(trial, pipe) == expected
            print('matched', 'pipe' if pipe else 'file', len(expected))
        invalid = '\ud800' if windows else b'\xff'
        assert run(trial, [invalid]) == (65, b'', b'')

        # Rename two imports in a second, test-only object. No GNU ld
        # --wrap dependency on Darwin and no POSIX emulation on Windows.
        wrapper = base / ('faults' + ext)
        subprocess.run(['rustc', '--edition=2024', 'tests/support/runtime_free_cc.rs',
                        '-o', wrapper], check=True)
        sysroot = Path(subprocess.check_output(['rustc', '--print', 'sysroot'], text=True).strip())
        tools = sysroot / 'lib' / 'rustlib' / host / 'bin'
        env['RF_OBJCOPY'] = 'objcopy' if windows else str(tools / 'llvm-objcopy')
        env['RF_HEADER'] = str(Path('tests/runtime_free_text_faults.h').resolve())
        env[key] = str(wrapper)
        probe = base / ('probe' + ext)
        subprocess.run([*cmd, '--runtime-free', '-o', probe], env=env, check=True)
        for fault, expected in [(0, b'spool 0.2.0\n'), (1, b'start failed'),
                                (2, b'join failed'), (3, b'\n'),
                                (4, b'spool 0.2.0'), (9, b'join failed')]:
            actual = subprocess.check_output([probe, '--version'], env={'RF_FAULT': str(fault)},
                                             cwd=base, timeout=10)
            assert actual == expected, (fault, actual)
        print('balanced allocation counts on success and five injected failures')

        # A second consumer would observe a freed value. Reject before cc.
        output = 'let _ = write(stdout(), to_bytes(text));'
        src.write_text(src.read_text(encoding='utf-8').replace(output, output + output))
        env[key] = str(base / 'must-not-run')
        result = subprocess.run([*cmd, '--runtime-free', '-o', base / 'bad'],
                                capture_output=True, text=True, env=env)
        assert result.returncode != 0 and 'unsupported argument, string or output lifetime' in result.stderr, result.stderr
        print('invalid argv and duplicate result use rejected')

        if not windows:
            import signal
            src.write_bytes(Path('tests/runtime_free_streams.coil.in').read_bytes())
            subprocess.run([*cmd, '-o', normal], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a')))
            subprocess.run([*cmd, '--runtime-free', '-o', trial], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(base / 'missing.a')))
            audit(trial, threaded=False)
            for app in (normal, trial):
                for text in ('π🍎', payload):
                    assert run(app, [text]) == (0, text.encode() + b'\n', b'done\n')
                for restore in (False, True):
                    reader, writer = os.pipe()
                    os.close(reader)
                    with os.fdopen(writer, 'wb') as output:
                        result = subprocess.run([app, 'closed'], stdout=output, stderr=subprocess.PIPE,
                                                restore_signals=restore, cwd=base, timeout=20, env={})
                    assert (result.returncode, result.stderr) == (-signal.SIGPIPE if restore else 1, b''), result
            print('Spool terminal output, retry and closed pipes matched')

            # Exercise the stdlib Write dictionary and both write_all calls
            # (the body and the separately allocated newline).
            src.write_bytes(Path('tests/runtime_free_sync.coil.in').read_bytes())
            subprocess.run([*cmd, '-o', normal], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a')))
            subprocess.run([*cmd, '--runtime-free', '-o', trial], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(base / 'missing.a')))
            audit(trial, threaded=False)
            for app in (normal, trial):
                for text in ('', 'π🍎', 'a,,π,b', payload):
                    assert run(app, [text]) == (0, b'', text.replace(',', '\n').encode() + b'\n')
                for restore in (False, True):
                    reader, writer = os.pipe()
                    os.close(reader)
                    with os.fdopen(writer, 'wb') as output:
                        result = subprocess.run([app, 'closed'], stderr=output, stdout=subprocess.PIPE,
                                                restore_signals=restore, cwd=base, timeout=20, env={})
                    assert (result.returncode, result.stdout) == (-signal.SIGPIPE if restore else 7, b''), result
            print('Synchronous stream dictionary, short writes and closed pipes matched')

        # Exercise the pinned Spool parser, including the format expressions in
        # its real error arms. Keep the public package defaults as the oracle.
        src.write_bytes(Path('tests/runtime_free_parse.coil.in').read_bytes())
        env = dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a'))
        subprocess.run([*cmd, '-o', normal], env=env, check=True)
        env['COIL_RT_LIB'] = str(base / 'missing.a')
        subprocess.run([*cmd, '--runtime-free', '-o', trial], env=env, check=True)
        audit(trial, threaded=False)
        for args, code, text in [
            ([], 0, ''),
            (['-v', '--name', 'a b', 'pos'], 0, 'b\t-vo\t--name\ta bp\tpos'),
            (['--name=π🍎', '--name=x=y'], 0, 'o\t--name\tπ🍎o\t--name\tx=y'),
            (['--name=', '--', '--name', '-v'], 0, 'o\t--name\tr\t--namer\t-v'),
            (['--name=x'] * 256, 0, 'o\t--name\tx' * 256),
            (['-v', '--name'], 2, '--name needs a value'),
            (['--name=x', '--bad=π'], 2, 'unknown flag --bad=π'),
        ]:
            expected = (code, text.encode(), b'')
            for app in (normal, trial):
                observed = run(app, args)
                assert observed == expected, (app, args[:3], observed)
        print('Seven Spool argument parser comparisons passed')
        src.write_bytes(Path('tests/runtime_free_propagate.coil.in').read_bytes())
        subprocess.run([*cmd, '-o', normal], check=True,
                       env=dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a')))
        subprocess.run([*cmd, '--runtime-free', '-o', trial], check=True,
                       env=dict(os.environ, COIL_RT_LIB=str(base / 'missing.a')))
        audit(trial, threaded=False)
        for args, code, text in [
            (['--name=π', '--no-git', '--lib'], 4, ''),
            (['--lib', '--name'], 22, '--name needs a value'),
            (['--name=x', '--other'], 22, 'unknown flag --other'),
        ]:
            for app in (normal, trial):
                assert run(app, args) == (code, text.encode(), b''), (app, args)
        print('Three parser error propagation comparisons passed')
        # Includes argv[0] as one positional. Encode both the number of
        # positionals and byte length of the last matching option.
        src.write_bytes(Path('tests/runtime_free_parsed_rows.coil.in').read_bytes())
        subprocess.run([*cmd, '-o', normal], check=True,
                       env=dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a')))
        subprocess.run([*cmd, '--runtime-free', '-o', trial], check=True,
                       env=dict(os.environ, COIL_RT_LIB=str(base / 'missing.a')))
        audit(trial, threaded=False)
        for args, code, text in [
            ([], 10, ''),
            (['x', '--name=first', '--name=π', '--lib'], 22, ''),
            (['x', '--name=foo', '--name=', 'y'], 30, ''),
            (['--name', '🍎', '--', '--name', 'x'], 14, ''),
            (['--lib', '--name=a'] * 80, 11, ''),
            (['--name=stop'], 99, ''),
            (['one', 'two', 'extra'], 22, 'unexpected argument extra\nusage: tool NAME'),
            (['--name=ok', '--bad'], 22, 'unknown flag --bad'),
        ]:
            for app in (normal, trial):
                assert run(app, args) == (code, text.encode(), b''), (app, args[:5])
        print('Eight parsed-vector and option lookup comparisons passed')

        def package_process(name, *grants):
            src.write_bytes(Path(f'tests/runtime_free_{name}.coil.in').read_bytes())
            subprocess.run([*cmd, *grants, '-o', normal], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a')))
            subprocess.run([*cmd, *grants, '--runtime-free', '-o', trial], check=True,
                           env=dict(os.environ, COIL_RT_LIB=str(base / 'missing.a')))
            audit(trial, threaded=False)
            return normal, trial

        cases = ["mixed", "structured", "structured_text", "rows_result", "scalar_record", "word_record"]
        if not windows:  # from_bytes still uses the Unix file helper set
            cases.append("structured_utf8")
        for case in cases:
            for app in package_process(case):
                assert run(app, []) == (0, b"", b""), case
        if not windows:
            folder = base / "π folder"
            folder.mkdir()
            file = folder / "file"
            file.touch()
            loop = folder / "loop"
            loop.symlink_to(loop)
            for app in package_process("dir_result", "--allow-env", "--allow-read", "--allow-write"):
                child = folder / app.name / "child"
                for path, expected in ((child, 0), (child, 0), (file, 0),
                                       (file / "child", 1), (loop, 1), ("", 0)):
                    result = subprocess.run([app], env=dict(os.environ, RF_DIR=str(path)),
                                            timeout=10, capture_output=True)
                    assert (result.returncode, result.stdout, result.stderr) == (expected, b"", b""), path
                assert child.is_dir()
        process_checks(base, package_process)

        if not windows:
            source = base / 'package π'
            dest = base / 'copy'
            grants = ['--allow-env', '--allow-read', '--allow-write']
            for name in ['readtext', 'read']:
                apps = package_process(name, *grants)
                cases = [b'', Path('Cargo.toml').read_bytes(), 'π🍎'.encode() * 2000]
                if name == 'read':
                    cases.extend([bytes(range(256)), b'a' * 4096, b'b' * 4097,
                                  bytes(range(256)) * 321 + b'Z'])
                for app in apps:
                    for data in cases:
                        source.write_bytes(data)
                        assert run(app, [source, dest]) == (0, b'', b'')
                        assert dest.read_bytes() == data
                    for invalid in [base, base / 'missing-input']:
                        assert run(app, [invalid, dest]) == (23, b'', b'')
                    if name == 'readtext':
                        source.write_bytes(b'bad\xf1\x90')
                        assert run(app, [source, dest]) == (23, b'', b'')
                if name == 'readtext':
                    # This C-string profile must never silently truncate valid UTF-8.
                    source.write_bytes(b'abc\0def')
                    dest.unlink(missing_ok=True)
                    assert run(trial, [source, dest]) == (65, b'', b'')
                    assert not dest.exists()
            # The fault shim asserts balanced allocations on every exit.
            env[key] = str(wrapper)
            env['RF_OBJCOPY'] = str(tools / 'llvm-objcopy')
            env['RF_HEADER'] = str(Path('tests/runtime_free_text_faults.h').resolve())
            subprocess.run([*cmd, *grants, '--runtime-free', '-o', probe], env=env, check=True)
            for fault in range(1, 33):
                r = subprocess.run([probe, source, dest], env={'RF_PARSE_CASE': '1',
                                   'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
                assert not r.stdout and not r.stderr and r.returncode in (0, 1), r
                if not r.returncode:
                    assert fault > 2 and source.read_bytes() == dest.read_bytes()
                    break
            else:
                raise AssertionError('byte buffer never completed')
            print('Matched binary and UTF-8 reads and failed growth cleanup')

        # The first record stays in a separate queue and must
        # drain at shutdown, including failure while filling the other.
        for app in package_process("channel"):
            assert run(app, []) == (0, b"", b"")
        env[key] = str(wrapper)
        env['RF_OBJCOPY'] = 'objcopy' if windows else str(tools / 'llvm-objcopy')
        env['RF_HEADER'] = str(Path('tests/runtime_free_text_faults.h').resolve())
        subprocess.run([*cmd, '--runtime-free', '-o', probe], env=env, check=True)
        for fault in range(5):
            r = subprocess.run([probe], env={"RF_CHANNEL_CASE": "1", "RF_FAULT": str(fault)},
                               capture_output=True, timeout=10)
            assert (r.returncode, r.stdout, r.stderr) == (int(1 <= fault <= 3), b'', b''), r

        if not windows:
            for app in package_process('row_borrow', '--allow-env'):
                for args, tail in [([], 'fallback'), (['/abc/def'], 'def'),
                                   (['x/π 🍏'], 'π 🍏'), (['a/'], ''), ([''], '')]:
                    assert run(app, args) == (0, tail.encode(), b'')
            for name, allocations in [('words', 2), ('vector_layouts', 3), ('empty_place', 2)]:
                grants = ['--allow-env'] if name == 'words' else []
                apps = package_process(name, *grants)
                subprocess.run([*cmd, *grants, '--runtime-free', '-o', probe], env=env, check=True)
                for n in ([0, 15, 16, 17] if name == 'words' else [0]):
                    args = ['x' * n] if name == 'words' else []
                    expected = run(apps[0], args)
                    assert expected[0] == int(n >= 16) and run(apps[1], args) == expected
                    for fault in range(allocations + 2):
                        r = subprocess.run([probe, *args], capture_output=True, timeout=10,
                                           env={'RF_PARSE_CASE': '1', 'RF_FAULT': str(fault)})
                        assert (r.returncode, r.stdout, r.stderr) == (
                            (1, b'', b'') if 1 <= fault <= allocations else expected
                        ), r
            for app in package_process('byte_fork'):
                assert run(app, []) == (0, b'', b'')
            subprocess.run([*cmd, '--runtime-free', '-o', probe], env=env, check=True)
            # Fill one backing word. Fail its initial reserve, then the
            # ninth byte's growth through two levels of caller places.
            for fault in range(4):
                r = subprocess.run([probe], capture_output=True, timeout=10,
                                   env={'RF_PARSE_CASE': '1', 'RF_FAULT': str(fault)})
                assert (r.returncode, r.stdout, r.stderr) == (int(fault in (1, 2)), b'', b''), r
            for app in package_process('codec'):
                assert run(app, []) == (0, b'', b'')
            for app in package_process('byte_value', '--allow-env'):
                for args in [[], [''], ['π 🍎', '', 'abc'], ['x' * 65, '🍏'] * 16]:
                    assert run(app, args) == (0, ''.join(args).encode(), b'')
            apps = package_process('text_join', '--allow-env')
            subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe], env=env, check=True)
            for n in range(7):
                args = ['π b', 'x' * n]
                selected = args[0] if not n or n % 2 else str(base.resolve())
                text = ('too many: ' if n > 3 else '') + selected
                for app in apps:
                    assert run(app, args) == (0, text.encode(), b'')
                # Stop at the intentionally ignored write error. All staged
                # and committed text owners must drain on every earlier exit.
                for fault in range(1, 64):
                    r = subprocess.run([probe, *args], cwd=base, capture_output=True, timeout=10,
                                       env={'RF_PARSE_CASE': '1', 'RF_FAULT': str(fault)})
                    assert not r.stderr and not r.stdout and r.returncode in (0, 1), r
                    if not r.returncode:
                        assert fault >= 2
                        break
                else:
                    raise AssertionError('did not reach the output allocation')
            apps = package_process('decode', '--allow-env')
            subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe], env=env, check=True)
            for n, text in enumerate([b'', b'invalid', 'π'.encode(), 'π\0'.encode()]):
                args = ['x'] * n
                assert run(apps[0], args) == (0, text, b'')
                expected = (65, b'', b'') if n == 3 else (0, text, b'')
                assert run(apps[1], args) == expected
                # Reserve, convert, then copy the fallback only on invalid input.
                for fault in range(3 + int(n == 1)):
                    r = subprocess.run([probe, *args], capture_output=True, timeout=10,
                                       env={'RF_PARSE_CASE': '1', 'RF_FAULT': str(fault)})
                    assert (r.returncode, r.stdout, r.stderr) == (
                        (1, b'', b'') if fault else expected
                    ), r
            apps = package_process('packed', '--allow-env')
            subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe], env=env, check=True)
            for size in ['', 'x', 'xx', 'π', 'x' * 81]:
                for index in ['a', 'x' * 79, 'x' * 80]:
                    args = [size, index]
                    expected = run(apps[0], args)
                    assert expected[0] == int(len(index) == 80)
                    assert run(apps[1], args) == expected
                    count = 1 if len(size) == 81 else 2
                    for fault in range(count + 2):
                        r = subprocess.run([probe, *args], capture_output=True, timeout=15,
                                           env={'RF_PARSE_CASE': '1', 'RF_FAULT': str(fault)})
                        assert (r.returncode, r.stdout, r.stderr) == (
                            (1, b'', b'') if 1 <= fault <= count else expected
                        ), r
            src.write_bytes(Path('tests/runtime_free_packed_overflow.coil.in').read_bytes())
            subprocess.run([*cmd, '--runtime-free', '-o', probe], env=env, check=True)
            r = subprocess.run([probe], capture_output=True, timeout=10,
                               env={'RF_PARSE_CASE': '1', 'RF_FAULT': '0'})
            assert (r.returncode, r.stdout, r.stderr) == (1, b'', b''), r

        if host == 'x86_64-unknown-linux-gnu':
            values = ['a b', 'π🍎', '$HOME', '; echo bad', '*.coil', '', '"quoted"']
            literal = ''.join('<' + s + '>' for s in values).encode()
            for name in ['exec', 'relay', 'child']:
                for app in package_process(name, '--allow-env', '--allow-exec'):
                    assert run(app, ['/usr/bin/printf', '<%s>', *values]) == (0, literal, b'')
                    assert run(app, ['/bin/false']) == (1, b'', b'')
                    assert run(app, [base / 'absent-child']) == (71, b'', b'')
                    assert run(app, [sys.executable, '-c', 'raise SystemExit(37)']) == (37, b'', b'')
                    assert run(app, [sys.executable, '-c',
                                     'import os,signal;os.kill(os.getpid(),signal.SIGTERM)']) == (143, b'', b'')
            source_text = src.read_text()
            for change, grants, expected in [
                (source_text, [], b'--allow-exec'),
                (source_text.split('let code = match')[0] + '}\n', ['--allow-exec'], b'unsupported'),
                (source_text.replace('let code = match', 'let _ = child.wait(); let code = match'),
                 ['--allow-exec'], b'unsupported'),
            ]:
                src.write_text(change)
                result = subprocess.run([*cmd, '--allow-env', *grants, '--runtime-free', '-o', trial],
                                        env={**env, key: str(base / 'must-not-run')}, capture_output=True)
                assert result.returncode and expected in result.stderr, result
            print('Child argument, status, signal, grant and ownership checks passed')

        pcm = package_process('pcm', '--allow-env')
        for arg in ['', 'a', 'π', 'abc', 'abcd', '🍎']:
            expected = run(pcm[0], [arg])
            assert run(pcm[1], [arg]) == expected, (arg, expected)
            if len(arg.encode()) >= 4:
                assert expected[0] == 1 and b'SharedBuffer::set: index 4' in expected[2]
            else:
                assert expected == (0, b'', b'')
        subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe],
                       env=env, check=True)
        for fault in range(8):
            r = subprocess.run([probe, 'x'], env={'RF_PARSE_CASE': '1',
                               'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
            assert (r.returncode, r.stdout, r.stderr) == (int(1 <= fault <= 6), b'', b''), r

        for app in package_process('record_args', '--allow-env'):
            for args in ([], ['π', 'space here'], ['a'] * 64):
                assert run(app, args) == (0, b'', b'')
        subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe],
                       env=env, check=True)
        for fault in range(1, 33):
            r = subprocess.run([probe, 'a', 'b'], env={'RF_PARSE_CASE': '1',
                               'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
            assert not r.stdout and not r.stderr and r.returncode in (0, 1), r
            if not r.returncode:
                assert fault > 12
                break
        else:
            raise AssertionError('record vector never completed')

        for app in package_process('fields', '--allow-env'):
            for arg, code in [('X', 0), ('π', 4), ('', 4)]:
                assert run(app, [arg]) == (code, b'', b'')
        subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe],
                       env=env, check=True)
        for fault in range(1, 17):
            r = subprocess.run([probe, 'X'], env={'RF_PARSE_CASE': '1',
                               'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
            assert not r.stdout and not r.stderr and r.returncode in (0, 1), r
            if not r.returncode:
                assert fault >= 8
                break
        else:
            raise AssertionError('managed fields never completed')
        # Never replace managed fields when doing so would elide a destructor.
        src.write_text(src.read_text() + '\nimpl Info { fn drop() { exit(92); } }\n')
        rejected = subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', trial],
                                  env={**env, key: str(base / 'must-not-run')},
                                  capture_output=True)
        assert rejected.returncode and b'unsupported' in rejected.stderr and (
            b'Info::new' in rejected.stderr or b'unsupported object lifetime' in rejected.stderr
        ), rejected

        # Field owner moves through two different ? encodings. The last
        # case fails while the earlier successful record is still live.
        apps = package_process('record_owner', '--allow-env')
        subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe], env=env, check=True)
        for arg, status, allocations in [('a', 0, 1), ('π', 2, 1), ('', 5, 1),
                                         ('x', 9, 1), ('bad', 3, 2)]:
            for app in apps:
                assert run(app, [arg]) == (status, b'', b''), (app, arg)
            for fault in range(4):
                r = subprocess.run([probe, arg], env={'RF_PARSE_CASE': '1', 'RF_RECORD_EXIT': '1',
                                   'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
                expected = 1 if 1 <= fault <= allocations else status
                assert (r.returncode, r.stdout, r.stderr) == (expected, b'', b''), r
        original = src.read_bytes()
        for owner in ('Note', 'Flag', 'Problem'):
            src.write_bytes(original + f"\nimpl {owner} {{ fn drop() {{ exit(92); }} }}\n".encode())
            rejected = subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', trial],
                                      env={**env, key: str(base / 'must-not-run')},
                                      capture_output=True)
            assert rejected.returncode and b'unsupported' in rejected.stderr, rejected
        print('Matched tagged record ownership and failure cleanup')

        outcomes = [('a', 0), ('🍎', 0), ('fail', 4), ('', 5)]
        for app in package_process('record_result', '--allow-env'):
            for arg, status in outcomes:
                assert run(app, [arg]) == (status, b'', b''), (app, arg)
        subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', probe],
                       env=env, check=True)
        for arg, status in outcomes:
            for fault in range(3):
                r = subprocess.run([probe, arg], env={'RF_PARSE_CASE': '1',
                                   'RF_FAULT': str(fault)}, capture_output=True, timeout=15)
                expected = 1 if status and fault == 1 else status
                assert (r.returncode, r.stdout, r.stderr) == (expected, b'', b''), r
        # Scalar replacement must never discard a user destructor.
        source_text = src.read_text()
        for owner in ('Audio', 'Problem'):
            src.write_text(source_text + f'\nimpl {owner} {{ fn drop() {{ exit(92); }} }}\n')
            rejected = subprocess.run([*cmd, '--allow-env', '--runtime-free', '-o', trial],
                                      env={**env, key: str(base / 'must-not-run')},
                                      capture_output=True)
            assert rejected.returncode and b'unsupported object lifetime' in rejected.stderr, rejected
        print('Matched scalar constructors, owned errors and forwarding cleanup')

        src.write_bytes(Path("tests/runtime_free_channel_wait.coil.in").read_bytes())
        subprocess.run([*cmd, "-o", normal], check=True,
                       env=dict(os.environ, COIL_RT_LIB=str(build / "libcoil.a")))
        for _ in range(5):
            subprocess.run([normal], check=True, timeout=15,
                           env={"COIL_MAX_WORKER_THREADS": "2"})
        env[key] = str(base / 'must-not-run')
        rejected = subprocess.run([*cmd, '--runtime-free', '-o', trial], env=env,
                                  capture_output=True)
        assert rejected.returncode and b'scheduler-aware waits' in rejected.stderr, rejected
        print("Channel FIFO, sharing, drain, failed allocation and hosted close/wake passed")


if __name__ == '__main__':
    main()

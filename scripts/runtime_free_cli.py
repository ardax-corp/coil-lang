"""Native CLI parity and failure checks. Supply the CLI directory, stdlib src and Spool src."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit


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


if __name__ == '__main__':
    main()

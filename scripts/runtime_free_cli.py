"""GNU Linux x86-64. Supply the CLI directory, stdlib src and Spool src."""
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from runtime_free_smoke import audit


def main():
    build, stdlib, spool = (Path(p).resolve() for p in sys.argv[1:])
    with tempfile.TemporaryDirectory() as tmp:
        base = Path(tmp)
        src = base / 'cli.coil'
        src.write_bytes(Path('tests/runtime_free_cli.coil.in').read_bytes())
        normal, trial = base / 'normal', base / 'trial'
        cmd = [build / 'coil', 'package', '--allow-exit', '--no-build-cache',
               '--root', stdlib, '--root', spool, src]
        env = dict(os.environ, COIL_RT_LIB=str(build / 'libcoil.a'))
        subprocess.run([*cmd, '-o', normal], env=env, check=True)
        env['COIL_RT_LIB'] = str(base / 'missing.a')
        subprocess.run([*cmd, '--runtime-free', '-o', trial], env=env, check=True)
        audit(trial)
        syms = subprocess.check_output(['nm', trial], text=True)
        for suffix in ['rf_concat', 'rf_drop', 'rf_output', 'system_alloc', 'system_free']:
            assert 'coil_bootstrap_' + suffix in syms, suffix

        def run(app, args):
            result = subprocess.run([app, *args], cwd=base, env={}, capture_output=True, timeout=20)
            return result.returncode, result.stdout, result.stderr

        for args in [[], ['a', 'b'], ['--version'], [''], ['worker'], ['π🍎'], ['x' * 2048]]:
            expected = run(normal, args)
            assert expected[0] == (0 if len(args) == 1 else 64) and not expected[2]
            if args == ['--version']:
                assert expected[1] == b'spool 0.2.0\n'
            elif len(args) == 1:
                assert expected[1] == b'spool ' + args[0].encode() + b'\n'
            else:
                assert expected[1] == b'usage'
            assert run(trial, args) == expected, str(args)[:40]
            print('matched', str(args)[:20], expected[0], len(expected[1]))
        # Compare regular-file writes and a pipe held full until exit.
        payload = 'x' * 98304
        def long_output(app, pipe):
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
            assert pipe or expected == full
            assert long_output(trial, pipe) == expected
            print('matched', 'undrained pipe' if pipe else 'file', len(expected))
        assert run(trial, [b'\xff']) == (65, b'', b'')

        wrapper = base / 'faults.sh'
        wrapper.write_text('#!/bin/sh\nexec cc "$@" tests/runtime_free_text_faults.c '
                           '-Wl,--wrap=malloc,--wrap=free,--wrap=pthread_join\n')
        wrapper.chmod(0o700)
        env['CC_x86_64_unknown_linux_gnu'] = str(wrapper)
        probe = base / 'probe'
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
        src.write_text(src.read_text().replace(output, output + output))
        env['CC_x86_64_unknown_linux_gnu'] = str(base / 'must-not-run')
        result = subprocess.run([*cmd, '--runtime-free', '-o', base / 'bad'],
                                capture_output=True, text=True, env=env)
        assert result.returncode != 0 and 'unsupported argument, string or output lifetime' in result.stderr, result.stderr
        print('invalid argv and duplicate result use rejected')


if __name__ == '__main__':
    main()

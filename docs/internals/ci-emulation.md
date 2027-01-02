# Other machines on Linux runners

What CI can learn about Windows, macOS and ARM without their runners, measured
on 2027-01-02 on four cores.

## Windows: Wine

Wine runs x86-64 Windows programs on the same CPU, so nothing is emulated but
the system. `setup-coil` with `windows: "true"` installs the Windows toolkit
and puts `coil-windows` on PATH:

```yaml
- id: coil
  uses: ardax-corp/coil-lang/.github/actions/setup-coil@main
  with:
    stdlib: true
    windows: true
- name: Tests as Windows programs (Wine)
  continue-on-error: ${{ steps.coil.outputs.windows-current != 'true' }}
  run: coil-windows test --root "${{ steps.coil.outputs.stdlib }}"
```

A package's tests take about twice as long as on Linux (coil-json 12 s and
21 s). The Windows toolkit of `edge` is rebuilt every six hours, the Linux one
on every push; `windows-current` says whether both are of one compiler.

It does not replace the Windows jobs here. Every process start goes through
one Wine server, so the whole corpus, which starts thousands, takes 13 minutes
against 10 on a Windows runner and 3 on Linux (the compiler written in Coil).

Not shown by Wine: symbolic links as Windows makes them, programs that start
`sh` (a Windows runner has Git's), the real loader and unwinder, and timing.
Of the corpus, `host/process_spawn.coil` and `host/fs_tree_round_trip.coil`
fail for the first two reasons.

## ARM: the ARM Linux runners

They run natively. qemu-user stays where only a small C program is run
(`c abi (aarch64-linux, qemu)`).

## macOS: only parts

Nothing on Linux runs a whole macOS program: Unicorn and qemu-user emulate the
CPU, not libSystem. Armature uses Unicorn for single functions and for linked
programs without imports, which checks encodings, calling conventions and
relocations. Threads, signals, files and `MAP_JIT` need a Mac (`ci:macos`).

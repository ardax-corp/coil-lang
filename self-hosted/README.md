# Coil in Coil

The parts of the toolchain that are written in Coil, on the branch
`feature/self-hosted`. Each directory is a package of its own.

- [`syntax`](syntax): lexer, parser, syntax tree and error text.
- [`mir`](mir): MIR, its binary form and its checks.
- [`compiler`](compiler): checker and lowering to MIR, for functions of
  numbers and control flow so far.
- [`opt`](opt): makes MIR faster.
- [`link`](link): makes programs that run, with nothing of the Rust compiler in
  them.
- [`native`](native): makes machine code of them with Armature, without
  Cranelift.

# Third-party sources

## cranelift-codegen

`cranelift-codegen` 0.138.0 as published on crates.io, used through
`[patch.crates-io]` in the workspace `Cargo.toml`, with one change on top
(the commit after the import holds only it): loads, stores and compares off
the pinned register (the native context, `NativeCtx`) and the stack pointer
use the register itself rather than a copy of it in a temporary.

- `src/isa/x64/inst.isle`: `amode_imm_reg_pinned` (an address off the pinned
  register), `is_nonzero` of a sinkable 64-bit load as `cmp $0, mem`, and
  `emit_cmp` of `get_stack_pointer` against `rsp`.
- `src/isa/aarch64/inst.isle`: `amode_no_more_iconst` off the pinned register
  (`x21`) with an immediate offset.

To move to a new Cranelift release: replace this directory with the new
crate's published sources (drop `.cargo_vcs_info.json`, `.cargo-ok`,
`Cargo.toml.orig` and `Cargo.lock`), re-apply the rules (or drop them if
upstream has them), and bump the other `cranelift-*` crates in
`coil-native/Cargo.toml` to the same version.

This crate contains the core Cranelift code generator. It translates code from an
intermediate representation into executable machine code.

# In coil

This is cranelift-codegen 0.138.0 as published, with these changes.

Left out: the riscv64, s390x and Pulley backends, the emission tests and the
proof specs (`src/spec`, `src/isa/aarch64/spec`). `build.rs` skips the rules of
the missing backends.

Rules added:

- `src/isa/x64/inst.isle`, `amode_imm_reg_pinned`, and
  `src/isa/aarch64/inst.isle`, `amode_no_more_iconst` of `get_pinned_reg`: a
  load or store off the pinned register (Coil's `NativeCtx`) addresses it
  directly. Upstream copies it into a temporary each time, so every stack check
  and every test after a call paid for a move.
- `src/isa/x64/inst.isle`, `emit_cmp` of `get_stack_pointer`: compares `rsp`
  itself.
- `src/isa/x64/inst.isle`, `is_nonzero` of a load used once: `cmp $0, mem`. Only
  selects and traps get it, since Cranelift does not move a load into the
  branch that ends a block.
- `src/opts/remat.isle`: a stack slot's address is taken again in each block, as
  a constant is, rather than held or spilled across a loop.

To see every change, diff this directory with the published crate.

To move to another version of Cranelift, copy that version's crate here, remove
what is listed above, make the same changes, and bump every `cranelift-*` crate
(and the other copies in `third_party/`) together. Drop this copy and its line in
`[patch.crates-io]` once upstream has the rules.

This crate provides a straightforward way to create a
[Cranelift](https://crates.io/crates/cranelift) IR function and fill it with
instructions translated from another language. It contains an SSA construction
module that provides convenient methods for translating non-SSA variables into
SSA Cranelift IR values via `use_var` and `def_var` calls.

# In coil

This is cranelift-frontend 0.138.0 with `src/definitions.rs` added, which
`src/ssa.rs` uses for `SSABuilder::variables`: upstream keeps an array as long
as the highest block for each variable, so a function with many of both took
gigabytes (coil-lang#3619). The code it builds is the same.

To move to another version of Cranelift, copy that version's crate here and
make the same change, or drop this copy and `[patch.crates-io]` in the root
`Cargo.toml` once upstream's map is sparse.

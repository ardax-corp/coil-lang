---
name: coil-security
description: >-
  Review or change Coil language mechanics that affect security. Use for
  host capabilities, compile-time IO and macros, archive trust, native FFI,
  HashMap and HashDoS, resource limits, or ownership across threads. Also
  use when advising applications that handle untrusted input with these features.
---

# Review Coil security boundaries

Start with the mechanic being changed. Identify who controls the input,
which process acts on it, and what the caller expects Coil to enforce.
Write down one observable rule before reviewing the change. For example,
a macro with permission to read one file must still fail to read a sibling
file. Use temporary files with synthetic contents for both cases.

Use [coil-contributor](../coil-contributor/SKILL.md) to trace implementation
changes and [coil-project](../coil-project/SKILL.md) to check actual flags.
Read only the sections below that apply to the change.

## Host calls and compile-time execution

- For a new host operation, record its effects, required grants and whether
  it can run during compilation. Follow the declaration in
  [host.rs](../../../common/src/host.rs) through reachability checks and
  runtime dispatch. Check wrapper calls, generated code and test entry points.
  A denied operation should leave the protected resource unchanged.
- Keep runtime `--allow-*` and build-time `--comptime-*` grants separate.
  Check the macro provider's module scope, path or host and port.
  Prefer the narrowest grant. Avoid using `-A` to resolve a failing test.
  Check the [compile-time native table](../../../comptime/src/lib.rs) and
  [IO gate](../../../comptime/src/io_gate.rs) together when adding a native.
- Treat generated output, diagnostics and cached results as possible
  destinations for build inputs. Keep secrets out of fixtures and shared
  caches. Verify an offline cache hit and a refused network miss separately.
  A host grant permits a connection. It gives no assurance about the
  downloaded content. See [compile-time IO](../../../docs/internals/comptime.md).

## Archives and native code

- Treat `.ccoil` files as executable code. [The CLI contract](../../../src/cli.rs)
  applies host grants at compile time. Running an archive or embedding it
  does not reapply those flags. Establish provenance before loading it.
  For a restricted deployment, build reviewed source with the intended
  grants and isolate the process if the host requires runtime enforcement.
- Distinguish library lookup, permission and identity. A search path locates
  a library. For a custom library, scope `--allow-dload` to its stem and
  prefer a digest from a trusted source over blanket trust. Review
  `--allow-libc` separately. Native code runs with process privileges.
- At an FFI boundary, record the ABI, length units, buffer owner, lifetime,
  mutation rights and cleanup on failure. Check lengths before conversion
  and allocation. Verify missing grants and mismatched pins with local
  fixtures. See [compiler pipeline tests](../../../compiler/tests/pipeline.rs).

## Collections and resource use

- Coil uses a [process seed](../../../machine/src/hash_seed.rs) for string
  hashing, composite hashes and table placement. Keep `COIL_HASH_SEED`
  for reproducible tests and leave it unset in normal deployments.
  Distinguish an internal address table from a map holding application keys.
- For a custom `Hash`, require equal keys to hash equally and include the
  fields that distinguish keys. Table mixing cannot separate identical
  input hashes. Prefer derived hashing where it matches equality.
  Check insertion, lookup, growth and deletion with distinct keys sharing
  a hash. Distribution tests alone cannot establish HashDoS resistance.
  See [key indexing](../../../docs/internals/key-index.md).
- For application-controlled collections receiving external data, bound
  key count, key length and aggregate bytes before growing the collection.
  For runtime changes, check size arithmetic, nesting and allocation
  failure. Test just below, at and above a small configured limit.
  Compile-time step and heap budgets apply to evaluation during the build.
  Establish runtime limits separately.

## Ownership and concurrency

For changes to captures, shared values, native handles or task cancellation,
trace who owns each resource on success, error and cancellation. Check that
it stays live through the last use and is released exactly once. Pair a
permitted transfer with a compile-fail case for a disallowed transfer.
Consult [coil-concurrency](../coil-concurrency/SKILL.md) and the
[Send and Sync rules](../../../docs/internals/send-sync.md).

## Verify and report

Use [coil-testing](../coil-testing/SKILL.md) for focused regressions.
Choose the relevant existing check from the repository root, for example

```sh
cargo test -p compiler --test pipeline macro_generated_host_calls_still_need_their_capabilities
cargo test -p coil --test comptime_cache_cli a_network_read_is_granted_and_cached
cargo test -p machine clustered_hashes_spread_over_the_cells
```

Confirm the filter ran the intended test. Where execution differs by engine,
compare the MIR interpreter and native code with the same inputs and grants.
For archive changes, include a fresh compile and reload.

Report the expected rule, observed behavior, affected stage, evidence and
tests actually run. Separate a broken language guarantee from a deployment
choice or an application limit. State any remaining uncertainty. Check for
existing reports and the repository's disclosure policy before filing.
Keep sensitive details out of public issues.

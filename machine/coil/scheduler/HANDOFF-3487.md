# Scheduler pause and handoff for draft #3487

Work is paused on [feature/coil-stackful-scheduler](https://github.com/ardax-corp/coil-lang/pull/3487) while the strict compiler track addresses common string and vector ownership. Keep this opt-in Linux x86-64 glibc experiment on the feature branch. The draft is not ready to merge.

## Revisions and evidence

| Component | Commit |
| --- | --- |
| Scheduler checkpoint with unfinished shared captures | `c19cafb160ee7dcd81495c43620ad8206ffd5157` |
| Last scheduler revision with full local gates run | `f58f11b0a14d8c376422ad873defe8829dc2659e` |
| Strict compiler integration base from #3488 | `140aeefa9b358d5f3b2898b8ba2b0e3d292b2582` |
| Scheduler branch base | `245fa6741650c0fec43c56f7567c585c8811ee76` |
| coil-stdlib checkout | `859519b750b0a81ce538e3a88aac4e2e55cda7bd` |
| Spool hosted Range reference | `3b19c4041f6878cba18a96b9eea3d4ea518e594e` |

This handoff is the documentation-only commit immediately after the checkpoint. Use `git log -1 --format=%H -- machine/coil/scheduler/HANDOFF-3487.md` to locate it.

At **f58f11b**, all ten smoke apps passed strict execution and link checks with the runtime archive absent. The plain control excluded both scheduler and coil-rt. Hosted JIT and AOT each passed all twelve parity programs. All ten hosted task programs triggered the expected negative link checks. Strict passed nine controls including plain, channels, nested drain, sibling failure and ordered typed Range-shaped joins. Four rejection checks passed. The hosted scheduler and I/O suite passed 20 tests including the three unchanged TCP cases.

The private socket probes covered partial reads, EOF, close versus cancellation, descriptor reuse, EINTR and cleanup. Six loopback connects entered EINPROGRESS. Three succeeded, one was refused, one was cancelled and one timed out with readiness deliberately masked. The peer verified 131072 bytes under backpressure. Undrained sockets exercised write timeout and cancellation. The TCP probe passed 100 additional allocator perturbation runs. Immediate connect success was not observed.

At **c19cafb**, only the focused `scope_shared.coil.in` comparison completed on the final implementation. The hosted CLI and the patched strict package executable each printed `shared` and exited successfully. One sibling added 11 and parked, a second added 7, and the first rolled back its own 11 and retried with 13. An unjoined nested task added 2. A cancelled waiter never executed the following mutation. The creator saw 23 bytes and four attempts. **The expanded smoke, allocation, parity and rejection suites remain unverified at this checkpoint.** Do not apply the earlier suite counts to this revision.

## Pending original gates

| Source | Last observed strict blocker |
| --- | --- |
| `tests/scheduler_parity/task_park.coil` | `Show__int__show` block 0 returns a managed HeapRef |
| `tests/scheduler_parity/task_fail.coil` | The scope returns the full consuming join result including TaskError. Only limited projections are supported |
| `tests/scheduler_parity/no_task.coil` | Main block 0 rejects the call to outer with defer and println |
| `tests/tasks/sched_io_park_through_calls.coil` | Direct packaging stopped at “bind the send value before waiting”. Public Stream, managed byte results and defer parity remain open |

Use the original sources unchanged. A successful plain control does not clear no_task. Channel and stream close deliver an error to a live waiter. Cancellation exits through cleanup. Keep the independent generator ordering issue #3489 separate.

## Ownership and compiler boundary

The five patches in this directory and the two copied compiler inputs below are the integration seam. The compiler owns typed task entry, checked-HIR closure conversion, managed value representation and cleanup. The private context adapter exchanges paired cleanup heads and guarded stacks. Rebuild its 19-word header with the matching worker. Coil owns queueing, scope drain, timer arbitration and socket readiness. See [the switch and transport contracts](README.md) and [compiler-only reproducers](compiler-handoff/README.md).

The checkpoint narrows the earlier README exclusion of shared objects. In `typed_scopes.rs`, the checked plan recognizes local, nonescaping shared classes with positional integer fields and no methods or finalizers. It lowers construction and field operations to `share_words`, `init_word`, `load_word` and `store_word`. One creator-owned record lives through descendant drain. Child packets carry only a logical ID. Lookup checks ancestry and bounds. Failed publication acquires no child ownership. `worker::returned` releases the creator's records after its children finish. This is an experimental task-lifetime restriction. It does not cover arbitrary class aliases, nested managed fields or Spool's Meter and Bar.

The #3488 track owns the common string and vector layer. Coordinate its representation, retain and release operations, partially initialized payload rollback, root exchange and typed result cleanup before extending captures. The current text and vector snapshots cannot provide shared identity. Do not place borrowed stack pointers in packets or add a private Meter implementation.

## Replay after resumption

Run from the feature checkout with the pinned sibling coil-stdlib checkout, Rust toolchain, C compiler, GNU linker and binutils. Use a fresh detached worktree for the compiler. These commands leave the strict branch untouched.

```bash
set -euo pipefail
src="$PWD/machine/coil/scheduler"
stdlib="$PWD/../coil-stdlib/src"
tmp=$(mktemp -d)
strict="$tmp/compiler"
base=140aeefa9b358d5f3b2898b8ba2b0e3d292b2582
git cat-file -e "$base^{commit}" || git fetch origin "$base"
git worktree add --detach "$strict" "$base"
for patch in roots entry reactor scopes static-words
do
    git -C "$strict" apply "$src/strict-$patch.patch"
done
cp "$src/typed_scopes.rs" "$src/entry.coil.in" "$strict/compiler/src/"
(cd "$strict" && CARGO_TARGET_DIR="$tmp/target" cargo build --locked -p coil -p coil-rt)
bin="$tmp/target/debug"
"$src/smoke.sh" "$bin/coil"
"$src/scope_parity.sh" "$bin" --root "$stdlib" --json "$tmp/parity.json"
"$bin/coil" test --root "$stdlib" --allow-net tests/tasks/sched_*.coil \
    tests/host/io_park_policy.coil tests/memory/rc_io_wait_owners.coil
```

Inspect individual parity rows even if the harness exits zero. Strict uses the experimental scopes flag, runtime-free packaging and a missing COIL_RT_LIB. Hosted AOT uses the matching libcoil.a. The shared smoke wrapper expects 18 provider allocations and matching releases. Verify that expectation, repeat under allocator perturbation, and check rejection of escaping aliases, managed fields and finalizers. Exercise failed spawn and cancellation before first dispatch with a shared record. Review task-lifetime retention in long-running scopes before accepting this design.

After the ownership gates, rerun the original fixtures and coordinate the public [Stream and HTTP binding](README.md#public-stream-and-http-handoff). Preserve io::sync::write_all, coil-http pooling and BodyStream framing. Use Spool's pinned tests/fetch.coil for Range order, retries and part-file cleanup. Strict Spool still requires managed Meter identity, TaskError formatting, string scope results and cross-module lowering. No HTTP, TLS, Spool or shared compiler changes are part of this pause.

---
name: coil-concurrency
description: >-
  Write or diagnose Coil generators, scoped tasks, OS threads, channels,
  cancellation, closure captures, Send and Sync errors, and blocked joins.
---

# Choose a Coil execution model

| Need | Start with | Example |
|---|---|---|
| Caller pulls values on demand | `gen fn`, `yield`, `for x in` | `examples/for_in_coro.coil` |
| Overlap IO or timers on one OS thread | `task::{scope, Scope}`, `s.spawn`, `t.join()` | `tests/tasks/task_scope_joins.coil` |
| Offload a blocking operation from a task | `task::blocking` or `blocking_with` | `tests/tasks/task_blocking.coil` |
| Independent OS worker | `thread::{spawn, join}` | `examples/thread_join.coil` |

There is no `async fn`. For manual generator driving, match
`GeneratorStep::Yielded` and `GeneratorStep::Returned` from `resume h`. Resuming
after completion panics. See [generator details](../coil-language/SKILL.md#coroutines).

## Scoped tasks

```coil
use task::{scope, Scope};
use tests::assert;

test("join a child inside its scope") {
    let result = scope(fn (Scope s) {
        let child = s.spawn(fn () => 42);
        return child.join();
    });
    assert!((result?)? == 42);
}
```

`scope` waits for all its children. Here the outer Result belongs to the scope
and the inner one to the join. Keep both error paths. A task runs until it
suspends. Use `task::sleep` for timers or `yield_now` to let ready tasks run.
A busy loop can starve the child and its timeout. For cancellation and cleanup
see [tasks](../../../docs/internals/tasks.md) and `tests/tasks/task_timeout_shield.coil`.

Use `task::channel(capacity)` with `ch.send(v)`, `ch.recv()` and `ch.close()`.
A full queue suspends the sender. Start the consumer before waiting for a
producer that might fill the queue. For state shared within a scope see the
`shared class Log` in `tests/tasks/task_scope.coil`. A stored task closure
cannot keep a `use (mut log)` borrow of a local vector (E0149).

## Thread transfer

```coil
use thread::{spawn, join};
use tests::assert;

test("send a snapshot to a worker") {
    let delta = 35;
    let worker = spawn(fn (int n) use (delta) => n + delta, 7)?;
    delta = 0;
    assert!(join(worker)? == 42);
}
```

- `thread::channel()` gives `(tx, rx)` for `send(tx, v)` and `recv(rx)`.
  Trace who owns each endpoint, who closes it, and which wait can unblock
  the other side. Check `spawn`, `send`, `recv` and `join` errors individually.
  When the worker returns a Result, `join(t)?` still leaves the worker's Result.
- For E0119 inspect every argument, capture and return value recursively.
  `Send` governs transfer and `Sync` governs shared access. A mutable
  `shared class` cannot cross this boundary. Use messages or protect sendable
  state with a thread mutex. For read-only sharing see `thread::Shared`
  in `tests/tasks/thread_shared.coil`. See `tests/tasks/thread_channels_and_locks.coil`.
- On current main, a fixed-arity closure with sendable by-value captures can
  itself be a job passed to `send`, `try_send` or `spawn`. The checker needs
  evidence of the original captures. A borrowed capture, thread-local GC root,
  reassigned job or opaque function parameter can block transfer. A function
  signature alone cannot establish `Send`.
- Compare `tests/tasks/thread_closure_jobs.coil` with
  `tests/tasks/compile_fail/thread_send_borrowed_job.coil`. If the diagnostic
  allows only named functions, check the compiler revision before rewriting.
  See [function jobs](../../../docs/internals/send-sync.md#function-jobs).

Run the focused file with [coil-testing](../coil-testing/SKILL.md). Bound
hangs and assert values or completion instead of elapsed time.

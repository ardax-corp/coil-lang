# Signals

The `signal` module lets a program run a callback when the process gets a
signal (Unix) or a console control event (Windows). When the callback asks
the program to stop, every Coil thread unwinds from where it is and runs
its pending `defer`s before the process exits. This page describes the
runtime side. The user-facing API is in the coil-website reference.

## Delivery: `machine/src/signals.rs`

No Coil code runs in signal context.

| Piece | What it does |
|-------|--------------|
| Handler (Unix) | Async-signal-safe: bumps a per-signal counter, writes the signal number to a non-blocking, close-on-exec self-pipe. `SA_RESTART`. |
| Console handler (Windows) | `SetConsoleCtrlHandler`. Ctrl+C, Ctrl+Break, close and logoff/shutdown map to `SIGINT`, `SIGQUIT`, `SIGHUP` and `SIGTERM`. The OS already calls it on a thread of its own, so it sends the number straight to the signal thread. |
| Signal thread (`coil-signals`) | Started by the first `register`. Reads one number at a time and runs that signal's callbacks in registration order. |
| `register` / `unregister` | The first registration of a signal installs the handler. The last unregister puts back the action that was there before. |

Refused: `SIGKILL`, `SIGSTOP` and the fault signals the runtime needs
(`Forbidden`), and a signal whose current handler is neither the default,
`SIG_IGN` nor one of the runtime's own (`InUse`, for an embedding host's
handler). `io::tty`'s raw-mode restore and `SIGWINCH` handlers count as
the runtime's. While a registration owns `SIGWINCH`, the handler still
feeds `io::tty::resized()`.

## Embedding hosts

A process that embeds Coil (`machine::Embedded::start` / `load` call
`signals::set_hosted`) keeps its own signal handling:

- The runtime installs a handler only for a signal Coil code registered,
  and never over one the host installed (`InUse`).
- `coil_signal_forward(sig)` (`signals::forward`) marks a signal the host
  feeds itself: a registration for it installs no OS handler (on Windows
  the console handler passes it on), and one already installed gives it
  back. The host's handler then calls `coil_signal_deliver(sig)`
  (`signals::deliver`): async-signal-safe (a lock-free registered flag, the
  counter and the pipe write the runtime's own handler does), 1 when a Coil
  handler will run.
- A handler's stop unwinds the running Coil calls with their `defer`s, as
  in a program, but never ends the process: `request_stop` and the second
  signal skip `end`, and `finish_stop` only runs in `run_natively`. The call
  returns as a panicked one does (`coil_runtime_panicked`), and
  `coil_signal_stop_status()` (`signals::stop_status`) gives the status the
  handler asked for (its `Exit` code, or `128 + n` for `Default`), -1 when
  none did. Calls made after it are stopped as they start.

Test: `tests/package_cli.rs`, `a_host_forwards_its_signals_to_coil_handlers`.

## The `signal` module

`compiler/src/prelude/signal.coil` (embedded as module `signal`) wraps five
HostInvoke natives (archive 8.45, `signal_disposition` 8.46):

| Native | What it does |
|--------|--------------|
| `signal_on(sig, handler)` (250) | Registers `handler: fn(int) -> int` for signal number `sig`; returns a token or `common::SIGNAL_FAIL_*`. Arms the stop registry ([`crate::thread::arm_stop`]). |
| `signal_remove(token)` (251) | Unregisters. |
| `signal_stopping()` (252) | Whether a stop was requested. |
| `signal_number(kind)` (253) | This platform's number for the `Signal` variant at index `kind`, or -1. |
| `signal_disposition(sig, ignore)` (254) | `signal::ignore` / `reset`: drops every registration of `sig`, then sets `SIG_IGN` or `SIG_DFL` (Unix) or marks the console event swallowed or not (Windows). `InUse` over a handler the runtime does not own; `io::tty`'s raw-mode restore stays on `reset`; a forwarded signal keeps the host's disposition. |

`signal::on_each` registers one `on` per signal and removes them again when
one fails. `Signal::exit_code()` is `128 + number()`. `Child::signal` takes
a `Signal` (its `number()`; a signal the platform lacks is `InvalidInput`).

`signal::on` turns the user's `fn(Signal) -> Action` into the native's
`fn(int) -> int`: `Action::Continue` is `SIGNAL_ACTION_CONTINUE` (-1),
`Action::Default` `SIGNAL_ACTION_DEFAULT` (-2), `Action::Exit(code)` the
code (0 to 255).

The handler is a closure job ([`crate::thread::callback_from_value`]): its
captures and the statics are copied at registration, as `thread::spawn`
copies them, and each delivery runs a fresh job **on the signal thread
itself** ([`crate::reactor::Reactor::run_now`]), so a handler runs even
when every reactor worker is busy in the loop it is meant to stop. The
signal thread has an 8 MiB stack. A handler that panics counts as
`Default`.

## Stopping: unwinding every thread

A handler that returns `Exit` or `Default` records the stop
(`signals::request_stop`) and calls [`crate::thread::stop_calls`]:

1. **Running native code.** Once a program registered a handler, every
   native call a thread enters is listed with its stack-limit word
   ([`crate::thread::CallGuard`], `THREAD_CALLS`, `SharedCalls`). The stop
   poisons every listed word of every thread with `CANCELLED_STACK_LIMIT`,
   the word a cancelled speculative auto-par job sees (#2442), and a call
   entered after the stop is poisoned as it starts. The thread traps at its
   next function entry or polled loop header with `TRAP_STACK`, and its
   pads run the `defer`s as a panic's would. Every call is poisoned, not
   only the innermost, since a task scope or a join may catch the inner
   panic. A call already running on another thread when the first handler
   was registered is listed at that thread's next call.

2. **Loops with no calls.** Native code polls the stack limit at the
   headers of loops with no call in them only in speculative bodies
   (`compiler::native_mir::spin_headers`). A program whose MIR makes the
   `signal_on` host call has every body compiled that way
   (`handles_signals` in `coil-native`); other programs compile exactly as
   before.

3. **Waits.** Once a program has handlers, a wait that would sleep
   through a stop looks for it ([`crate::thread::stopping`]) and returns
   early: `clock::sleep_ms` waits on a condvar the stop notifies
   ([`crate::thread::sleep_unless_stopped`]); a blocking read of a
   terminal, pipe or socket polls its descriptor in 50 ms slices first
   ([`crate::thread::wait_readable_unless_stopped`], Unix); on Windows,
   which has no readiness poll for a console or an anonymous pipe, a
   blocking file read lists its thread while it reads and the stop cancels
   its synchronous IO (`CancelSynchronousIo`, again every 20 ms until the
   thread has left the read, since a cancel that comes before the read
   starts finds nothing; [`crate::thread::read_unless_stopped`]); socket and
   accept waits run in 50 ms slices (`io_wait_unless_stopped`); a
   channel `recv` looks at each 5 ms slice; `Child::wait` polls the child
   every 10 ms (the child goes on, and is reaped once released). A host
   call that returns while its call is poisoned unwinds at once
   (`host_invoke` in `machine/src/native.rs`), before its caller sees the
   early result. `stopping()` turns true only after every listed call is
   poisoned (`STOPPED`, after `STOPPING`), so no wait returns into a call
   the stop has not reached yet. Joins and locks need nothing of their
   own: the thread they wait for unwinds too and ends or releases.

4. **Tasks.** The first time a stopped program's scheduler waits for
   events (`task_wait_events`), it cancels every task and wakes every
   blocked one, children first and the root task last, so each unwinds
   from its wait and runs its `defer`s before the root leaves their scope.
   A scheduler that has handlers to serve waits in 50 ms slices.

5. **Reporting and exit.** The driver does not report a `TRAP_STACK` taken
   while stopping. After `main` has unwound and the threads it left have
   been joined, `run_natively` calls `signals::finish_stop`: stdout and
   stderr are flushed and the process exits with the code, or, for
   `Default`, the signal is re-raised with its default action (Windows:
   `STATUS_CONTROL_C_EXIT` for Ctrl+C and Ctrl+Break, 1 otherwise). A
   signal that arrives while the program unwinds ends the process at once
   the same way.

The MIR interpreter (`coil --mir`, `coil debug`) runs a program's Coil
calls as frames of one activation, so the stack check at its entry does not
see a stop that comes while it runs. It looks at the call's stack limit at
each frame start and each taken back-edge, where it also charges fuel
(`cancelled` in `coil-mir-interp/src/exec.rs`), and unwinds with
`TRAP_STACK` as native code does.

A handler's `use` captures are checked for `Send` as a `spawn` closure's
are (E0119): the typechecker treats a call to `signal::on` or
`signal::on_each` (by path or a `use` of it) as handing its handler
argument to another thread (`UseKind::SignalCapture`).

E0123 ("defer will never run", a `defer` before an endless loop) is not
reported in a program where any module names `signal::on` or
`signal::on_each`: a handler's stop unwinds the loop and runs the defer.
`Pipeline` scans every module's AST before checking
(`control_flow::registers_signal_handlers`, `Checker::program_signal_handlers`).

Foreign code (an `extern` call into C) is not interrupted. The stop lands
when the call returns to Coil.

Tests: `tests/signal_handlers_cli.rs` runs programs in a process of their
own (a stop ends the whole process, so no in-process harness can run one).

## Child processes

`process::release` (the `Child` finalizer) hands a child that is still
running to a reaper thread, which waits for it so it does not stay a zombie
(#3210).

`Child::terminate` and `Child::interrupt` send `SIGTERM` and `SIGINT`
through `process_signal`. On Windows that native knows 15 and 9 (end the
child, as `kill`) and 2 and 3 (`GenerateConsoleCtrlEvent` with Ctrl+Break,
which reaches only a child in a console process group of its own).

`Command` packs two more spawn flags (`machine/src/process.rs`): bit 7
starts the child in a process group of its own (`process_group(0)` on Unix,
`CREATE_NEW_PROCESS_GROUP` on Windows), so a terminal's Ctrl+C reaches only
the parent; bit 8 lists its pid for `stop_tied_children`, which asks every
listed child still running to end (`SIGTERM` / `TerminateProcess`) when
`run_natively` finishes, in `env::exit` and in `signals::end`. A parent
killed outright cannot do that. `PR_SET_PDEATHSIG` would cover it on Linux,
but it fires when the spawning *thread* ends, and Coil's reactor threads
come and go.

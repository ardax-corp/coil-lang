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

## Stopping: unwinding every thread

A callback that returns `Exit` or `Default` sets the process-wide stop
request. The stop reuses machinery that already exists for cancelling
speculative auto-par jobs (#2442) and for task cancellation:

1. **Running native code.** Each OS thread that runs Coil has one *call
   slot*, listed in a global registry the first time the thread enters a
   native call. The slot holds the stack-limit word of the thread's
   innermost native call ([`crate::thread::CallGuard`] sets it on entry
   and puts the previous one back on exit). The stop poisons each slot's
   word with `CANCELLED_STACK_LIMIT`. The thread then traps at its next
   function entry, or at the next loop header that polls the limit, with
   `TRAP_STACK`. Its pads, which run the `defer`s, unwind it as a panic
   would. Only the innermost call needs poisoning: the outer native calls
   see the inner panic when the host call returns, and unwind in turn. A
   call entered after the stop is poisoned on entry.

   The slot swap and the poison write cannot race with the end of a call:
   the poisoner swaps the slot to a busy marker, writes, and swaps the
   pointer back. A thread leaving its call waits while the slot is busy.
   Without a stop, entering and leaving a call costs two uncontended
   atomic swaps.

2. **Loops with no calls.** Native code polls the stack limit at loop
   headers only in speculative bodies (`spin_headers`). A program that
   registers a signal handler has every body compiled that way (the
   program plan's `stoppable` flag, set when any body makes the
   `signal_on` host call). Other programs compile exactly as before.

3. **The MIR interpreter** checks the stop request where it checks
   `gc_due`: at function entries and loop headers.

4. **Blocked threads.** Waits that sleep in the runtime (`clock::sleep_ms`,
   stream and socket waits, `thread` joins, channels and locks,
   `Child::wait`) wake when the stop is requested and return as panics from
   the host call. The native frame then unwinds.

5. **Tasks.** A scope's scheduler cancels every task it runs. Cancellation
   already unwinds a task at its suspension point and runs its `defer`s.
   `task::shield` sections finish first.

6. **Reporting and exit.** A trap during a stop is not reported as a stack
   overflow or a panic. When `main` has unwound and the threads it left
   have ended, the process exits with the requested code. For `Default`,
   the runtime restores the signal's previous action and re-raises it, so
   the parent sees the process killed by the signal. A second terminating
   signal during the unwind exits at once with `128 + n`.

Foreign code (an `extern` call into C) is not interrupted. The stop lands
when the call returns to Coil.

## Child processes

`process::release` (the `Child` finalizer) hands a child that is still
running to a reaper thread, which waits for it so it does not stay a zombie
(#3210).

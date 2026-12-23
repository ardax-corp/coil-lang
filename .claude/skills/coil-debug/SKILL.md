---
name: coil-debug
description: >-
  Troubleshoot coil programs with `coil debug` (GDB-style REPL / batch scripts):
  infinite loops, hangs, wrong values, panics, unexpected call stacks. Use when
  a `.coil` program loops forever, hangs, panics, prints wrong output, or when the
  user asks to debug, step, breakpoint, backtrace, or inspect program state.
---

# coil debug troubleshooting

## Reproduce first

Record the failing command, input, roots, grants, optimization level and
`coil targets --build-id`. Preserve the output and exit status. For a test
case, start with [coil-testing](../coil-testing/SKILL.md). Reduce it to a
standalone `main` before using the debugger. For missing helpers or modules
see [coil-project](../coil-project/SKILL.md).

`coil debug` compiles source in memory at `-O0` and interprets raw MIR.
It cannot reproduce every optimized or native failure. For a standalone
program, compare the original run with `coil -O0` and `coil --mir` using
the same arguments. If only optimized code fails, inspect the failing
level with `coil dissect` before drawing conclusions from stepping.

## Batch session

From coil-lang with the sibling stdlib layout, run

```bash
stdlib=../coil-stdlib/src
coil debug --root "$stdlib" examples/fib.coil --batch <<'CMDS'
break fib
run
bt
info locals
print n
quit
CMDS
```

Confirm a stop in `fib` and a value for `n`. Auto-par splits recursion even at `-O0`, so `bt` can show `__coil_par_fib` frames between the `fib` calls. Quoting the delimiter preserves
slot names like `$0`. Use `-x path/to/commands --batch` to replay a file.
A failed command leaves the rest of the script running but makes the final
status nonzero. A script ending in `quit` at a breakpoint only proves that
execution reached the stop. Rerun the original command to verify the fix.

## Command cheat sheet

| Need | Commands |
|------|----------|
| IDE debug session | `coil debug --dap` (DAP client launches adapter) |
| Stop in a function | `break fib` / `break fib if n == 3` / `b Foo::method` then `run` |
| Stop at a line | `break file.coil:12` or `break 12` (entry file) |
| See how you got here | `bt` |
| See source | `list` |
| See MIR | `disas` / `disas fib` |
| Inspect locals | `print n` / `print $0` / `info locals` |
| See the heap | `info memory` (strategy, live objects by kind and by what frees them, collections); `coil debug --memory gc` to debug under another strategy |
| Step | `stepi` (one MIR op), `step` (line into), `next` (over), `finish` |
| Resume | `continue` — clear recursive BPs first with `delete` if needed |
| Restart | `run` |
| Exit | `quit` |

Recursive functions re-hit function breakpoints on every call — `delete` before `continue` to run to completion.

## Interpret a stop

- **Hang** — bound the debugger process with an external timeout. Break
  before the suspected loop, inspect `bt`, `list` and `info locals`, then
  repeat `stepi` and `info registers`. Track the loop condition or recursion
  depth across iterations. A repeated line alone proves little. If execution
  waits on a channel or join, trace the producer and consumer with
  [coil-concurrency](../coil-concurrency/SKILL.md).
- **Wrong value** — stop just before the write, compare named locals before
  and after `next`, and inspect `disas` if several operations share a line.
  Check copy-on-write versus a `mut` borrow and any dropped Result.
- **Panic** — keep the original stderr and first application frame. Break
  before that location and collect `bt`, `list` and operands while the frame
  is live. Check for an `Err` escaping `main` as well as explicit panics.
- **Missing breakpoint** — use `coil dissect --root "$stdlib" examples/fib.coil --fn fib --hir`
  with the real file and name to find the qualified symbol. Prefer a function
  breakpoint when the line lacks a code location. For generated source try
  `--expand`. For native-only failures keep a focused reproducer and follow
  [coil-contributor](../coil-contributor/SKILL.md).

## Related docs

- [docs/internals/debugger.md](../../../docs/internals/debugger.md)
- [docs/internals/dissect.md](../../../docs/internals/dissect.md)
- [docs/internals/debug-info.md](../../../docs/internals/debug-info.md)

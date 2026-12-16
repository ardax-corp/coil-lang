# The `format` renderer, in Coil

`format` renders in Coil: the embedded module `fmt_render`
([`compiler/src/prelude/fmt_render.coil`](../../compiler/src/prelude/fmt_render.coil))
walks the format string and renders each argument. Every program depends on
it, as on `core` (`pipeline::enqueue_core`), so it compiles into the program
and a packaged binary needs no stdlib to run it. A program that formats
nothing drops its bodies with the other dead ones.

## Lowering

Planning (`emit_hir_mir::hir_mir_format_coil`) gives a `format` site, and a
tuple's or record's `%v` text (`HirShow::Product`), a `HirFormatCoil`: the
renderer's entries and how the format string splits. Direct MIR
(`from_hir::format_coil`) then emits plain calls:

| Step | Call |
|------|------|
| no argument | `literal(fmt)`: `fmt` with `%%` as `%` (`fmt` itself when it has none), as the runtime's `FORMAT` of no argument |
| start | `out = begin(fmt)`, a `Vec<byte>` |
| each argument, in order | `at = int_arg / bool_arg / float_arg / str_arg(fmt, at, out, word)` by the word's MIR type; each walks `fmt` from `at` to its next specifier and renders the word by that letter |
| end | `finish(fmt, at, out)`: the rest of the walk, then the text (`from_bytes`) |

A format string that starts with `%s` renders its rest, and the head
appends the result through `FORMAT "%s%s"`, as the runtime's renderer
appended to the head (in place when the head's bytes end its buffer, so a
`s = format("%s…", s, …)` loop stays linear). A format of only `%s`
(string `+`, `join`) stays `FORMAT`, which appends. Any other `FORMAT` is
refused at lowering ("format renderer"): new code never renders in the
runtime.

What each letter writes is the runtime renderer's (`machine/src/format.rs`):
`%i` decimal, `%u` the 64 bits unsigned, `%x` / `%b` lowercase hex / binary
of the bits, `%p` the target pointer bits in hex padded to at least 8 digits, `%z` `true` for a nonzero word, `%f` the
runtime's float text (`float.show()`, `STRINGIFY`), `%s` the string, `%%` a
`%`; an unknown `%X` and a trailing `%` stay text. A specifier past the
last argument renders the zero word. Integers render without negating, so
`int`'s least value has digits too.

## Older archives

The MIR `Format` op and the runtime's renderer are unchanged, so an archive
compiled before the move runs as it did; no archive version changes. The
runtime renders only for those archives and appends strings for new ones.

## Cost

Measured 2026-12-16 on x86_64 Linux, AOT (`coil package`), against `main`
at e9489a3. A 5-argument line (`"id=%i hex=%x flag=%z name=%s val=%u %%\n"`)
costs about 11,000 instructions in Coil against 2,100 in the runtime.
Most of it is `Vec<byte>` `push` (roughly 30 to 80 instructions a byte),
the `Vec` allocation and call overhead, not the walk.

| Workload (2M lines, `examples`-style loop) | Runtime | Coil | Peak RSS (both) |
|---|---|---|---|
| mixed specifiers | 280 ms | 1,750 ms | 13.6 MiB |
| log lines (`[%s] req %i took %ims (%i%%) bin=%b`) | 309 ms | 1,737 ms | 13.6 MiB |
| growing text, `format("%s%i,", acc, i)` x 1M | 88 ms | 275 ms | 13.6 MiB |

Speeding up `Vec<byte>` push and `Vec` allocation in native code is what
closes the gap.

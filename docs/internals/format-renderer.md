# The `format` renderer, in Coil

`format` renders in Coil: the embedded module `string::formatting`
([`compiler/src/prelude/string/formatting.coil`](../../compiler/src/prelude/string/formatting.coil))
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
| no argument | `literal(fmt)`: `fmt` with `%%` as `%` (`fmt` itself when it has none) |
| start | `out = begin(fmt)`, a `Vec<byte>` |
| each argument, in order | `at = int_arg / bool_arg / float_arg / str_arg(fmt, at, out, word)` by the word's MIR type; each walks `fmt` from `at` to its next specifier and renders the word by that letter |
| end | `finish(fmt, at, out)`: the rest of the walk, then the text (`from_bytes`) |

A format string that starts with `%s` renders its rest, and the head takes
the result as string `+` does. A format of only `%s` concatenates its
strings.

## String `+`

`string` has `Add` (a builtin instance, `Add__string__add`), so a `T: Add`
body takes strings too. `a + b` on strings, the `%s` head and a format of
only `%s` lower to host native `string_concat` (archive 8.60, a chain left
to right). It appends `b` in place when `a` ends at its shared buffer's tail
(`StrData::concat`), so `s = s + x` and `s = format("%s…", s, …)` loops stay
linear. The bytes stay in the runtime's string storage until strings
themselves move into Coil; the runtime has no `FORMAT` renderer and MIR no
`Format` instruction.

What each letter writes is what the runtime's renderer wrote before the move:
`%i` decimal, `%u` the 64 bits unsigned, `%x` / `%b` lowercase hex / binary
of the bits, `%p` hex padded to 8, `%z` `true` for a nonzero word, `%f` the
runtime's float text (`float.show()`, `STRINGIFY`), `%s` the string, `%%` a
`%`; an unknown `%X` and a trailing `%` stay text. A specifier past the
last argument renders the zero word. Integers render without negating, so
`int`'s least value has digits too.

## Older archives

The public function remains `string::format`. Archives that call the
renderer under its earlier name `fmt_render` carry the bodies and direct
call targets together. No runtime hook looks up the renderer by name.

The MIR `Format` instruction is gone (MIR section format 32, archive 8.60,
[archive-history.md](archive-history.md)): a reader refuses an older section,
so an archive compiled before is recompiled.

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

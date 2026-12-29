# syntax

Coil's parser, written in Coil. It depends on nothing, needs no grants and
never fails: whatever the source, it returns a tree and a list of errors.

```coil
use syntax::diagnostic::render;
use syntax::parser::parse;

let parsed = parse(source);
print(render(parsed.diagnostics, source, "main.coil", 0))?;
for item in parsed.tree.items { … }
```

| Module | Holds |
|--------|-------|
| `syntax::parser` | `parse`, `parse_at` (text inside a larger one), `parse_expr`, `parse_type`, `parse_stmts` |
| `syntax::ast` | the tree |
| `syntax::walk` | `children` of any node, without a `match` over every kind |
| `syntax::diagnostic` | `Diagnostic`, `render`, `LineMap`; for the checker too |
| `syntax::text` | what string and byte literals stand for |
| `syntax::token`, `syntax::lexer` | tokens and comments |
| `syntax::dump` | a tree as text, for tests |

## The tree

- Expressions, patterns, types, statements, blocks, declarations, parameters,
  fields and cases have an `id`. Ids are dense from `first_id` up to
  `Parsed.next_id`, so a table can hold facts about nodes; pass the last
  file's `next_id` on to keep them unique over a program.
- `start..end` are byte offsets of the node's own text, without space or
  comments around it. A child lies inside its parent.
- The tree keeps what a formatter needs: parentheses (`Group`), the spelling
  of function types, attributes, docs. Comments are in `Parsed.comments`, all
  tokens in `Parsed.tokens`, both in the order of the source. Token `i` is
  `kinds[i]`, from `start(i)` up to `end(i)`.
- Literals keep their text where the value loses some (`Str`, `Float`).
- Text that could not be read is an `Error` node, reported in `diagnostics`.

## What it reads

The language of the Rust parser, and four forms that one rejects. The checker
does not know them yet:

- guards: `Some(n) if n > 1 => …`
- alternatives: `A(_) | B => …`, also inside a payload
- tuples: `match (a, b) { (A, B) => …, default => … }`
- bytes: `'a'`, `'\n'`, `'\xff'`, a `byte`; also as patterns

No word is reserved, as in the Rust parser: `match` is a keyword where a
`match` can stand and a value follows, and a name elsewhere.

## Errors

A mistake is reported once and the parser goes on after it, so one run finds
the mistakes of the whole file (the Rust parser stops at the first). How:

- A missing `;`, `,` or `{`, or a parameter written `name: Type`, is reported
  and read as if it were right.
- After anything else `Parser.failed` is set, nothing more is reported, and
  the nearest list (statements, fields, arms, declarations) goes on at its next
  element.
- A missing `}` is looked for by indentation. A declaration in the first
  column ends every open block.

## Working on it

From this directory, with `coil-stdlib` beside `coil-lang`:

```sh
coil test tests --root src --root ../../../coil-stdlib/src
tools/compare.py --mutate 5000 ../..        # against the Rust parser
coil --allow-read --allow-env --root src --root ../../../coil-stdlib/src tools/check.coil -- FILE
tools/bench.py ../../../wire ../../../spool # how fast it reads whole projects
```

`tools/check_tree.coil` checks the promises about ids and ranges above on a
list of files. `tools/bench.py --instructions` counts instructions too;
`--keep PATH` and `--binary OLD --binary NEW` compare two versions.

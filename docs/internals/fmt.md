# Formatter (`coil fmt`)

`coil fmt` re-execs the sibling `coil-fmt` helper (git-style). That helper parses
`.coil` sources and pretty-prints from the AST (hardcoded 4-space indent).

```bash
cargo build   # coil + coil-fmt (+ other helpers)
coil fmt path/to/file.coil
coil fmt src/
coil fmt --check .
coil fmt --fix src/          # idiomatic rewrites too
# or invoke the helper directly:
coil-fmt --check examples/fib.coil
```

CI runs `coil-fmt --check` over `examples` and `tests`. Walking a
directory skips `compile_fail/` subdirectories: they hold deliberately broken
programs (a `compile_fail` file named on the command line is still checked).

## Behavior

| Mode | Effect |
|------|--------|
| default | Rewrite files in place |
| `--check` | Report paths that would change; exit `1` if any; no writes |
| `--fix` | Rewrite longhand code first (below), then format |
| `--fix --check` | List each rewrite as `file:line:col: advice (rule)`; exit `1` if any; no writes |

Directories are walked recursively for `*.coil`. Non-`.coil` files given explicitly are rejected.

## Line wrapping

Soft wraps kick in when a construct would exceed **100** columns:

| Construct | Break style |
|-----------|-------------|
| `&&` / `\|\|` / `??` chains | Operator stays at end of the previous line; continuation hangs under the first operand |
| `.` / `?.` member and method chains | Each `.name` / `.name(args)` on its own line at +1 indent |
| Call args, tuples, arrays/lists, dicts, type args, params | One item per line at +1 indent; **trailing comma** after every item (including the last) |

Short forms stay on one line (except 1-tuples, which always keep `(x,)`).

`Owner::m` and `Owner::m()` are different nodes (a static method's value and its call, #2746), so each prints as written; so do `Option::None` and `Option::None()`.

A broken list made only of short literals (numbers, `true`/`false`, strings of
up to 8 characters) fills each line up to the width instead of one item per
line, still with a trailing comma.

Class and enum bodies are always multiline when non-empty and use trailing commas after each field/variant. Match arms are one per line with a trailing comma after every arm, including the last.

Record payloads keep one space before `{` and one inside each brace
(`Shape::Circle { r: 1 }`, `{ a: 1, b: 2 }`); tuple payloads attach `(` to the
name (`Shape::Pair(a, b)`). A constructor pattern (`match` arm, `if let`,
`while let`) stays on one line only while it fits and every payload in it is
short: at most four shorthand fields or tuple elements, at most three fields
once any field binds a sub-pattern (`r: _`). Past that, or when a comment
sits inside it, each field or element goes on its own line at +1 indent with a
trailing comma, so wide patterns read well in a narrow split. Comments stay
with their element (a `// c` after `a,` trails `a`; `/* c */ b` leads `b`):

```hy
Shape::Big {
    a,
    b,
    c,
    d,
    e,
} => 1,
```

## Normalization

- A statement-position `match` loses its trailing `;` (it ends at `}` like `if`).
- Redundant parentheses are removed: around a whole initializer, return value,
  argument, element or `if` / `while` / `match` head (`let w = ((1 + 2));` →
  `let w = 1 + 2;`, `if (a > 1)` → `if a > 1`), and around atoms anywhere
  (`(y).z` → `y.z`). Parens that change precedence (`(1 + 2) * 3`), tuples, and
  `(1).f()` (which would read as a float) are kept. A `{` record head keeps its
  parens so it does not read as the body.
- An empty block is `{}`.

Adjacent `use` statements are kept together; a blank line or a comment the
author put between two `use`s starts a new group and is kept.
Imports with the same namespace are grouped, such as
`use io::{stdout, open};`. Brace-group forms (`use io::{stdout, open};`) round-trip
through the same grouping. Different nested namespaces are grouped only when each
import has more than three path segments.

## Rewrites

`--fix` applies the rules of `parser/src/idiom.rs`, until none fires, and then
formats. Plain `coil fmt` only lays code out.

| Rule | From | To |
|------|------|----|
| `compound_assign` | `x = x + 1;` | `x += 1;` |
| `coalesce` | `match o { Some(v) => v, None => d }` | `o ?? d`; for a `Result` with a literal `d`, `r.unwrap_or(d)` |
| `question_mark` | `match r { Ok(v) => v, Err(e) => raise e }` | `r?` |
| `if_let` | a `match` whose second arm is `{}` | `if let P = e { … }` |
| `while_let` | `while true { match e { P => { … }, _ => break } }` | `while let P = e { … }` |
| `needless_bool` | `if c { return true; } else { return false; }` | `return c;` |
| `bool_comparison` | `if c == true` | `if c` |
| `negated_equality` | `!(a == b)` | `a != b` |
| `collapsible_if` | `if a { if b { … } }` | `if a && b { … }` |
| `collapsible_else_if` | `else { if … }` | `else if …` |
| `let_return` | `let x = e; return x;` | `return e;` |
| `range_loop` | a counting `while` | `for i in a..b { … }` |
| `iter_loop` | `for i in 0..xs.len()` that only reads `xs[i]` | `for x in xs` |

A rule sees the syntax tree only, so it fires where that alone shows the
program does the same: an operand with a call is not evaluated more or less
often, a loop's bound is not written in its body, a name does not go out of
scope that is read later. A rewrite that would drop a comment is not made.
When a temporary's `drop` runs is not part of that: a `for` over eight or
fewer literal rounds is unrolled and may hold its last one longer (#3734).

No rule may cost run time. Where the short form compiled to more than the
long one, the compiler was changed (`??` lowers as the written `match`, a
range's counter is known not to be negative as a `while`'s is) or the rule
leaves the code alone (`unwrap_or` with a fallback that does work, `i <= n`,
whose `..=n` has to look out for the largest `int`). Check a
new rule the same way: rewrite `examples/perf`, package both versions with
`--fold-calls off` and compare instruction counts.

`#[allow(rewrites)]` on a block or on a function, method, class or enum
keeps the code in it as written, and `#[allow(range_loop, coalesce)]` keeps
it from those rules. The same attribute silences warnings
(`compiler/src/allow.rs`): `#[allow(E0141)]`, or `#[allow(warnings)]` for all.

```coil
fn wait(Vec<int> xs) -> int {
    let n = 0;
    #[allow(rewrites)]
    {
        n = n + xs[0];
    }
    return n;
}
```

## Comments and docs

- `//` and `/* */` comments are parser **trivia** (`trivia()` in
  `parser/src/lib.rs`): they may sit between any two tokens and never reach
  the AST. The formatter reads them from `parser::comments::collect` and
  reattaches them by byte position: a comment on its own line leads the next
  item (at that item's indent), a comment after code on the same line trails
  it (`let x = 1; // why`, `fn f() { // why`, `}, // arm`). A comment inside an
  otherwise flat list / record forces the multi-line layout. A comment in the
  middle of an expression moves to the next line boundary; none is ever dropped.
- Blank lines: a single blank line between statements, fields, arms or list
  items is kept (runs collapse to one); none is added at the start or end of
  a body. Top level: one blank line between items, except that a comment
  directly above an item stays attached and a header comment block stays one
  block.
- Safety net: `format_source` re-parses its output and recounts comments. If
  either check fails it returns a `coil fmt bug` error and the file is left
  unchanged.
- `///` doc comments attach to the following declaration (`fn`, `class`, `field`, `trait`, `enum`, `macro`, `derive`, …) as `docs: Vec<&str>`. Read them later via [`parser::item_docs`](../../parser/src/ast.rs). `////` is an ordinary line comment, not a doc.
- `///` lines immediately inside a function parameter list attach to that
  parameter; documented parameter lists are formatted one item per line with
  trailing commas.
- Orphan `///` (not immediately before a documentable item) is a **parse error**.
- Attributes may follow docs: `/// …` then `#[…]` then the keyword.

## Limitations

- Style is fixed (4 spaces, 100 columns); there is no config file by design.
- Parse errors abort that file (pretty diagnostics via the reporting crate); other files in a multi-path run still process.

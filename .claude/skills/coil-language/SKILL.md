---
name: coil-language
description: >-
  Write, edit or explain .coil source and resolve syntax and type errors.
  Covers inference, value semantics, mut borrows, classes, traits, match,
  Result, generators, macros and imports.
---

# Write Coil programs

1. Read the nearest working `.coil` caller and its imports. Look up unfamiliar
   constructs with `coil doc show --no-pager mut` or `coil doc show --no-pager Vec::push`.
   In this checkout, `compiler/src/builtin_docs/keywords.md` has runnable
   examples. Check `tests/<domain>/compile_fail/` for rejected forms.
2. Keep the existing project runner and roots. See [coil-project](../coil-project/SKILL.md)
   for setup, missing modules, grants and archive builds. With a sibling
   stdlib, run `coil --root ../coil-stdlib/src examples/fib.coil` (2178309).
3. Verify the smallest changed behavior with [coil-testing](../coil-testing/SKILL.md)
   and `coil fmt --fix --check path/to/file.coil` (`--fix` also rewrites
   longhand code into idiomatic Coil; plain `coil fmt` only lays it out). Use [coil-debug](../coil-debug/SKILL.md)
   for runtime failures and [coil-concurrency](../coil-concurrency/SKILL.md)
   for tasks, threads and Send errors.

For untrusted input, custom hashing, compile-time IO or native libraries, see [coil-security](../coil-security/SKILL.md).

## File shape

Every runnable program needs `fn main()` **unless** the file only has `test("…")` cases (harness injects virtual `main` for `coil test`; do not mix `main` and `test()` in one file).

Implicit imports (no `use` needed): prelude (`prelude`, `prelude::ops`, `prelude::math`) — injected by the compiler, not written in source. `prelude::math` holds only the linear-algebra helpers (`dot`, `cross`, `matmul`, `matrix`, `intersect`, `diff`). Float functions (`sin` … `tanh`, `sqrt`, `floor`, `ceil`, `exp`, `ln`, `atan2`, …) are [coil-stdlib `math`](https://github.com/ardax-corp/coil-stdlib/blob/main/docs/modules.md), userland Coil: write `use math::{sin, sqrt};` (a bare `sin(x)` is E0101). Powers and float remainder are `**` and `%`. Named `PI` / `E` / `TAU` are coil-stdlib `num` (`const`), not natives.

Imports are private to the file: `use b::x` works only if `b` declares `x` or re-exports it with `pub use a::{x};` (top level only; a plain `use` in `b` is E0100 for importers). Qualified paths follow re-exports too: after `mod b;`, `b::x` names the item `b` re-exports (calls, `new b::C()`, types, `b::E::V` constructors and patterns).

Explicit `use` for: `io`, `string`, `ffi`, `thread`, `task`, `env`, `process`, `gc`, `clock` (`wall_nanos` / `mono_nanos` / `sleep_ms`), `entropy` (`bytes(n)`, OS CSPRNG). Time calendar/format: [coil-time](https://github.com/ardax-corp/coil-time). Regex: [coil-regex](https://github.com/ardax-corp/coil-regex). TLS: [coil-tls](https://github.com/ardax-corp/coil-tls). Crypto: [coil-crypto](https://github.com/ardax-corp/coil-crypto).

```coil
use io::sync::println;
use string::format;

fn main() {
    println(format("%i", 42))?;
}
```

There is **no `print` statement**: `io::sync::println` / `print` (no newline) write a string and return a `Result` (`let _ =` or `?`). `write_all(stream, bytes)` is for other streams and raw bytes.

## Bindings and mutation

`let` permits reassignment. `const` prevents rebinding. Use `readonly` to
restrict writes through a value. Ordinary class instances and vectors have
copy-on-write value semantics. A local `mut` borrow reaches the original.
`shared class` opts into shared identity. See `examples/readonly_seal.coil`.

```coil
use tests::assert;

test("copy versus borrow") {
    let a: Vec<int> = [1];
    let b = a;
    b[0] = 2;
    assert!(a[0] == 1);
    let c = mut a;
    c[0] = 3;
    assert!(a[0] == 3);
}
```

The write to `b` copies it. Nothing uses `b` afterwards, so the write is lost
and warns `E0141`; a copy that is used is not reported. `#[allow(E0141)]` on a
block or function silences it. Use `for mut item in items` to update the objects of a `Vec` in
place (`mut` over `int` or another copied value is `E0150`: assign back with
`items[i] = …`). A lambda names its
captures explicitly (`fn (int n) use (k) => n + k`). Use `use (mut xs)`
only when the borrow can stay local. Escaping borrows can trigger E0149.

## Syntax essentials

| Topic | Rule |
|-------|------|
| Functions | `fn name(T arg) -> R { … }`. Generic parameters follow the name (`fn id<T>(T x) -> T`). |
| Bindings | `let x: T = e;`, `let (a, b) = pair;`, `let { x } = record;` |
| Control | `if`/`else`, `if let P = e`, `while`, `while let P = e`, `for x in` / `for (k, v) in`, `break`/`continue` |
| Types | Primitives `int` `float` `float32` `string` `bool` `byte`; fixed arrays `[T; N]`, growable `Vec<T>` (a bare `[T]` type is an error); tuples; records `{x: 1, y: 2}` (structural, fixed fields, not iterable) |
| Enums | `enum E { A, B(int) }`. Prefer `E::B(x)`. Bare `Some`, `None`, `Ok`, `Err` require unambiguous resolution. For scalar-backed enums and pattern forms see [reference.md](reference.md). |
| Match | `match opt { Option::Some(n) => n, Option::None => 0 }`. Use `default` to discard the remaining cases or an identifier to bind the value. Use `_` only inside a pattern (`Result::Err(_)`). |
| Errors | `raise e` returns `Result::Err(e)`. Propagate with `?` or handle with `match`. An `Err` escaping `main` prints a panic and exits nonzero (see `tests/main_result_err_cli.rs`). A child task panic fails its task and scope. |
| Classes | `class C { pub x: int, y: int }` (fields are `name: Type`, private unless `pub`, `E0128`), `impl C { … }`, `new C(1, 2)` (fields in order). Prefer methods for type-tied ops; methods have implicit `self` and need `pub` for outside calls; `pub static fn make() -> C` is called as `C::make()`. An inherent `fn drop()` runs once, when the last reference goes (scope end) |
| Traits | `trait Area<T> { fn area(T x) -> int; }`, `impl Area for Sq { … }`. Call a trait method as `x.area()` or `Area::area(x)` (both lower to the same call; the qualified form picks between traits sharing a name). A bare `area(x)` is not a trait call (`E0153`). A static trait method is declared `static fn make() -> T {}` and implemented as `pub static fn make()`; call it `Sq::make()`, `T::make()` or `Make::make()` (the expected type picks the instance) |
| Modules | `use path::{a, b};`, `mod foo;` (load without binding) |
| FFI | `extern "lib" { fn …; }` (custom library stem, see coil-project for grants; `ffi::types::{Bytes, ConstBytes}` for buffers); load at run time with the coil-ffi package (`use coil_ffi::{Library}`) |
| Attributes | `#[derive(Show, Eq, Ord, Hash, Default, Send, Sensitive)]` (composes with `#[repr(int)]` on scalar enums), user derives and attribute macros (below); tests are `test("desc") { … }` only |
| Macros | `derive Name(TypeDecl t) -> Code attrs(helper) { … }`, `attr name(FnDecl f, int by) -> Code { … }` and `macro name(Expr a, Vec<Expr> rest) -> Code { … }` (used as `name!(…)` in expression, statement or item position) run at compile time; build output with `quote items\|expr\|stmts\|type { … ${x} … $(xs),* }` (`use macro::{TypeDecl, Expr, Code, lit, raw, ident}`). Import with `use`; a module cannot use its own macros. IO needs separate [compile-time grants](../../../docs/internals/macros.md#compile-time-io). Use `coil dissect --expand` to inspect output. |
| Type query | `typeof expr` → compile-time FQN string (not evaluated at runtime); unary prefix, so `typeof x == "int"` compares the name |
| Compile time | `comptime f(32)` evaluates a call while compiling (calls with constant arguments fold on their own within a budget; `E0138` notes one that ran too long). `comptime if target::os() == "windows" { … } else { … }` compiles one branch. `static let log: string = "";` is a module-level mutable |
| Integers | `int` is 64-bit and overflow panics; floats are IEEE. For wrapping, checked or saturating arithmetic use coil-stdlib `arith` (`use arith::{Wrapping};` then `x.wrapping_add(1)`) |

Named call-site args: positional prefix then `f(name: v)`. Rest: trailing `T... xs`. Spread: `f(...pack)`.

Ranges `a..b` / `a..=b` are **lazy** `Range<T: Ord>` / `RangeInclusive<T: Ord>`.
`for` and `.to_vec()` step `int`/`byte`/`float` only; other `Ord` is a type error.

Full grammar: [syntax](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/language/syntax.md) (`/docs/language/syntax`).

## Virtual modules (explicit `use`)

`use path::*` is banned (`E0124`) — list names explicitly for virtual and
userland modules. Prelude is auto-injected.

| Module | Typical import | Notes |
|--------|----------------|-------|
| `io` | `use io::{stdout, open, read, write};` | `Stream`, `Vec<byte>` buffers, files, TCP/UDP; non-blocking L0 |
| `io::tty` | `use io::tty::{is_tty, size, enter_raw, leave_raw, read_timeout};` | terminal on a `Stream`: isatty, `(cols, rows)`, raw mode (restored at exit), timed read, `resized()`; no flag |
| `string` | `use string::{format, to_bytes, from_bytes};` | Formatting / UTF-8 bytes |
| `ffi` | `use ffi::types::{Bytes, ConstBytes};` | Buffer params of `extern` blocks; `ffi::{Error, ErrorKind}` |
| `task` | `use task::{scope, Scope};` | Scoped tasks on one OS thread |
| `thread` | `use thread::{spawn, join, channel, send, recv};` | OS threads, channels, mutex |
| `env` | `use env::{args, var, set_var, exit};` | process environment |
| `process` | `use process::{Command, Stdio, exec};` | run programs (no shell): `Command` setters, `spawn` / `status` / `output`, child pipes are `Stream`s; needs `--allow-exec` |
| `clock` | `use clock::{wall_nanos, mono_nanos, sleep_ms};` | Wall time, monotonic time and thread sleep |
| `entropy` | `use entropy::{bytes};` | `bytes(n) -> Vec<byte>` from the OS CSPRNG, no grant |
| `key_index` | `use key_index::{table, probe, insert, find, eq_mode};` | insertion-ordered hash index over `Vec<int>`s for any `Hash + Eq` key; usually through stdlib `collections::index::KeyIndex` / `HashMap` ([key-index.md](../../../docs/internals/key-index.md)) |
| `time` | `use time::{…}` via [coil-time](https://github.com/ardax-corp/coil-time) | pure Coil calendar/format package; not a virtual module |
| `gc` | `use gc::{root, weak, collect};` | `Root` keeps a value alive. `Weak` permits the value to be freed. `collect()` runs the cycle collector |
| `signal` | `use signal::{Signal, Action};` | `signal::on(Signal::Interrupt, handler)` runs a handler on Ctrl+C / `SIGTERM`; `defer`s run on stop ([signals.md](../../../docs/internals/signals.md)) |
| `target` | `use target;` | facts of the build target fixed while compiling: `target::os()`, `arch()`, `defined("NAME")` / `value("NAME")` for `--define`; use in `comptime if` |
| `mem::raw` | `use mem::raw::{load64, store64};` | loads, stores, `cas64`, `fetch_add64`, `copy` on an `int` address; needs `--allow-memory` (not in `-A`). Memory strategies, regions, `#[no_alloc]`: [reference.md](reference.md#attributes) |

`byte` is 0..=255; integer literals coerce under `byte` / `Vec<byte>` / `[byte; N]` expectations.

## Coroutines

`gen fn` returns a suspended handle. In `coroutine<Y, S, R>` the types
are yield, sent reply and final return. Omitted trailing types default to
`unit`. `for x in h` visits yields only. For a two-way protocol see
`examples/generator_steps.coil` and `tests/tasks/generator_send.coil`.

- `resume h` produces `GeneratorStep::Yielded(y)` or `GeneratorStep::Returned(r)`.
  A bare return or fall-through gives `Returned(())`. Match both variants
  unless the protocol guarantees one (`.expect_yield()`, `.expect_return()`).
- Inside the generator, `let reply = yield value;` binds an `Option<S>`.
  `resume h with v` supplies `Some(v)` and a plain resume supplies `None`.
- Check `done(h)` before another resume. Resuming a completed handle panics.

## Collections and fallible calls

- Use `let xs: Vec<int> = Vec::new();` then `xs.push(42);`.
  `xs.pop()` returns `Option<int>`. A fixed `[int; 3]` cannot grow.
  Use `xs.len()` and check bounds before indexing. Out-of-bounds access panics.
- Look in `compiler/src/prelude/core.coil` for `Option` and `Result` methods.
  Use `map` to transform a success, `and_then` for a fallible next step and
  `map_err` to align error types before `?`. Use `unwrap_or` only when a
  fallback is meaningful. See [error handling](reference.md#error-handling-patterns).

## Tests

Use `test("description") { … }` and `use tests::assert;` as above.
A failed `assert!` returns an error. Propagate helper failures with `?`.
For harness headers, negative tests and engine comparisons see
[coil-testing](../coil-testing/SKILL.md).

## Learn by example

| Topic | File |
|-------|------|
| Fibonacci smoke | `examples/fib.coil` |
| Option/Result | `examples/option.coil`, `examples/result.coil` |
| Modules | `examples/modules.coil` |
| Coroutines | `examples/coro.coil` |
| FFI | `examples/ffi_extern.coil` (extern block), `examples/ffi_sum.coil`, `examples/ffi_callback.coil` |
| `fn drop()` | `examples/finalizer.coil` |
| Full catalog | [examples](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/manual/examples.md) (`/docs/manual/examples`) |

Tutorial path: [getting-started](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/manual/getting-started.md) (`/docs/manual/getting-started`) → chapters 01–11.

## Additional resources

- Syntax cheat sheet + patterns: [reference.md](reference.md)
- API lookup: [API reference](https://github.com/ardax-corp/coil-website/tree/main/src/content/reference) (`/docs/reference`); language pages: [language](https://github.com/ardax-corp/coil-website/tree/main/src/content/docs/language) (`/docs/language/…`)
- Userland stdlib: [coil-stdlib docs](https://github.com/ardax-corp/coil-stdlib/blob/main/docs/README.md)
- Internals (contributors): **coil-contributor** skill

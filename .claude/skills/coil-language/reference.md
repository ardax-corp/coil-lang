# coil language reference (agent cheat sheet)

Read when you need syntax detail beyond SKILL.md. User docs live in [coil-website](https://github.com/ardax-corp/coil-website) (`src/content/docs/`; routes `/docs/…` until a domain is set).

## Type system highlights

- HM inference with generics, traits, associated types/GATs, existentials.
- Type aliases: `type Name = T;` — lexically scoped; inner may shadow outer.
- `never` from `return`/`raise`/`panic` and proven-infinite loops absorbs in joins.
- Path completeness: concrete non-unit returns need all paths to exit (`E0111`).
- Casts: `expr as T` — see [casts](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/language/casts.md) (`/docs/language/casts`).
- For `float32` conversions see `tests/types/float32_scalars.coil`. Common casts (`expr as T`; `T` is `int`, `float`, `byte`, `bool` or a byte array; no sized integer types, no `string` / `char` target). `int` to `float` converts; `float` to `int` truncates toward zero, saturates at the `int` range and gives `0` for `NaN`; `int` to `byte` keeps the low 8 bits (`300` is `44`, `-1` is `255`); `int` to `bool` is `x != 0`; `byte` to `int` and `bool` to `int` widen (`true` is `1`). These pairs are `E0102`: `byte` to `float`, `byte` to `bool`, `float` to `byte`, `float` to `bool`, `bool` to `byte`, `bool` to `float`; go through `int` (`b as int as float`). A literal `int` outside `0..=255` `as byte` is a compile error. Byte arrays convert both ways (`v as [byte; N]` of a `Vec<byte>`, `a as Vec<byte>` of a `[byte; N]`); a `Vec<byte>` whose length is not `N` panics (`cannot cast a \`Vec<byte>\` of 3 bytes to \`[byte; 2]\``), and the result is a value of its own (a write through it never shows in the operand). `Into` has the same pairs (`let f: float = n.into()`).
- Scalar-backed enums stay a nominal type (`Status`). In expression position they implicitly coerce to the backing (`let n: int = Status::Ok`, `Status::Ok + 1`). Every operator the backing type takes works on the backing value and gives the backing type: arithmetic, bitwise, shift, string `+`, unary `-` / `~` / `!`, `&&` / `||`, a condition, and `x += Status::Ok` on an `int` `x`. `s += 1` on a `Status` is an error (the result is an `int`). Two values of one enum that has the operator's instance (`impl Mul for Bit`) use the instance. Show of a scalar case is the backing (`Status::Ok` shows as `200`). No reverse coerce (`int` → `Status`) and no matching a raw `200` against a `Status` scrutinee.
- Payload enums are not heap-only: heap `Option<T>` / heap-heap `Result<T,E>` are pointer niches; `Option<int>` / immediate-Ok `Result` / arity-≤1 user payload enums use two words `[payload, tag]` on a *direct* call and return. Arity-2 immediate products use `[a, b]` ([#302](https://github.com/ardax-corp/coil-lang/pull/302)). Nested, `CallIndirect`, and unsure consumers stay boxed `ObjEnum`.

## Function values and calls that look alike

- A bare `Owner::m` is the static method's function value (`pub static fn inc(int x)`: `let f = Src::inc; f(4)`); the call needs `()` (`Src::inc(4)`). `Owner::m` of an instance method is `E0119` (call it on a value). A bare trait method (`T::make`, `Make::make`) has no value: `E0119`. `let c: Counter = Counter::fresh;` is `E0102` (add `()`).
- `o.f(x)` on a field `f` of function type calls the function, unless the type has a method `f` (the method wins). `o.n(4)` on a field that is not a function is `E0104`.
- A ground annotation on a `let` of a generic function fixes its type: `let f: int -> int = id;` (`fn id<T>(T x) -> T`); `f("a")` is then a type error. Without an annotation, or with a `forall` one, `f` keeps its generic type.
- `==` on two bare-trait existentials (`let x: Tr = …`) needs an `Eq` the trait gives its values (`trait Tr<S: Eq>`); without it `E0119`. Values of different types are never equal.
- `coil test` takes `.coil` files and directories, several at once (`coil test a.coil dir/`).
- Nesting: `E0125` past 4000 nested brackets, or 2000 levels in the checker (a parenthesised group counts about two; `f(f(…))` one per call). On wasm the limits are 400 and 1000, and 700 chained operators.

## Show output (`%v`, `x.show()`, `Show::show(x)`)

One rule: a `string` is never quoted or escaped, alone or inside anything, and `%s` and `%v` print a string the same. So `(1, "a")` shows as `(1, a)`, `["a", "b"]` as `[a, b]`, `Some("a")` as `Some(a)`, `{x: 1, s: "a"}` as `{ s: a, x: 1 }` (fields in name order), and a derived `Show` class `Person { name, age }` as `Person { name: Ann, age: 3 }` (fields in declaration order). A payload enum with `#[derive(Show)]` shows as `Tok::Word(hi)`, `Tok::Pair(hi, 2)`; without the derive only the case name prints (`Tok::Word`). Output cannot tell `"1"` from `1`; build the quotes yourself (`"\"" + s + "\""`) when it matters. A bare `show(x)` is `E0153`.

## Expression forms

```
call        f(a, b, name: v)
index       arr[i]
field       rec.field (chained)
match       match e { pat => expr, … }   // catch-all is `default` only (not `_`)
if          if cond { … } else { … }
block       { stmts; expr }
lambda      fn (T x) use (y) => expr   // first-class fn values; named fns CALL without use
array lit   [1, 2, 3]
tuple       (a, b)
record      { key: val, … }
enum ctor   Status::Ok, Option::Some(x), Color::Red
raise       raise "msg"        // catchable Result::Err (not process abort)
panic       panic "msg"        // fails the current task or top-level run
try?        expr?              // Result early return
default     expr ?? default
optional    expr?.field             // Option<field type>: None when expr is None
range       0..10, 0..=10
for         for x in iter { … }
```

## Pattern forms

`match` and `if let` / `while let` take the same patterns; `let` and `for` take another set.

| Pattern | `match`, `if let`, `while let` | `let`, `for` |
|---------|-------------------------------|--------------|
| Identifier (binds) | yes (`k => …` is a catch-all arm) | yes |
| `_` | only nested (`E::B(_)`); a whole arm `_ =>` is `E0216`, use `default` | yes, also nested (`let (a, _) = t`) |
| `default` | whole-arm catch-all, `match` only | no |
| Int literal, negative too (`3`, `-3`, `E::B(3)`) | yes | no |
| String, bool, range (`1..5`), or-pattern (`1 \| 3`), guard (`x if x > 2`) | no (a bool is `if` / `else`) | no |
| Enum case `E::A`, `E::B(p, q)`, nested (`Option::Some(Option::Some(x))`) | yes | no (`let E::B(x) = e` is a parse error) |
| Record variant `E::R { x, y }`, `E::R { x: 1, y: b }`, `{ f: pattern }` | yes | no |
| Tuple `(a, b)`, nested `(a, (b, c))` | **no**, top level or inside a case's payload | yes |
| Record `{ x, y }`, `{ x: px, y }` | **no** | yes, an anonymous record only (a `class` is `E0119`) |

Matching a tuple or an anonymous record is a `let`: `let (a, b) = t;` and then `match` on `a` and `b`, or `match` on an enum that holds them. A bare `Some(x)` / `None` pattern works where it is unambiguous (`Option::Some(x)` always).

## IO patterns

```coil
use io::{stdout, open, close};
use io::sync::{println, write_all, read_to_end};
use string::{format, to_bytes};

fn main() {
    println(format("%s %i", "hi", 42))?;
    write_all(stdout(), to_bytes("raw"))?;
    let s = open("path", "r")?;
    defer use (s) {
        let _ = close(s);
    }
    let buf = read_to_end(s)?;
    println(buf.len().show())?;
}
```

This example requires a readable file named `path`, the stdlib root and
`--allow-read`. The deferred close runs even when reading fails.

Buffers are `Vec<byte>`, not `string`. Convert via `string::to_bytes` / `from_bytes`.

Sync adapters exist for blocking-style loops on non-blocking streams — see [io](https://github.com/ardax-corp/coil-website/blob/main/src/content/reference/io/index.md) (`/docs/reference/io`).

## Error handling patterns

```coil
fn positive(int n) -> Result<int, string> {
    if n <= 0 {
        raise "expected a positive number";
    }
    return n;
}

fn increment(int n) -> Result<int, string> {
    let x = positive(n)?;
    return x + 1;
}
```

Constructor names are per-enum. Qualified form is canonical (`Status::Ok`, `Result::Ok(x)`, `Option::Some(x)`). Bare `Some`/`None`/`Ok`/`Err` is prelude sugar only when a single in-scope enum owns that case; otherwise it is a compile error and you must write `Enum::Case`.

`assert!(cond)` / `assert!(cond, msg)` in tests (`use tests::assert;`, coil-stdlib) — raises `Err` when `cond` is false.

`raise` returns `Err` from the current function. In Result mode, successful
bare returns are wrapped in `Ok`. An unhandled `Err` from `main` fails the run.

## Module resolution

1. Virtual modules (`prelude`, `io`, `ffi`, …) — compiler-owned.
2. `mod name;` or `use` of user module → disk file under a `--root` search root.
3. Entry script namespace is empty; other files get prefix from path.

`use foo::bar as b;` — `as` on concrete imports and brace items.

## Attributes

| Attribute | Target |
|-----------|--------|
| `#[derive(Show, Eq, Ord, Hash)]` | `enum`, `class` — composes with `#[repr(int)]` (etc.) on scalar-backed enums. Eq/Hash/Ord/Show use the backing word (`Status::Ok` shows as `200`). Traits that cannot be derived on a payload enum also fail on a scalar enum. |
| `#[repr(int)]` / `float` / `string` / `bool` | `enum` — scalar-backed cases (`Status::Ok = 200`); omitted when every case is the same simple literal type. Runtime is the unboxed literal; the type is still the enum and coerces to the backing in expression position |
| Attribute macro `#[name(...)]` | `fn`, methods, `class`, `enum` — declared `attr name(FnDecl f, …) -> Code` / `attr name(TypeDecl t, …) -> Code` in another module; returns the code that replaces the item. Stacked ones apply outermost first |
| User derive `#[derive(X)]` | `class`, `enum` — `derive X(TypeDecl t) -> Code attrs(helper)` in another module; `#[helper(...)]` on fields / variants |
| Function-style macro `name!(…)` | expression, statement or top-level item — `macro name(Expr a, …) -> Code` in another module; each argument is an ordinary expression, a last `Vec<Expr>` takes the rest |

| `#[memory(Counting)]` / `Arena` / `MarkSweep` / `NoFree` | the entry module's `fn main` only — the program's memory strategy, fixed at compile time (`--memory rc|arena|gc|none` says the same; a different one is E0416). Resource objects (`drop` classes, generators, streams) are counted under every strategy, so `drop` still runs at scope end |
| `#[memory(Arena)] region { … }` | a block in a `Counting` program — its objects that nothing reaches after the `}` are bump-allocated and given back there. No `return` / `raise` / `?` / `yield` / `break` / `defer` out of it (E0416); outside the entry module it needs `--allow-memory=MODULE` (E0414). A plain block in an `Arena` / `MarkSweep` program |
| `#[allow(E0141)]`, `#[allow(warnings)]`, `#[allow(rewrites)]`, `#[allow(range_loop)]` | a block `#[allow(…)] { … }`, `region`, `fn`, methods, `class`, `enum` — silences warnings by code, or keeps `coil fmt --fix` from the code (all rewrites, or one rule). `--deny-warnings` makes the warnings left errors, in the project's own files |
| `#[no_alloc]` | `fn`, methods (not generators) — the function and everything it calls must not allocate, count, copy on write or call indirectly (E0415). Combines with `#[realtime]` |

Tests are `test("desc") { … }` statements, not `#[test]` on `fn`.

## FFI quick patterns

For a linked call see `examples/ffi_extern.coil` and its build instructions.
The locally built library uses the following declaration.

```coil
extern "sum" {
    fn sum(int a, int b) -> int;
}
```

Runtime: the `ffi::{dload, declare, invoke}` functions are gone; load a
library while the program runs with the coil-ffi package
(`use coil_ffi::{Library}`; every `Library::open` takes a sha256 pin).

## Iterator / for-in

`for x in expr` uses `IntoIterator` / `Iterator` from prelude. Works on arrays, homogeneous tuples, numeric ranges (`int`/`byte`/`float`), coroutines, user `impl`s, and a value of a type parameter bounded by `Iterator` (`fn f<I: Iterator>(I it) { for x in it { … } }`, through the bound's dictionary; it advances `it`). A type parameter bounded only by `IntoIterator` is E0119: no bound says what `T::IntoIter`'s `next` is. Numeric ranges also have inherent `.to_vec() -> Vec<T>`.

## What does NOT exist

See [not-builtins](https://github.com/ardax-corp/coil-website/blob/main/src/content/docs/language/not-builtins.md) (`/docs/language/not-builtins`): general sorting and trimming live in userland. For a byte range use `string::slice_bytes(s, start, end)`, which returns `Result<string, StringError>`. HTTP is a package. Memory management is automatic.

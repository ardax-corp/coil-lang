Hover docs for Coil keywords, contextual keywords and builtin statement forms.
Each entry starts with a `## word` line. Contextual words are only special in
the position their entry describes and stay ordinary identifiers elsewhere.

## fn

Declares a function, a method, or (written in an expression) an anonymous function.

A declaration lists typed parameters as `Type name`, an optional `-> ReturnType`
and a body. Generic parameters go in `<…>` after the name. In an expression,
`fn (int x) => x + 1` is a lambda; it captures outer locals only when they are
listed in `use (…)`.

```coil
fn add(int a, int b) -> int {
    return a + b;
}

fn main() {
    let k = 10;
    let add_k = fn (int x) use (k) => x + k;
    let n = add_k(add(1, 2)); // 13
}
```

## let

Declares a mutable local variable.

The type is inferred from the initializer, or written after a colon. A `let`
can destructure a tuple: `let (a, b) = pair;`. `if let` and `while let` test a
pattern instead.

```coil
fn main() {
    let count = 0;
    let name: string = "coil";
    let (x, y) = (1, 2);
    count = count + x + y;
}
```

## mut

Borrows a place instead of copying it: the new name reaches the same object.

Class instances, vectors and maps are values: `let b = a;` gives `b` a
copy, made only when one side writes (copy-on-write). `mut` asks for the
original instead. `let c = mut a.config;` makes `c` another name for
`a.config`, `for mut item in items` changes each element in place, and
`fn () use (mut list) { … }` lets a lambda change the outer `list`.

```coil
use tests::assert;

class Point {
    pub x: int,
}

fn main() {
    let a = new Point(1);
    let b = a;
    b.x = 2; // copies: `a.x` stays 1
    let c = mut a;
    c.x = 5; // writes `a`'s object
    let ps: Vec<Point> = [new Point(0)];
    for mut p in ps {
        p.x = 9;
    }
    assert!(a.x == 5 && b.x == 2 && ps[0].x == 9);
}
```

## const

Declares a binding that cannot be reassigned: a local, a module constant, or a class field that is set only by `new`.

A `const` local is shallow: the variable cannot be reassigned, but the
contents of a `Vec`, class instance or record it holds can still change (the
compiler warns about that). On a class field, `const` forbids any write after
construction, even from the class's own methods.

A module-level `const` whose value is known at compile time (`const LIMIT =
100;`) is inlined where it is read. Any other value (an array such as
`const TABLE = [1, 2, 3];`, or a function call) is computed once, before
`main`, and the name still cannot be reassigned. `static const` is the old spelling of this: it
warns (E0129), and `coil fmt` rewrites it to `const`.

A `const` set to a `readonly` array literal is a lookup table: a read at a
constant index folds to the element, and a function-local
`const t = readonly [1, 2, 3];` is built on its first run and reused.

```coil
const VERSION = "1.0";

class Point {
    pub const x: int,
    pub const y: int,
}

fn main() {
    const limit = 100;
    let p = new Point(1, 2);
    let total = limit + p.x + p.y;
}
```

## static

Declares a module-level or class-level slot shared by the whole program, or a method without `self`.

`static let` is a reassignable module variable; its initializer runs once
before `main` (a module constant is a `const`). In a class, `static count: int = 0`
is a class field read as `Class::count`. In an `impl` or trait, `static fn`
is a method called on the type (`Counter::fresh()`), never on a value.

A thread started with `thread::spawn` gets a copy of every static as it was
when it was spawned: constants read the same values there, and its writes
to a `static let` stay in that thread. A `stdin()`, `stdout()` or
`stderr()` in a static, on its own or inside a tuple, array, enum or class
field, is the same process stream in the thread; a file or socket stream
cannot cross threads, and using it there panics.

```coil
static let hits = 0;

class Counter {
    value: int,
}

impl Counter {
    pub static fn fresh() -> Counter {
        hits = hits + 1;
        return new Counter(0);
    }
}

fn main() {
    let c = Counter::fresh();
}
```

## readonly

A read-only view of a value: nothing reachable through it can be changed.

`readonly T` is a type, written anywhere a type is: parameters, returns, `let`
annotations, class fields and generic arguments (`Vec<readonly Point>`).
`readonly e` views any expression read-only (`readonly [1, 2, 3]`,
`readonly new Point(1, 2)`, `readonly p`). Field writes, index writes and
`push`/`pop`/… through it are compile errors, and so is calling a method or
function that mutates it: the compiler infers which parameters (`self`
included) each body mutates, and the error names the write (`it mutates
`self` (writes field `x`)`). A trait method is callable on a `readonly` value,
`readonly Area` trait objects included, only when the trait declares
`readonly A self`; its impls must then not mutate `self`. The seal is deep: a
field, element, loop variable or matched payload read through it is
`readonly` too (`readonly Option<P>` is `Option<readonly P>`), and so is what
a method called on it returns (`p.get_inner()`, `r.get()` on a `readonly
Ref<P>`), unless its trait declares `readonly A self`. A `T` converts
to `readonly T`, never back, and `Vec<T>` does not convert to
`Vec<readonly T>`; a parameter that only reads takes `readonly Vec<T>`.
`readonly` costs nothing at run time, and the variable itself can still be
rebound.

```coil
class Point {
    pub x: int,
    pub y: int,
}

impl Point {
    pub fn norm1() -> int {
        return self.x + self.y;
    }

    pub fn shift() {
        self.x = self.x + 1;
    }
}

fn sum(readonly Point p) -> int {
    return p.x + p.y; // reading is fine; `p.x = 5;` would not compile
}

fn main() {
    let xs = readonly [1, 2, 3];
    let p = new Point(1, 2);
    let r = readonly p;
    let total = sum(p) + sum(r) + r.norm1(); // `r.shift()` would not compile
}
```

## if

Runs a block when a `bool` condition is true.

The condition needs no parentheses and the body always takes braces. Chain
alternatives with `else if` and `else`. `if let Pattern = value { … }` runs the
block when the value matches the pattern, binding its names.

```coil
fn sign(int n) -> int {
    if n < 0 {
        return -1;
    } else if n == 0 {
        return 0;
    } else {
        return 1;
    }
}

fn main() {
    let found = Option::Some(3);
    if let Option::Some(v) = found {
        let doubled = v * 2;
    }
}
```

## else

Introduces the branch of an `if` that runs when its condition is false (or its pattern does not match).

`else` is followed by a block or by another `if`, which forms an `else if`
chain.

```coil
fn describe(int n) -> string {
    if n % 2 == 0 {
        return "even";
    } else {
        return "odd";
    }
}
```

## while

Repeats a block while a `bool` condition is true.

`while let Pattern = value { … }` repeats while the value matches. A `while`
header can carry `invariant` and `decreases` clauses before its body. Use
`break` and `continue` to leave or restart the loop.

```coil
fn main() {
    let i = 0;
    let total = 0;
    while i < 5 {
        total = total + i;
        i = i + 1;
    }
}
```

## for

Iterates over the values of an array, `Vec`, range, coroutine or any `IntoIterator`.

`for x in expr { … }` pulls one value at a time; ranges such as `0..n` are
lazy and allocate nothing. `x` is a copy of each element; `for mut x in xs`
borrows it, so writes through `x` change `xs`. C-style `for (init; cond; step)` loops do not
exist. In `impl Trait for Type`, `for` names the type the trait is
implemented for.

```coil
fn main() {
    let total = 0;
    for x in [1, 2, 3] {
        total = total + x;
    }
    for i in 0..10 {
        total = total + i;
    }
}
```

## in

Separates the loop variable from the iterated value in a `for` loop.

```coil
fn main() {
    let names = ["ada", "grace"];
    let letters = 0;
    for name in names {
        letters = letters + name.len();
    }
}
```

## break

Leaves the innermost `while` or `for` loop at once.

A `break` skips the loop's `invariant` check.

```coil
fn first_negative(Vec<int> xs) -> int {
    let found = 0;
    for x in xs {
        if x < 0 {
            found = x;
            break;
        }
    }
    return found;
}
```

## continue

Skips the rest of the current iteration and goes on with the next one.

In a `while` loop the condition is tested again; in a `for` loop the next
value is taken.

```coil
fn sum_odd(int n) -> int {
    let total = 0;
    for i in 0..n {
        if i % 2 == 0 {
            continue;
        }
        total = total + i;
    }
    return total;
}
```

## return

Leaves the current function, optionally with a value.

`return;` returns `unit`. In a function in result mode (one that returns a
`Result`, uses `raise` or uses `?`), a plain `return v` is wrapped as
`Result::Ok(v)`. Pending `defer` blocks run before the function returns.

```coil
fn clamp(int n, int lo, int hi) -> int {
    if n < lo {
        return lo;
    }
    if n > hi {
        return hi;
    }
    return n;
}
```

## raise

Returns early from the current function with `Result::Err(e)`.

Using `raise` puts the function in result mode: its successful returns are
wrapped in `Result::Ok`. Each function has one error type, so every `raise`
and `?` in it must agree on `E`. It works as a statement or an expression.

```coil
fn parse_age(int n) -> Result<int, string> {
    if n < 0 {
        raise "age cannot be negative";
    }
    return n;
}
```

## panic

Aborts with a message: `panic "message"`.

The message is printed as `panic: <message> at <file>:<line>:<col>` and the
program exits with status 1. The `defer` blocks of the functions it leaves
still run. A panic inside a child task fails that task and its scope instead
of the program. Prefer `raise` or `Result` for errors a caller can handle.

```coil
fn checked_div(int a, int b) -> int {
    if b == 0 {
        panic "division by zero";
    }
    return a / b;
}
```

## typeof

Gives the static type of an expression as a `string`, at compile time.

The operand is type-checked but never evaluated. Nominal types are written
with their defining module (`prelude::Option<int>`); types from the entry
file stay bare. A type that is not fully known is a compile error.

`typeof` is a unary prefix, like `-` or `readonly`: it takes the operand
right after it (with any calls, fields or indexing), so
`typeof x == "int"` compares the type name. Parenthesize a larger operand:
`typeof (a + b)`.

```coil
fn main() {
    let a = typeof 42; // "int"
    let b = typeof (1, "x"); // "(int, string)"
    let c = typeof Option::Some(1); // "prelude::Option<int>"
    let d = typeof a == "string"; // true
}
```

## comptime

Computes an expression while compiling; the program gets its value.

`comptime e` binds like unary `-`: `comptime f(x) + 1` adds at run time, so
write `comptime (a + b)` for a whole expression. The expression follows the
rules of a `const`: it may call any function, but must not read or change a
`static let`, may do IO only as `--comptime-read`, `--comptime-write`,
`--comptime-env` and `--comptime-net` allow, and cannot
use local variables or parameters. A panic or a value with no compile-time
form (a function, a handle) is a compile error. Each `comptime` expression is computed once and shared by every use.

```coil
fn sq(int x) -> int {
    return x * x;
}

fn main() {
    let a = comptime sq(12); // 144, computed while compiling
    let b = comptime sq(2) + 1; // 5: the `+ 1` runs in the program
}
```

Inside a function, `comptime { … }` is a block computed the same way: the
value it returns takes its place. It follows the same rules, so it cannot
use the function's parameters or local variables.

```coil
fn sq(int x) -> int {
    return x * x;
}

fn main() {
    let n = comptime {
        let base = sq(3);
        return base * 4; // 36, computed while compiling
    };
}
```

At the top level, `comptime { … }` is a block that returns `Code`: the
declarations it generates replace it. It runs before the module is checked,
so it may only call code from other modules, and it gets the same IO grants.

```coil
use macro::raw;

comptime {
    return raw("fn answer() -> int {\n    return 42;\n}\n");
}

fn main() {
    let a = answer(); // 42
}
```

`comptime if COND { … } else if COND { … } else { … }` compiles only the
branch whose condition holds for the build target. The condition reads the
`target` module (`target::os()`, `target::arch()`, `target::family()`,
`target::env()`, `target::pointer_width()`, `target::endian()`,
`target::defined("name")`, `target::value("name")`) with literals, `==`,
`!=`, `&&`, `||`, `!` and parentheses. At the top level the branches hold
declarations; in a body, statements. The taken branch's items take the
`comptime if`'s place, with no scope of their own; the other branches must
parse, but nothing in them is resolved or checked, so they may use what only
another target has. The facts are the compiler's host unless `coil package
--target` names another triple; `--define name[=value]` sets the names.

```coil
use target;

comptime if target::family() == "windows" {
    fn separator() -> string {
        return "\\";
    }
} else {
    fn separator() -> string {
        return "/";
    }
}

fn main() {
    comptime if target::defined("verbose") {
        let level = 2;
    } else {
        let level = 0;
    }
    let s = separator();
}
```

## enum

Declares a sum type: a value is exactly one of its variants.

Variants can carry no data, a tuple payload or named fields. Build them with
`Enum::Variant` and take them apart with `match`. With `#[repr(int)]` (or
`string`, `float`, `bool`), each variant is backed by a literal (`Ok = 200`).
An enum may be generic.

```coil
enum Shape {
    Circle(float),
    Rect { w: float, h: float },
    Empty,
}

fn area(Shape s) -> float {
    return match s {
        Shape::Circle(r) => 3.14 * r * r,
        Shape::Rect { w, h } => w * h,
        Shape::Empty => 0.0,
    };
}
```

## match

Compares a value against patterns and evaluates the first arm that matches.

Arms are `pattern => expression` separated by commas. Patterns can be enum
variants (with nested payload patterns), integer literals, bindings, and `_`
inside a payload. The arms must cover every case; `default =>` catches the
rest. `match` is an expression, so it yields a value.

```coil
fn label(Option<int> code) -> string {
    return match code {
        Option::Some(200) => "ok",
        Option::Some(_) => "other",
        Option::None => "none",
    };
}
```

## default

The catch-all arm of a `match`: `default => …`.

It matches anything the earlier arms did not. It must be a whole arm: a
whole-arm `_ =>` is an error (`_` only works inside a payload, such as
`Option::Some(_)`). A `match` can have one `default`.

```coil
fn status_text(int status) -> string {
    return match status {
        200 => "ok",
        404 => "missing",
        default => "other",
    };
}
```

## type

Declares a type alias, or an associated type in a trait or `impl`.

`type Name = T;` gives an existing type a new name; the alias is replaced by
its type at compile time and may take type parameters. Inside a trait,
`type Elem;` declares an associated type that each `impl` defines with
`type Elem = int;`.

```coil
type UserId = int;
type Pair<T> = (T, T);

fn swap(Pair<UserId> p) -> Pair<UserId> {
    return (p[1], p[0]);
}
```

## use

Imports items from a module, or lists the outer variables a lambda or `defer` captures.

`use path::item;`, `use path::{a, b};` and `use path::item as alias;` bring
names into scope; `use path::*` is rejected. The prelude is imported
automatically. After a lambda's parameters or after `defer`, `use (x, y)`
names the outer locals the body may use.

```coil
use string::{format};
use io::sync::{println as say};

fn main() {
    let name = "coil";
    let greet = fn () use (name) => format("hello %s", name);
    let _ = say(greet());
}
```

## as

Renames an import, or converts a value between primitive types.

In `use path::item as alias;`, the item is bound as `alias`. In an
expression, `x as T` converts between `int`, `float`, `byte` and `bool`;
`float as int` truncates toward zero.

```coil
use io::sync::{println as say};

fn main() {
    let n = 7.9 as int; // 7
    let f = 3 as float; // 3.0
    let _ = say("done");
}
```

## mod

Loads a module file without importing any of its names: `mod name;`.

The file is looked up as `name.coil` in each source root. Use `use` to bind
items from it.

```coil
mod helpers;

use helpers::double;

fn main() {
    let n = double(21);
}
```

## extern

Binds C functions from a native library at compile time: `extern "lib" { fn …; }`.

Each declaration is a signature ending in `;`, called like an ordinary
function. The compiler loads the library and declares the functions for you,
panicking with a clear message if that fails. A trailing bare `...` marks C
varargs. The library stem is gated: the build needs
`--allow-dload STEM`, and the run a `--dload-pin` or `--dload-trusted` for
it. `extern "c"` binds the C library the process already has (no file,
no pin) and needs `--allow-libc` instead: C functions reach past every
other grant. The same grant covers the system libraries the OS ships:
macOS frameworks (`extern "CoreFoundation"`, `extern "CoreServices"`) and
Windows system DLLs (`extern "kernel32"`), loaded from the system's own
directory. A block for another system's library fails when the program
starts, so gate it with `comptime if`. Process-exec symbols (`system`,
`execve`, `syscall`, `fork`, `dlsym`, `WinExec`, `LSOpen…`, …) still need
`--allow-ffi-exec`. `extern struct Name { … };`
declares a C struct passed by value.

```coil
extern "sum" {
    fn sum(int a, int b) -> int;
    fn sum_n(int n, ...) -> int;
}

fn main() {
    let n = sum(40, 2);
}
```

## class

Declares a class: a named heap type with fields, constructed with `new`.

Fields are `name: Type`, private unless marked `pub`; `const` fields are
set only by the constructor and `static` fields belong to the class. Methods
go in an `impl` block. A class can be generic and can declare an
`invariant`.

```coil
class Account {
    pub owner: string,
    balance: int,
}

impl Account {
    pub fn deposit(int amount) {
        self.balance = self.balance + amount;
    }
}

fn main() {
    let a = new Account("ada", 0);
    a.deposit(10);
}
```

## shared

Declares a `shared class`: a class whose instances are never copied.

Plain class instances are values, copied on write (see `mut`). A shared
class stands for one identity, such as a connection, a window or a
registry: every name that holds an instance reaches the same object, and
a write through one is seen through all. `Ref<T>` from `cell` is a shared
class. `shared` is a keyword only before `class` or `readonly class`.

```coil
use tests::assert;

shared class Log {
    pub lines: int,
}

fn main() {
    let log = new Log(0);
    let alias = log;
    alias.lines += 1;
    assert!(log.lines == 1);
}
```

## view

Declares a `view class`: a class whose `mut` fields borrow places.

A `mut` field is filled with `mut place` at construction, like `let c = mut
place`, and names that place's object instead of a copy of it. A view value
is held to the scope of the borrows it holds. `view` is a keyword only before
`class`.

```coil
class Counter {
    pub n: int,
}

view class Bump {
    mut c: Counter,
    by: int,
}

fn main() {
    let k = new Counter(1);
    let _ = new Bump(mut k, 10);
}
```

## impl

Adds methods to a type (`impl Type { … }`) or implements a trait for it (`impl Trait for Type { … }`).

Methods have an implicit `self`; `pub` makes them callable from outside the
type, and `static fn` declares one that is called on the type. An inherent
`fn drop()` is a finalizer that runs once, when the object's last owner
lets go of it or at the end of the scope that owns it.

A generic type's inherent impl declares its parameters, `impl Cell<T> { … }`
(bounds as `impl Cell<T: Eq>`). `impl Show<Foo> { … }` is an error: a trait
instance is always written `impl Show for Foo`.

```coil
class Celsius {
    pub deg: float,
}

trait Describe<T> {
    fn describe(T x) -> string;
}

impl Celsius {
    pub fn to_fahrenheit() -> float {
        return self.deg * 9.0 / 5.0 + 32.0;
    }
}

impl Describe for Celsius {
    fn describe(Celsius c) -> string {
        return "temperature";
    }
}
```

## pub

Makes a class field or method accessible from outside the type.

Without `pub`, fields and methods are private to the type's own `impl`
blocks. Top-level items need no `pub`.

```coil
class User {
    pub name: string,
    password: string,
}

impl User {
    pub fn greeting() -> string {
        return "hi " + self.name;
    }

    fn secret_len() -> int {
        return self.password.len();
    }
}
```

## new

Constructs a class instance: `new Class(args)`.

Arguments fill the fields in declaration order.
A class invariant is checked after construction. `readonly new Class(…)`
builds a sealed instance.

```coil
class Point {
    pub x: int,
    pub y: int,
}

fn main() {
    let p = new Point(3, 4);
    let sum = p.x + p.y;
}
```

## defer

Schedules a block to run when the enclosing block ends.

Deferred blocks run when their block ends: on falling off its end, on a
`return`, on a `break` or `continue` that leaves it, and while a panic or
task cancellation unwinds. The defers of one block run in reverse order of
the `defer` statements that were reached, and an inner block's run before
an outer one's. A `defer` in a loop body runs at the end of every
iteration.

The block sees outer locals only when they are listed in `defer use (…)`.
As with a lambda, each one is copied when the `defer` statement runs: a
later assignment is not seen. `use (mut x)` borrows `x` instead, so the
block sees its value when it runs and its writes reach `x`.

A deferred block cannot choose another way out: `return`, `raise`, `?`, and
a `break` or `continue` that would leave the block are errors (E0146).
Handle a failure inside it with `match` or `.unwrap_or(..)`. A `panic`
inside it starts (or replaces) a panic: the callers' defers still run. If
the function was already unwinding, its defers that have not run yet are
skipped.

```coil
fn work(Vec<string> log) -> int {
    log.push("start");
    defer use (mut log) {
        log.push("cleanup");
    }
    return log.len(); // 1: the defer runs after the value is computed
}

fn main() {
    let log: Vec<string> = Vec::new();
    let n = work(log); // log is now ["start", "cleanup"]
}
```

## true

The `bool` value true.

```coil
fn main() {
    let ready = true;
    if ready {
        let x = 1;
    }
}
```

## false

The `bool` value false.

```coil
fn main() {
    let done_yet = false;
    while !done_yet {
        done_yet = true;
    }
}
```

## gen

Declares a generator function (a coroutine): `gen fn name(…) { … }`.

The type `coroutine<Y, S, R>` gives the yielded item, sent value and final
return type in order. Trailing types default to `unit` in annotations.
Omit the whole annotation to infer all three. Iteration binds only yields.

Calling it allocates a suspended coroutine handle and runs nothing. Each
`resume` runs it to the next `yield` (or its `return`), and `for` can iterate
it. `gen` is only a keyword directly before `fn` (or `static fn`).

```coil
gen fn countdown(int n) {
    let i = n;
    while i > 0 {
        yield i;
        i = i - 1;
    }
}

fn main() {
    let total = 0;
    for v in countdown(3) {
        total = total + v;
    }
}
```

## async

Removed. Generator functions are spelled `gen fn`; `async fn` is a parse
error that names `gen fn`. Coil has no `async` / `await`; concurrency uses
the `task` module and threads.

## yield

`yield v` suspends the generator. Its caller gets `GeneratorStep::Yielded(v)`.
When the caller resumes it, the expression evaluates to `Some(x)` for
`resume h with x` and `None` for `resume h` or iteration. A statement
`yield v;` discards that reply.

```coil
gen fn prompt() -> coroutine<string, int, bool> {
    let reply = yield "Continue?";
    return match reply {
        Some(n) => n > 0,
        None => false,
    };
}

fn main() {
    let h = prompt();
    let question = (resume h).expect_yield();
    let accepted = (resume h with 1).expect_return();
}
```

## resume

Each resume of a `coroutine<Y, S, R>` produces a `GeneratorStep<Y, R>`.
Match both variants when the next step is unknown. A bare return or
falling off the end produces `Returned(())`. Resuming after completion
panics. Use `done(h)` to check a handle before resuming it.

```coil
gen fn steps() {
    yield 10;
    return "done";
}

fn main() {
    let h = steps();
    while !done(h) {
        match resume h {
            GeneratorStep::Yielded(n) => { let item = n; },
            GeneratorStep::Returned(s) => { let result = s; },
        }
    }
}
```

## with

Start a generator with `resume h`. Once it has yielded, `resume h with x`
delivers `Some(x)` to the suspended yield. Sending before the first yield
panics. When the protocol guarantees a particular step, `expect_yield()`
and `expect_return()` extract its payload and panic on the other variant.

```coil
gen fn adder() -> coroutine<int, int, int> {
    let n = yield 0;
    return n.unwrap_or(0) + 1;
}

fn main() {
    let h = adder();
    resume h;
    let six = (resume h with 5).expect_return();
}
```

## where

Adds trait constraints to a generic function: `where Trait<A, B>`.

It comes after the return type and is needed for constraints with several
type parameters. A single-parameter bound is written on the parameter:
`fn f<T: Num>`, or a separate bounded impl block, `impl Cell<T: Num> { … }`,
for methods that need a bound on the impl's parameter. A unary
`where Num<T>` is an error.

```coil
fn convert<A, B>(A x) -> B where Into<A, B> {
    return x.into();
}

class Cell<T> {
    pub v: T,
}

impl Cell<T: Num> {
    pub fn doubled() -> T {
        return self.v + self.v;
    }
}
```

## pure

Declares that a function has no effects: `pure fn name(…)`.

The compiler checks the promise: a call that reads or writes files, uses the
network, the environment, threads or shared mutable state is error `E0413`.
Panicking and building new objects are allowed. Contextual: only a keyword
directly before `fn`.

```coil
pure fn area(int w, int h) -> int {
    return w * h;
}
```

## uses

Declares the effects a function may have: `uses {read, write}`.

The effects are `read`, `write`, `net`, `env`, `exec`, `ffi`, `thread`,
`suspend` and `mutate`. The compiler checks the list against what the body
does (error `E0413`); `uses {}` means the same as `pure`. Contextual: only a
keyword after the signature (and its `where` clause).

```coil
static let hits = 0;

fn bump() uses {read, mutate} {
    hits = hits + 1;
}
```

## requires

States a precondition, checked when the function is entered: `requires cond, "message"`.

A failed `requires` panics and blames the caller (the message names the call
site). Clauses come after the signature and before the body. Contextual:
only a keyword in that position.

```coil
fn isqrt(int n) -> int
    requires n >= 0, "negative input"
{
    let r = 0;
    while (r + 1) * (r + 1) <= n {
        r = r + 1;
    }
    return r;
}
```

## ensures

States a postcondition, checked on every return: `ensures cond, "message"`.

Inside the clause, `result` is the value being returned and `old(e)` is the
value `e` had on entry. Contextual: only a keyword after the signature.

```coil
fn abs(int n) -> int
    ensures result >= 0
{
    if n < 0 {
        return -n;
    }
    return n;
}
```

## invariant

States a condition that must always hold for a class's instances, or each time a loop tests its condition.

On a class (`class Name invariant cond { … }`) it is checked after `new` and
whenever a `pub` method returns. On a `while` or `for` loop it is checked
before the first iteration and after each one. Contextual: only a keyword in
those headers.

```coil
class Account
    invariant self.balance >= 0, "no overdraft"
{
    balance: int,
}

fn main() {
    let i = 0;
    while i < 3
        invariant i <= 3
    {
        i = i + 1;
    }
}
```

## decreases

States an `int` that every iteration of a `while` loop makes smaller, without going negative.

It proves the loop ends; a violation panics with `(went negative)` or
`(did not decrease)`. Contextual: only a keyword in a `while` header.

```coil
fn sum_to(int n) -> int {
    let i = 0;
    let s = 0;
    while i < n
        decreases n - i
    {
        s = s + i;
        i = i + 1;
    }
    return s;
}
```

## trait

Declares a trait: a set of functions that types implement with `impl Trait for Type`.

Its first type parameter is the implementing type. Methods may have default
bodies, and a trait can declare associated types (`type Elem;`) and
`static fn` constructors. Use it as a bound (`T: Area`) or as an
existential parameter type.

A trait method is called as a method (`x.area()`) or qualified by its
trait (`Area::area(x)`); both compile to the same call. The qualified form
only considers that trait's method, so it picks between two traits (or a
trait and a free function) that share a method name, and it is the
spelling for a method without a receiver. A bare `area(x)` is not a trait
call (E0153).

```coil
trait Area<T> {
    fn area(T x) -> int;
}

class Square {
    pub side: int,
}

impl Area for Square {
    fn area(Square s) -> int {
        return s.side * s.side;
    }
}

fn total<T: Area>(T a, T b) -> int {
    return a.area() + Area::area(b);
}
```

## test

Declares a test case run by `coil test`: `test("name") { … }`.

The body runs in result mode, so `assert!(…)`, `raise` and `?` fail the case.
Each case runs in its own runtime. Cases are left out of ordinary builds; a file
with test cases has no `fn main`.

```coil
use tests::assert;

test("addition works") {
    assert!(1 + 1 == 2);
}
```

## forall

Writes a polymorphic (higher-rank) function type: `forall T. T -> T`.

A parameter of that type accepts a generic function that the callee can use
at several types. Constraints go on the binder: `forall T: Num. T -> T`.

```coil
fn id<T>(T x) -> T {
    return x;
}

fn both(forall T. T -> T f) -> (int, string) {
    return (f(1), f("one"));
}

fn main() {
    let pair = both(id);
}
```

## from

Delegates a generator to another coroutine: `yield from other()`.

Each value the inner coroutine yields is yielded by the outer one, and sent
values pass through to it. The expression `yield from other()` evaluates to
the inner generator’s completion value.

```coil
gen fn inner() {
    yield 1;
    yield 2;
}

gen fn outer() {
    yield 0;
    yield from inner();
}
```

## struct

Declares a C struct layout for FFI: `extern struct Name { field: type, … };`.

The struct can be passed to and returned from C functions by value. In Coil
its value is a record with the same fields: build one with a record literal,
`{ x: 3, y: 4 }`, and read a field with `.field`. Field types are C scalar names
such as `int32`, `int` or `float`, or another `extern struct` (a nested record).
There are no Coil structs: use `class`.

```coil
extern struct Point {
    x: int32,
    y: int32,
};
```

## attr

Declares an attribute macro: `attr name(FnDecl f, …) -> Code { … }`.

It runs at compile time on the item marked `#[name(…)]` (a function, method,
class or enum) and its output replaces that item. The first parameter is a
`FnDecl` or `TypeDecl`; the others bind the attribute's arguments. A module
cannot use its own macros: import them from a provider module.

```coil
use macro::{FnDecl, Code, raw};

/// Keeps the function and adds a `name_twice` wrapper.
attr twice(FnDecl f) -> Code {
    return quote items {
        ${raw(f.source)}
        fn ${raw(f.name.str())}_twice() -> int {
            return ${raw(f.name.str())}() * 2;
        }
    };
}
```

## derive

Declares a derive macro: `derive Name(TypeDecl t) -> Code { … }`, used as `#[derive(Name)]`.

It runs at compile time on the class or enum it is attached to, and its
output (usually an `impl`) is added after the type. `attrs(h, …)` lists the
field and variant attributes it owns. The built-in derives (`Show`, `Eq`,
`Ord`, `Hash`, `String`, `Default`, `Send`, `Sensitive`) need no import.
Contextual: elsewhere `derive` is an ordinary name.

```coil
use macro::{TypeDecl, Code, lit};

/// `T::type_name()` returns the type's name.
derive TypeName(TypeDecl t) -> Code {
    return quote items {
        impl ${t.name} {
            pub static fn type_name() -> string {
                return ${lit(t.name.str())};
            }
        }
    };
}
```

## macro

Declares a function-style macro: `macro name(Expr a, …) -> Code { … }`, used as `name!(…)`.

It runs at compile time with the call's arguments as unevaluated `Expr`
values and returns code that replaces the call: an expression, statements,
or declarations depending on where the call is. A last `Vec<Expr>` parameter
takes the remaining arguments. Contextual: `use macro::{…}` names the macro
model module.

```coil
use macro::{Expr, Code};

/// `square!(e)` expands to `e * e`.
macro square(Expr e) -> Code {
    return quote expr { ${e} * ${e} };
}
```

## quote

Builds generated code inside a macro: `quote items|expr|stmts|type { template }`.

The template is Coil source with holes: `${e}` splices an expression, name,
type or `Code`, and `$(xs),*` splices a `Vec<Code>` with a separator. The
result is a `Code` value. Names bound inside the template are renamed so
they cannot clash with the caller's. Contextual: `quote(x)` stays a call.

```coil
use macro::{Expr, Code};

macro twice(Expr e) -> Code {
    return quote stmts {
        ${e};
        ${e};
    };
}
```

## attrs

Lists the field and variant attributes a derive macro owns: `derive Name(TypeDecl t) -> Code attrs(names) { … }`.

An attribute such as `#[names(rename = "…")]` on a field is accepted only
when a derive on the type owns it. Contextual: only a keyword in a `derive`
header.

```coil
use macro::{TypeDecl, Code, lit};

derive FieldNames(TypeDecl t) -> Code attrs(names) {
    let names: Vec<Code> = Vec::new();
    for f in t.fields() {
        names.push(lit(f.attr_str("names", "rename", f.name.str())));
    }
    return quote items {
        impl ${t.name} {
            pub static fn field_names() -> Vec<string> {
                let out: Vec<string> = Vec::from([$(names),*]);
                return out;
            }
        }
    };
}
```

## done

Tells whether a coroutine has finished: `done(handle)` returns a `bool`.

It is `false` before the first `resume` and while the coroutine is suspended
at a `yield`, and `true` once its body has returned.

```coil
gen fn two() {
    yield 1;
    yield 2;
}

fn main() {
    let h = two();
    while !done(h) {
        resume h;
    }
}
```

## self

The receiver of a method: the instance the method was called on.

Instance methods take `self` implicitly (it is not listed in the
parameters). Read and write fields as `self.field` and call other methods as
`self.method()`. `static fn` methods have no `self`. Class invariants and
`ensures` clauses can mention `self`.

```coil
class Counter {
    n: int,
}

impl Counter {
    pub fn bump() -> int {
        self.n = self.n + 1;
        return self.n;
    }
}
```

## result

The value being returned, inside an `ensures` clause.

For a function returning `Result<T, E>`, `result` is the whole `Result`. A
function with an `ensures` cannot have a parameter named `result`.
Contextual: elsewhere `result` is an ordinary name.

```coil
fn double(int n) -> int
    ensures result == n * 2
{
    return n + n;
}
```

## old

The value an expression had when the function was entered, inside an `ensures` clause: `old(e)`.

Each `old(e)` is evaluated once, right after the `requires` checks.
Contextual: only special inside `ensures`.

```coil
class Account {
    pub balance: int,
}

impl Account {
    pub fn deposit(int amount)
        requires amount > 0
        ensures self.balance == old(self.balance) + amount
    {
        self.balance = self.balance + amount;
    }
}
```

## Constraint

The kind of a constraint, in a kind annotation: `c: * -> Constraint`.

It lets a type parameter stand for a trait, so a function can be generic over
which trait bounds another parameter.

```coil
fn show_it<c: * -> Constraint, T: c>(T x) -> string {
    return x.show();
}
```

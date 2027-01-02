# compiler

Coil source to MIR, on the parser in [`syntax`](../syntax) and the MIR data in
[`mir`](../mir). It compiles functions of numbers, strings, enums,
classes, tuples and control flow. A function with anything else in it is left out with
the reason, not reported as wrong, so it can run over any program.

```coil
use compiler::compile::compile;

let program = compile(source);
print(program.errors("main.coil") + program.report())?;
```

`compile_with(source, find)` takes the text of other modules from `find`, which
gets a path like `a/b`.

| Module | Does |
|--------|------|
| `compiler::load` | the program's file and the modules it names, parsed |
| `compiler::builtin` | the modules the compiler answers itself (`string`, `io`), as Coil declarations |
| `compiler::target` | the machine the program is for and what compile-time code may do; the branch of each `comptime if` |
| `compiler::grants` | what a program is allowed to do (files, the network, libraries, raw memory), from the flags of `coil` |
| `compiler::reached` | what a program can come to do from its `main`, against its grants |
| `compiler::comptime` | each `comptime` expression as a constant of its own |
| `compiler::macros` | the macros a file declares, as functions of `macro` |
| `compiler::expand` | what macros write, put where they are called; it runs them |
| `compiler::stage` | the tokens of a file while macros write parts of it, and where each part belongs |
| `compiler::describe` | declarations and expressions as the text a macro gets |
| `compiler::run` | runs compiled functions inside the compiler, with `compiler::code`, `compiler::heap` and `compiler::natives` |
| `compiler::outside` | files and the environment for code that runs while compiling, where a grant allows it |
| `compiler::results` | the folder in which the results of such code stay for the next build |
| `compiler::bake` | a computed value as the code that makes it |
| `compiler::derive` | the impls that `derive` asks for and the text every type has, as Coil source |
| `compiler::check` | names and types; errors with the codes and words of the Rust compiler |
| `compiler::traits` | the traits of a program and which impl a type has |
| `compiler::cover` | which patterns of a `match` are never reached and which values are left |
| `compiler::order` | in which order functions without a declared result are checked |
| `compiler::packs` | a function with `... xs` once for each list of types it is called with |
| `compiler::mono` | a body of its own for each list of types a generic function is used with, and for named functions as values |
| `compiler::format` | the pieces of the text `string::format` is given |
| `compiler::constant` | values known when compiling: constants, and whether a loop can end |
| `compiler::build` | the typed tree (`compiler::hir`), with `while`, `+=` and `++` spelled out |
| `compiler::assigned` | reads of a local that has no value yet |
| `compiler::print` | the typed tree as `coil dissect --hir` prints it |
| `compiler::writes` | which parameters a function writes to, and what it keeps or gives back |
| `compiler::lower` | the typed tree to MIR, through `compiler::ssa`, which places the phis |
| `compiler::counts` | who owns each object: the reference counts |
| `compiler::tidy` | copies, phis of one value and empty blocks removed, numbers in order |
| `compiler::compile` | all of that |
| `compiler::contracts` | the clauses that impls have from their traits |
| `compiler::externs` | what C calls a type, how it lays a struct out, and the C functions of a program |
| `compiler::strategy` | what `#[memory]` on `main` and the strategy classes say |
| `compiler::region` | where `#[region]` blocks and `mem::region` begin and end |
| `compiler::no_alloc` | the functions that say they make no object, checked on their MIR |
| `compiler::keys` | the number of each function that asks `symbol::fn_key` |
| `compiler::linear` | matrices: the operators, `dot`, `cross` and `matmul` |
| `compiler::cells` | what the elements of a matrix are to the lowering |
| `compiler::splice` | puts compiled functions into the MIR another compiler made of the program |

## What it takes

Functions whose parameters, result and locals are `int`, `float`, `bool`,
`byte`, `string`, `()`, a class, a `Vec`, a tuple, a range, a function or an enum of those, made of `let`, `const`, assignments,
arithmetic, joins, comparisons, `.len()` of a string, `.show()`, casts, calls of such functions, `if`, `while`, `for` over a range, a `Vec`, a tuple and what has an iterator,
`match`, `if let`, `while let`, `?`, `??`, `break`, `continue`, `return` and `panic`; and of `new`
with its arguments in order or by name, fields read and written, and methods and static functions of a class or an enum.

Functions, enums and constants may stand in other modules. A `const`, or a
`static let` that nothing writes, is its value where it is used where that value can be told. One that must be
computed is made at its first use, as is a `static let` that changes. `test` blocks
are functions, `assert!` is what the macro of `tests` expands to, and `raise e`
is `return Err(e)`. A constant of a module is one everywhere in it: it may stand below its first use, and a
closure reads it without `use`, which the Rust compiler refuses (#3933). A `const` in a function is a local.

`compiler::builtin` holds the functions of `string`, `string::formatting`, `io`,
`io::fs`, `io::tty`, `io::net::tcp`, `io::net::udp`, `clock`, `entropy`, `env`, `gc` and what the
prelude has of numbers and hashes, but for those that are generic. Each has a number in
`mir::host`, and calling it is one instruction. A `Stream` is a number;
its methods are those of `io::Read`, `io::Write` and `io::Close`, which are Coil source here
(`stream_io`). `string::format` is taken apart here, as in the Rust
compiler: each piece is added to one buffer. `%v` takes any value that has a text: where the
type is not a number, a bool or a string it is a call of `Show`.
The modules `arbitrary`, `ffi_buffers`, `macro`, `mem`, `process`, `signal`, `simd`, `task` and
`thread_locks` are Coil code like any other, and are read from the folder that
`--prelude` names (`compiler/src/prelude`).
The modules `thread` and `prelude::task` are left out with the functions that use them.

A function that ends in a call of itself is a loop, also where its
arguments are objects. Of two functions that call each other, only
calls that own nothing take the caller's frame.

An enum is one of the program's or an `Option` or `Result`. Its form follows from its cases:

- At most one payload a case, and at least one with a payload: two words everywhere, the payload
  and the tag, also as a parameter and for `Option` of a number enum, where the Rust compiler
  makes an object. As a payload of another enum it is boxed.
- `Option` and `Result` of what is one pointer (a string, a class, a `Vec`, an enum of the
  program): one word, with the case in the pointer.
- A case with more than one payload, or no payload at all: an object. A case without payload is
  one object that is never freed, and only the test for a case loads its payload.
- Cases with numbers (`Low = 3`): the number.

An enum object never changes. What a pattern binds is borrowed from it where it is only looked
at, and has its own count otherwise. Payloads may have names, and an enum may hold itself.
`==` and `!=` compare what two enums hold, `x == E::Plain` only looks at the case. Guards,
`A | B` patterns are still refused. `tools/compare.py --why` counts what the corpus needs next.

A tuple is the words of its items, at most 16: each a register of its own as a local, a
parameter and a result, so making one and taking it apart costs nothing. A tuple of two
numbers, or of 3 to 16 numbers and single objects at any depth, also is its words as a field
and as an element of a `Vec`. Other tuples there, and all as a payload of an enum, are one
object that never changes, as the Rust compiler has them. `==` compares item by item. Tuples with
`()` in them are such objects everywhere, and a result of more than 16 words is one too. `t[i]` with a computed
`i` takes a tuple whose items all have one type, as `for x in t` does.

`()` has no word as a local, a parameter or a result; as a field, an element or a payload it is an
object without words, as the Rust compiler has it (`fn(()) -> T` and `fn() -> T` are one type).

A class has fields of those types, `pub` or not. An object is a heap object of a
word a field, and after those the tag of each field whose enum takes two words and the further
words of tuples.
The invariants of a class are checked where its public methods return.
An object of a `shared class` is one place under all its names: nothing copies it, and
`compiler::cycles` tells the runtime which of them can own themselves.
A view (`view class`) is an object that holds what it borrows. Making one makes the object
there the only one of its value, and writes through the view are to that object;
`compiler::views` finds the views that outlive it and the other names it gets meanwhile.
A `readonly` value has the same code as any other. `readonly T` is a type while a program is
checked; the typed tree has plain types, and `Body.seen` what the source says. A write is
refused where it is written, and where the value is given to a function that writes to it or to
what it reads of it (`Effect.touches`), with the reason.

A name can borrow too: `let c = mut place;`, `for mut x in v` and `use (mut x)` of a function
value. The object keeps its names, but it is pinned: the next second name it gets is a copy.
Classes with a default value of a field are left out, with the functions that name them.

A class or an enum with a `drop` runs it when its last name ends, at the end of the block that
has it; the runtime finds it through the table of classes (`Compiled.classes`), where the enums
come after the classes. An object like that is kept to the end of its block, not to its last use
(`Op::KeepAlive`), and so is a generator, which is closed there.

`compiler::plain` writes out casts between byte arrays before functions are made of the tree.

A record `{ a: int, b: string }` is a class with that name, made where its type is first seen: its
fields stand in the order of their names, it has no methods, and nothing copies it. Reading a
field that only one case of an enum has stops the program where the value is another case;
the Rust compiler reads it all the same (#3856).

An enum with values that are no numbers (`Low = 0.5`, `On = true`, `Name = "x"`) is its value:
`compiler::erase` puts the value in place of each case before the types are lowered. A type
alias is gone once the checker has read it. A `static` of a class is a module's static named
`C::x`.

`+ - * / % **` between arrays, tuples and `Vec`s of numbers, or one of them and a number, work on
each element. `mono` writes them out for up to 8 elements and calls a loop of the prelude
(`__each_add`, …) for more.

A `Range<T>` or `RangeInclusive<T>` is the words of its two ends, as a tuple is. `mono` makes
tuples of them; only a `for` over one still knows whether its end belongs to it.

A `gen fn` gives a `coroutine<Y, S, R>`, an object that runs its body on a stack of its own. Its
steps are a `GeneratorStep<Y, R>`: `yield` and `return` hand over one word and the runtime says
which it was, so a step becomes an enum only in the function that asked for it. The body owns
its parameters. A `for` over a generator that nothing else has closes it on each way out.

`task`, `thread` and the locks are modules in Coil (`compiler::tasks`) over functions of the runtime.
What takes a value of any type, such as `send`, `mutex`, `gc::root`, gets it in one word.
`compiler::send` finds the values that may not go to another thread, and those `gc::weak` does not
take: a use in a generic function becomes something each call of it has to have. What a closure
captures is known where a local has it, until the local gets another value.

A `defer` runs at the end of its block. What it captures without `mut` is copied where it
stands. Each way out of the block that is known when compiling (its end, `break`, `return`, `?`)
has the body in line. For a panic the function keeps in homes what the bodies need and which of them
wait, and `Func.cleanup` runs those, the last first, before it lets go of what the function owns.

Functions, classes and enums may be generic. A body is checked once, with its type parameters as
they are, and a call finds their types from its arguments and from what is expected of it.
`compiler::mono` then makes a body for each list of types that is used, and a class or an enum
of its own for each list of types, so everything after it only sees types it knows.
A class of an `int` and one of a `string` have nothing in common but their name. A type parameter that only the result tells and nothing expects
is left out. Types that grow without end (`fn f<T>(T x) { f((x, 1)); }`) end in an object with any value: where a
function has called itself with ever deeper types a few times, `T` is a class like that of the objects of a trait, with
a tag for each type there is (`mono.call_of`). Where `T` is a part of a parameter's type (`Vec<T>`, `(T, int)`, a class, an enum,
`A -> T`), the argument is made over into one with such objects by a function made for the two types (`mono.change`), and what
the call gives, or has written to the argument, is made over the other way. An object of a `shared class` or of one with a `drop` stays the
one it is, so a call that needs that for it is E0804, as is one of `T::default()`, which has no value with a tag.

A function without a declared result is checked before those that call it (`compiler::order`), so the callers know
what it gives. Generic ones may call each other in a circle: what one gives is told to the others when its body is
checked (`Checker.close`). A type that a body leaves open, as `return None;` does, is one for all callers. `Option`, `Result`,
`Sender`, `Thread` and the like without their arguments are of the types that the program uses them with.
An `F: * -> *` stands for a type without its arguments: `F<A>` is `Ty::App` until a call tells `F`, and
`Option` alone is `Option<_>` with `Ty::Slot`. An instance's `type Ref<T> = …;` has its own parameters
behind those of the impl.

A trait has functions, some with a body that an impl may leave out. `x.area()`, `Area::area(x)`,
`T::make(n)` and an operator are calls of one where the type of `x` has an impl or is a type
parameter bound by it. The checker leaves the function of the trait in the typed tree, and
`compiler::mono` puts the one of the impl in its place once the type is known, so no call is looked
up when the program runs. The traits of the language (`Eq`, `Ord`, `Add` to `Rem`, `Show`, `Length`, `Hash`,
`Into`, `Default`) are a module of `compiler::builtin`; numbers, strings and bools have them without an impl.
A trait may ask for fields (`x: int`), which any class or record with those has.
Impls may be for any type: `()`, tuples, arrays and functions as well. Bounds may stand at functions, impls
and classes (looked at where one is made with `new`), or behind `where` for traits of more types. A
`c: * -> Constraint` becomes the trait whose function the body calls first. An operator on a type parameter
needs its trait. `==` of an enum without an `Eq` goes by its case where something in it has one (`mono.same_case`).
Traits with constants are left out.

A type `Shape` that names a trait is an object with any value that has an impl of it. The checker says
where a value is put into one (`Checked.packed`), and `mono` makes a class for each type that is: a
tag, then the value. A method called on such an object is a function that `mono` makes last, when
all these types are known: it reads the tag and calls the method of the type on the value where it
is. An object that a call may write to is not a copy of the value but a view of its place
(`Kind::Pack`). Static functions of the trait, and methods that take or give other things made of its
type, are left out. An object goes to no other thread.

A `forall T. T -> T` is made the same way: its class stands for what it says, whatever its type
parameters are called, each generic function that is put into one has a tag, and a call is a function made for
the types of that call. A value of one `forall` type may go to a less general one, which holds it.

A macro is an ordinary function once `compiler::macros` has written its `quote` as joins of
text (`__macro_x`, `__derive_X`, `__attr_x`). `compiler::expand` compiles the module that declares it as a program of its own and
runs it in `compiler::run`, which knows the whole runtime a macro may use: objects, counts, and the functions of
`string` and `HashMap`; what asks for anything outside needs a grant. What it gives is read as tokens
that go where the call was, while its text goes behind the text of the file. So positions of what the
file says itself never change, and a mistake in what a macro wrote is told at its call (`compiler::stage.settle`)
with the line it wrote. A name a macro binds with `let` ends in `__m`, and names of its module are written with their path.
Calls in what was written are taken in the next round, 16 at most. A macro whose function the compiler does
not take yet refuses the functions that call it. `assert!` is made by the checker, without a macro.

Constants that no literal gives are computed once the program is compiled, in the same machine. A panic in one is an
error at the constant that names the line it happened at. The value then stands in the program in place of what computed it: `compiler::bake`
writes it as a typed tree of its parts, which goes to MIR as any other. Not so for a `HashMap`, whose places differ in each run, for a large value and for one
that has something only a running program can have: the program makes those as it starts. A `comptime` expression whose value has a
function is an error, as is one that read a file and cannot stay.
Files, the environment and connections need `--comptime-read`, `--comptime-write`, `--comptime-env` or
`--comptime-net` for the module (`Target.grants`); each path is looked at without its links as the code asks for it.
Such code stops with an error after `--comptime-steps N` jumps and calls, once its live objects
take more than `--comptime-mem MIB` (1024), or where it reaches outside after `--comptime-timeout SECS` (300).

`compiler::derive` writes the impls of `derive` as Coil, and the loader parses them after the
file they belong to. An error in one is told at the type, and only where the file has no error
of its own. A class or an enum without type parameters has a text without asking, as in the Rust compiler.
A function written this way is checked in every program and compiled only where something calls it.

`==` of a class, a `Vec`, an `Option`, a `Result` or a tuple goes through the impls of what is
in it, also through type parameters. Where nothing in it has one of its own it is one call of the runtime.

A `Vec` has elements of all those types and of other `Vec`s. An element whose enum takes
two words is two words there too; those of bytes and bools are one byte each. Its methods are
the ones the language knows: `push`, `pop`, `insert`, `remove`, `clear`, `reserve`,
`capacity` and `len`, with `Vec::new` and `Vec::with_capacity`. A fixed array (`[int; 3]`) is a `Vec` whose length is part
of its type. Operators on
elements (`v + 1`) and a string literal as a `Vec<byte>` are left out.

Classes and `Vec`s are values: a second name is a second value. An object is copied only when it
is written to while something else owns it, which its count says. A parameter that a
function writes to is the caller's object: `compiler::writes` finds those, through
all the calls a program makes, and the caller makes sure it is the only owner first.
An argument that is a place gives the object that is there when its turn comes; what a
later argument writes inside that object is seen (`compiler::later`), another object put there is not.
Two written arguments may be one object, or one in the other: the inner one is pinned for the call, so both names
stay names of the one object. Only where one of them goes into an object of a trait is such a call refused.
This also holds for a value that comes out of an `if`, a `match` or `??`, where the
Rust compiler has a bug (#3796), and out of a call (#3800).

The counts follow `docs/internals/memory.md`: a parameter is the caller's, a
result is given away with a count, and the last use lets go. What a function owns
while something in it may panic is also in a word of its frame (`homestore`), and its cleanup
body lets go of those when a panic that is caught further out passes it.

A type that an instance names (`type Item = T;`) is `Ty::Assoc` where only a call tells the instance, as in
`C::Elem`. The checker puts a variable in its place in each call and fills it in once the type it hangs on is known;
`mono` finds what is left. A `for` over a value with an iterator becomes a loop around a `match` of `next`; a local that is
itself the iterator is the one that moves on. `Body.turns` keeps what was written, for the text of the tree. The element may
also be taken apart, `for (k, v) in …`, which the Rust compiler refuses.

A function value is an object of a function and what it holds, each with a count of its own. The
call of one goes by the type alone, so every argument and the result is one word: a
pair or a tuple goes as an object, and what the lambda captured comes before the arguments, as the words it is.
A named function whose parameters or result take more words gets a small body in between
(`mono.as_value`). Of a function that is not known, a call takes
that it writes to, keeps and gives back every argument that can change; a parameter that is written to
for the caller is pinned meanwhile, so what the function keeps is a copy. `let f = id;` of a generic function
is another name for it, with types of its own at each use, and makes no value. A lambda captures by copy and
holds only what its body names; a captured object it writes to is a fresh copy in each call.
`use (mut x)` and a type parameter's method as a value are left out.

Functions may share a name: the arguments, or the function type that is expected, choose one
(`Checker.overload`). Arguments may have names, `...x` hands over the items of a tuple, a fixed array
or a `Vec`, and `T... xs` takes the rest as a `Vec<T>`; they are read in the order written. A call
that leaves arguments out is a function of those (`mono.partial`), and one with more than the function
takes calls the result. `int -> int -> int` is one type for a function of two and for one that
gives a function: the runtime sees which it has. A function with `... xs` of any types is
copied for each list of types that calls give it (`f__va0`, `compiler::packs`), 64 at most, until a round of the checker wants no
new one. In a call from a generic function the list may have that one's type parameters: the copy is generic in those, with
their bounds.
What the same call also writes to is no part of what a lambda holds (#3816, #3818) or a method gave (#3817),
and the pin ends with the call (#3819).

`requires` is a check in front of the body and `ensures` one behind it, where each `return` goes;
`old(x)` is kept at the start. Those of a trait hold for its impls, those of a class for each object, and
`invariant` and `decreases` of a loop are checked at each turn.

`extern "lib" { }` declares functions of C, `extern struct` records that C lays out, and `ptr` and `ptr<T>` are
numbers. The library and the address of a function are statics, made before the program runs, and a call is one
`extern` instruction (`Program.externs`). `extern fn` is a function that C may call (`Program.exports`). A
pointer to a function of C (`extern fn(int) -> int` as a type) is an `External` without a symbol whose first argument
is the address. A struct for the `...` of a function is laid out by the `extern struct` that has its fields; two that
lay them out in two ways are refused. `#[inline]`, `#[cold]` and `#[hot]` are in `Func.hints` for the optimizer. A `let` with a `Stream` or a generator keeps it open until its
block ends. What a program may ask of C is in its grants (below).

`float32` is held as the `float` of the same value, and what makes a new one rounds it (`RoundF32`). A
string literal where a `Vec<byte>` or a `[byte; N]` is expected is an array of its bytes.

What `pure fn` and `uses {…}` say is checked by `compiler::effects`, on functions made for their types, so that a
call of a trait's function has the effects of the impl it runs. A generic function that says what it
does is looked at as it is written: a function of a trait does what the trait says. A write counts where somebody
else sees it: through a parameter, a static or a shared object. As classes and `Vec`s are values, a write to a
second name of an object is none, where the Rust compiler still takes it for one. Contracts and the values of
constants may do nothing. `compiler::escape` checks `#[fresh]` and `#[noescape]`.

`HashMap` is the one of the standard library, compiled as any other class. What it asks the runtime, how the keys of a
type compare (`key_index::eq_mode`) and whether a value is one word, is a number here once the type is known.
The methods of `Option` and `Result` are Coil in `compiler::builtin`, as in the Rust compiler's prelude.

With `--opt`, and without `--fold-calls off`, `compiler::fold` computes each call whose arguments are known, of a
function without effects, and puts the result in its place. The program is optimized after that, so what follows from
it goes too. `compiler::run` computes it, in a million steps at most for one call and twenty million for a program; a
call that takes more stays, and a note (E0138) says that `comptime` would compute it. A call also stays if it panics,
gives an object other than a string, runs a `drop`, or hashes a string, as a hash is another one in each run. Where
lines are counted (`--coverage`) no call is computed.

A construct the checker does not know refuses its function (`Checker.refuse`),
and errors found in a refused function are dropped: they may come from what it
did not understand.

The length of an array is a number, a constant, or an operator over those. A constant that only running code says
(`const N = k();`) is compiled and computed first, with what it needs, and the types are checked again
(`compiler::lengths`).

## What it refuses on purpose

The Rust compiler takes these, and no program of the libraries or the examples has one. Here they are
errors of the language (#3905).

| What | Error | Why |
|------|-------|-----|
| A type parameter that grows with each recursive call, in a `shared class` or a class with `drop` | E0804 | The function would be made for types without end. Made once for all of them, it would copy a shared object or run `drop` at other times |
| A recursive function over an enum whose payload has a larger type of the same enum | E0804 | The same |
| `T::f()`, a trait's function without a value, at a type that grows | E0804 | Nothing that is there when the program runs says which `f` it is |
| One local that is assigned two generic functions and called with two types | E0102 | A local has one function of one type. `let f = id;` alone is another name of `id`, with any types |
| `Vec::from` in a local, called with arrays of two lengths | E0102 | The same: the length is part of the type |
| `never` as the type of a field, a payload or a constant | E0119 | There is no value to put there |
| A static field whose type has the type parameter of its class | E0119 | There is one value for every `T` |
| `impl Vec<T> { … }`, `impl int { … }` and others of a built-in type, without a trait | E0119 | A program adds methods to those through a trait of its own (#3876) |

## Working on it

From this directory, with `coil-stdlib` beside `coil-lang`:

```sh
roots="--root src --root ../syntax/src --root ../mir/src --root ../../../coil-stdlib/src"
coil test tests $roots
coil --allow-read --allow-write --allow-env $roots tools/dump.coil -- --prelude ../../compiler/src/prelude FILE.coil
cargo build --release -p coil
cargo build --release -p compiler --example mir_section --example compile_time
python3 tools/compare.py --every 10
python3 tools/programs.py /tmp/programs && python3 tools/compare.py /tmp/programs
python3 tools/errors.py
python3 tools/bench.py
```

`compare.py` gives the corpus to both compilers. The typed trees must be equal,
the verifier must take the MIR, and each program must print the same with that
MIR in place of the Rust compiler's. A function takes the place of the one
with the same parameters and result: of `name$words` where `name` takes its
enums as objects. Where there is no such body it is put beside it, as
`name$coil`, for our other functions to call. A program that leaves objects
behind where the Rust compiler's does not is a difference too.
MIR text is not compared: the Rust
compiler folds constants even at `-O 0`. `programs.py` writes random programs of
objects for it, to find missing copies and wrong counts. `errors.py` compares the errors on the
`compile_fail` files: the code, the message, the place, the label and the help. Those that
differ on purpose are in `tools/errors_known.txt`, with the reason. After a wrong import this
compiler stops at that mistake, without the ones that follow from it. With `--warnings` it
compares the warnings instead, of any files. They are found in `compiler::warn` (what never runs,
bytes that wrap, constants that may change) and `compiler::lost` (writes to a copy that nothing
reads), and `#[allow(CODE)]` takes them away.

A program may do only what is allowed: `compile` takes a `Permits` (`compiler::grants`) that
allows nothing by default, and the tools take the flags of `coil` for it (`--allow-net`,
`--allow-dload m`, `--allow-memory=a/b`, `-A`). With `--file-flags` the `// @flags` line of the
program counts too, which is for tests only: a program must not grant itself anything.

`tools/bench.py` times both compilers from source to MIR on generated programs.
With `--objects` those have classes, enums, strings and `Vec`s, and `--cost` adds the peak memory
and the instructions. Its numbers favour this one: the Rust compiler also checks classes, traits,
generics and effects, and compiles the runtime with every program.

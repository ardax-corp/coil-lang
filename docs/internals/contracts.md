# Contracts

`requires` and `ensures` clauses on functions and methods, `old(e)` in
`ensures`, `invariant` on classes and loops and `decreases` on `while`
loops, and clauses on trait methods that every impl inherits, checked at
run time (plan steps C0 to C2), tests generated from them (C3), and
`coil verify`, which proves them with an SMT solver (C4).

```coil
fn isqrt(int n) -> int
    requires n >= 0, "negative input"
    ensures result * result <= n
    ensures (result + 1) * (result + 1) > n
{
    // ...
}
```

## Syntax

Clauses come after `where` and `uses {…}`, in any number and order:

```
function_decl ::= … where_clause? effect_clause? fn_clause* (block | ';')
fn_clause     ::= ('requires' | 'ensures') expr (',' string)?
while_loop    ::= 'while' expr (('invariant' | 'decreases') expr (',' string)?)* block
for_loop      ::= 'for' pat 'in' expr ('invariant' expr (',' string)?)* block
class_decl    ::= 'class' name type_params? ('invariant' expr (',' string)?)* '{' fields '}'
```

A loop parses its clauses with the expression parser it already has
(`Pratt::contracts_with`): building a fresh one inside an expression
recurses without end. A clause's span runs from its keyword to the end of
its expression or message.

`requires`, `ensures` and `result` are contextual words, so code that names
a variable `result` keeps working. `coil fmt` puts each clause on its own
line, one level in, with the body brace on its own line
(`fmt_function_expr` in `coil-fmt`, ardax-corp/spool).

The AST keeps each clause as `parser::ast::Contract`: its kind, expression,
the expression's source text (the default failure message) and the
optional message.

## Typing

`Checker::infer_contracts` (`compiler/src/typechecking/infer/infer_fn.rs`)
types every clause after the body, with the parameters in scope. Each
clause must be a `bool`. In `ensures`, `result` is bound to the declared
return type (the whole `Result<T, E>` for a result-mode function). A
parameter named `result` on a function with `ensures` is an error, and so
is `ensures` on a `gen fn` for now. Clause nodes get their `NodeId`s after
the body's (`typechecking/id.rs`), in the same order the checker visits them.

A clause must have no visible effect: the HIR effect analysis
(`ModuleEffects::contract_violations`) reports E0413 when anything inside a
clause writes, does IO, mutates shared state or suspends. Reading memory is
not an effect, so a `pure fn` can carry contracts. Only the clauses that
are compiled in are checked, so `--contracts=off` skips this check.

## Checks

HIR build (`Cx::function` in `compiler/src/hir/build.rs`) lowers the clauses
when the contract level enables them:

- each `requires` becomes `if !(cond) { panic … }` at the top of the body;
- for `ensures`, every `return v`, including the error return of a `?`,
  becomes `return { let result = v; checks; result }`. A unit body that
  runs off its end gets the checks as its last statement.

The panic message is `contract violated: <keyword> <text> ("<message>") in
<function>`. An `ensures` panic is reported at its clause. A `requires`
panic blames the caller. Its `Builtin::Panic` carries a second argument, and
`emit_hir` turns that into `contract_fail` (HostInvoke **159**,
`HostOp::Task`, archive minor 35). The driver adds `, called from
<file:line:col>` from the frame below and prints no location of its own.
A call through a bound's dictionary reaches the method through the
instance's `$dict` adapter, a compiler-made body with no source location:
the caller is the first frame below that has one (#2503).
Calls of a function with a `requires` are not tiny-inlined
(`Compiler::caller_blame_fns`), and the HIR inliner refuses any body with a
`Builtin`, so the caller always has its own frame.

## `old(e)`

Inside `ensures`, `old(e)` is `e` as it was on entry. The checker types the
call as `e` (`Checker::in_ensures`); HIR build evaluates every `old(e)` into
a local after the `requires` checks (`Cx::old_values`) and lowers the call
to a read of it (`BodyBuilder::olds`, keyed by the call node's address).

## Loops

`Cx::checked_loop` runs the invariants, then the `decreases` checks, at the
top of every iteration, before a `while` loop's condition and before a
`for` loop takes its next item; a `for` loop checks its invariants once
more after the last item. An invariant therefore holds whenever the
condition is tested; a `break` skips the final check. `decreases d` keeps
the previous value in a temp: `d` must be non-negative and lower than last
time, or the panic says `(went negative)` / `(did not decrease)`. A `for`
loop takes no `decreases`: it ends when its items do. Loop clauses are typed
in the scope around the loop, so a `for` binding is not visible in them.

A loop whose clause reads a local the loop writes runs sequentially: auto-par
(`Scan::checks_follow_the_loop` in `hir/par/loop_par.rs`) does not chunk it,
since a chunk worker has only its own partial of the accumulator. A clause
over values the loop leaves alone is checked in every chunk.

## Class invariants

`class C invariant e { … }` is typed with `self: C` and the class's private
fields visible (`Checker::infer_class_invariants`). HIR build collects the
clauses per class (`class_invariants`) and checks them:

- on every return of a `pub` instance method of an inherent impl, like an
  `ensures` (private helpers may break the invariant for a while; `drop`
  and static methods are not checked);
- after `new C(…)`, as `{ let self = new C(…); checks; self }`, reported as
  `in new C`.

A violation is reported once, however many bodies check the clause.

### Facts

An instance of a `readonly class` never changes, so a clause that held when
it was built holds at every later read. The optimizer reads those clauses as
facts, which is only sound if no instance escapes the check, so a readonly
class's clauses are checked differently:

- after every `new C(…)` in any module (a class's clauses used to be checked
  only by a `new` in its own module), and at every contract level but `off`,
  `-O2`'s `requires` included;
- from a form any module can rebuild: `ClassFacts` in
  `typechecking/class_facts.rs`, which the checker records per class key
  (`Checker::class_facts`) and HIR build turns into checks (`checked_new`).
  It takes compares and `&&` / `||` / `!` over the object's `int` fields and
  integer literals. A class with any other clause gets no facts and keeps
  the old checks (defining module only, at `all`).

A read of a field that a top-level conjunct bounds below by zero
(`self.size >= 0`, `self.n > -1`, `self.k == 4`) gets `HirFlags::NONNEG`
whenever contracts are on. With it, `i < 0 || i >= self.size` lowers to one
unsigned compare ([mir.md](mir.md), "Compares"). `SharedBuffer` declares
`invariant self.size >= 0`. `--contracts=off` turns off both the checks
and the facts.

A call's result is a fact the same way when its function's `ensures` bounds
`result` below by zero (`ensures result >= 0`) and that clause holds at run
time: checked (`--contracts=all`, the default at `-O0` / `-O1`), or proved by
a complete `coil verify` proof of the entry module while `requires` are
checked. A clause that is only such a floor (`result >= 0`, `result > -1`,
`0 <= result`; `class_facts::is_result_floor`) is checked at every level but
`off`, `-O2`'s `requires` included, and even when proved: its check, inlined
with the function, is the edge MIR `range_fold` reads as a lower bound. `index_facts` (`nonneg_result_fns`) collects such free functions of
the module being walked (a name defined twice in it is left out), and a local
bound to a call of one by name (`let n = count(v);`) is non-negative until it
is assigned again, so `i < 0 || i >= n` is one compare.

There is no clause the compiler trusts without checking: a wrong one would
turn a range check into an out-of-bounds access.

### Covered checks

A checked clause is a branch in MIR, so what it holds decides the body's
own tests of the same values: past `requires n >= 1`, `if n < 1 { … }`
never holds and `n > 0` always does. MIR `cond_fold` ([mir.md](mir.md),
"Compares") folds those, and so does a caller's test of what a callee
ensures (`let p = pos(x); if p <= 0`), inlined or not. It folds only what
a check actually in the code proves: at `--contracts=off` nothing is.

The checker warns about such a test (E0157, "this check never holds" or
"always holds", `typechecking/covered_checks.rs`) at every level, since
the clause says the case cannot happen whether or not it is checked. The
warning is narrow so that it never names a test that can go either way:
`int` parameters and locals bound to a direct call of a function of the
same module that returns `int` and is declared once; clauses and tests
that compare one name with an integer literal (a clause's `&&` splits);
only `if` conditions among the body's own statements, up to the first
statement that may assign or rebind the name (a `match`, an `if let`, a
nested function or a closure parameter counts as rebinding).

## Trait methods

A trait method's `requires` and `ensures` hold for every impl of it.
`Pipeline::inherit_trait_contracts` (`pipeline_contracts.rs`) runs after
macro expansion, so derive output is covered too. For each impl method of
a trait method with clauses it:

- re-parses the trait's clauses as generated text
  (`CachedAst::parse_generated`), so each copy has its own spans, node ids
  and effect causes;
- renames the trait's parameters to the impl's, by position (a lambda in a
  clause is left alone, since its own parameters may shadow them);
- puts the copies before the impl's own clauses;
- records a `GeneratedRange` whose site is the impl method's header, so
  diagnostics and panic locations point there ("in code generated by the
  contracts of `Area::area`").

From there the impl method is checked like any function, with the
messages naming the trait's clause text. An impl may add `ensures` but not
`requires` (a caller that knows only the trait could not see it), which is
an error at the impl's clause. The trait is found by path, by `use`, in
the impl's own module, or as the only trait of that name. A trait's
default method body checks its own clauses as a function does.
`compile_src` takes the cached-file path for sources with a trait and a
clause, as it does for `#[`.

## Levels

`--contracts=all|requires|off` on `coil`, `coil test` and `coil dissect`
sets `Pipeline::set_contracts`. `all` adds `ensures`, `old`, invariants and
`decreases` to `requires`; a readonly class's invariants are checked at
every level but `off` (see "Facts" above). With no flag the build profile
decides: `dev` (the default of `coil FILE`, `compile` and `test`) checks
everything; `release` and `size` (`coil package`'s default) check only
`requires`: cheap entry checks that protect a library from its callers.
Under a raw `-O` level, `-O0` and `-O1` check everything and `-O2` and
above only `requires`. The level reaches HIR build through
`hir::set_contract_level`, set at the start of every compile.

## Generated tests

`coil test` turns contracts into test cases: each function with a
`requires` or `ensures` is called with random arguments, and a failed
`ensures` (or any other panic) fails the case with the arguments that
caused it.

```text
> Test "contract: clamp" failed: clamp(x = 0, lo = -1, hi = -1): contract violated: ensures result >= lo && result <= hi in clamp
```

### `arbitrary`

`compiler/src/prelude/arbitrary.coil` is embedded as module `arbitrary`
(`<coil>/arbitrary.coil`, like `task`):

| Item | Meaning |
|------|---------|
| `Gen` | seeded xorshift source; `size` bounds values (ints in `[-size, size]`, lengths up to `size`), `depth` tracks nesting |
| `Gen::new(seed)`, `g.resize(n)`, `g.below(n)`, `g.int_in(lo, hi)`, `g.one_in(n)`, `g.len()`, `g.enter()` / `g.leave()` / `g.deep()` | building blocks for instances |
| `trait Arbitrary<T> { static fn arbitrary(Gen g) -> T }` | instances for `int`, `byte`, `bool`, `float`, `string`, `Vec<T>` and `Option<T>` |
| `any(g)` | `T::arbitrary(g)`, `T` chosen by the expected type: `let v: Vec<int> = any(g);` |
| `#[derive(Arbitrary)]` | after `use arbitrary::Arbitrary`: a class draws each field, an enum picks a variant and draws its payloads |

Ints avoid huge values, so a case does not end on an int overflow panic
in the code under test. Below `deep()` (depth 4) collections are empty
and derived enums take their first variant without payloads, so recursive
types end. A derived class value may break the class's `invariant`; such a
class needs a hand-written instance. The derive is a macro of the module
itself, so macro resolution follows `use` into embedded modules
(`Pipeline::resolve_macro`).

### Cases

`Pipeline::add_contract_tests` (`pipeline_contract_tests.rs`) runs after
trait contracts are inherited, when `set_contract_runs(n)` is above 0
(`coil test --contract-runs`, default 100), tests are included and the
contract level is not `off`. For the entry file it picks every function
and `pub static` method that:

- has a `requires` or `ensures`, no type parameters, and is not a `gen fn`;
- takes only parameters whose types have an `Arbitrary` instance: the
  primitives, `Vec` / `Option` of such types, and types with an
  `impl Arbitrary` anywhere in the program (derived ones included);
- lives in a file without `fn main` (test cases cannot share a file with
  it).

Instance methods are left out: their receiver must keep the class
invariant. Each target gets `test("contract: f") { … }`, parsed as
generated text with the function's header as its site, plus one aliased
`use arbitrary::{…}` at the top of the file. The case:

1. seeds a `Gen` from the case name (the same arguments every run) and
   grows its size with the calls made, so the first failures are small;
2. draws each argument with `any`, and draws again while a `requires` is
   false (at most ten draws per call over the whole case);
3. calls the function in a child task (`arbitrary::run_case`), so a panic
   comes back as a message instead of ending the job;
4. on a panic, fails with the arguments: primitives and types with a
   `Show` instance print their value (strings quoted, `Vec` / `Option` of
   those via `show_vec` / `show_option`), anything else prints its type.

A function with no parameters is called once. Draws are not shrunk.

### Effects

Random arguments must not delete files or open sockets. Codegen asks the
HIR effect summary of the target (`Compiler::contract_case_allowed`) when it
emits a generated case: anything visible besides `read` and `mutate` (or a
call through a function parameter) and the case is dropped from the
runnable cases in `finalize_bodies`. Its body is still emitted and listed
until then, so labels and node ids stay in step.

### Project sources

Contracts usually sit in `src/`, which the test root only imports. While
compiling a test file, the pipeline lists the other modules that would get
cases (`Pipeline::contract_sources`). The runner keeps those under the
current directory, outside the test root and `.deps/`, and after the suite
compiles each as the entry (`contracts of N project files`). A file outside
the test root runs only its `contract: ` cases, never its `main` or its own
`test` blocks; none left is `Compiled::Nothing`.

### Mutation testing

`coil mutate`'s baseline is a `coil test` run, so the generated cases cover
project lines like any test and a mutant that breaks an `ensures` is killed
by them (`killed … (src/mathx.coil: contract: twice)`). Clauses themselves
are never mutated: the site walker does not visit them.

## Static verification

`coil verify FILE` (`coil-verify`, which [spool](https://github.com/ardax-corp/spool) builds in `tools/coil-verify`) proves clauses instead of
testing them. It compiles the file with every check on, captures the entry
module's HIR (`compiler::verify::start_verify_capture`), and turns each
reachable contract panic into an SMT-LIB query (`compiler/src/verify/
encode.rs`) for an external solver: `z3 -in` on PATH by default,
`--solver PATH` otherwise. `unsat` proves the check
can never fail.

```text
proved   clamp: ensures result >= lo && result <= hi  [a.coil:5:5]
FAILED   calls_half: call to half: requires x >= 0  [a.coil:15:12]
         counterexample: x = 0
unknown  sum_to: invariant s >= 0  [a.coil:9:17] (possible counterexample n = 1)
```

Only failed and not-proved checks are listed, then the summary; `-v` /
`--verbose` lists every check (as above) and repeats the ones not proved
after the list. On a terminal a progress bar counts checks on stderr while
the solver runs.

Exit status 1 when a clause has a counterexample, or with `--strict` when
one is not proved. Each index into a `Vec` or string is also a goal; the
summary counts them (`3 of 4 index bounds checks proved`) and `--bounds`
lists them.

### Proof file

`coil verify FILE` writes `FILE.proof` (`--no-proof` skips it; a `--fn`
run never writes one). It records the compiler version, a hash of the
source and every proved clause and index (`compiler/src/verify/proof.rs`).
A build of `FILE` (`Pipeline::compile_src_from_file`) loads it while the
hash still matches, and HIR building:

- drops each proved `ensures` and `invariant` check (function, loop and
  class), keeping every `requires`. The proof assumed the function's own
  `requires` and its callees' `ensures`, which are themselves checked or
  proved;
- marks each proved `Vec` / array index `IN_BOUNDS`, so it lowers
  unchecked. Only when every contract goal of the file was proved
  (`complete true`) and `requires` are checked: at `--contracts=requires`
  the callee `ensures` an index proof assumed are not checked at run time.

An edited file, a new compiler (`FORMAT` in `proof.rs` is bumped when what
a proof means changes) or a damaged proof is ignored, never trusted.

### Encoding

Symbolic execution over the HIR body: a state maps locals to terms under a
guard (the condition for execution to reach that point). `if` and `match`
run each branch under its condition and join with `ite`. `return`, `break`
and panics end their path. Every term is bound by a `define-fun`, so joins
share their operands and do not copy them.

- Values:
  - `int` is a 64-bit bit-vector. Int `+ - *` and negation trap on
    overflow, so a path that goes on assumes the exact result fits.
  - `bool` is `Bool`. A `byte` is a bit-vector below 256.
  - `Vec<int>`, `Vec<byte>` and `string` are a length plus an array of
    items. A length is below 2^48.
  - Records, tuples, class instances and enum values are objects. A
    field read is remembered per object until something may write it; a
    field write forgets that field of every other object (it may be the
    same one under another name). An enum's tag and payload are `$tag` and
    `$Variant.field` fields, which never change. A `match` reads what its
    arms take apart once, so every arm and the code after the match agree.
  - A state carries a heap generation, renewed wherever fields are
    forgotten (a field or sequence write, a call or loop that may write, a
    join of two states with different generations). The value made up for
    a field's first read is kept by object, field and generation, so a
    read on the other side of a branch (the right of `&&`), or after a
    join that dropped it, sees the same value.
  - An instance of a `readonly class` (`Checker::is_readonly_class`, passed
    to `verify_module`) is frozen (`Enc::frozen`): no write can change its
    fields, so calls, loop heads and field writes keep what is known of
    them, like an enum's payload (#1560). A sequence a frozen field holds
    may still change through another reference, so it is forgotten as
    usual, and so are the fields of an ordinary object one holds. A
    `readonly C` parameter of an ordinary class is not frozen: the caller
    may hold a writable alias of it.
    spool's `tools/coil-verify/tests/fixtures/readonly.coil` has the cases.
  - Floats and anything else are fresh constants.
- Own `requires`: the function's own checks end their failing path without
  a goal, so they are assumptions.
- Calls:
  - A call to a function of the same file, or to a method `x.m(…)` of a
    class declared in it (`C::m`), is modular. Its `requires` is a goal at
    the call (`call to f: requires …`), and its `ensures` hold of a fresh
    result. A callee that may write forgets every field and sequence.
  - `len` and `Vec::push` are modelled.
  - Any other call gets a fresh result and forgets every sequence and
    object field it could reach.
- Panics: indexing outside `0..len`, division by zero and `MIN / -1` panic,
  so a path that goes on excludes them.
- Writes and aliasing: a write through one sequence is seen through its
  aliases, and every other sequence forgets its contents.
- Loops are cut at their head:
  - The leading checks (`invariant`, `decreases`) are goals on entry.
  - Every local the body assigns becomes fresh, the checks are re-run as
    assumptions, and the body runs once from there.
  - Each path back to the head must re-establish them.
  - A `for` loop over `lo..hi` or a sequence binds its variable within
    range. Its exit is any state where the clauses hold.
  - `decreases` is reported as skipped: termination is not checked.
- Exact counterexamples: a query is `exact` when nothing on the way was
  made up. Only an exact model is reported as `FAILED` with a
  counterexample. Any other model is a "possible counterexample" of a
  clause that is not proved: the invariant may just be too weak.

Not yet: floats, termination (`decreases`), proofs across files, and the
fields `new C(…)` sets (a fresh instance's fields are unknown, so a
caller's `call to f: requires c.x > 0` after `new C(1)` is not proved).

### Readonly class fields: measurements (#1560)

spool's `tools/coil-verify/tests/fixtures/readonly.coil`: 0 of 9 goals proved before, 5
after, and the proof drops 4 checks (two `ensures` across a call, the
loop's `ensures` and its invariant). Of the 5, `span` (a field read only
on the right of `&&` in its `requires`) needed the generation fix alone;
`fill`'s `ensures` needed it too; the other 3 need frozen fields. The 4
not proved are the negative cases: a plain class written by a callee, a
plain class across a call that may write, a `readonly` view of a plain
class, and the length of a `Vec` a readonly class holds.

Run time of a build that drops the proved checks: a 999-iteration loop,
called 20 000 times, whose invariant reads two readonly class fields and
whose body calls a function that writes a field of another object
(`--contracts=all` and `-O0`, release build, 11 runs, 4-core container).
Min / median, s:

| | with proof | without |
|---|---|---|
| `--contracts=all` | 1.651 / 1.731, 1.772 / 2.085 | 1.713 / 1.774, 1.632 / 1.923 |
| `-O0` | 2.580 / 2.752, 2.568 / 2.932 | 2.631 / 2.941, 2.518 / 2.648 |

Two rounds each: a wash within noise. The invariant is three compares
next to a call per iteration, so dropping it is not measurable here; the
gain is in what is proved. Default `-O2` builds do not run `ensures` or
invariants at all, so they are unaffected.

## Elsewhere

- The macro model's `FnDecl` has `requires` / `ensures` (each clause as
  written after its keyword) and `contract_clauses()`. `with_name` keeps
  them.
- `coil-lsp` hover shows a function's clauses.

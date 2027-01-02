# Copy-on-write across calls

How `hir/cow.rs` treats arguments and results at a call (#2206). The
[ownership count](memory.md#copy-on-write-from-the-count) matters alongside
the shared flag. An ordinary shared value can be updated in place again
when only one owner remains. View classes are covered in
[view-classes.md](view-classes.md).

## Which aliases observe a write?

Take `let snapshot = xs` and `let held = first(xs)`, where `first<T>`
returns `xs[0]` by value. Each row starts with those bindings.
The element is either an ordinary copy-on-write class or a `shared class`.

| Operation | Ordinary element | Shared element |
|---|---|---|
| A generic callee calls `xs[0].increment()` | Only `xs` sees the increment | `xs`, `snapshot` and `held` all see it |
| `held.increment()` | Only `held` changes | All three see it |
| `first(xs).increment()` | The temporary changes and is discarded | All three see it |
| Replace `xs[0]` | Only `xs` sees the replacement | Only `xs` sees the replacement |

The vector owns the slot. Replacing the slot leaves other copies of the
vector alone, even when the old element has shared identity. Conversely,
two names for a shared owner see the same vector field, while a vector
saved separately before the write keeps its old slots.

[The mixed element tests](../../tests/memory/cow_shared_elements.coil)
exercise both directions, including a row with one field of each kind.
Run them on both engines with the default clone budget and again with
`--clone-budget 0`. Specialization must preserve which aliases see a write.

## Summary bits

`hir/effects.rs` `Summary` carries, per parameter `i`:

| bit | meaning | set by |
|-----|---------|--------|
| `mutates` | the callee may write through the parameter (inout: the caller's place sees the write) | effects walk |
| `keeps` | the parameter's object is stored past the call (field, element, capture, `yield`) | `cow::keeps` |
| `returns_arg` | the result may be the parameter's object itself | `cow::keeps` (`return p`, through `let x = p` and calls that return their argument) |
| `returns_inner` | the result may be an object held inside the parameter (`return p.f`, `return p.xs[i]`) | `cow::keeps` via `inner_params`; for a result of a bare type parameter, also every parameter the result may reach (`returns`, `escapes`) that is not a bare type parameter itself |
| `opaque_args` | the parameter reaches code not known here (a trait call on a type parameter, a function value) | `cow::keeps` |

Code that is not known (`ArgUse` `unknown`: a function value, a trait
call through a dictionary) counts as returning and writing every
argument, with `inner` set for every argument. The rewrite reads a
call's summary as the solver does (`ProgramEffects::call_summary`): a
function by its def, a static method (`H::wrap(s, i)`), whose def names
no function summary, by its body's name (#2222). Before #2222 such a call
was unknown, so its argument was made unique before every call and its
result shared, a copy per call once the argument was shared.
A function value writes no argument that its type takes `readonly`
(`fn_type_readonly`), and nothing it is given can be written through an
enum, tuple or `Option` that holds no object. Before that, `h.read(m)`
with `read: fn(readonly M)` copied a shared `m` at every call.

### Writes through a bound (#2921)

A body that writes a parameter only by passing what it reaches to a trait
method through a bound (`Blend::blend(self.values[0], ..)` in
`impl Track<T: Blend>`, `w.write(buf)` on `W: Write`) writes it only when
the impl the call site's type arguments pick writes that argument. The
summary keeps such writes apart: `bound_writes` lists them as
`(parameter, callee, argument)`, and `bound_only` holds the bits of
`mutates` that nothing else sets. Each call site (`resolve_bound_writes`,
in the effects walk and in `ProgramEffects::call_summary`) looks up the
impls of the method among the instances the checker picked for the call.
It clears the parameter when none of them writes that argument. A call
that passes on a bound of the calling body (`forwarded_dicts_at`) hands
the write to that body's caller in the same way. Everything else keeps
the write, including an impl body not known here (a builtin's) and a trait
among the bounds' superclasses that has the method but no instance on the
call. So `t.sample(0.5)` on a `Track<P>` of a `readonly class P` neither
copies a shared `t` nor writes it, and a `Bump` impl that writes its
argument still does (`tests/effects/bound_call_on_values_from_self.coil`).

### Writes by a function the caller passes (#3737)

`map` calls `f(xs[i])` with `f` of type `T -> U`: whether that writes `xs`
depends on the function passed. The body records it as a bound write too
(`BoundCallee::Param(k)`: the function in parameter `k`), and the call site
decides it (`fn_write_at`): dropped when the function takes the argument
`readonly` or by value, or when it is a named function, a lambda or a local
bound once to one whose own summary does not write it; passed on when the
argument is the calling body's own function parameter at an open type; kept
for a function not known here. So `xs.map(bump)` writes `xs`, which is made
unique first, and a copy saved earlier keeps its old elements, as with the
non-generic form. `xs.map(look)` copies nothing.

The function called need not be the body's own parameter (#3744,
`fn_source`). A `let` that renames a parameter stands for it. A lambda that
captures it records `BoundCallee::Capture`, which the body holding the
lambda reads as its own parameter (`fn_write`). Anything else, a function
held in a field among them, is `BoundCallee::Open`: it counts as writing
what it gets at every call further out, except where the argument's type
rules it out (`open_write_at`: a `readonly` or by-value type, or a `Vec` of
one when only elements are passed). None of these is ever an E0107: the
function's type takes a `readonly` value as `readonly`.

The summary of a trait method called on a `Vec` or an array is the one of
the impl the checker picked (`impl_summary`); without it the call read as
one that writes nothing, and the method's `xs.push(..)` reached every copy
(`tests/memory/cow_callback_element_writes.coil`).

### A call on a trait value (#3724)

`s.area()` on an `s: Shape` may run any impl, so it writes what the trait does not declare
`readonly`. The program's last module (`ProgramEffects::set_last_module`, the entry file) knows
every impl: there the call writes only what some impl's body writes (`trait_value_mutates`), and a
receiver every impl only reads keeps its other owners without a check. An impl with no body seen
counts as writing. Earlier modules go by the declaration. So does a body's own summary in every
module: what a `readonly` value may be passed to (E0107) does not depend on the impls a program has.

A trait value is a tuple of the value and its dictionary, and the copy-on-write object is the value
inside it. A share or a unique of the place is the value's (`existential_cow`), never the plain
in-place op on a field or an element, and a container's copy marks the values its trait values hold
as shared (`share_packed` in `rt.coil`, #3747).

## The callee

A `return` of a parameter, or of a parameter's field or element, does
not share: `Plan::store_result` records the value as stored and leaves
the share to the caller. Coroutines keep the old rule (they share what
they hand back), since a resumed frame outlives the call. For the same
reason a coroutine's parameter is never the caller's place (#2662): its
writes run on `resume`, after the caller has its value back, so the body
makes the parameter unique where it writes it, as a local.

A parameter written in place for the caller (an `inout`: `mutates`, not
reassigned, not a coroutine's) is copied eagerly wherever the body stores
it, so storing the parameter itself does not keep the caller's object:
`cow::keeps` leaves its `keeps` bit clear for such a store
(`copied_params`). The caller then passes its place and the callee's
writes reach it (#2850; before, the caller treated the argument as a store
and an `inout` argument was an eager copy, so a callee that kept and wrote
it wrote the copy). A store through an alias (`let q = p`) or of a value a
call hands back still counts as a keep.

### Shared generic bodies: the `kinds` word

A shared generic body holds a value of a type parameter `T` (or `F<A>` over
a type parameter `F`) as the ground type's word, which may be a scalar or an
object, so it cannot tell on its own whether a share or a unique applies, and
a unique replaces the word. It reads that from its `kinds` word (#2506,
`codegen/kinds.rs`): bit `i` set when type parameter `i` is a type `cow_ty`
holds copy-on-write at the call (a class instance, a `Vec`, an array; not a
scalar, `string`, `Option`, tuple, enum or function). `Lower` emits both ops
on such a word under a test of the bit (`guarded_cow`), so a body pays a
test and a branch, and the op only where the type is an object, as its
per-type clone does. A `for mut` binding of an item of an array of `T` is
made unique and stored back in its array under the same test, as a clone's
loop does to each item at an object type (#2836). A body with no bit for the
variable (a cleanup pad, an outlined helper) emits no op. Native code sets a share's flag inline, with no
call ([native.md](native.md), "Inline share"), so a body whose type is a scalar
pays the test alone. The bits past the mask carry a sentinel the
entry checks in debug builds and under `COIL_MIR_VERIFY`, so an edge that
does not pass the word fails loudly.

Where the word comes from:

- a shared generic free function or inherent method takes it after its
  dictionaries, its scheme's type parameters (`Scheme::bounds`) in order;
  a class's `drop`, which the runtime calls, takes none;
- a trait method reads it from its dictionary, which carries a `kinds`
  word after its methods (the trait's parameters, then the instance head's
  type variables; [dictionary-passing.md](dictionary-passing.md)): a
  default body and a generic-head instance's method read it at entry. A
  trait method with type parameters of its own (`fn visit<W>`) takes their
  word after its own bounds' dictionaries at every entry of it: the shared
  one, a per-type clone, the `$dict` adapter, a forwarder, a clone's thunk;
- a lambda captures its body's word after the dictionaries;
- a `PolyFn` value captures it after its dictionaries: the word at the type
  it is read at. A type parameter left open there (the value is an argument
  a `forall` parameter takes, or a local bound from the function) gets its
  bit from each call (#2621). A call through a `forall` parameter or such a
  local passes, last, one bit per type variable of the type it sees (the
  `forall`'s, or the function's own), in order of first appearance in that
  type, and their count at bit 56 (`common::KINDS_CALL_COUNT_SHIFT`); bit 63
  is clear, so it is no entry's word. A call made at the calling body's own type parameter forwards that body's bit for it (#2652). Where the value is made, the checker
  has recorded the `forall` type it is passed to (`rank_n_arg_at`), and
  each open type parameter captures a `common::kinds_from_call(n, to, from)`
  word after the `kinds` word: the runtime's call of a function value (`apply` in `rt.coil`) sets bit `to` when the call's word counts `n`
  variables and has bit `from`, and passes no word for it. A type and one
  that renames it into another declared order list their variables in the
  same order, so a value passed on to a `forall` of another order keeps
  its bits. A local bound from a generic function and read as a
  value (passed to a `forall` parameter, returned, stored, captured, sent)
  is the function's value made at that read, as its name would be (#2637,
  #2658). A `forall` parameter passed on to a
  `forall` that is not its own type renamed (a less general one) is refused
  (E0801 `forall-relay`): the value cannot read that type's order (#2637). A
  function value read at a ground type captures no such word.

A ground call passes a constant; a shared caller forwards its own bit for a
type parameter and a constant for a type with a known head (`Vec<T>` is 1,
`Option<T>` 0); a partial application fills it as its last parameter.

Since the body shares exactly what a clone shares, a result of a bare type
parameter it hands back from a call (`return c.get()`) is shared there as in
a clone (#2502). Compiler-made glue (`==`, `Show`, `hash`) plans no op on
an open word and takes no word.

## The caller

For each argument `a` of a call `c` (`Plan` `HirKind::Call`):

- `kept`: share `a` (it now has a second name).
- `returned`, `c`'s result is a copy-on-write value, and `a` is not moved
  into the call:
  - opaque code: share the result after the call (lazy; the writes the
    callee made are done),
  - a known callee that writes `a`: an eager copy of the result (one copy,
    decided 2026-11-02),
  - otherwise: share `a`.
- `inner` on an argument that may hold objects (not a scalar, `string` or
  function) and is not moved in: share the result, unless the caller only
  reads it.

`moved_into_call` decides "moved": a temporary argument (a call result, a
new object, a literal), the last read of a local that owns its object, or
a place the result is assigned straight back to (`l = f(l)`,
`self.f = g(self.f)`, `a[i] = h(a[i])`). For a place, the root and every
index must be plain locals (not borrowed or captured), indices must be
literals or the same place on both sides, and nothing else in the call
may read the root or an index.

`read_only_result` is a result dropped as a statement or by `let _`, or
an operator operand.

## Consequences

- `v = f(v)` and `self.items = f(self.items)` copy nothing.
- An entry-style chain, `m.entry(k).and_modify(f).or_insert(init)` with
  the result dropped, copies nothing.
- A returned parameter may be the same object as the argument (values
  only; nothing observes identity).
- A generic trait call whose result the caller then writes copies once
  per call (the result is shared because the dictionary call is opaque).

## Bindings

A binding (`let r = …`, an assignment, a pattern) is a second name for each
place its value may come from, through block tails, `if`, `match` and `??`
(`view::value_places`). `Plan::new` shares such a place unless

- it is moved: the last read of a local that owns its object, or of a `match`
  binding that takes the payload out of a value nothing reads again
  (`payload_moved`), or
- the binding only reads: nothing writes through it, and while it holds the
  value nothing writes the place, whichever name the write goes by
  (`names_of`: `b.a` for `let a = b.a; let r = a;`).

A variable that a loop assigns but does not declare may hold its value into
the next round, so there the whole loop counts (`Facts::name_span`).

A call's result handed on as an argument that is written (`grow(v,
first(b))`) is shared before the unique, so the write goes to a copy. Only a
call with no summary (an `extern`) gets the object itself: `c_fill(buf.bytes(),
n)` fills `buf`.

Tests: `tests/memory/cow_branch_names.coil`,
`tests/memory/cow_loop_round_names.coil`,
`tests/memory/cow_inner_result_argument.coil`.

## `use (mut x)` captures

A `use (mut x)` capture of a copy-on-write value is a borrow of `x`'s
object for as long as the closure lives (#2787), under the E0149 rule of
`let w = mut x` (`Plan::check_borrows`): while it lives, a second name for
`x` (a `let`, a store, an argument a callee keeps) is a copy made there (see
"Pinned objects") and `x` is not replaced.
The closure's life (`closure_life`) runs from the lambda to the last read of
any local holding it (`let f = …`, copies of `f`, closures capturing `f`, to
the end of the body for a `defer` capturing it) and through any call that
takes it without keeping it. A closure that is returned, stored (a field,
an element, a value built around it) or passed to a call that may keep it
(`kept` or `opaque`: a spawned task, a partial application) holds the
borrow past the body: the capture is E0149 itself. Before, a share during
the closure's life went unreported, and the next write through `x` copied
its object while the closure kept the old one. State a kept closure shares
belongs in a `Ref<T>` or a `shared class`. Tests:
`tests/memory/capture_borrow_in_step.coil`,
`tests/memory/borrow_second_name_copies.coil`,
`tests/memory/compile_fail/capture_borrow_*.coil`.

## `defer` captures

A `defer` is no closure: its body runs at the end of the scope it is declared
in, in the same frame. `defer use (mut d)` reads and writes the variable `d`
when it runs (an assignment after the `defer` statement is seen), and
`defer use (d)` works on a copy taken when the statement runs (`hir/build.rs`
binds a local to it). So neither is a borrow of an object over a span, and
E0149 has nothing to check: a write through the capture, in the deferred body
or after the statement, is a write to that local, made unique as any other
write, and the copy is written back to the variable (#2830). Before, every
write to a local a `defer` captured skipped the local's unique: a write showed
through another name sharing the object (`let d = c; defer use (mut d) {
d.x = 7; }` changed `c`), and a `use (d)` copy's write reached the outer `d`.
Test: `tests/memory/defer_capture_writes.coil`.

## Call results that may be a borrowed object

While a borrow lives, a call's result that may be the borrowed object, or an
object holding it, is a second name like a `let` of the place (#2818), E0149
where it is bound, stored or passed on (to a call that keeps it, hands it
back or hands it to code not known here). Before, nothing recorded such a
result as a store, so the borrow's in-place writes showed through it. A
result may be the object when the call is given the borrowed place or a
holder of it (a place rooted at the borrow's source whose steps lead to the
borrowed one) and
- the call may hand the argument back (`returned`: opaque code, or a known
  callee whose summary has `returns_arg`), or
- its result may be an object inside a holder (`inner`, `returns_inner`), or
- it writes a holder and hands it back: the eager copy of the result still
  holds the borrowed object.

Reading a field or element of the result counts the steps: `g(d).c` may be
`d.c`. A result that cannot be one is no second name: a scalar or `string`,
a fresh result (the summary's `shared_ret` clear), a result only read
(dropped, an operand, a receiver a call only reads), an object inside the
borrowed one (the borrow makes it unique before writing it), and the eager
copy of the borrowed object itself. Code not known here given the borrow
local itself (`g(w)`), or an `inout` parameter, that is written after the
call (later in the body, or in a loop around it) hands back a copy (an eager
copy of the result, as `let r = w` copies), since a write through either is
never tested; a result only read is not copied. Tests: `tests/memory/borrow_call_results.coil`,
`tests/memory/compile_fail/borrow_{opaque_result,inner_result,inner_result_stored,holder_returned_written}.coil`.

## Code not known here given a borrowed object

Code not known here (a function value, a trait method called through a
dictionary or on an existential, a known callee that hands its parameter to
such code: `ArgUse` `opaque`) given the borrowed object, a holder of it, or
the borrow itself may keep it: a second holder, which shares the object
where it stores it, while the borrow's writes are never tested (#2825). It
is E0149 at the argument when a write through the borrow, a write through
the source to the borrowed object or a holder of it, or a call of a
`use (mut a)` closure that borrows it may run after the call while the
borrow lives (later in the body, or in a loop around the call that does not
also start the borrow; a `for mut` binding is a new borrow each pass).
Before, `k(h, a); w.x += 10` with `k` a function value that stores `a` in
`h` showed the write through `h`. With no write after the call nothing can
show, so a generic body calling a mutating trait method on a `for mut`
binding (`for mut t in v { t.reset(); }`) stays legal, as does an object
inside the borrowed one (the borrow makes it unique before writing it).
Tests: `tests/memory/borrow_opaque_args.coil`,
`tests/memory/compile_fail/borrow_opaque_{kept,holder_kept,dict_kept}.coil`.

## Writes through a borrowed source

The shared flag is sticky: nothing clears it when the second name dies. A
callee that only walks its parameter (`for p in m` over a map: `iter()`
stores `m` in the iterator, which shares it) keeps nothing past the call,
so its summary's `keeps` bit is clear and E0149 lets a borrowed object be
passed to it, but the object comes back flagged. A write through the
borrow writes in place (the borrow is in `inout`), while a write through
the source (`a` after `let w = mut a`, or the outer `a` of a `use (mut a)`
closure) made it unique, copied it and left the borrow on the old object
(#2816).

`Plan::hold_borrowed` treats the source as the borrow does: a write whose
path runs through a borrowed place while the borrow lives (the span E0149
checks) leaves the borrowed object, and each object holding it on the way
from the root, without a unique; objects below the borrowed one are made
unique as before, and the copy is written into the object both names
share. This is sound for the reason a borrow's own in-place writes are:
the borrow made those objects unique where it began, and while it lives
E0149 refuses every second name for them (a `let`, a store, an argument a
callee keeps or hands to code not known here, a capture), so a flag there
can only come from a holder that died with the call that made it. The
same reasoning already leaves a fresh local that nothing keeps without a
unique (`fresh_locals`). Writes keep their unique where a holder E0149
does not see may exist: inside a `for` over an iterator (not an array,
tuple or range), whose iterator holds its iterable while the body runs;
and for every borrow of a root when, during one of them, the borrowed
object or one holding it is handed to code not known here (`opaque`), a
holder of it is passed to a call whose result may be an object inside it
(`inner`), or a `use (mut a)` closure's body keeps, returns or hands its
capture to such code (`Facts::loose_captures`). An iterator or generator that outlives the
call (`let it = a.iter()`, `let g = values(a)` for a `gen fn`) is kept,
so it stays E0149 while the borrow lives. A flag left by a walk still
costs one copy at the first write after the borrow is done, unless the
source is a fresh local (below, "After a walk"). Tests:
`tests/memory/borrow_iterating_callee.coil`,
`tests/memory/compile_fail/borrow_iterator_kept.coil`,
`tests/memory/compile_fail/borrow_generator_walk.coil`.

## Writing what a `for` walks

Every `for` walks the value its iterable had when the loop began. A `for`
over an iterator (`ForInKind::Custom`: `into_iter`, then `next`) gets that
from its iterator, which holds the collection (`into_iter` stores it, which
shares it), so a write to it in the body copies it and the loop goes on over
the old object (#2819). A `for` over a `Vec` or an array (`ForInKind::Array`)
is an index loop that reads the length once and each element from the
object it started on; where its body may write that object
(`walk_written`: a write whose path from the iterable's root leads to
it, below it or to an object holding it, a call that may write one of those,
code not known here given one, a write through a borrow of the root other
than the loop's own `for mut` binding; over a `static`, a call that may write
a `static`), the loop takes a share of its iterable at its start, so the
first write copies it once (#2827). A parameter written in place for the
caller (an `inout`) is the caller's place, and its writes are never tested:
a loop over one whose body writes it walks an eager copy, over a `Vec` or an
array and through an iterator alike (#2826; before, an iterator over a map
parameter the body grew found each new entry, and the loop never ended),
while the writes reach the caller's object. A walk that keeps its iterable
(`walk_keeps`) stores it, which copies an `inout` already.
A loop whose body cannot write its iterable takes no share and costs what
it did (every `examples/` and `examples/perf` archive is unchanged).
A write in such a loop whose root is the iterable's root keeps its unique on
a fresh local too (`Plan::walked`; `fresh_locals` would skip it), or the
write would go into the object the loop walks: a user iterator over a
growing `Vec` never ended. Past the loop its other holder is dead, so a
fresh local's later writes still need no test. Bench:
`examples/perf/cow_walk_write_vec.coil` (one copy per walk).

While a borrow lives, the loop is a second holder of what it walks. A
`for` (over an iterator, a `Vec` or an array) whose iterable is the borrowed
place, one holding it, or the borrow itself (`for p in w`), whose body writes
what the loop
walks (a path from the source that leads to the walked object or below it,
any write through the borrow, or a call of a `use (mut a)` closure that
borrows it), is E0149 at the iterable: a write through the source would
copy the object away from the borrow, and one through the borrow would
change what the loop walks (before, `for p in a { w.insert(…) }` never
ended). It is refused rather than given a meaning because the iterator's
old object and the borrow's object cannot both be the one value. A walk of
an object inside the borrowed one (`for p in a.m` while `w = mut a`) is a
second name below the borrow, which writes make unique first, as for any
other second name. A walk whose body writes nothing it walks, or one after
the borrow's last use, is fine; so is a loop's own `for mut` binding, which
writes the element it is bound to. That binding borrows an element of the
iterable (its place is the iterable's with one element step), so a second
name for an element while it lives (`let b = a[0]`, `vs.push(a[0])`, a
keeping or opaque callee given one) is E0149, as for `let w = mut a[0]`;
before, it went unreported and the binding's writes showed through it
(`tests/memory/for_mut_element_names.coil`,
`tests/memory/compile_fail/for_mut_element_*.coil`). A `for` over a `Vec` or an array binds
elements, not a second name for the iterable: a read-only walk over a
borrowed `Vec` is legal, as over a borrowed map. Tests:
`tests/memory/for_walk_writes_iterable.coil`,
`tests/memory/for_array_walks_old_value.coil`,
`tests/memory/compile_fail/borrow_for_*.coil`,
`tests/memory/compile_fail/capture_borrow_for_*written.coil`,
`tests/memory/for_walk_inout_param.coil`.

## After a walk

A walk shares what it walks (`into_iter` stores it in the iterator) and the
flag stays set when the iterator dies with the loop, so the next write
copied: walking and growing a map was quadratic (#2821). Where the plan
knows every name of the object, the write needs no test. That is
`fresh_locals`: a local only ever given fresh objects (a constructor, a
call whose summary has `shared_ret` clear), never shared, captured or bound
from a place, and passed only to calls that neither keep it, hand it back
nor hand it to code not known here; nor may a `mut` borrow of it be passed to
such a call (before, `let w = mut a; let r = g(w); a.x += 1` with `g` a
function value that hands `w` back wrote `r`'s object in place,
`tests/memory/borrow_handed_back_fresh.coil`). Its flag after a walk is one a dead
holder left, in this body or in a callee that walked it and returned.

That is sound only if a walk keeps nothing past the loop but its iterator.
A `for` is no `Call` in HIR, so `walk_keeps` reads the loop's `into_iter`
and `next` (the instance bodies its desugar names, `ForInKind::Custom`, by
their key: `module.instance_fns` for this module, the recorded
`ProgramEffects` instance keys for earlier ones): a walk keeps the
iterable when either may keep what it is given other than in its result
(`escapes`), hands it to code not known here, is not known, or when `next`
may hand back an object inside the iterator whose type is the iterable's
(the walked object itself). Such a loop counts as a call that keeps its
iterable: `cow::keeps` sets the parameter's `keeps` bit, and the caller's
`Plan` stores the iterable (shared, a second name under E0149, no fresh
local). Before, a `for` was never a keep, so an `into_iter` that stored its
collection elsewhere saw the caller's next write in place.

`HashMap::new` / `with_capacity` are fresh calls since `key_index::table`
(registry `key_index_table`) is in `escape::FRESH_HOSTS`: a host export is
classified by its surface name (`table`), so a fresh host under another
surface name is looked up by its registry name (`escape::fresh_registry`).

Not covered (the flag is the only record, so a write after the walk still
copies once): a walked object that is not a fresh local (a field such as
`r.m`, a local copied from another name or bound from a call that may
share its result, a captured local), and a collection whose iterator holds
an object inside it (`new It(b.items)`) instead of the collection: the flag
is then on that inner object. A run-time restore for those is designed on
#2821. Tests: `tests/memory/cow_walk_holder_died.coil` (values for every
escape: a second name, a keeping callee, a body that stores, passes or
captures the collection or keeps an element, an iterator that keeps what
it walks elsewhere, `break` / `return`, a generator suspended mid-walk, a
task that panics mid-walk with a `defer`). Benches:
`examples/perf/cow_walk_grow_map.coil`, `cow_walk_grow_vec.coil` (the
control: a read-only `Vec` walk is an index loop and shares nothing).

## Checks of a write path in place

The rewrite puts `place = unique(place)` before a write for each step of its
path, root first: `ps[i].tags.push(r)` gets `ps = unique(ps)` (when `ps`
needs it), `ps[i] = unique(ps[i])` and `ps[i].tags = unique(ps[i].tags)`.
Lowering takes each such statement whole: a field of any place is one
`Cow { field: Some(slot) }` on the object, and an element of a heap array of
objects is one `CowIndex { array, index }`. Each writes the slot back only
when it copied, so the unshared case is a load and a header test, with no
count changes, no homes and no store back. Neither takes nor drops an owner
of what it reads, nor ends a borrow (a copy replaces only a shared object,
whose other owner keeps it). `CowIndex`'s dest is the element after the
check, which the count insertion treats as an `Index` load from the array.
`for mut row in g` and `let w = mut g[i]` reach the same statements.

Two MIR passes then drop checks (`mir/cow_motion.rs`): a block checks a
slot once while nothing in between may share an object again or put another
in a slot (a share, a pin, a store of a word that may be an object, a call),
and reads the element there as the check's dest instead of loading it
again; and a loop with none of those checks the slots it does not change
once, ahead of it behind a copy of its test (`g[i][j] = g[i][j] + j` checks
`g[i]` once per row). Another place's check does not end what a block has
checked: a copy marks only the children of what it copied shared, and an
object a check made unique is a child of its holder alone, which the path
made unique first, so `ps[i].tags.push(a); ps[i].tags.push(b)` checks `ps`,
`ps[i]` and `ps[i].tags` once. Hit benches:
`examples/perf/elem_push_hot.coil`, `elem_field_write_hot.coil`,
`for_mut_push_hot.coil`, `elem_grid_hot.coil`.

A small array literal can live in a frame slot per element instead
(`hir::query::stack_arrays`). One that holds objects does not when an element
is written at an index only known at run time, or read at one in a loop the
array outlives: each step of `ps[i].x = ps[i].x + 1` would pick its slot with
a chain of compares and count the object in every arm (#3729,
`examples/perf/elem_field_literal.coil`).

A third (`drop_read_only_uniques`) drops a word's unique check (`Cow` with no
field) whose result is only read: an `Option` payload handed to a lambda that,
once inlined, reads a field of it (`r.get("a").map_or(0, fn (JsonValue v) =>
v.as_int().unwrap_or(0))` copied the payload every time). Each use of the
result, and of each non-number word read out of it, must be a load, a length,
a compare, a cast or a count; and the source's own names, back through casts,
barriers and shares, must only be read too, because a check can be the copy
that lets another name be written in place (`for x in v { v[2] = 99; }` walks
a unique copy while the body writes `v`).

## Pinned objects

The runtime has a second header bit beside the shared flag, the pin
(`FLAG_PINNED` in the header's flags byte, archive 8.2). A pinned object is one some name writes
in place without a test while the pin lasts (an `inout` parameter, a
borrow), so it must never be shared: `Heap::cow_share` gives a pinned
object's share a copy instead of setting its flag (native code's inline
share tests the pin and calls the helper for it), and `Heap::cow_unique`'s
loop over a copy's children copies a pinned child for the copy instead of
flagging it. The copy is deep through pinned objects and shallow below the
first unpinned one, which is flagged as before. So pinned implies not
shared, and every new name of a pinned object is a copy made where the name
was made: the shared flag's rule with the copy moved to the share.

Two MIR ops set and clear it: `CowPin { dest, src }` gives whether the
object was pinned and pins it; `CowUnpin { dest, src, saved }` clears it
when `saved`, the `CowPin`'s result, is `false`, so pins nest. Both are
header bit operations and allocate nothing; for a word that is no class instance or
array (null, another kind) `CowPin` gives `false` and `CowUnpin` does
nothing. A pin left set is never wrong: it costs a copy at each later
share. `Gc::recycle` clears the bit.

The pair has the shape #2821's run-time half needs for the shared flag (a
save that reads the bit, a restore that clears it when the save read
`false`); that save only reads, so #2821 would add its own op or a mode on
these rather than reuse `CowPin` as it is.

`Plan::pins` in `hir/cow.rs` places them (#2842 step 2). It pins two kinds
of object:

- a parameter written in place for the caller that the body hands to code
  not known here (which may keep it) with a write to it that may run after
  that call: pinned from the body's entry, unpinned before each `return` of
  a plain value and at the end of the body;
- an argument a call writes in place while another argument of the same
  call is that object or one holding it, or the argument is in a `static`
  and the callee may read one: the path from its root pinned around the
  call. The other argument is then a copy made at the call, so
  `bump(c, c, out)` with `d` written reads the `c` from before the call
  (`tests/codegen/licm_field_reads_past_element_stores.coil`). The same
  holds for the object read inside another argument that keeps it
  (`h(x, new Box(x))`, `k(y, [y])`, `h(x, keep(x))`): that read is shared
  under the pin, so the second name is a copy, made after the written
  argument was made unique (#3617,
  `tests/memory/arg_holder_made_by_later_arg.coil`).

`Plan::check_borrows` adds a third (#2842 step 3):

- a borrow (`let w = mut a.f`, `for mut x in a`, `use (mut a)`) that meets a
  second name while it lives: a binding or store of the borrowed place or
  of one holding it, a call result that may be the object, code not known
  here that may keep it, a copy capture, a `for` that walks it. The
  borrow's path is pinned where the borrow begins (after its `let`, after
  the statement holding the closure, at the start of each pass of a `for
  mut` with the element last) and never unpinned. Each second name then
  takes the object through a share, which copies it: the binding, store or
  call result is wrapped in one, and a copy capture captures a bound copy
  (as for an `inout` parameter, #2843) since a statement share's copy would
  be lost. The name reads the value the object had where it was made.

A borrow with no second name pins nothing, so a program E0149 accepted
before compiles to the same code. E0149 stays for replacing the borrowed
place, for a `use (mut x)` closure that outlives the body, and for a view's
borrows; where this document below says a second name for a borrowed object
is E0149, it is now this copy unless the borrow is a view.

`COIL_COW_PIN=0` leaves the pins out, to measure what they cost (and turns
step 3's copies back into E0149). Tests:
`tests/memory/inout_opaque_kept.coil`,
`tests/memory/borrow_second_name_copies.coil`,
`tests/memory/borrow_second_name_copies_more.coil`.

## Casts

A cast between byte arrays (`v as Vec<byte>`, `v as [byte; N]`, `a as
Vec<byte>`) emits no op: the result is the operand's object (#2823). The
rewrite stores the operand there (a share, unless it is moved), so a
write through the result copies it; before, `let w = v as Vec<byte>;
w.push(b)` grew `v` too. Test: `tests/types/byte_array_casts.coil`.

## Loop views

A write through a nested path, `f.blocks[b].insts[i] = v`, makes each
object on the path unique before it runs. In a loop that is a `unique` per
level on every iteration, and the calls keep MIR from hoisting the path's
loads (#2351: 17x the loop through a `let xs = mut f.blocks[b].insts`
view). `hir/cow_view.rs` binds such a path once before the loop, as that
`let … = mut` would, when nothing in the loop can change which objects the
path names or give one of them a second name: the root and indexes are
locals the loop does not assign and nothing captures; no write in the loop
changes an object above the path's last one (a store into another field
is fine) or goes through another name that may reach it; nothing in the
loop shares an object on the path, and calls only read the objects above
the last one; no `yield`, `resume`, closure or `defer`; a root the body
does not own (a parameter, which may be a `static` in the caller) meets
only calls that touch no `static` and switch no task. Evaluating the path
early must not fail where the loop would not: its last index step is read
first on entry (the `while` test, the `for` iterable), after nothing but
locals and literals.

A view makes no copy the loop would not: a write through the path must run
on every iteration that completes (not under an `if`, a `match` arm, the
right of `&&` / `||`, `?` or a nested loop, nor after a `break`,
`continue` or `return` that may run first), so the first iteration would
have made the path unique there; and the view sits behind a copy of the
loop's first test, `if test { let v = mut path; while test { … } }` (for a
range `for`, `start < end`), so a loop that runs no iteration makes
nothing unique. Only a `while` loop whose test, or a range `for` whose
bounds, read nothing but locals, literals, fields, elements, operators and
`len()` qualifies, since the test runs once more. A write in a nested loop
does not count for the outer loop (the inner one may run no iteration):
the inner loop makes its own view from the original root.

A round views the outermost loops; the next round sees the inner loops
with the views as roots, so the issue's pass, which also pushes to
`blocks[b].insts` on each outer iteration, makes `f.blocks` unique once
per call and `blocks[b].insts` once per block. The rewrite runs again on
the viewed body and keeps a view only if that draws no new diagnostic
(E0149 checks it as a written borrow) and shares no view. Tests:
`tests/memory/cow_loop_path_writes.coil` (values),
`hir/cow_view.tests.rs` (which loops get one), `tests/cow_call_share_cli.rs`
`a_loop_whose_write_does_not_run_copies_what_one_with_no_write_does`.
Bench: `examples/perf/cow_nested_path_loop.coil`.

Tests: `tests/cow_call_share_cli.rs` (copy counts),
`tests/memory/cow_generic_bodies_shared.coil` (a type parameter result of
a shared body), `tests/memory/cow_generic_bodies_unique.coil` (a write
through a copy of a type parameter's value, the `kinds` word),
`tests/memory/cow_generic_trait_methods.coil` (the same in trait methods),
`tests/memory/cow_generic_forall_values.coil` (through a `forall` value),
`tests/memory/cow_generic_forall_order.coil` (the same over several type
parameters in any order),
`tests/memory/cow_generic_fn_value_in_clone.coil` (a value made in a
per-type clone or a shared body at its own type parameter),
`tests/memory/cow_returned_param_names.coil` and
`tests/memory/cow_returned_field.coil` (soundness). Benches:
`examples/perf/cow_call_reassign.coil`, `cow_call_field.coil`,
`cow_entry_update.coil`.

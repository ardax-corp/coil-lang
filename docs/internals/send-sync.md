# Send and Sync

Two marker traits say which values may cross threads. The compiler works
both out from a type's parts; nobody implements them.

- `Send`: a value of the type may be handed to another thread. `spawn`'s
  argument, the value the spawned function returns, a spawned closure's
  `use` captures, a value `send` / `try_send` puts on a channel and a value
  `mutex` / `rwlock` puts in a lock must be `Send`.
- `Sync`: several threads may read one value of the type through a shared
  pointer at the same time, none writing it.

The rules live in `compiler/src/typechecking/infer/send_sync.rs`
(`Checker::thread_safety`):

| Type | `Send` / `Sync` |
|------|-----------------|
| numbers, `bool`, `byte`, `string`, `()`, scalar enums, FFI integers | both |
| tuple, record, array, `Vec`, `HashMap`, `Option`, `Result`, enum, value class | what all its parts are (a recursive enum is what its other parts are) |
| `Mutex<T>`, `RwLock<T>`, `Sender<T>`, `Receiver<T>` | both when `T` is `Send` |
| `shared`, `view` or `drop` class | both only when every field is `readonly` (or the class is `shared readonly class`) and `Sync`, or is a lock or a channel end |
| `Stream`, coroutine, `Thread`, library, `gc::Weak`, `gc::Root`, FFI pointer | neither |
| function value | neither by type alone. See function jobs below |

A mutable `shared` / `view` / `drop` instance is one identity: two threads
holding it would race on its fields. It used to be deep-copied into the
thread, which silently lost its identity; it is now a compile error. Hold
the state in a `Mutex` instead, or make every field `readonly`.

## Function jobs

`send(tx, double)`, `try_send(tx, double)` and `spawn(worker, double)`
accept a direct reference to a non-generic, fixed-arity top-level function.
A worker can also name it in a `use` capture. The checker verifies the
resolved declaration and the binding frame at the transfer site. A local
with the same name and type can be a closure, so the signature alone is
insufficient.

A fixed-arity lambda may have no captures or take sendable captures by
value. A borrowed capture (`use (mut x)`) would need the original thread's
storage and is refused. When inferring a local initialized with a lambda,
the checker records the types of its captures before binding the local.
It checks them only on transfer, so a closure that stays on its thread
can still capture a thread-local value. The usual requirement checks
propagate a captured type parameter's `Send` obligation to its callers.

Aliases and nested closures refer to the earlier binding's evidence.
A write invalidates it even if the transfer textually precedes the write,
since a loop can execute the transfer again. Shadowing creates a new
binding. A plain function parameter or field does not identify a closure's
environment. Function types alone still fail `T: Send` and `T: Sync`.
A channel carrying functions can cross threads because each send checks
the job at the transfer site.

The channel and spawn arguments use `PortableValue::Function`. The two
threads run the same program, so the entry identifies the same body.
The encoder walks the captures with the surrounding value's cycle
detector, preserving scalar bits and sharing host handles. The receiver
reconstructs the environment in order and allocates its own function
object. Partial applications, rest functions and dictionary-bearing
functions are rejected.

## Bounds

`T: Send` and `T: Sync` may bound a function's, an impl's or a class's type
parameter:

```coil
fn on_thread<T: Send>(T x) -> Result<T, ThreadError> {
    let t = spawn(fn (T v) => v, x)?;
    return join(t);
}
```

They are not dictionary traits: a marker bound adds no constraint to the
scheme, no dictionary parameter and no instance lookup
(`Checker::marker_bound`, filtered wherever binder bounds become
`Constraint`s). It becomes a requirement on its type variable instead
(below), so each instantiation with a type that is not `Send` is an error at
the call, and inside the body the parameter counts as `Send` (spawning it
adds nothing new). `Send` is also the prelude's method-less trait that
`#[derive(Send)]` implements; that impl adds nothing, since the property is
structural. A module's own `trait Send` keeps the name for itself. `Sync`
is not registered as a trait: only a bound names it.

A bound is optional: a generic that spawns its `T` without declaring
`T: Send` gets the requirement inferred.

## The requirement engine

`compiler/src/typechecking/infer/requirements.rs` (`ParamRequirements`)
serves every property an operand must have when the checker cannot tell at
the operation, because the operand's type is a type parameter: `Send` /
`Sync` here, and `Prop::Weakable` for `gc::weak` (`weak_check.rs`, #1670).

- Each operation records a *use*: its operand's type, the property, the
  enclosing function and the call's range.
- Each scheme instantiation records its bound-variable → fresh-variable
  mapping; a generic trait instance selected for a goal records its head's.
- A forward stub's parameters are aliased to the body's.
- A declared bound is a requirement on its parameter from the start.

Once substitution is closed (`run_pending_requirement_checks`, at the end
of each module), each use is checked: a type that fails is reported at the
operation; the type variables it leaves (a `T` itself, the `T` of a
`Vec<T>`, the `T` of a `Mutex<T>` as `Send` whatever the lock needs) become
requirements on those variables. Then, to a fixed point, every
instantiation that maps a required variable checks what it maps it to: a
type that fails is reported at the instantiating call (E0119, naming the
part of the type that is not `Send` and why, with a label at the operation
or bound the requirement comes from when it is in the same module); type
variables it leaves carry the requirement on to the caller's own
parameters. Requirements stay across modules, since a later module
instantiates an earlier one's generics.

A requirement on a parameter of an enclosing scope (an `impl`'s `T`, met
in one method) is tied to that method's scheme, so other methods of the
impl do not carry it; a declared bound holds for every scheme that
quantifies the parameter.

The runtime still refuses a value it cannot copy to another thread; the checks above make that
unreachable for checked programs.

## Auto-par forks

What a fork hands its jobs must be `Sync`. Loop forks admit an `int` word
and a `Vec`, an array or a string the loop body only reads
(`Scan::shared_readable`); the chunks read it through the one pointer.
`thread_spawn_shared` is `thread_spawn` with the job marked speculative.

## Shared

`thread::Shared<T: Sync>` lets user threads read one value without each
copying it. It is a `readonly class` of one private field in the embedded
`thread_locks` module (`compiler/src/prelude/thread_locks.coil`, reached by
`use thread::Shared` through `macros::forward_thread_uses`), so its own
`Send` and `Sync` follow from `T` by the structural rules above, and the
`T: Sync` bound on the class and its `impl` is checked where `Shared::new`
is called. `get` returns `readonly T`.

`Shared::new` calls `prelude::thread::freeze` (host native **229**
`thread_freeze`, archive 8.21). It copies the
value's graph once (`x_cross` in mode 2) into objects with an immortal count
and the shared flag, so no thread ever changes a count in it, and a write
through any name would copy out first. The field of the handle holds the
word of the copy.

- **Crossing threads.** The word is an immortal object's, so a `Shared`
  crosses `spawn` and channels as its one field.
- **Lifetime.** The copy is never freed. A program that freezes in a loop
  grows; `Shared` is for values made once and read many times.

A value whose graph closes a cycle is refused (a panic in `Shared::new`);
one that reaches an object twice (a DAG) gets a copy per name.

## Atomic

`thread::Atomic` is an `int` that every thread holding it reads and writes
in place, for counters, flags and a shared work index. It is a
`readonly class` of one private field in `thread_locks`, next to `Shared`,
so `use thread::Atomic` reaches it the same way. Its field is a
`Mutex<int>` handle, which is `Send` and `Sync` whatever it holds, so
`Atomic` is both by the structural rules, and it crosses `spawn`, `use`
captures and channels as the handle does: by the `Arc` under it, never by
a copy of the cell.

The cell is not the lock's guarded value: a lock's block has room for words
beside it, which the lock never takes; an `Atomic` has one.
`Atomic::new` calls `prelude::thread::atomic_new` (host native **233**,
archive 8.32), which makes a fresh lock with the cell set. `load`, `store`, `add`, `swap` and `compare_exchange` are natives
234 to 238. Every operation is sequentially consistent; `add` wraps on
overflow and returns the value before, and `compare_exchange` returns
`Ok(expected)` when it stored, else `Err` with the value it found.

The natives carry `THREAD` effects, so no pass moves, merges or drops a
call. A later step lowers them to inline atomics in native code (#3006).

## SharedBuffer

`thread::SharedBuffer<T>` is a fixed number of `int`, `float`, `float32` or
`byte` elements that every thread holding it reads and writes in place, so
workers can fill disjoint parts of one buffer and the spawner reads the
results after `join`, with no copy. It sits in `thread_locks` beside
`Atomic`: a `readonly class` of a `Mutex<int>` handle and the length, so
it is `Send` and `Sync` and crosses threads as the handle does.

The elements are the handle's cells: one word
per `int` or `float` (a `float` by its bits), bytes packed eight to a word,
and `float32`s packed two to a word as their `f32` bits (#3204). `T` is bounded by the
prelude trait `BufferElement`, which `int`, `float`, `byte` and `float32`
implement; its static `element_kind()` (`0`, `1`, `2`, `3`) is the last
argument of every native
(**239** to **244**, archive 8.33), and any other
`T` is an E0119 "No instance" error where the buffer is made or used. The
bound is on the `impl`, not the class: a class bound naming a prelude trait
is resolved in the using module, where `BufferElement` is not in scope.

Every element read and write is a relaxed atomic load or store: a plain
load or store on x86-64 and arm64, yet two threads racing on one element
leave one of the two values and a reader never sees a torn one. Races are
the program's to avoid; `join` and `Atomic` order threads. The methods
check every index and range and panic outside it; the natives trust them.
`get`, `set` and `fill` pass the element as its word, so their HostInvoke
edges take an `f64` where `T` is `float` or `float32`
(`host_allow::buffer_element`); a `float32` widens from and narrows to its
`f32` in the cells. Native code reads and writes the elements in place, and
loads the cells address with `readonly` and `can_move` flags, since it never
changes while the buffer lives, so a loop loads it once.

## How a value crosses

Every thread has a context, statics and allocation cursors of its own, and
all share one heap region ([coil-runtime-aot.md](coil-runtime-aot.md)). A
value crosses (`x_cross` in `rt.coil`: a spawn argument or capture, a channel
send, a lock's value, a join result) with an owner of its own, in one of two
ways:

- **By pointer.** Every object it reaches gets `FLAG_SHARED` and
  `FLAG_XHEAP`. From then on every thread, the one that made it too, counts
  it atomically and copies it before a write, so nothing unmarked ever hangs
  under a marked object and the walk may stop at one. A marked object with one
  owner loses the mark on its next write and is written in place again.
- **As a copy**, when it reaches an object that is written in place: an
  identity class (one with a `drop`), a pinned object, one C holds. The
  statics a job may write are copies too.

Native code tests the flag only in a program that starts threads or forks
(`Plan::shares` in `coil-native`): there an inline count op sends a marked
object to the runtime. Other programs pay nothing.

A callee writes its parameters in place, since its callers make them unique
first; the runtime does the same for the calls it makes with a crossed value
(a thread's entry and captures, a lock's callback) by copying its top. A
fork's body only reads what it is handed, so its arguments and the spawner's
statics are taken as they came, and a tree a fork builds comes back by
pointer.

A `gc::weak` handle to a marked object holds an owner instead of being
cleared. An object that owes a `drop` runs it on the thread that made it
(`HEADER_OWNER`), or on whoever collects once no job is in flight.

Under `--memory arena` and `--memory none` a job allocates in chunks of its
own (`JOB_HEAPS`), and what leaves it is copied out.

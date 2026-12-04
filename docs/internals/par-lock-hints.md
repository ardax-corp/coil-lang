# Userland locks + parallelization hints (F3)

COI-369.
Architect-locked model: **userland locks + hints**, not compiler-inserted
locks. This note is the first-cut contract. **Discard freely** if the
wording, coverage rule, or sequential-on-cover choice is wrong.

Related: [auto-par.md](auto-par.md) (F0–F2 IPA),
[shared-heap-sendability.md](shared-heap-sendability.md) (what a fork may share).

## Goal

Heap objects / user classes stay unshared by default (C0). Unlocked FD /
FFI escapes refuse auto-par the same way. When a **call bag** (independent
IPA arms: `f(…) ⊕ g(…)`, n-ary associative `+`/`*`/`^`, let-bound arms)
would fork except for shared escapes, compile-time **info** names **every**
lockable edge on that bag (not only a primary `stdout`). The compiler does **not**
insert a lock or auto-fork on the hint. A covering userland lock is a
**coverage check** this cut; admit of shared steal is a later hold check /
runtime assert. Missing lock → today’s sequential refuse.

Out of scope: compiler-owned per-FD locks; silent I/O reordering without a
user lock; claiming deadlock freedom; boiling every FFI type.

## Hint text

Diagnostic **E0805** (`ParLockHint`), severity **info** (not an error).
Emitted only when `--auto-par` is on (same as IPA codegen).

The hints come from `HirModule::par_escape_hints`
([`hir/par/par_hint.rs`](../../compiler/src/hir/par/par_hint.rs)), over the
module's HIR as built. A call bag is a fork site of
[`par_profit`](auto-par.md) with every user function taken as an arm. The
walk reads calls as they are written: a host is classified by the short name
of a bare call (`write(…)`) or of a lower-case module path (`io::write(…)`),
and a resource is named by the local or the factory at the call (`f`,
`stdout`). A method call (`f.write(…)`), a call through a trait and
`Type::f(…)` name no host. Nothing under `if let`, `while let` or the
arguments of `new` is looked at.

Unlocked (the user has not taken a covering lock). The resource list is
comma-separated **all** named escapes, for example
`` `stdout` (FD), `f` (FD), `invoke` (FFI handle) ``:

```
this call bag in `{fn}` would be parallelizable if resource `{R}` ({kind}), `{R2}` ({kind}) is locked across the parallel region
```

`kind` is one of `FD` / `FFI handle` / `mutex` / `user object`. Help:

```
take a covering lock in userland (e.g. `thread::with_lock`); the compiler does not insert locks or auto-fork on this hint
```

Covering (`with_lock` / `with_read` / `with_write` callback contains the bag):

```
covering lock on `{R}` (mutex) around the call bag in `{fn}`; lockable edges `{R}` (mutex), `{R2}` ({kind}); shared steal stays sequential this cut (missing lock remains today's refuse)
```

Help:

```
the compiler does not auto-fork on a covering lock yet; a later hold check / runtime assert may admit shared steal
```

A covering bag that lives only in a lambda is detected too (the walk enters
a lambda's body). Lambdas
may **CALL** in-scope named `fn`s without `use (…)` (empty captures). Outer
**locals** still need `use`, and capturing lambdas are not host-sendable
(`with_lock` / spawn refuse `ObjFn` with captures). A typechecking covering
example that also names outer locals therefore still needs `use` on those
locals (and then cannot be passed to `with_lock`). The compile smoke uses an
unlocked mutex on the named-fn bag instead. The covering wording is covered
by the unit tests.

No hint when:

- The function is **pure** (F0–F2 already IPA or grain-refuses).
- Impurity is not lockable (`panic` / `yield` / clocks / unknown).
- There is no call-bag shape (a single `write` in `main` is not a bag).

The walker names the full host IO / FFI / mutex / heap-mut surface Coil
uses: `stdin` / `stdout` / `stderr`, `open` / `read` / `write*` / `close`,
tcp/udp/`fs_*`, `dload` / `declare` / `invoke`, mutex and rwlock ops, and
index / field stores. `format` / `to_bytes` / `from_bytes` are purity-IO
but not lockable FD edges. If `open` (or another FD factory) is bound to a
local, a later `write`/`close` through that local names the **binding**
(e.g. `` `f` (FD) ``), not only the factory.

Loop IPA with an impure body is **not** hinted this cut (expression call
bags only). Grain is **not** required for a hint: the refuse reason is the
escape, not `W`.

## Coverage rule

A lock **covers** a bag when a `thread::with_lock` (or rwlock
`with_read` / `with_write`) call’s callback **contains** the call bag, and
the first argument names `R`. Per-arm `with_lock` in a base case does **not**
cover the parallel region (the combine still runs unlocked). Nested
`with_lock` around `rec(n-1) + rec(n-2)` **does** cover.

First cut does **not** treat a held mutex as making the body pure, and does
**not** emit `__coil_par_*` workers for covered bags. That keeps F0–F2
behavior intact for pure boards and avoids I/O reordering / deadlock from
compiler-inserted forks.

Compile-time coverage is structural. It is not a proof that every
dynamic path holds `R`, and it is not deadlock-free.

## Runtime check story (not shipped)

When admit is allowed later, all of these should hold:

1. **Compiler:** covering lock of every named escape `R` on the bag
   (this note’s check). Missing → sequential, same as today.
2. **Spawn gate:** `thread_spawn_shared` only if each `R` is on the C0
   whitelist (Mutex / RwLock Arc already is; FD / FFI stay refuse until a
   user lock object wraps them).
3. **Runtime assert (Layer A):** at steal start, `R` is held by the
   joining mutator for the epoch. If not held → sequential leftover / isolate
   fallback, not a data race. Do not “best effort” share.
4. Stolen bodies must not **re-lock** `R` (would deadlock on a
   non-recursive mutex). That is a later lint.

User classes: same protocol. Hint names the object; lock in userland →
eligible for a later admit. Unlocked class fields stay C0 refuse.

## What F3 ships

| Piece | Status |
|---|---|
| Internals note (this file) | this cut |
| E0805 info on refused call bags, listing **all** lockable edges | this cut |
| Covering-lock detection; sequential + documented gate | this cut |
| Auto-insert locks / auto-fork on hint | **never** (model) |
| Runtime hold assert / admit steal | **not this cut** |
| Loop-IPA impure-body hints | later |
| Compiler per-FD locks | out of scope |

Prove: stdout FD hint; `open`+`write` names the bound FD; FFI
`dload`/`invoke`; stderr; a multi-edge bag whose hint text lists **both**
resources; one covering mutex path that documents the gate and still stays
sequential. A4 `--auto-par off` flagships unchanged (hints are diagnostics;
IPA off). Do not auto-merge — Architect re-accept after this fix.

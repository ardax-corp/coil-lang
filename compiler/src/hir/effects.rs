//! Effects over HIR (E1): which bodies are pure, and which of their
//! function-typed parameters they call.
//!
//! The AST walk ([`crate::typechecking::purity`], which now only feeds the
//! checker's bounds proofs) keys effects by name and gives any call through
//! a function value unknown effects, so every higher-order function (`map`,
//! `filter`, `fold`) and every caller of one is impure there. Here a body's
//! [`Summary`] keeps the effects it has of its own
//! apart from the parameters it calls (`latent`). A call site fills those in
//! from its arguments, so `map(xs, fn (int x) => x * 2)` costs the lambda's
//! effects, which are none: each instance of a generic function gets the
//! effects of the functions it is passed, without a copy per instance.
//!
//! A generic function's calls of trait methods on its type-parameter
//! parameters stay open the same way (`dispatch`): `fn put<W: Write>(W w)`
//! calling `w.write(..)` has the effects of the `Write` impl of the type a
//! call site passes for `w`, which that call site looks up.
//!
//! Summaries are solved per module to a fixed point and kept for the whole
//! program in [`ProgramEffects`] (modules compile in dependency order), so
//! a call into an earlier module sees the callee's summary.
//!
//! A summary also says which parameters a body mutates (`mutates`, `self`
//! is parameter 0 of a method): a write through a value reached from the
//! parameter, or passing such a value where the callee mutates it. A call
//! that passes a `readonly` value where the callee mutates it is E0107
//! ([`ModuleEffects::readonly_messages`], #1558).
//!
//! A write into an object the body made itself is invisible to callers.
//! That covers a call that mutates only such an object too (design §3.7,
//! #1648): [`Summary::param_only`] keeps apart the `mutate` a body has
//! only from changing what its parameters reach, and a caller passing
//! there only objects it owns ([`BodyFacts::owned`]) does not pay it.

use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};

use common::EffectFlags;

use super::{BodyKind, Builtin, BinOp, Callee, HirBody, HirId, HirKind, HirModule, HirPat, IndexKind, LocalId, LocalKind, MakeKind, UnOp};
use crate::typechecking::def_id::DefId;
use crate::typechecking::infer::{Checker, ForInKind};
use crate::effects::classify_host_name;
use crate::typechecking::ty::Ty;

const UNKNOWN: EffectFlags =
    EffectFlags::from_bits(EffectFlags::UNKNOWN | EffectFlags::HOST | EffectFlags::RESIZE);

/// `Vec` methods that change the receiver.
const VEC_MUTATORS: &[&str] = &["push", "pop", "insert", "remove", "clear", "reserve"];

/// What calling a body costs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Effects of the body itself and of every call it makes whose callee
    /// is known.
    pub flags: EffectFlags,
    /// What a user sees and declares (`uses {…}`): `flags` without panics,
    /// `defer`, GC, generator yields and resizes.
    pub visible: EffectFlags,
    /// Bit `i`: the body calls its parameter `i` (a function value), so a
    /// call also has the effects of the function passed there.
    pub latent: u64,
    /// The trait methods the body calls on values of a type parameter's
    /// type (`w.write(..)` on `W w`, `b.v.weight()` on `Box<T> b`), itself
    /// or through a callee, as an interned set of [`DispatchCall`]s
    /// ([`Dispatch`]): a call also has the effects of the impls of those
    /// methods for the types passed there.
    pub dispatch: Dispatch,
    /// Bit `i`: the body may change what its parameter `i` reaches (a
    /// field, an element, a `Vec`), itself or through a callee. A
    /// `readonly` argument there is E0107.
    pub mutates: u64,
    /// The bits of `mutates` set only by writes through a bound
    /// ([`Self::bound_writes`]): a call site whose impls write none of
    /// them clears them ([`resolve_bound_writes`]).
    pub bound_only: u64,
    /// The parameter writes that go through a trait method called on a
    /// value of a type parameter's type, itself or through a callee
    /// (`Blend::blend(self.values[0], ..)` in `impl Track<T: Blend>`), as
    /// an interned set of `(parameter, method, argument)` ([`BoundWrites`]):
    /// the body passes what its parameter reaches as that argument of
    /// `method`, which the bound's trait leaves writable. Whether the call
    /// writes it is up to the impl of `method` the call site's type
    /// arguments pick (#2921). A write a function value passed as another
    /// parameter may make of a value of a type parameter's type
    /// (`f(xs[i])` in `map`) is one too: the function the call site passes
    /// decides it (#3737).
    pub bound_writes: BoundWrites,
    /// Reads or writes a mutable `static`, itself or through a callee: what
    /// compile-time code may never do, even with IO granted.
    pub statics: bool,
    /// The bits of `flags` among [`OWNED_BITS`] that come only from
    /// changing what its parameters reach, through a parameter or a field
    /// or element path from one. A caller that passes there only objects
    /// it owns ([`BodyFacts::owned`]) discharges them (design §3.7, #1648).
    pub param_only: u16,
    /// Bit `i`: the call may keep what its parameter `i` reaches after it
    /// returns, other than through its result ([`escape`]).
    pub escapes: u64,
    /// Bit `i`: the call may keep the object passed as parameter `i`
    /// itself (not only what it reaches) after it returns, other than
    /// through its result: what copy-on-write must share at the call.
    pub keeps: u64,
    /// Bit `i`: the result may be the object passed as parameter `i`
    /// itself: what copy-on-write shares at the call unless the argument
    /// is moved (#2206). Narrower than [`Self::returns`], which also counts
    /// what the parameter reaches.
    pub returns_arg: u64,
    /// Bit `i`: the result may be an object held inside parameter `i` (a
    /// field or element returned without a share): the caller shares the
    /// result unless it only reads it (#2206).
    pub returns_inner: u64,
    /// Bit `i`: the call hands parameter `i` itself to code not known here
    /// (a trait method, a closure), which may keep it all the same.
    pub opaque_args: u64,
    /// Bit `i`: the result may reach what parameter `i` reaches.
    pub returns: u64,
    /// The result may reach an object this call did not allocate, or one
    /// something else also reaches. `false`: a caller that drops the
    /// result may free all of it.
    pub shared_ret: bool,
    /// As [`Self::shared_ret`], leaving out the objects the parameters
    /// reach: a call given only values with nothing mutable in them
    /// returns an object no other code can write while this is `false`
    /// (#3110).
    pub shared_beyond_args: bool,
}

#[path = "escape.rs"]
mod escape;
#[path = "early_free.rs"]
mod early_free;
#[path = "region.rs"]
mod region;
pub use early_free::Slots;
pub(crate) use early_free::may_drop;
#[path = "cow.rs"]
pub mod cow;

/// Effects a write to an object can have that its owner hides.
const OWNED_BITS: u16 = EffectFlags::HEAP_MUT | EffectFlags::RESIZE;

/// `open(path, "r")` with a literal mode reads or writes only as the mode
/// says, as the capability check reads it (#886).
fn open_mode_summary(body: &HirBody, name: &str, args: &[HirId], s: Summary) -> Summary {
    if name.rsplit("::").next() != Some("open") {
        return s;
    }
    let Some(HirKind::Lit(super::Lit::Str(mode))) = args.get(1).map(|&a| &body.expr(a).kind) else {
        return s;
    };
    let caps = common::open_mode_caps(Some(mode));
    let mut drop = 0;
    if !caps.contains(common::Caps::READ) {
        drop |= EffectFlags::READ;
    }
    if !caps.contains(common::Caps::WRITE) {
        drop |= EffectFlags::WRITE;
    }
    let keep = |f: EffectFlags| EffectFlags::from_bits(f.bits() & !drop);
    Summary {
        flags: keep(s.flags),
        visible: keep(s.visible),
        ..s
    }
}

/// How many levels of default method bodies a generic call's trait method
/// calls on its receiver are resolved through at a call site
/// ([`Cx::dispatch_impl`]) before they are unknown.
const DISPATCH_DEPTH: u32 = 4;

/// An interned set of trait method calls a body makes on values of a type
/// parameter's type ([`Summary::dispatch`]). Interned so that [`Summary`]
/// stays `Copy` and every lookup of a callee's summary carries the set
/// along; the empty set is the default.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Dispatch(u32);

/// One trait method call of a [`Dispatch`]: `.method()` on a value of a
/// type parameter's type that parameter `param`'s type holds at `path`
/// (indices into the type arguments of a generic type, the items of a
/// tuple or the element of an array, [`ty_children`]). An empty path is
/// the parameter itself (`w.write(..)` on `W w`), whose impl a call site's
/// instances decide; another (`b.v.weight()` on `Box<T> b`, path `[0]`)
/// is decided by `class`'s instance for the type the call site's argument
/// holds there, through the instance's context (#3644).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DispatchCall {
    pub param: u32,
    pub path: Vec<u32>,
    pub method: String,
    /// The trait the call dispatched through, when the checker recorded it.
    pub class: Option<String>,
}

/// The sets [`Dispatch`] ids name, the empty one first.
struct DispatchSets {
    sets: Vec<std::sync::Arc<[DispatchCall]>>,
    ids: HashMap<std::sync::Arc<[DispatchCall]>, u32>,
}

static DISPATCH_SETS: std::sync::LazyLock<std::sync::Mutex<DispatchSets>> = std::sync::LazyLock::new(|| {
    let empty: std::sync::Arc<[DispatchCall]> = std::sync::Arc::from(Vec::new());
    std::sync::Mutex::new(DispatchSets {
        sets: vec![empty.clone()],
        ids: HashMap::from_iter([(empty, 0)]),
    })
});

impl Dispatch {
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The calls, sorted.
    pub fn calls(self) -> std::sync::Arc<[DispatchCall]> {
        let sets = DISPATCH_SETS.lock().unwrap_or_else(|e| e.into_inner());
        sets.sets[self.0 as usize].clone()
    }

    fn intern(mut calls: Vec<DispatchCall>) -> Self {
        calls.sort_unstable();
        calls.dedup();
        let calls: std::sync::Arc<[DispatchCall]> = calls.into();
        let mut sets = DISPATCH_SETS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = sets.ids.get(&calls) {
            return Self(id);
        }
        let id = u32::try_from(sets.sets.len()).expect("dispatch sets fit in u32");
        sets.sets.push(calls.clone());
        sets.ids.insert(calls, id);
        Self(id)
    }

    fn union(self, other: Self) -> Self {
        if other.is_empty() || self == other {
            return self;
        }
        if self.is_empty() {
            return other;
        }
        Self::intern(self.calls().iter().chain(other.calls().iter()).cloned().collect())
    }

    fn with(self, call: DispatchCall) -> Self {
        let calls = self.calls();
        if calls.contains(&call) {
            return self;
        }
        Self::intern(calls.iter().cloned().chain([call]).collect())
    }
}

/// An interned set of `(parameter, callee, argument)` writes through a
/// bound or a function parameter ([`Summary::bound_writes`]), as
/// [`Dispatch`] is: the body passes what `parameter` reaches as `argument`
/// of `callee`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoundWrites(u32);

/// One write through a bound ([`BoundWrites`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BoundWrite {
    pub param: u32,
    pub callee: BoundCallee,
    pub arg: u32,
    /// The value passed is the parameter itself, not something it holds.
    pub whole: bool,
}

/// What a [`BoundWrite`] is made by, for a call site to resolve.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum BoundCallee {
    /// The trait method, called on a value of a type parameter's type.
    Method(String),
    /// The function passed as this parameter of the body.
    Param(u32),
    /// The function a lambda captures from this local of the body it is in,
    /// which reads it in its own terms ([`fn_source`]).
    Capture(LocalId),
    /// A function not known here (held in a field, #3744), called at a type
    /// parameter's type: it may write what it gets, except a `readonly`
    /// value, which it takes as one.
    Open,
}

/// The sets [`BoundWrites`] ids name, the empty one first.
struct BoundWriteSets {
    sets: Vec<std::sync::Arc<[BoundWrite]>>,
    ids: HashMap<std::sync::Arc<[BoundWrite]>, u32>,
}

static BOUND_WRITE_SETS: std::sync::LazyLock<std::sync::Mutex<BoundWriteSets>> = std::sync::LazyLock::new(|| {
    let empty: std::sync::Arc<[BoundWrite]> = std::sync::Arc::from(Vec::new());
    std::sync::Mutex::new(BoundWriteSets {
        sets: vec![empty.clone()],
        ids: HashMap::from_iter([(empty, 0)]),
    })
});

impl BoundWrites {
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The writes, sorted.
    pub fn writes(self) -> std::sync::Arc<[BoundWrite]> {
        let sets = BOUND_WRITE_SETS.lock().unwrap_or_else(|e| e.into_inner());
        sets.sets[self.0 as usize].clone()
    }

    fn intern(mut writes: Vec<BoundWrite>) -> Self {
        writes.sort_unstable();
        writes.dedup();
        let writes: std::sync::Arc<[BoundWrite]> = writes.into();
        let mut sets = BOUND_WRITE_SETS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = sets.ids.get(&writes) {
            return Self(id);
        }
        let id = u32::try_from(sets.sets.len()).expect("bound write sets fit in u32");
        sets.sets.push(writes.clone());
        sets.ids.insert(writes, id);
        Self(id)
    }

    fn union(self, other: Self) -> Self {
        if other.is_empty() || self == other {
            return self;
        }
        if self.is_empty() {
            return other;
        }
        Self::intern(self.writes().iter().chain(other.writes().iter()).cloned().collect())
    }

    fn with(self, write: BoundWrite) -> Self {
        let writes = self.writes();
        if writes.contains(&write) {
            return self;
        }
        Self::intern(writes.iter().cloned().chain([write]).collect())
    }
}

impl Summary {
    /// Pure whatever it is passed.
    pub fn is_pure(self) -> bool {
        self.flags.is_pure() && !self.depends_on_args()
    }

    /// Never changes the length of an array or `Vec`, whatever it is passed.
    pub fn is_steady(self) -> bool {
        !self.depends_on_args() && !self.flags.contains(EffectFlags::RESIZE | EffectFlags::YIELD)
    }

    /// A call also has effects that depend on what it is passed: the
    /// functions it calls among its parameters (`latent`), or the impls of
    /// the trait methods it calls on them (`dispatch`).
    pub fn depends_on_args(self) -> bool {
        self.latent != 0 || !self.dispatch.is_empty()
    }

    /// What a call costs that runs this body or `other`, the caller not
    /// knowing which.
    fn join(self, other: Self) -> Self {
        Self {
            flags: self.flags.union(other.flags),
            visible: self.visible.union(other.visible),
            latent: self.latent | other.latent,
            dispatch: self.dispatch.union(other.dispatch),
            mutates: self.mutates | other.mutates,
            // A bit either body writes otherwise is written otherwise.
            bound_only: (self.mutates | other.mutates)
                & !((self.mutates & !self.bound_only) | (other.mutates & !other.bound_only)),
            bound_writes: self.bound_writes.union(other.bound_writes),
            statics: self.statics || other.statics,
            // Discharged only where both bodies' bits are.
            param_only: self.param_only & other.param_only,
            escapes: self.escapes | other.escapes,
            keeps: self.keeps | other.keeps,
            returns_arg: self.returns_arg | other.returns_arg,
            returns_inner: self.returns_inner | other.returns_inner,
            opaque_args: self.opaque_args | other.opaque_args,
            returns: self.returns | other.returns,
            shared_ret: self.shared_ret || other.shared_ret,
            shared_beyond_args: self.shared_beyond_args || other.shared_beyond_args,
        }
    }

    fn of(flags: EffectFlags) -> Self {
        // Host tables pair `unknown` with host state to be safe; unknown
        // already says it all.
        let hidden = if flags.contains(EffectFlags::UNKNOWN) { HIDDEN | EffectFlags::HOST } else { HIDDEN };
        Self {
            flags,
            visible: EffectFlags::from_bits(flags.bits() & !hidden),
            latent: 0,
            dispatch: Dispatch::default(),
            mutates: 0,
            bound_only: 0,
            bound_writes: BoundWrites::default(),
            statics: false,
            param_only: 0,
            escapes: u64::MAX,
            keeps: 0,
            // Unknown code is covered by `opaque_args`, as for `keeps`.
            returns_arg: 0,
            returns_inner: 0,
            opaque_args: if flags.contains(EffectFlags::UNKNOWN) { u64::MAX } else { 0 },
            returns: u64::MAX,
            shared_ret: true,
            shared_beyond_args: true,
        }
    }
}

/// Bits that are never user-visible effects.
const HIDDEN: u16 = EffectFlags::GC | EffectFlags::YIELD | EffectFlags::RESIZE | EffectFlags::ALLOC;

/// The `uses {…}` vocabulary and the bits each name covers. `read` covers
/// the clock and mutable statics too: what a function reads besides its
/// arguments.
pub const VOCABULARY: &[(&str, u16)] = &[
    ("read", EffectFlags::READ | EffectFlags::HOST),
    ("write", EffectFlags::WRITE),
    ("net", EffectFlags::NET),
    ("env", EffectFlags::ENV),
    ("exec", EffectFlags::EXEC),
    ("ffi", EffectFlags::FFI),
    ("thread", EffectFlags::THREAD),
    ("suspend", EffectFlags::SUSPEND | EffectFlags::ATTACH_PARK),
    ("mutate", EffectFlags::HEAP_MUT),
];

/// The `uses {…}` names for `visible`, then `unknown` for effects this
/// analysis cannot see (no declaration covers those).
pub fn uses_names(visible: EffectFlags) -> Vec<&'static str> {
    let mut out: Vec<&str> = VOCABULARY
        .iter()
        .filter(|(_, bits)| visible.contains(*bits))
        .map(|(n, _)| *n)
        .collect();
    if visible.contains(EffectFlags::UNKNOWN) {
        out.push("unknown");
    }
    out
}

/// `uses {read, write}` for `visible`.
pub fn uses_clause(visible: EffectFlags) -> String {
    format!("uses {{{}}}", uses_names(visible).join(", "))
}

/// The bits a declaration's names allow.
pub fn allowed(names: &[String]) -> EffectFlags {
    let bits = names
        .iter()
        .filter_map(|n| VOCABULARY.iter().find(|(v, _)| v == n))
        .fold(0, |acc, (_, bits)| acc | bits);
    EffectFlags::from_bits(bits)
}

/// Why bodies mutate their parameters, by full body name:
/// `(parameter index, "writes field `x`")`.
pub type Mutations = HashMap<String, Vec<(u32, String)>>;

/// Summaries of every body compiled so far, by full body name
/// (`module::f`, `module::Owner::m`) and by [`DefId`] for functions.
#[derive(Debug, Default)]
pub struct ProgramEffects {
    fns: HashMap<DefId, Summary>,
    by_name: HashMap<String, Summary>,
    /// Trait methods of every module so far, with their declarations.
    traits: Vec<super::TraitEffects>,
    /// Why a body mutates each parameter it mutates, by full body name:
    /// `(parameter index, "writes field `x`")`.
    mutations: Mutations,
    /// The full body name of each trait impl method so far, by the module
    /// of its `impl` and the key its calls name (the instance's
    /// `method_fqns`): what a later module's call of that instance runs.
    instance_bodies: HashMap<(String, String), String>,
    /// Trait default method bodies by their key (`Class__default__m`):
    /// the body's name.
    default_bodies: HashMap<String, String>,
    /// The same by the key alone (`IntoIterator__Bag__into_iter`): the
    /// instance a `for` loop's desugar names (#2821).
    instance_by_key: HashMap<String, String>,
    /// A `drop` so far may change the length of an array or `Vec`.
    drop_resizes: bool,
    /// The module being compiled is the program's last, so every impl of a
    /// trait is known.
    last_module: bool,
}

impl ProgramEffects {
    /// Say whether the module compiled next is the program's last.
    pub fn set_last_module(&mut self, last: bool) {
        self.last_module = last;
    }

    /// What `recv.method()` on a value of trait type `class` may change:
    /// what the trait does not declare `readonly`, and in the program's last
    /// module, which knows every impl, only what some impl writes. `None`
    /// when no such trait has `method`.
    ///
    /// For the call itself only. A body that makes the call still counts as
    /// writing what the trait declares (`Cx::trait_call_mutates`), so what a
    /// `readonly` value may be passed to (E0107) does not depend on the
    /// impls a program has.
    fn trait_value_mutates(&self, checker: &Checker, class: &str, method: &str) -> Option<u64> {
        let declared = trait_mutates(checker, Some(class), method)?;
        if !self.last_module {
            return Some(declared);
        }
        let mut written = 0;
        for inst in checker.generics().instances().iter().filter(|i| short_name(&i.class) == short_name(class)) {
            let body = inst.method_fqns.get(method).and_then(|fqn| {
                if fqn.contains("__default__") { self.default_body(fqn) } else { self.instance_body(&inst.defined_module, fqn) }
            });
            // An impl with no body seen (a builtin's) may write.
            let Some((_, s)) = body else { return Some(declared) };
            written |= s.mutates;
        }
        Some(declared & written)
    }

    /// Why the body named `key` (or `module::key`) mutates its parameter
    /// `j`, when an earlier module said. `.m()` names a method and a trait
    /// method's name its impl: `owner` is the class it was called on and
    /// `trait_name` the trait, when the call knows them; `module_path` is
    /// the calling module.
    ///
    /// Several bodies may share a short name (`HashMap::insert`,
    /// `SortedSet::insert`): the owner and the trait pick among them, and
    /// what is still a tie goes to the first by name, never to the map's
    /// iteration order (#2464).
    fn mutation_reason(&self, key: &str, owner: Option<&str>, trait_name: Option<&str>, module_path: &str, j: u32) -> Option<String> {
        let method = key.starts_with('.');
        let key = key.trim_start_matches('.').trim_end_matches("()");
        let reason = |name: &str| self.mutations.get(name)?.iter().find(|(k, _)| *k == j).map(|(_, r)| r.clone());
        let exact = match owner {
            // The keys `Cx::method` finds an inherent method's summary under.
            Some(owner) if method => [format!("{owner}::{key}"), format!("{module_path}::{owner}::{key}"), format!("core::{owner}::{key}")]
                .iter()
                .find_map(|k| reason(k)),
            _ => reason(key),
        };
        if exact.is_some() {
            return exact;
        }
        // The first by name of the bodies `path::key` that `keep` takes.
        let first = |key: &str, keep: &dyn Fn(&str) -> bool| {
            let suffix = format!("::{key}");
            let mut names: Vec<&str> =
                self.mutations.keys().map(String::as_str).filter(|name| name.strip_suffix(&suffix).is_some_and(keep)).collect();
            names.sort_unstable();
            names.into_iter().find_map(reason)
        };
        let Some(head) = owner.map(type_head) else {
            return first(key, &|_| true);
        };
        let of_owner = |path: &str| {
            type_head(path) == head
                && trait_name.is_none_or(|t| path.rsplit_once(" for ").is_some_and(|(tr, _)| short_name(tr) == short_name(t)))
        };
        // A method of another class or trait says nothing of this call; a
        // name that is also some trait method's may still be a function.
        first(short_name(key), &of_owner).or_else(|| if method || trait_name.is_some() { None } else { first(key, &|_| true) })
    }

    /// A trait's default method body by its key (`Write__default__write_from`),
    /// as an earlier module recorded it: its name and summary.
    fn default_body(&self, fqn: &str) -> Option<(&str, Summary)> {
        let name = self.default_bodies.get(fqn)?;
        Some((name.as_str(), *self.by_name.get(name)?))
    }

    /// The impl body an earlier module recorded for the method `fqn` of an
    /// instance declared in `module`: its full name and summary.
    fn instance_body(&self, module: &str, fqn: &str) -> Option<(&str, Summary)> {
        let name = self.instance_bodies.get(&(module.to_string(), fqn.to_string()))?;
        Some((name.as_str(), *self.by_name.get(name)?))
    }

    /// Why the body named `name` mutates its parameter `j`, when an earlier
    /// module said.
    fn reason_of(&self, name: &str, j: u32) -> Option<String> {
        self.mutations.get(name)?.iter().find(|(k, _)| *k == j).map(|(_, r)| r.clone())
    }

    /// The summary of the body named `name` (`module::f`, `module::Owner::m`).
    pub fn summary_named(&self, name: &str) -> Option<Summary> {
        self.by_name.get(name).copied()
    }

    /// Whether `Owner::drop` keeps nothing of `self` past its return: an
    /// early free may run it and then free the object. `owner` is the class
    /// key, bare or module-qualified. `false` when no summary was recorded.
    pub fn drop_keeps_nothing(&self, owner: &str) -> bool {
        let key = format!("{owner}::drop");
        let suffix = format!("::{key}");
        let found = self.by_name.get(key.as_str()).copied().or_else(|| {
            let mut hits = self.by_name.iter().filter(|(n, _)| n.ends_with(&suffix));
            let first = hits.next().map(|(_, s)| *s);
            // Two modules' classes of one short name: do not guess.
            if hits.next().is_some() { None } else { first }
        });
        found.is_some_and(|s| s.escapes & 1 == 0 && s.keeps & 1 == 0 && s.opaque_args & 1 == 0)
    }

    /// `body` (as the HIR optimizer left it) with early frees of the
    /// objects nothing else reaches ([`early_free`]), when it has any.
    /// `host` names the host native a call node runs, as planned; `slots`
    /// is what the plan keeps in frame slots.
    pub fn early_frees(
        &self,
        checker: &Checker,
        module_path: &str,
        module: &HirModule,
        body: &HirBody,
        host: &dyn Fn(HirId) -> Option<usize>,
        slots: &early_free::Slots<'_>,
    ) -> Option<HirBody> {
        let lookup = |callee: &Callee, args: &[HirId]| self.call_summary(checker, module_path, body, callee, args);
        early_free::rewrite(checker, module, body, &lookup, host, slots)
    }

    /// `body` with the objects its arena regions make flagged
    /// ([`region`]), when it flags any.
    pub fn region_makes(&self, checker: &Checker, module_path: &str, module: &HirModule, body: &HirBody) -> Option<HirBody> {
        let lookup = |callee: &Callee, args: &[HirId]| self.call_summary(checker, module_path, body, callee, args);
        region::mark(module, body, &lookup)
    }

    /// `body` with regions opened where a heavy clone's result dies
    /// ([`region::infer`]), or `None` when none is.
    pub fn region_infer(&self, checker: &Checker, module_path: &str, module: &HirModule, body: &HirBody, heavy: &dyn Fn(HirId) -> bool) -> Option<HirBody> {
        let lookup = |callee: &Callee, args: &[HirId]| self.call_summary(checker, module_path, body, callee, args);
        region::infer(module, body, &lookup, heavy)
    }

    /// Function `body` as its region clone runs it ([`region::mark_clone`]),
    /// or `None` when a clone does not suit it.
    pub fn region_clone(&self, checker: &Checker, module_path: &str, module: &HirModule, body: &HirBody) -> Option<HirBody> {
        let lookup = |callee: &Callee, args: &[HirId]| self.call_summary(checker, module_path, body, callee, args);
        region::mark_clone(module, body, &lookup)
    }

    /// Whether `body` opens an arena region.
    pub fn has_region(body: &HirBody) -> bool {
        body.exprs.iter().any(|e| matches!(e.kind, HirKind::Builtin { op: Builtin::RegionEnter, .. }))
    }

    /// `body` with a free at the end of each stream or generator local's scope, for a
    /// body [`Self::early_frees`] does not run on.
    pub fn keep_closing(body: &HirBody) -> Option<HirBody> {
        early_free::keep_closing(body)
    }

    /// Body `index` of `module` with its copy-on-write ops ([`cow`]), when
    /// it needs any. `mutates` holds the summary bits of each body of `module`: the
    /// parameters it writes in place for its caller.
    pub fn cow_rewrite(&self, checker: &Checker, module_path: &str, module: &HirModule, index: usize, mutates: &[u64]) -> cow::Rewrite {
        // The rewrite may analyse a body it made (loop views): each call is
        // read in the body that holds it.
        let lookup = |b: &HirBody, callee: &Callee, args: &[HirId]| self.call_summary_with(checker, module_path, b, callee, args, mutates);
        cow::rewrite(checker, module, &module.bodies[index], &lookup, mutates.get(index).copied().unwrap_or(0))
    }

    /// What a call in `body` may do, from the summaries recorded so far:
    /// the solver's view of a call ([`Cx::named`], [`Cx::method`]) without
    /// its fixed point. `None` (unknown) where that view needs more.
    fn call_summary(&self, checker: &Checker, module_path: &str, body: &HirBody, callee: &Callee, args: &[HirId]) -> Option<Summary> {
        self.call_summary_with(checker, module_path, body, callee, args, &[])
    }

    /// [`Self::call_summary`], where `mutates` says what each body of the
    /// module writes: the lambdas the call passes among them.
    fn call_summary_with(&self, checker: &Checker, module_path: &str, body: &HirBody, callee: &Callee, args: &[HirId], mutates: &[u64]) -> Option<Summary> {
        let s = self.callee_summary(checker, module_path, body, callee, args)?;
        if s.bound_writes.is_empty() {
            return Some(s);
        }
        // The callee's writes through its bounds, as this call's impls
        // decide them (#2921); one passed on to the calling body's bounds
        // stays a write here.
        let Some(at) = call_at(body, args) else { return Some(s) };
        let e = body.expr(at);
        let dicts = e.node.and_then(|n| checker.call_dicts_at(n)).or_else(|| checker.call_dicts_for_span(e.span.0, e.span.1));
        let forwards = call_forwards(checker, body, at);
        let impl_mutates = |inst: &crate::typechecking::generics::InstanceDef, fqn: &str| {
            if fqn.contains("__default__") {
                return self.default_body(fqn).map(|(_, s)| s.mutates);
            }
            self.instance_body(&inst.defined_module, fqn).map(|(_, s)| s.mutates)
        };
        let fn_mutates = |id: HirId, arg: u32| {
            let bits = self.fn_value_mutates(checker, module_path, body, id, mutates)?;
            Some(if arg < 64 && bits & (1u64 << arg) == 0 { FnWrite::No } else { FnWrite::Yes })
        };
        Some(
            resolve_bound_writes(s, &|write| match &write.callee {
                BoundCallee::Method(m) => bound_write_at(checker, dicts, forwards, m, write.arg, &impl_mutates),
                BoundCallee::Param(k) => fn_write_at(body, args, *k, write.arg, &fn_mutates),
                BoundCallee::Capture(_) | BoundCallee::Open => open_write_at(body, args, write),
            })
            .0,
        )
    }

    /// What the function value `id` of `body` mutates of its arguments, when
    /// it is known which function it is: a named one, a lambda (by the bits
    /// of its body in `mutates`), or a local only ever bound to one.
    fn fn_value_mutates(&self, checker: &Checker, module_path: &str, body: &HirBody, id: HirId, mutates: &[u64]) -> Option<u64> {
        match &body.expr(id).kind {
            HirKind::Lambda { body: inner } => mutates.get(*inner).copied(),
            HirKind::Global { name, def } => self.named_summary(checker, module_path, name, *def).map(|s| s.mutates),
            HirKind::Local(l) => {
                let mut bound = None;
                for e in &body.exprs {
                    match e.kind {
                        HirKind::Let { local, init: Some(init) } if local == *l && bound.replace(init).is_some() => return None,
                        HirKind::Assign { place, .. } if body.expr(place).kind == HirKind::Local(*l) => return None,
                        _ => {}
                    }
                }
                match &body.expr(bound?).kind {
                    HirKind::Local(_) => None,
                    _ => self.fn_value_mutates(checker, module_path, body, bound?, mutates),
                }
            }
            _ => None,
        }
    }

    /// The summary of the impl body the call of trait method `name` on
    /// `args[0]`, of class `owner`, runs, when the checker picked its
    /// instance ([`Cx::call_impl`]).
    fn impl_summary(&self, checker: &Checker, body: &HirBody, name: &str, args: &[HirId], owner: &str) -> Option<Summary> {
        if !checker.generics().typeclasses.values().any(|t| t.methods.iter().any(|m| m.name == name)) {
            return None;
        }
        let e = body.expr(call_at(body, args)?);
        let dicts = e.node.and_then(|n| checker.call_dicts_at(n)).or_else(|| checker.call_dicts_for_span(e.span.0, e.span.1))?;
        let (inst, fqn) = dicts.iter().find_map(|inst| {
            let fqn = inst.method_fqns.get(name)?;
            (class_of(inst.args.first()) == Some(owner)).then_some((inst, fqn))
        })?;
        if fqn.contains("__default__") {
            return self.default_body(fqn).map(|(_, s)| s);
        }
        self.instance_body(&inst.defined_module, fqn).map(|(_, s)| s)
    }

    /// What a call of `callee` may do, before the call's impls decide the
    /// callee's writes through its bounds.
    fn callee_summary(&self, checker: &Checker, module_path: &str, body: &HirBody, callee: &Callee, args: &[HirId]) -> Option<Summary> {
        match callee {
            Callee::Named { name, def, .. } => self.named_summary(checker, module_path, name, *def).or_else(|| {
                // `Trait::m(p)` on a value of a type parameter's type.
                let method = name.rsplit("::").next().unwrap_or(name);
                bound_call_summary(checker, body, *args.first()?, method, true)
            }),
            Callee::Method { name } => {
                let recv = body.expr(*args.first()?);
                let ty = recv.ty.as_ref();
                match ty.map(crate::typechecking::ty::strip_readonly) {
                    Some(Ty::Existential { class }) => return self.trait_value_mutates(checker, class, name).map(trait_call_summary),
                    Some(Ty::Var(_)) => return bound_call_summary(checker, body, args[0], name, false),
                    _ => {}
                }
                let owner = checker.class_owner_at_span(recv.span).or_else(|| class_of(ty).map(str::to_string))?;
                let key = format!("{owner}::{name}");
                [key.clone(), format!("{module_path}::{key}"), format!("core::{key}")]
                    .iter()
                    .find_map(|k| self.by_name.get(k.as_str()).copied())
                    // A trait's method: its impl may write or keep the
                    // receiver, a `Vec` too (#3737).
                    .or_else(|| self.impl_summary(checker, body, name, args, &owner))
            }
            Callee::Value(f) => match &body.expr(*f).kind {
                HirKind::Global { name, def } => self.named_summary(checker, module_path, name, *def),
                _ => None,
            },
            Callee::Resolved(_) => None,
        }
    }

    fn named_summary(&self, checker: &Checker, module_path: &str, name: &str, def: Option<DefId>) -> Option<Summary> {
        let current = checker.current_module_name() == module_path;
        let def = def.or_else(|| current.then(|| checker.def_id_of(name)).flatten());
        if let Some(def) = def {
            if let Some(&s) = self.fns.get(&def) {
                return Some(s);
            }
            // `fns` holds functions only: a static method's def (`H::wrap`)
            // is found by its body's name below, as the solver finds it
            // (`Cx::known_named`). A function with no summary is unknown.
            use crate::typechecking::DefKind;
            if checker.def_interner().info(def).is_some_and(|info| matches!(info.kind, DefKind::Fn | DefKind::Ffi)) {
                return None;
            }
        }
        if let Some(&s) = self.by_name.get(name).or_else(|| self.by_name.get(format!("{module_path}::{name}").as_str())) {
            return Some(s);
        }
        // A trait impl method by its instance key (a `for` loop's
        // `into_iter` / `next`).
        if let Some(&s) = self.instance_by_key.get(name).and_then(|n| self.by_name.get(n)) {
            return Some(s);
        }
        // An imported type's static (`Pool::with_capacity`), by the module
        // the type is in; never a host native of the same short name.
        if let Some((owner, m)) = name.rsplit_once("::")
            && let Some(key) = checker.resolve_class_key(owner)
            && let Some(&s) = self.by_name.get(format!("{key}::{m}").as_str())
        {
            return Some(s);
        }
        if user_type_member(checker, name) {
            return None;
        }
        let member = name.rsplit_once("::");
        let method = member.map_or(name, |(_, m)| m);
        if checker.generics().typeclasses.values().any(|t| t.methods.iter().any(|m| m.name == method)) {
            return None;
        }
        if is_vec_ctor(name) || name == "Vec::from" || member.is_some_and(|(owner, m)| checker.tag_for(owner, m).is_some()) {
            return Some(Summary {
                returns: u64::MAX,
                ..Summary::default()
            });
        }
        let short = if current && let Some(export) = checker.scope_binding(name) {
            escape::fresh_registry(export).unwrap_or(export.short_name()).to_string()
        } else {
            name.to_string()
        };
        let flags = classify_host_name(&short);
        // Only a known native: anything else is a user function this view
        // cannot see. One that writes the heap may write any argument (as
        // [`Cx::named`] has it), so copy-on-write makes a `Vec` it is
        // handed unique first.
        (!flags.contains(EffectFlags::UNKNOWN) || escape::is_listed_host(&short)).then(|| {
            let mut s = escape::host_summary(&short, Summary::of(flags));
            if flags.contains(EffectFlags::HEAP_MUT) {
                s.mutates = if escape::writes_first_arg_only(&short) { 1 } else { u64::MAX };
            }
            s
        })
    }

    /// Whether a `drop` of the modules so far may change the length of an
    /// array or `Vec`. A finalizer runs at any allocation, so while this is
    /// `false` and no later module has such a `drop` either, an allocation
    /// leaves every length as it was.
    pub fn drop_may_resize(&self) -> bool {
        self.drop_resizes
    }

    /// Keep why a module's bodies mutate their parameters
    /// ([`ModuleEffects::mutations`]), so a later module's E0107 can say so.
    pub fn record_mutations(&mut self, mutations: Mutations) {
        self.mutations.extend(mutations);
    }

    /// Keep `module`'s summaries for the modules compiled after it.
    pub fn record(&mut self, module: &HirModule, checker: &Checker, module_path: &str, summaries: &[Summary]) {
        self.traits.extend(module.trait_effects.iter().cloned());
        for (fqn, &i) in &module.instance_fns {
            self.instance_bodies.insert((module_path.to_string(), fqn.clone()), module.bodies[i].name.clone());
            self.instance_by_key.insert(fqn.clone(), module.bodies[i].name.clone());
        }
        for (fqn, &i) in &module.default_fns {
            self.default_bodies.insert(fqn.clone(), module.bodies[i].name.clone());
        }
        // The overloads of a name share it and its def: a later module's
        // call may run any of them.
        let mut named: HashMap<&str, Summary> = HashMap::default();
        for (body, &s) in module.bodies.iter().zip(summaries) {
            if !matches!(body.kind, BodyKind::Function | BodyKind::Method) {
                continue;
            }
            let s = *named.entry(body.name.as_str()).and_modify(|all| *all = all.join(s)).or_insert(s);
            self.by_name.insert(body.name.clone(), s);
            self.drop_resizes |= short_name(&body.name) == "drop" && !s.is_steady();
            if body.kind == BodyKind::Function
                && let Some(def) = def_of(checker, module_path, &body.name)
            {
                self.fns.insert(def, s);
            }
        }
    }
}

/// Names of `module`'s pure functions and methods, as a callee is looked
/// up ([`crate::pure_call::name_in`]): each body's own name, local (`f`,
/// `Owner::m`, `Trait for Owner::m`) and with the module path in front. A
/// name with several bodies (overloads) is listed when all of them are
/// pure. No body is listed under its short name alone: a bare `m(..)` or
/// another type's `Other::m(..)` is not a call of `Owner::m` (#2436).
pub fn pure_names(module: &HirModule, module_path: &str, summaries: &[Summary]) -> HashSet<String> {
    names_where(module, module_path, summaries, Summary::is_pure)
}

/// Functions and methods that never change the length of an array or
/// `Vec` (no append, resize, yield or unknown code), whatever they are
/// passed.
pub fn steady_names(module: &HirModule, module_path: &str, summaries: &[Summary]) -> HashSet<String> {
    names_where(module, module_path, summaries, Summary::is_steady)
}

/// Whether some body of each short name (`f`, the `m` of `Owner::m`) among
/// `module`'s functions and methods is impure: the names and verdicts the
/// E0805 hints go by ([`HirModule::par_escape_hints`]).
pub fn impure_short_names(module: &HirModule, summaries: &[Summary]) -> HashMap<String, bool> {
    let mut out: HashMap<String, bool> = HashMap::default();
    for (body, s) in module.bodies.iter().zip(summaries) {
        if matches!(body.kind, BodyKind::Function | BodyKind::Method) {
            *out.entry(short_name(&body.name).to_string()).or_default() |= !s.is_pure();
        }
    }
    out
}

/// The pure functions of a lone module, for the tests of the passes that
/// take them.
#[cfg(test)]
pub(crate) fn lone_module_effects(module: &HirModule, checker: &Checker) -> (HashSet<String>, HashMap<String, bool>) {
    let program = ProgramEffects::default();
    let summaries = ModuleEffects::solve(module, checker, "", &program).summaries;
    (pure_names(module, "", &summaries), impure_short_names(module, &summaries))
}

/// How a function or method body is written: what its names are keyed on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameShape {
    /// `fn f` at the top of a module.
    Function,
    /// `fn inner` inside another body (`outer::inner`), or a method of an
    /// impl written inside one.
    Nested,
    /// A method of `impl Owner`, or a trait's own default body.
    Method,
    /// A method of `impl Trait for Owner`.
    TraitImpl,
}

/// The shape of `body` and its short name, from its module-local name.
fn name_shape(kind: BodyKind, local: &str) -> Option<(NameShape, &str)> {
    let (owner, short) = match local.rsplit_once("::") {
        Some((owner, short)) => (Some(owner), short),
        None => (None, local),
    };
    let shape = match (kind, owner) {
        (BodyKind::Function, None) => NameShape::Function,
        (BodyKind::Function, Some(_)) => NameShape::Nested,
        (BodyKind::Method, Some(owner)) if owner.contains(' ') => NameShape::TraitImpl,
        (BodyKind::Method, Some(owner)) if owner.contains("::") => NameShape::Nested,
        (BodyKind::Method, Some(_)) => NameShape::Method,
        _ => return None,
    };
    Some((shape, short))
}

fn names_where(module: &HirModule, module_path: &str, summaries: &[Summary], ok: impl Fn(Summary) -> bool) -> HashSet<String> {
    // Every body of a name has to qualify: the overloads of `f` share it.
    let mut by_name: HashMap<&str, bool> = HashMap::default();
    for (body, s) in module.bodies.iter().zip(summaries) {
        let Some(local) = local_name(module_path, &body.name) else { continue };
        if name_shape(body.kind, local).is_none() {
            continue;
        }
        *by_name.entry(local).or_insert(true) &= ok(*s);
        if local != body.name {
            *by_name.entry(body.name.as_str()).or_insert(true) &= ok(*s);
        }
    }
    by_name.into_iter().filter(|(_, good)| *good).map(|(name, _)| name.to_string()).collect()
}

/// The env var that turns [`log_seed_disagreements`] on in a debug build.
const SEED_DIFF_ENV: &str = "COIL_EFFECTS_SEED_DIFF";

/// Debug builds, with `COIL_EFFECTS_SEED_DIFF` set: one stderr line for each
/// function and method the checker's AST walk and these summaries disagree
/// on being length-stable, with the body's shape and what it does here.
/// `ast_steady` is the walk's set ([`crate::effects::LengthStability::fns`]),
/// which the checker's bounds proofs (`index_facts`) still read: it runs
/// before there is any HIR.
pub(crate) fn log_seed_disagreements(module: &HirModule, module_path: &str, fx: &ModuleEffects<'_>, ast_steady: &HashSet<String>) {
    if !cfg!(debug_assertions) || std::env::var_os(SEED_DIFF_ENV).is_none() {
        return;
    }
    for (index, body) in module.bodies.iter().enumerate() {
        let Some(local) = local_name(module_path, &body.name) else { continue };
        let Some((shape, short)) = name_shape(body.kind, local) else { continue };
        // The walk keys a method `Owner::m` whatever trait the impl is
        // for, without the owner's type arguments, and a nested function
        // by its bare name.
        let key = match shape {
            NameShape::Function => local.to_string(),
            NameShape::Nested => short.to_string(),
            NameShape::Method | NameShape::TraitImpl => {
                let owner = local.rsplit_once("::").map_or("", |(o, _)| o);
                let owner = owner.rsplit_once(" for ").map_or(owner, |(_, o)| o);
                let owner = owner.split('<').next().unwrap_or(owner);
                format!("{owner}::{short}")
            }
        };
        let (ast, hir) = (ast_steady.contains(&key), fx.summaries[index].is_steady());
        if ast != hir {
            let side = |yes: bool| if yes { "steady" } else { "not" };
            eprintln!("effects-seed\tsteady\tast={}\thir={}\t{shape:?}\t{module_path}\t{}\t{}", side(ast), side(hir), body.name, fx.why(index));
        }
    }
}

thread_local! {
    static EFFECTS_CAPTURE: std::cell::RefCell<Option<EffectsCapture>> =
        const { std::cell::RefCell::new(None) };
}

/// Effects recorded by [`start_effects_capture`] (`coil dissect --effects`).
#[derive(Debug, Default)]
pub struct EffectsCapture {
    /// `(body name, description)` per function and method, in compile order.
    pub fns: Vec<(String, String)>,
    /// `(body name, escape facts)` per function and method, in compile
    /// order: `keeps `x`; returns `y`; result fresh`.
    pub escape: Vec<(String, String)>,
    /// Why auto-par left a loop or a function sequential.
    pub auto_par: Vec<String>,
    /// Auto-par was off for some module.
    pub auto_par_off: bool,
}

/// Start recording each module's effects as codegen compiles it.
pub fn start_effects_capture() {
    EFFECTS_CAPTURE.with(|c| *c.borrow_mut() = Some(EffectsCapture::default()));
}

/// Everything recorded since [`start_effects_capture`].
pub fn take_effects_capture() -> EffectsCapture {
    EFFECTS_CAPTURE.with(|c| c.borrow_mut().take().unwrap_or_default())
}

pub(crate) fn effects_capture_active() -> bool {
    EFFECTS_CAPTURE.with(|c| c.borrow().is_some())
}

/// Record `fx`'s functions and the auto-par explanations (`None`: auto-par off).
pub(crate) fn capture(module: &HirModule, fx: &ModuleEffects<'_>, auto_par: Option<Vec<String>>) {
    let fns: Vec<(String, String)> = module
        .bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(b.kind, BodyKind::Function | BodyKind::Method))
        .map(|(i, b)| (b.name.clone(), fx.describe(i)))
        .collect();
    let escape: Vec<(String, String)> = module
        .bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(b.kind, BodyKind::Function | BodyKind::Method))
        .map(|(i, b)| (b.name.clone(), fx.describe_escape(i)))
        .collect();
    EFFECTS_CAPTURE.with(|c| {
        if let Some(out) = c.borrow_mut().as_mut() {
            out.fns.extend(fns);
            out.escape.extend(escape);
            match auto_par {
                Some(lines) => out.auto_par.extend(lines),
                None => out.auto_par_off = true,
            }
        }
    });
}

/// Effects of every function and method in one checked file (`""` module),
/// for editor hover: `(name, description)`.
pub fn describe_fns(checker: &Checker, ast: &parser::ast::Output<'_>) -> Vec<(String, String)> {
    let sidecar = checker.typed_sidecar();
    let module = super::build_module(checker, &sidecar, "", ast);
    let program = ProgramEffects::default();
    let fx = ModuleEffects::solve(&module, checker, "", &program);
    module
        .bodies
        .iter()
        .enumerate()
        .filter(|(_, b)| matches!(b.kind, BodyKind::Function | BodyKind::Method))
        .map(|(i, b)| (b.name.clone(), fx.describe(i)))
        .collect()
}

/// Broken effect declarations in one checked file (`""` module), for the
/// editor: codegen reports the same errors.
pub fn effect_declaration_errors(checker: &Checker, ast: &parser::ast::Output<'_>) -> Vec<reporting::Message> {
    if !declares_effects(ast) {
        return Vec::new();
    }
    let sidecar = checker.typed_sidecar();
    let module = super::build_module(checker, &sidecar, "", ast);
    let program = ProgramEffects::default();
    ModuleEffects::solve(&module, checker, "", &program).violation_messages()
}

/// Why auto-par leaves loops and functions of this module sequential when
/// purity is all that stops it: each counted loop or fork site that would
/// split if every function it calls were pure, with the impure callee and
/// the first reason it is impure ("`step` calls `write_all` (write)").
pub(crate) fn auto_par_explanations(module: &HirModule, module_path: &str, fx: &ModuleEffects<'_>, pure: &HashSet<String>) -> Vec<String> {
    let mut all = pure.clone();
    for body in &module.bodies {
        if matches!(body.kind, BodyKind::Function | BodyKind::Method)
            && let Some(local) = local_name(module_path, &body.name)
        {
            all.insert(local.to_string());
            all.insert(local.rsplit("::").next().unwrap_or(local).to_string());
        }
    }
    let mut out = Vec::new();
    let actual = module.loop_par_sites(fx.cx.checker, module_path, pure);
    let mut blocked: Vec<_> = module.loop_par_sites(fx.cx.checker, module_path, &all)
        .into_iter()
        .filter(|(span, _)| !actual.contains_key(span))
        .collect();
    blocked.sort_by_key(|(span, _)| *span);
    let owner_of = |(start, end): (usize, usize)| {
        module
            .bodies
            .iter()
            .filter(|b| matches!(b.kind, BodyKind::Function | BodyKind::Method | BodyKind::Test))
            .filter(|b| b.span.0 <= start && end <= b.span.1)
            .min_by_key(|b| b.span.1 - b.span.0)
    };
    // A fold whose terms are not proved to have one sign (#2423).
    let mut unsigned: Vec<_> = module.loop_par_unsigned(fx.cx.checker, module_path, pure).into_iter().collect();
    unsigned.sort_by_key(|(span, _)| *span);
    for (span, site) in unsigned {
        let Some(owner) = owner_of(span) else { continue };
        let (op, signs) = match site.op {
            crate::hir::par::LoopReduceOp::Mul => ("*", "`>= 1` or `<= -2`"),
            _ => ("+", "all `>= 0` or all `<= 0`"),
        };
        out.push(format!(
            "loop over `{}` in `{}` not parallelized: the terms of its `{op}` fold onto `{}` are not proved {signs}",
            site.index, owner.name, site.acc
        ));
    }
    // A fold signed by a run-time test of its captures.
    let mut guarded: Vec<_> = actual.iter().filter(|(_, site)| !site.guard.is_empty()).collect();
    guarded.sort_by_key(|(span, _)| **span);
    for (&span, site) in guarded {
        let Some(owner) = owner_of(span) else { continue };
        let tests: Vec<String> = site.guard.iter().map(|t| format!("`{t}`")).collect();
        let (op, signs) = match site.op {
            crate::hir::par::LoopReduceOp::Mul => ("*", "may be `0` or `-1`"),
            _ => ("+", "may have both signs"),
        };
        out.push(format!(
            "loop over `{}` in `{}` parallel only when {}: otherwise the terms of its `{op}` fold onto `{}` {signs}",
            site.index,
            owner.name,
            tests.join(" and "),
            site.acc
        ));
    }
    for ((start, end), site) in blocked {
        let Some(owner) = owner_of((start, end)) else { continue };
        let reasons = impure_callees(fx, owner, (start, end), pure);
        if reasons.is_empty() {
            continue;
        }
        out.push(format!(
            "loop over `{}` in `{}` not parallelized: {}",
            site.index,
            owner.name,
            reasons.join("; ")
        ));
    }
    let actual = module.par_fork_sites(fx.cx.checker, pure);
    let mut blocked: Vec<String> = module
        .par_fork_sites(fx.cx.checker, &all)
        .into_keys()
        .filter(|name| !actual.contains_key(name))
        .collect();
    blocked.sort();
    for name in blocked {
        let index = fx.cx.by_name.get(name.as_str()).copied().flatten();
        let Some(reason) = index.and_then(|i| fx.first_reason(i)) else { continue };
        out.push(format!("`{name}` not parallelized: `{name}` {reason}"));
    }
    out
}

/// "`f` calls `write_all` (write)" for each impure user function called in
/// `owner` inside `span`.
fn impure_callees(fx: &ModuleEffects<'_>, owner: &HirBody, span: super::Span, pure: &HashSet<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::default();
    for e in &owner.exprs {
        let HirKind::Call { callee: Callee::Named { name, .. }, .. } = &e.kind else { continue };
        if e.span.0 < span.0 || span.1 < e.span.1 || pure.contains(name) || !seen.insert(name.clone()) {
            continue;
        }
        let Some(Some(i)) = fx.cx.by_name.get(name.as_str()) else { continue };
        if let Some(reason) = fx.first_reason(*i) {
            out.push(format!("`{name}` {reason}"));
        }
    }
    out
}

/// Some function in `ast` is `pure fn` or has a `uses {…}` clause.
pub fn declares_effects(ast: &parser::ast::Output<'_>) -> bool {
    use parser::ast::Expression as E;
    let any = |items: &[parser::ast::Output<'_>]| items.iter().any(declares_effects);
    match ast.1.as_ref() {
        E::Function { effects, .. } => effects.is_some(),
        E::Program(items) | E::Block(items) | E::Fragment(items) => any(items),
        E::Implementation { methods, .. } | E::TypeClassImpl { methods, .. } | E::TypeClass { methods, .. } => {
            any(methods)
        }
        E::Method(_, inner) | E::Module(_, inner) | E::Expr(inner) | E::Statement(inner) => declares_effects(inner),
        _ => false,
    }
}

/// The last segment of a path: `shapes::Shape` → `Shape`.
fn short_name(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// The short name of the type a method's owner path names: `Tally` for
/// `store::Tally`, `Pair<int>` and `store::Show for Tally`.
fn type_head(owner: &str) -> &str {
    let ty = owner.rsplit_once(" for ").map_or(owner, |(_, ty)| ty);
    short_name(ty.split('<').next().unwrap_or(ty).trim())
}

/// `name` without the module prefix, or `None` when it is not this module's.
pub(crate) fn local_name<'a>(module_path: &str, name: &'a str) -> Option<&'a str> {
    if module_path.is_empty() {
        return Some(name);
    }
    name.strip_prefix(module_path)?.strip_prefix("::")
}

pub(super) fn def_of(checker: &Checker, module_path: &str, name: &str) -> Option<DefId> {
    let local = local_name(module_path, name)?;
    checker
        .interned_def(module_path, local)
        .or_else(|| (checker.current_module_name() == module_path).then(|| checker.def_id_of(local)).flatten())
}

/// A module's solved summaries, with what it takes to explain them.
pub struct ModuleEffects<'a> {
    cx: Cx<'a>,
    pub summaries: Vec<Summary>,
}

impl<'a> ModuleEffects<'a> {
    pub fn solve(module: &'a HirModule, checker: &'a Checker, module_path: &'a str, program: &'a ProgramEffects) -> Self {
        let mut by_def = HashMap::default();
        let mut by_name: HashMap<&str, Option<usize>> = HashMap::default();
        let mut overloads: HashMap<&str, Vec<(Option<u32>, usize)>> = HashMap::default();
        for (i, body) in module.bodies.iter().enumerate() {
            if !matches!(body.kind, BodyKind::Function | BodyKind::Method) {
                continue;
            }
            let id = checker.overload_decl_at(body.span.0, body.span.1).map(|(id, ..)| id);
            let mut names = vec![body.name.as_str()];
            if let Some(local) = local_name(module_path, &body.name)
                && local != body.name
            {
                names.push(local);
            }
            for n in names {
                by_name.entry(n).and_modify(|seen| *seen = None).or_insert(Some(i));
                overloads.entry(n).or_default().push((id, i));
            }
        }
        overloads.retain(|_, bodies| bodies.len() > 1);
        // The overloads of a name share its def, which then names no one body.
        for (i, body) in module.bodies.iter().enumerate() {
            if body.kind == BodyKind::Function
                && !overloads.contains_key(body.name.as_str())
                && let Some(def) = def_of(checker, module_path, &body.name)
            {
                by_def.insert(def, i);
            }
        }
        let facts: Vec<BodyFacts> = module.bodies.iter().map(|b| BodyFacts::new(module, b)).collect();
        let mut instances: HashMap<(String, String), Vec<InstanceBody>> = HashMap::default();
        for (name, &s) in &program.by_name {
            if let Some(key) = instance_key(name) {
                instances.entry(key).or_default().push(InstanceBody::Program(s));
            }
        }
        for (i, body) in module.bodies.iter().enumerate() {
            if body.kind == BodyKind::Method
                && let Some(key) = instance_key(&body.name)
            {
                instances.entry(key).or_default().push(InstanceBody::Local(i));
            }
        }
        let cx = Cx {
            module,
            checker,
            module_path,
            program,
            by_def,
            by_name,
            overloads,
            facts,
            instances,
        };
        let mut out = vec![Summary::default(); module.bodies.len()];
        loop {
            let mut changed = false;
            for i in 0..module.bodies.len() {
                let s = cx.body(i, &out);
                if s != out[i] {
                    out[i] = s;
                    changed = true;
                }
            }
            if !changed {
                return Self { cx, summaries: out };
            }
        }
    }

    /// Why each function and method mutates each parameter it mutates.
    pub fn mutations(&self) -> Mutations {
        let mut out = Mutations::default();
        for (i, body) in self.cx.module.bodies.iter().enumerate() {
            let m = self.summaries[i].mutates;
            if m == 0 || !matches!(body.kind, BodyKind::Function | BodyKind::Method) {
                continue;
            }
            let reasons = (0..64u32)
                .filter(|j| m & (1 << j) != 0)
                .map(|j| (j, self.mutation_reason(i, j)))
                .collect();
            out.insert(body.name.clone(), reasons);
        }
        out
    }

    /// Why body `index` mutates its parameter `j`.
    pub fn mutation_reason(&self, index: usize, j: u32) -> String {
        self.cx.mutation_reason(index, j, &self.summaries)
    }

    /// E0107 for every call that passes a `readonly` value where the callee
    /// mutates it, and for every trait impl method that mutates a
    /// parameter its trait declares `readonly` (#1558).
    pub fn readonly_messages(&self) -> Vec<reporting::Message> {
        use reporting::{ErrorCode, Message};
        let mut out = Vec::new();
        let mut seen = HashSet::default();
        for i in 0..self.cx.module.bodies.len() {
            let w = self.cx.walk_mutations(i, &self.summaries);
            for hit in w.ro_hits.unwrap_or_default() {
                if !seen.insert((hit.span, hit.message.clone())) {
                    continue;
                }
                let mut msg = Message::error(ErrorCode::InvalidAssignment, hit.message, hit.span.0..hit.span.1);
                msg.with_help(hit.help);
                out.push(msg);
            }
        }
        for (i, body) in self.cx.module.bodies.iter().enumerate() {
            let local = local_name(self.cx.module_path, &body.name).unwrap_or(&body.name);
            let Some((path, m)) = local.rsplit_once("::") else { continue };
            let Some((tr, _)) = path.split_once(" for ") else { continue };
            let declared = self.cx.checker.trait_readonly_params(tr, m);
            // What a function the caller passes writes is that call's doing.
            let bad = self.summaries[i].mutates & !fn_only(&self.summaries[i]) & declared;
            let Some(j) = (0..64u32).find(|j| bad & (1 << j) != 0) else { continue };
            let (_, param) = self.cx.callee_param(Some(i), None, j);
            let mut msg = Message::error(
                ErrorCode::InvalidAssignment,
                format!(
                    "`{local}` implements `{tr}::{m}`, which declares {param} `readonly`, but it mutates it: {}",
                    self.mutation_reason(i, j)
                ),
                body.span.0..body.span.1,
            );
            msg.with_help("an impl must keep to the trait's `readonly` parameters; drop the write, or the `readonly` from the trait".to_string());
            out.push(msg);
        }
        out
    }

    /// E0139: an escape fact a function states (`#[noescape(x)]`,
    /// `#[fresh]`) that its inferred facts do not support. Stating facts is
    /// optional; a stated fact is checked, never trusted.
    pub fn escape_messages(&self) -> Vec<reporting::Message> {
        use reporting::{ErrorCode, Message};
        let mut out = Vec::new();
        for (i, body) in self.cx.module.bodies.iter().enumerate() {
            let Some(stated) = &body.stated_escape else { continue };
            let s = self.summaries[i];
            let local = local_name(self.cx.module_path, &body.name).unwrap_or(&body.name);
            let span = stated.span.0..stated.span.1;
            for name in &stated.noescape {
                let Some(j) = body.params.iter().position(|p| body.local(*p).name == *name) else {
                    out.push(Message::error(
                        ErrorCode::EscapeMismatch,
                        format!("`#[noescape({name})]` names no parameter of `{local}`"),
                        span.clone(),
                    ));
                    continue;
                };
                let bit = if j < 64 { 1u64 << j } else { u64::MAX };
                let what = if s.escapes & bit != 0 {
                    "may keep"
                } else if s.returns & bit != 0 {
                    "may hand back in its result"
                } else {
                    continue;
                };
                let mut msg = Message::error(
                    ErrorCode::EscapeMismatch,
                    format!("`{local}` states `#[noescape({name})]`, but it {what} `{name}`"),
                    span.clone(),
                );
                msg.with_help(
                    "a call keeps a parameter when it stores it outside objects it made, captures it, or passes it where a callee keeps it; remove the attribute or the escape".to_string(),
                );
                out.push(msg);
            }
            if stated.fresh && s.shared_ret {
                let mut msg = Message::error(
                    ErrorCode::EscapeMismatch,
                    format!("`{local}` states `#[fresh]`, but its result may reach an object it did not allocate, or one something else also reaches"),
                    span.clone(),
                );
                msg.with_help("a fresh result holds only objects the call made and nothing else keeps; remove the attribute or return a new object".to_string());
                out.push(msg);
            }
        }
        out
    }

    /// Every reason body `index` is not pure, in source order.
    pub fn explain(&self, index: usize) -> Vec<Cause> {
        self.cx.walk(index, &self.summaries, true).causes.unwrap_or_default()
    }

    /// Body `index`'s user-visible effects in one line: `pure`, or its
    /// `uses {…}` and the reasons for it (`uses {write}: calls `write_all`
    /// (write)`).
    /// Every cause of an effect in `index`, hidden ones (a panic, a
    /// `defer`) included, and the parameters it calls: `; `-separated.
    fn why(&self, index: usize) -> String {
        let mut parts: Vec<String> = Vec::new();
        for cause in self.explain(index) {
            if !parts.contains(&cause.what) {
                parts.push(cause.what);
            }
        }
        if self.summaries[index].latent != 0 {
            parts.push("calls a parameter".into());
        }
        if !self.summaries[index].dispatch.is_empty() {
            parts.push("calls a trait method on a parameter".into());
        }
        parts.join("; ")
    }

    pub fn describe(&self, index: usize) -> String {
        let s = self.summaries[index];
        if s.visible.is_pure() && !s.depends_on_args() {
            return "pure".into();
        }
        let body = &self.cx.module.bodies[index];
        let mut parts: Vec<String> = Vec::new();
        let mut seen = HashSet::default();
        for cause in self.explain(index) {
            if !cause.visible.is_pure() && seen.insert(cause.what.clone()) {
                parts.push(format!("{} ({})", cause.what, uses_names(cause.visible).join(", ")));
            }
        }
        for (i, p) in body.params.iter().enumerate().take(64) {
            if s.latent & (1 << i) != 0 {
                parts.push(format!("calls parameter `{}`", body.local(*p).name));
            }
        }
        for call in s.dispatch.calls().iter() {
            if let Some(p) = body.params.get(call.param as usize) {
                parts.push(format!("calls `.{}()` on parameter `{}`", call.method, body.local(*p).name));
            }
        }
        for (i, p) in body.params.iter().enumerate().take(64) {
            if s.mutates & (1 << i) != 0 {
                match body.local(*p).name.as_str() {
                    "self" => parts.push("mutates self".to_string()),
                    n => parts.push(format!("mutates `{n}`")),
                }
            }
        }
        let head = if s.visible.is_pure() {
            "pure apart from its parameters".to_string()
        } else {
            uses_clause(s.visible)
        };
        format!("{head}: {}", parts.join("; "))
    }

    /// Body `index`'s escape facts in one line: the parameters it keeps
    /// and hands back, and whether its result is fresh.
    pub fn describe_escape(&self, index: usize) -> String {
        let s = self.summaries[index];
        let body = &self.cx.module.bodies[index];
        let names = |bits: u64| -> Vec<String> {
            body.params
                .iter()
                .enumerate()
                .take(64)
                .filter(|(i, _)| bits & (1 << i) != 0)
                .map(|(_, p)| format!("`{}`", body.local(*p).name))
                .collect()
        };
        let mut parts = Vec::new();
        let keeps = names(s.escapes);
        if !keeps.is_empty() {
            parts.push(format!("keeps {}", keeps.join(", ")));
        }
        let returns = names(s.returns);
        if !returns.is_empty() {
            parts.push(format!("returns {}", returns.join(", ")));
        }
        if body.ret.is_some() && !escape::no_heap(body.ret.as_ref()) {
            parts.push(if s.shared_ret { "result shared".into() } else { "result fresh".into() });
        }
        if parts.is_empty() {
            return "keeps nothing".into();
        }
        parts.join("; ")
    }

    /// Every function whose effects break what it declares (`pure fn`,
    /// `uses {…}`), and every trait impl method that breaks its trait
    /// method's declaration.
    pub fn violations(&self) -> Vec<Violation> {
        let module = self.cx.module;
        let mut out = Vec::new();
        for (i, body) in module.bodies.iter().enumerate() {
            if !matches!(body.kind, BodyKind::Function | BodyKind::Method) {
                continue;
            }
            let local = local_name(self.cx.module_path, &body.name).unwrap_or(&body.name);
            // A class invariant is checked in many bodies; report it once.
            for v in self.contract_violations(i) {
                if !out.iter().any(|o: &Violation| o.span == v.span && o.message == v.message) {
                    out.push(v);
                }
            }
            let visible = self.summaries[i].visible;
            if let Some(d) = &body.declared
                && let Some(v) = self.violation(i, visible, d, || format!("`{local}` is declared `{}`", d.text), d.span)
            {
                out.push(v);
            }
            // `Trait for Owner::m` keeps to `Trait::m`'s declaration.
            let Some((path, m)) = local.rsplit_once("::") else { continue };
            let Some((tr, _)) = path.split_once(" for ") else { continue };
            let decl = module
                .trait_effects
                .iter()
                .chain(&self.cx.program.traits)
                .find(|t| short_name(&t.trait_name) == short_name(tr) && t.method == m)
                .and_then(|t| t.declared.as_ref());
            if let Some(d) = decl
                && let Some(v) =
                    self.violation(i, visible, d, || format!("`{local}` implements `{tr}::{m}`, declared `{}`", d.text), body.span)
            {
                out.push(v);
            }
        }
        out
    }

    /// A contract clause that does more than read memory: a
    /// check must not change what the program does.
    fn contract_violations(&self, index: usize) -> Vec<Violation> {
        let body = &self.cx.module.bodies[index];
        if body.contract_spans.is_empty() {
            return Vec::new();
        }
        let mut out: Vec<Violation> = Vec::new();
        for cause in self.explain(index) {
            if cause.visible.is_pure() {
                continue;
            }
            let Some(&clause) = body
                .contract_spans
                .iter()
                // By start: a node's span can run on over trailing trivia.
                .find(|(s, e)| *s <= cause.span.0 && cause.span.0 < *e)
            else {
                continue;
            };
            if out.iter().any(|v| v.span == clause) {
                continue;
            }
            out.push(Violation {
                span: clause,
                message: format!(
                    "a contract clause must not have effects, but it {} ({})",
                    cause.what,
                    uses_names(cause.visible).join(", ")
                ),
                help: "check with pure functions; contracts only read values".to_string(),
            });
        }
        out
    }

    /// [`Self::violations`] as errors.
    pub fn violation_messages(&self) -> Vec<reporting::Message> {
        use reporting::{ErrorCode, Message};
        self.violations()
            .into_iter()
            .map(|v| {
                let mut msg = Message::error(ErrorCode::EffectMismatch, v.message, v.span.0..v.span.1);
                msg.with_help(v.help);
                msg
            })
            .collect()
    }

    fn violation(
        &self,
        index: usize,
        visible: EffectFlags,
        declared: &super::DeclaredEffects,
        head: impl FnOnce() -> String,
        span: super::Span,
    ) -> Option<Violation> {
        let allowed = allowed(&declared.names);
        let missing = EffectFlags::from_bits(visible.bits() & !allowed.bits());
        if missing.is_pure() {
            return None;
        }
        let known = EffectFlags::from_bits(allowed.bits() | (visible.bits() & !EffectFlags::UNKNOWN));
        let help = if missing.bits() == EffectFlags::UNKNOWN {
            "a declaration needs every call resolved: call through a trait method that declares its effects".to_string()
        } else {
            format!("declare `{}`", uses_clause(known))
        };
        Some(Violation {
            span,
            message: format!(
                "{} but needs {}: {}",
                head(),
                uses_names(missing).join(", "),
                self.chain(index, missing)
            ),
            help,
        })
    }

    /// How body `index` comes to have the effects in `missing`, as a call
    /// chain: `load → parse_file → open needs read`.
    fn chain(&self, index: usize, missing: EffectFlags) -> String {
        let module = self.cx.module;
        let name = |i: usize| {
            let n = &module.bodies[i].name;
            local_name(self.cx.module_path, n).unwrap_or(n).to_string()
        };
        let mut names = vec![name(index)];
        let mut seen = HashSet::from_iter([index]);
        let mut i = index;
        loop {
            let found = self
                .explain(i)
                .into_iter()
                .find(|c| c.visible.bits() & missing.bits() != 0);
            let Some(cause) = found else {
                return format!("{} needs {}", names.join(" → "), uses_names(missing).join(", "));
            };
            let need = uses_names(EffectFlags::from_bits(cause.visible.bits() & missing.bits())).join(", ");
            let Some(callee) = cause.callee else {
                return format!("{} needs {need}: it {}", names.join(" → "), cause.what);
            };
            names.push(callee.name);
            match callee.body {
                Some(j) if seen.insert(j) => i = j,
                _ => return format!("{} needs {need}", names.join(" → ")),
            }
        }
    }

    /// The first reason body `index` is not pure, as `calls `x` (write)`:
    /// in the `uses {…}` vocabulary, or the internal names for a reason no
    /// user sees (`may panic (unknown)`).
    pub fn first_reason(&self, index: usize) -> Option<String> {
        let s = self.summaries[index];
        if let Some(cause) = self.explain(index).into_iter().next() {
            let names = if cause.visible.is_pure() { effect_names(cause.flags) } else { uses_names(cause.visible) };
            return Some(format!("{} ({})", cause.what, names.join(", ")));
        }
        let body = &self.cx.module.bodies[index];
        if let Some(i) = (0..64).find(|i| s.latent & (1 << i) != 0) {
            return Some(format!("calls parameter `{}`", body.local(body.params[i]).name));
        }
        let call = s.dispatch.calls().first().cloned()?;
        Some(format!("calls `.{}()` on parameter `{}`", call.method, body.local(*body.params.get(call.param as usize)?).name))
    }
}

/// A broken effect declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    /// The declaration, or the impl method that breaks its trait's.
    pub span: super::Span,
    pub message: String,
    pub help: String,
}

/// User-facing names of the bits in `flags`. `resize` is left out: it
/// always comes with another bit.
pub fn effect_names(flags: EffectFlags) -> Vec<&'static str> {
    const NAMES: &[(u16, &str)] = &[
        (EffectFlags::READ, "read"),
        (EffectFlags::WRITE, "write"),
        (EffectFlags::NET, "net"),
        (EffectFlags::ENV, "env"),
        (EffectFlags::EXEC, "exec"),
        (EffectFlags::SUSPEND, "suspend"),
        (EffectFlags::HEAP_MUT, "heap write"),
        (EffectFlags::HOST, "host state"),
        (EffectFlags::FFI, "ffi"),
        (EffectFlags::YIELD, "yield"),
        (EffectFlags::THREAD, "thread"),
        (EffectFlags::GC, "gc"),
        (EffectFlags::ATTACH_PARK, "park"),
        (EffectFlags::UNKNOWN, "unknown"),
        (EffectFlags::ALLOC, "alloc"),
    ];
    NAMES.iter().filter(|(bit, _)| flags.contains(*bit)).map(|(_, n)| *n).collect()
}

/// Per-body facts that do not change while solving.
struct BodyFacts {
    /// Locals holding an object made in this body that never leaves it but
    /// by `return`: a write through one is invisible to callers.
    private: HashSet<LocalId>,
    /// `let f = <lambda or fn>` never reassigned: a call through `f` is a
    /// call of that function.
    fn_values: HashMap<LocalId, HirId>,
    /// Locals that may hold a value reached from parameters: bit `i` for
    /// parameter `i` ([`param_roots`]).
    derived: HashMap<LocalId, u64>,
    /// Private objects that may also be passed to calls ([`owned_locals`]):
    /// a call that mutates only these costs no `mutate`.
    owned: HashSet<LocalId>,
    /// Those of `private` and `owned` bound to a call given only inert
    /// values (`s.lines()`): private only while the call's result is fresh
    /// ([`Summary::shared_beyond_args`]), which the walk checks (#3110).
    fresh_calls: HashMap<LocalId, HirId>,
    /// Locals assigned after their binding: a parameter among them no
    /// longer holds what the caller passed.
    assigned: HashSet<LocalId>,
    /// Those of `owned` whose fields and elements hold only objects of
    /// their own too ([`deep_locals`]): a write through `x.f` / `x[i]` is
    /// invisible to callers (#3645).
    deep: HashSet<LocalId>,
    /// `let w = x.f` / `x[i]` (a place rooted at local `x`) of a type that
    /// may hold something mutable, never reassigned: `w` to `x`. Such a
    /// `w` is owned while `x` is deep ([`deep_locals`]).
    views: HashMap<LocalId, LocalId>,
}

impl BodyFacts {
    fn new(module: &HirModule, body: &HirBody) -> Self {
        let mut fresh = HashSet::default();
        let mut fresh_calls = HashMap::default();
        let mut fn_values = HashMap::default();
        let mut assigned = HashSet::default();
        for e in &body.exprs {
            match &e.kind {
                // A desugaring's temp too: a `for` binds a new iterator so (#3110).
                HirKind::Let { local, init: Some(init) }
                    if matches!(body.local(*local).kind, LocalKind::Let | LocalKind::Temp) =>
                {
                    match &body.expr(*init).kind {
                        HirKind::Make {
                            kind: MakeKind::Array | MakeKind::Tuple | MakeKind::Class(_) | MakeKind::Record(_),
                            ..
                        } => {
                            fresh.insert(*local);
                        }
                        HirKind::Call { callee: Callee::Named { name, .. }, .. } if is_vec_ctor(name) => {
                            fresh.insert(*local);
                        }
                        HirKind::Call {
                            callee: Callee::Named { .. } | Callee::Method { .. },
                            args,
                        } if args.iter().all(|a| inert(body, *a)) => {
                            fresh.insert(*local);
                            fresh_calls.insert(*local, *init);
                        }
                        HirKind::Lambda { .. } | HirKind::Global { .. } => {
                            fn_values.insert(*local, *init);
                        }
                        _ => {}
                    }
                }
                HirKind::Assign { place, .. } => {
                    if let HirKind::Local(l) = body.expr(*place).kind {
                        assigned.insert(l);
                    }
                }
                _ => {}
            }
        }
        fn_values.retain(|l, _| !assigned.contains(l));
        // Where a fresh local may appear: the base of `x.f` / `x[i]`, the
        // receiver of a `Vec` method, and `return x`, also inside a new
        // variant, tuple, array or record the return makes (`return
        // Result::Ok(x)`, `raise x`): the caller gets that value only once
        // the body is done with it (#3611).
        let mut allowed = HashSet::default();
        let mut escaped = assigned.clone();
        for e in &body.exprs {
            match &e.kind {
                HirKind::Field { base, .. } | HirKind::Index { base, .. } | HirKind::Append { base, .. } => {
                    allowed.insert(*base);
                }
                HirKind::Call { callee: Callee::Method { name }, args }
                    if VEC_MUTATORS.contains(&name.as_str()) || matches!(name.as_str(), "len" | "capacity") =>
                {
                    if let Some(&recv) = args.first()
                        && is_vec(body.expr(recv).ty.as_ref())
                    {
                        allowed.insert(recv);
                    }
                }
                HirKind::Return(Some(v)) => returned_parts(body, *v, &mut allowed),
                HirKind::Lambda { body: inner } => {
                    escaped.extend(module.bodies[*inner].captures.iter().map(|(outer, _)| *outer));
                }
                HirKind::Defer { captures, .. } => escaped.extend(captures.iter().flatten()),
                _ => {}
            }
        }
        // `let w = v1.v`: what `w` holds is `v1`'s own while `v1` is deep.
        let mut views = HashMap::default();
        for e in &body.exprs {
            if let HirKind::Let { local, init: Some(init) } = &e.kind
                && matches!(body.local(*local).kind, LocalKind::Let | LocalKind::Temp)
                && matches!(body.expr(*init).kind, HirKind::Field { .. } | HirKind::Index { .. })
                && !inert(body, *init)
                && let Some(root) = place_root(body, *init)
            {
                views.insert(*local, root);
            }
        }
        let mut owned: HashSet<LocalId> =
            fresh.iter().chain(views.keys()).copied().filter(|l| !escaped.contains(l)).collect();
        for (i, e) in body.exprs.iter().enumerate() {
            if let HirKind::Local(l) = e.kind
                && fresh.contains(&l)
                && !allowed.contains(&HirId(i as u32))
            {
                escaped.insert(l);
            }
        }
        fresh.retain(|l| !escaped.contains(l));
        // A view is owned only while what it was read from is deep, and
        // that is deep only while each of its views is (#3645).
        let deep = loop {
            owned_locals(body, &mut owned, &fresh_calls, &views);
            let deep = deep_locals(body, &owned, &views);
            let before = owned.len();
            owned.retain(|l| views.get(l).is_none_or(|r| deep.contains(r)));
            if owned.len() == before {
                break deep;
            }
        };
        fresh_calls.retain(|l, _| fresh.contains(l) || owned.contains(l));
        let derived = derived_locals(body);
        Self {
            private: fresh,
            fn_values,
            derived,
            owned,
            fresh_calls,
            assigned,
            deep,
            views,
        }
    }
}

/// The local a place `x.f.g` / `x[i]` reads or writes through.
fn place_root(body: &HirBody, id: HirId) -> Option<LocalId> {
    match &body.expr(id).kind {
        HirKind::Local(l) => Some(*l),
        HirKind::Field { base, .. } | HirKind::Index { base, .. } => place_root(body, *base),
        _ => None,
    }
}

/// Whether a value of `id`'s type holds nothing a write could change, or is
/// a `readonly` view.
fn holds_nothing_writable(body: &HirBody, id: HirId) -> bool {
    let ty = body.expr(id).ty.as_ref();
    !may_hold_mutable(ty) || matches!(ty, Some(Ty::Readonly(_)))
}

/// The owned locals whose fields and elements hold only objects this body
/// made (#3645). An owned local was made of [`inert`] values and given
/// only inert values since ([`owned_locals`]), so what its fields hold was
/// made here too, as long as no object of its own reaches anything else:
/// each place `x.f…` / `x[i]…` rooted at it that may hold something
/// mutable appears only as
/// - the place an assignment or an append writes;
/// - the receiver of a `Vec` method given inert values;
/// - an argument of a call whose other arguments are inert or owned and
///   whose result holds nothing mutable or is `readonly`;
/// - `return x.f` from a body that returns a `readonly` view;
/// - the value of `let w = x.f`, a view ([`BodyFacts::views`]) that is
///   owned and deep itself.
fn deep_locals(body: &HirBody, owned: &HashSet<LocalId>, views: &HashMap<LocalId, LocalId>) -> HashSet<LocalId> {
    let mut deep = owned.clone();
    if deep.is_empty() {
        return deep;
    }
    let readonly_ret = matches!(body.ret, Some(Ty::Readonly(_))) || !may_hold_mutable(body.ret.as_ref());
    let mut parent: HashMap<HirId, HirId> = HashMap::default();
    for i in 0..body.exprs.len() {
        let id = HirId(i as u32);
        for k in body.children(id) {
            parent.insert(k, id);
        }
    }
    for (i, e) in body.exprs.iter().enumerate() {
        if !matches!(e.kind, HirKind::Field { .. } | HirKind::Index { .. }) {
            continue;
        }
        let id = HirId(i as u32);
        let Some(root) = place_root(body, id) else { continue };
        if !deep.contains(&root) || holds_nothing_writable(body, id) {
            continue;
        }
        let ok = parent.get(&id).is_none_or(|&p| match &body.expr(p).kind {
            // An outer place: checked on its own.
            HirKind::Field { base, .. } | HirKind::Index { base, .. } => *base == id,
            HirKind::Assign { place, .. } => *place == id,
            HirKind::Append { base, .. } => *base == id,
            HirKind::Return(Some(_)) => readonly_ret,
            HirKind::Let { local, .. } => views.contains_key(local) && owned.contains(local),
            HirKind::Call { callee: Callee::Method { name }, args }
                if args.first().is_some_and(|&r| is_vec(body.expr(r).ty.as_ref()))
                    && (VEC_MUTATORS.contains(&name.as_str()) || matches!(name.as_str(), "len" | "capacity")) =>
            {
                args[0] == id && args[1..].iter().all(|a| inert(body, *a))
            }
            HirKind::Call {
                callee: Callee::Named { .. } | Callee::Method { .. },
                args,
            } => {
                holds_nothing_writable(body, p)
                    && args.iter().all(|&a| {
                        a == id || inert(body, a) || matches!(body.expr(a).kind, HirKind::Local(k) if owned.contains(&k))
                    })
            }
            _ => false,
        });
        if !ok {
            deep.remove(&root);
        }
    }
    // A view and what it was read from are deep together.
    loop {
        let before = deep.len();
        for (view, from) in views {
            if deep.contains(from) != (owned.contains(view) && deep.contains(view)) {
                deep.remove(from);
                deep.remove(view);
            }
        }
        if deep.len() == before {
            return deep;
        }
    }
}

/// Add the returned value `id` to `allowed`, and the parts of a new
/// variant, tuple, array or record it makes, as deep as such makes nest.
/// A class's `new` is left out: its constructor may keep an argument.
fn returned_parts(body: &HirBody, id: HirId, allowed: &mut HashSet<HirId>) {
    allowed.insert(id);
    match &body.expr(id).kind {
        HirKind::Make {
            kind: MakeKind::Variant { .. } | MakeKind::Tuple | MakeKind::Array | MakeKind::Record(_),
            args,
        } => {
            for &a in args {
                returned_parts(body, a, allowed);
            }
        }
        HirKind::Named { value, .. } => returned_parts(body, *value, allowed),
        _ => {}
    }
}

/// Whether a value of `id` can give a private object nothing a write
/// through that object could change but itself: a value of a type with
/// nothing mutable in it, a `readonly` one, or a new object or `Vec` made
/// of such values.
fn inert(body: &HirBody, id: HirId) -> bool {
    let e = body.expr(id);
    if !may_hold_mutable(e.ty.as_ref()) || matches!(e.ty, Some(Ty::Readonly(_))) {
        return true;
    }
    match &e.kind {
        HirKind::Named { value, .. } => inert(body, *value),
        HirKind::Make {
            kind: MakeKind::Array | MakeKind::Tuple | MakeKind::Class(_) | MakeKind::Record(_),
            args,
        } => args.iter().all(|a| inert(body, *a)),
        HirKind::Call { callee: Callee::Named { name, .. }, args } if is_vec_ctor(name) => {
            args.iter().all(|a| inert(body, *a))
        }
        _ => false,
    }
}

/// Narrow `owned` (fresh, never reassigned, captured or deferred locals) to
/// the objects no write through them can reach anything else, and that
/// never leave the body (design §3.7, #1648). Each is made of
/// [`inert`] values, is given only inert values afterwards, and appears
/// only as:
/// - the base of `x.f` / `x[i]`, or the receiver of a `Vec` method;
/// - `return x` from a body that returns a `readonly` view;
/// - an argument of a call whose other arguments are inert or owned and
///   whose result holds nothing mutable or is `readonly`, so the callee
///   can neither hand back an alias nor store a shared value in it.
fn owned_locals(
    body: &HirBody,
    owned: &mut HashSet<LocalId>,
    fresh_calls: &HashMap<LocalId, HirId>,
    views: &HashMap<LocalId, LocalId>,
) {
    if owned.is_empty() {
        return;
    }
    let readonly_ret = matches!(body.ret, Some(Ty::Readonly(_))) || !may_hold_mutable(body.ret.as_ref());
    let mut parent: HashMap<HirId, HirId> = HashMap::default();
    for i in 0..body.exprs.len() {
        let id = HirId(i as u32);
        for k in body.children(id) {
            parent.insert(k, id);
        }
    }
    for e in &body.exprs {
        match &e.kind {
            HirKind::Let { local, init: Some(init) }
                if owned.contains(local)
                    && !inert(body, *init)
                    && !fresh_calls.contains_key(local)
                    && !views.contains_key(local) =>
            {
                owned.remove(local);
            }
            HirKind::Assign { place, value } | HirKind::Append { base: place, value } => {
                if let Some(l) = place_root(body, *place)
                    && !inert(body, *value)
                {
                    owned.remove(&l);
                }
            }
            _ => {}
        }
    }
    loop {
        let before = owned.len();
        for (i, e) in body.exprs.iter().enumerate() {
            let HirKind::Local(l) = e.kind else { continue };
            if !owned.contains(&l) {
                continue;
            }
            let id = HirId(i as u32);
            let ok = parent.get(&id).is_some_and(|&p| match &body.expr(p).kind {
                HirKind::Field { base, .. } | HirKind::Index { base, .. } | HirKind::Append { base, .. } => *base == id,
                HirKind::Return(Some(_)) => readonly_ret,
                HirKind::Call { callee: Callee::Method { name }, args }
                    if args.first().is_some_and(|&r| is_vec(body.expr(r).ty.as_ref()))
                        && (VEC_MUTATORS.contains(&name.as_str()) || matches!(name.as_str(), "len" | "capacity")) =>
                {
                    args[0] == id && args[1..].iter().all(|a| inert(body, *a))
                }
                HirKind::Call {
                    callee: Callee::Named { .. } | Callee::Method { .. },
                    args,
                } => {
                    let ty = body.expr(p).ty.as_ref();
                    (!may_hold_mutable(ty) || matches!(ty, Some(Ty::Readonly(_))))
                        && args.iter().all(|&a| {
                            inert(body, a) || matches!(body.expr(a).kind, HirKind::Local(k) if owned.contains(&k))
                        })
                }
                _ => false,
            });
            if !ok {
                owned.remove(&l);
            }
        }
        if owned.len() == before {
            return;
        }
    }
}

/// Whether a value of `ty` can reach something a write could change.
/// Scalars, strings and functions cannot.
fn may_hold_mutable(ty: Option<&Ty>) -> bool {
    match ty {
        Some(Ty::Readonly(inner)) => may_hold_mutable(Some(inner)),
        Some(Ty::Con(n)) => !crate::typechecking::ty::is_builtin_scalar(n),
        Some(Ty::Fun(..)) => false,
        // An `Option` / `Result` holds only its payload (#3110).
        Some(t) if let Some(inner) = t.as_option() => may_hold_mutable(Some(inner)),
        Some(t) if let Some((ok, err)) = t.as_result() => may_hold_mutable(Some(ok)) || may_hold_mutable(Some(err)),
        _ => true,
    }
}

/// The types a value of `ty` holds directly, by the index a
/// [`DispatchCall`] path names them: a generic type's arguments, a tuple's
/// items, an array's element. `readonly` is looked through.
fn ty_children(ty: &Ty) -> &[Ty] {
    match crate::typechecking::ty::strip_readonly(ty) {
        Ty::App(_, args) => args,
        Ty::Tuple(items) => items,
        Ty::Array { element, .. } => std::slice::from_ref(&**element),
        _ => &[],
    }
}

/// Whether `ty` holds the type variable `v`, with `path` set to the
/// [`ty_children`] indices that lead to it (the first such place).
fn ty_path_to(ty: &Ty, v: crate::typechecking::ty::TyVarId, path: &mut Vec<u32>) -> bool {
    if matches!(crate::typechecking::ty::strip_readonly(ty), Ty::Var(x) if *x == v) {
        return true;
    }
    for (k, child) in ty_children(ty).iter().enumerate() {
        path.push(k as u32);
        if ty_path_to(child, v, path) {
            return true;
        }
        path.pop();
    }
    false
}

/// The type `ty` holds at `path` ([`ty_path_to`]).
fn ty_at_path<'t>(ty: &'t Ty, path: &[u32]) -> Option<&'t Ty> {
    path.iter().try_fold(ty, |t, &k| ty_children(t).get(k as usize))
}

/// Whether no value of `ty` holds an object: a scalar, or a tuple,
/// `Option`, `Result` or non-generic enum of such values, whose variants
/// carry nothing else. `seen` holds the enums being checked, so a
/// recursive one counts by its other payloads. Unknown types, classes,
/// functions (a closure may hand back what it captured) and generic user
/// enums count as holding one.
fn holds_no_object(checker: &Checker, ty: Option<&Ty>, seen: &mut HashSet<String>) -> bool {
    let Some(ty) = ty else { return false };
    if let Some(inner) = ty.as_option() {
        return holds_no_object(checker, Some(inner), seen);
    }
    if let Some((ok, err)) = ty.as_result() {
        return holds_no_object(checker, Some(ok), seen) && holds_no_object(checker, Some(err), seen);
    }
    match ty {
        Ty::Readonly(inner) => holds_no_object(checker, Some(inner), seen),
        Ty::Tuple(items) => items.iter().all(|t| holds_no_object(checker, Some(t), seen)),
        Ty::Constructor { owner, .. } => holds_no_object(checker, Some(owner), seen),
        Ty::Sum { name, .. } | Ty::Con(name) => {
            if crate::typechecking::ty::is_builtin_scalar(name) {
                return true;
            }
            let Some(variants) = checker.enum_variants(name) else { return false };
            if !seen.insert(name.clone()) {
                return true;
            }
            variants
                .iter()
                .flat_map(|(_, _, payload)| payload)
                .all(|t| crate::typechecking::ty::ftv_ty(t).is_empty() && holds_no_object(checker, Some(t), seen))
        }
        _ => false,
    }
}

/// The parameters (bit `i` for parameter `i`) whose values `id` may
/// reach: a parameter, a field, element or pattern binding read from one,
/// or what a call returns when it was given one (a getter may return
/// `self.inner`).
fn param_roots(body: &HirBody, derived: &HashMap<LocalId, u64>, id: HirId) -> u64 {
    let e = body.expr(id);
    if !may_hold_mutable(e.ty.as_ref()) {
        return 0;
    }
    let roots = |k: HirId| param_roots(body, derived, k);
    match &e.kind {
        HirKind::Local(l) => local_roots(body, derived, *l),
        HirKind::Field { base, .. } | HirKind::Index { base, .. } => roots(*base),
        HirKind::Cast { value } | HirKind::Named { value, .. } | HirKind::Spread(value) => roots(*value),
        // A `readonly` argument never reaches a result with no `readonly`
        // in its type: the checker refuses that conversion (#3047).
        HirKind::Call { args, .. } if no_readonly_in(e.ty.as_ref()) => args
            .iter()
            .filter(|a| !matches!(body.expr(**a).ty, Some(Ty::Readonly(_))))
            .fold(0, |m, a| m | roots(*a)),
        HirKind::Call { args, .. } | HirKind::Make { args, .. } | HirKind::Builtin { args, .. } => {
            args.iter().fold(0, |m, a| m | roots(*a))
        }
        HirKind::Block { tail: Some(t), .. } => roots(*t),
        HirKind::If { then, els, .. } => roots(*then) | els.map_or(0, roots),
        HirKind::Match { arms, .. } => arms.iter().fold(0, |m, a| m | roots(a.body)),
        _ => 0,
    }
}

/// A closed type with no `readonly` anywhere in it: a value of it holds
/// nothing a `readonly` value lent it.
fn no_readonly_in(ty: Option<&Ty>) -> bool {
    ty.is_some_and(|t| crate::typechecking::ty::ftv_ty(t).is_empty() && crate::typechecking::ty::strip_readonly_deep(t) == *t)
}

/// [`param_roots`] of local `l`. A lambda's captures count as parameters
/// after its own: bit `params.len() + k` for capture `k`, which the body
/// making the lambda maps back to the captured local.
fn local_roots(body: &HirBody, derived: &HashMap<LocalId, u64>, l: LocalId) -> u64 {
    let capture = body.captures.iter().position(|(_, inner)| *inner == l).map(|k| body.params.len() + k);
    let own = body
        .params
        .iter()
        .position(|p| *p == l)
        .or(capture)
        .filter(|&i| i < 64)
        .map_or(0, |i| 1u64 << i);
    own | derived.get(&l).copied().unwrap_or(0)
}

/// [`BodyFacts::derived`]: what each local may reach of the parameters,
/// through `let`, assignment, pattern bindings and `for` variables.
fn derived_locals(body: &HirBody) -> HashMap<LocalId, u64> {
    let mut derived: HashMap<LocalId, u64> = HashMap::default();
    if body.params.is_empty() && body.captures.is_empty() {
        return derived;
    }
    loop {
        let mut changed = false;
        let mut add = |derived: &mut HashMap<LocalId, u64>, l: LocalId, bits: u64| {
            if bits == 0 {
                return;
            }
            let slot = derived.entry(l).or_insert(0);
            if *slot | bits != *slot {
                *slot |= bits;
                changed = true;
            }
        };
        for e in &body.exprs {
            let mut binds = Vec::new();
            let bits = match &e.kind {
                HirKind::Let { local, init: Some(init) } => {
                    binds.push(*local);
                    param_roots(body, &derived, *init)
                }
                HirKind::Assign { place, value } => match body.expr(*place).kind {
                    HirKind::Local(l) => {
                        binds.push(l);
                        param_roots(body, &derived, *value)
                    }
                    _ => 0,
                },
                HirKind::LetPat { pat, init } => {
                    pat.for_each_bind(&mut |l| binds.push(l));
                    param_roots(body, &derived, *init)
                }
                HirKind::ForIn { pat, iterable, .. } => {
                    pat.for_each_bind(&mut |l| binds.push(l));
                    param_roots(body, &derived, *iterable)
                }
                HirKind::Match { scrutinee, arms } => {
                    for arm in arms {
                        arm.pat.for_each_bind(&mut |l| binds.push(l));
                    }
                    param_roots(body, &derived, *scrutinee)
                }
                _ => 0,
            };
            for l in binds {
                add(&mut derived, l, bits);
            }
        }
        if !changed {
            return derived;
        }
    }
}

/// The parameters a function value of type `ty` may mutate: every one
/// its type does not declare `readonly`. A type-variable parameter is left
/// out: the checker types the function passed for it with the argument's
/// own type, `readonly` included.
fn fn_type_mutates(ty: Option<&Ty>) -> u64 {
    let mut out = 0;
    let mut cur = ty;
    let mut i = 0;
    while let Some(Ty::Fun(p, r)) = cur {
        if i < 64 && !matches!(p.as_ref(), Ty::Readonly(_) | Ty::Var(_)) {
            out |= 1 << i;
        }
        i += 1;
        cur = Some(r.as_ref());
    }
    out
}

/// The parameters a function value of type `ty` takes `readonly`.
pub(super) fn fn_type_readonly(ty: Option<&Ty>) -> u64 {
    (0..64).filter(|&i| matches!(fn_param_ty(ty, i), Some(Ty::Readonly(_)))).fold(0, |bits, i| bits | (1 << i))
}

/// The parameters a function value of type `ty` takes at a type variable:
/// the ones [`fn_type_mutates`] leaves to the call that passes the function
/// ([`BoundCallee::Param`]).
fn fn_type_open(ty: Option<&Ty>) -> u64 {
    (0..64).filter(|&i| matches!(fn_param_ty(ty, i), Some(Ty::Var(_)))).fold(0, |bits, i| bits | (1 << i))
}

/// The type of parameter `i` of a function value of type `ty`.
fn fn_param_ty(ty: Option<&Ty>, i: u32) -> Option<&Ty> {
    let mut cur = ty.map(crate::typechecking::ty::strip_readonly)?;
    for _ in 0..i {
        let Ty::Fun(_, r) = cur else { return None };
        cur = r;
    }
    match cur {
        Ty::Fun(p, _) => Some(p),
        _ => None,
    }
}

/// The bits of `s.mutates` only a function the caller passes may set: every
/// write of them is one through a function parameter.
fn fn_only(s: &Summary) -> u64 {
    let writes = s.bound_writes.writes();
    let bits = |of: fn(&BoundCallee) -> bool| writes.iter().filter(|w| w.param < 64 && of(&w.callee)).fold(0u64, |b, w| b | (1 << w.param));
    s.bound_only & bits(|c| !matches!(c, BoundCallee::Method(_))) & !bits(|c| matches!(c, BoundCallee::Method(_)))
}

/// What a known function does with one of its arguments.
enum FnWrite {
    No,
    Yes,
    /// Only what this function, in the terms of the body that passes the
    /// known one, does with it.
    By(BoundCallee),
}

/// What the function of summary `s`, a value in `body`, does with its
/// argument `arg`.
fn fn_write(body: &HirBody, s: &Summary, arg: u32) -> FnWrite {
    if arg >= 64 {
        return FnWrite::Yes;
    }
    let bit = 1u64 << arg;
    if s.mutates & bit == 0 {
        return FnWrite::No;
    }
    if fn_only(s) & bit == 0 {
        return FnWrite::Yes;
    }
    let writes = s.bound_writes.writes();
    let mut by = None;
    for w in writes.iter().filter(|w| w.param == arg) {
        let from = match &w.callee {
            BoundCallee::Capture(l) => fn_source(body, *l),
            BoundCallee::Open => BoundCallee::Open,
            // A parameter of the known function, which its own caller fills.
            _ => return FnWrite::Yes,
        };
        by = Some(if by.as_ref().is_none_or(|b| *b == from) { from } else { BoundCallee::Open });
    }
    by.map_or(FnWrite::Yes, FnWrite::By)
}

/// Where `body` has the function value in its local `l` from: a parameter
/// (through `let`s that rename it), or a capture; [`BoundCallee::Open`]
/// for one that may hold another function.
fn fn_source(body: &HirBody, mut l: LocalId) -> BoundCallee {
    // Each step is an earlier `let`, so this ends; the bound is for a body
    // that is not well formed.
    for _ in 0..16 {
        let mut init = None;
        for e in &body.exprs {
            match e.kind {
                HirKind::Let { local, init: i } if local == l && init.replace(i).is_some() => return BoundCallee::Open,
                HirKind::Assign { place, .. } if body.expr(place).kind == HirKind::Local(l) => return BoundCallee::Open,
                _ => {}
            }
        }
        if let Some(i) = body.params.iter().take(64).position(|p| *p == l) {
            return BoundCallee::Param(i as u32);
        }
        if let Some((outer, _)) = body.captures.iter().find(|(_, inner)| *inner == l) {
            return BoundCallee::Capture(*outer);
        }
        match init.flatten().map(|i| &body.expr(i).kind) {
            Some(HirKind::Local(from)) => l = *from,
            _ => return BoundCallee::Open,
        }
    }
    BoundCallee::Open
}

/// [`fn_source`] of the function value `f`.
fn fn_source_of(body: &HirBody, f: HirId) -> BoundCallee {
    match body.expr(f).kind {
        HirKind::Local(l) => fn_source(body, l),
        _ => BoundCallee::Open,
    }
}

/// Whether passing a value of `ty` where a callee mutates it would write
/// through a `readonly`: a `readonly` value, or one in a tuple or an enum
/// payload (both immutable themselves).
fn readonly_at_top(checker: &Checker, ty: Option<&Ty>) -> bool {
    match ty {
        Some(Ty::Readonly(_)) => true,
        Some(Ty::Tuple(items)) => items.iter().any(|t| readonly_at_top(checker, Some(t))),
        Some(Ty::App(head, args)) => {
            matches!(head.as_ref(), Ty::Con(n) if common::is_poly_builtin_enum(n) || checker.enum_variants(n).is_some())
                && args.iter().any(|t| readonly_at_top(checker, Some(t)))
        }
        _ => false,
    }
}

/// `Owner::member` where `Owner` is a class or enum of the program (not
/// `Vec`): a user function, never a host native.
fn user_type_member(checker: &Checker, name: &str) -> bool {
    name.rsplit_once("::").is_some_and(|(owner, _)| {
        let short = owner.rsplit("::").next().unwrap_or(owner);
        short != "Vec" && short.starts_with(|c: char| c.is_ascii_uppercase()) && checker.has_impl(owner)
    })
}

fn is_vec_ctor(name: &str) -> bool {
    matches!(name, "Vec::new" | "Vec::with_capacity")
}

fn is_vec(ty: Option<&Ty>) -> bool {
    match ty {
        Some(Ty::Readonly(inner)) => is_vec(Some(inner)),
        Some(Ty::App(head, _)) => matches!(head.as_ref(), Ty::Con(n) if n == common::BUILTIN_VEC_TYPE),
        _ => false,
    }
}

/// A class name for a method receiver's type: a class's or an enum's
/// (`Sh::B(4)` has its variant's type), whose impls are keyed the same way
/// (#3610).
fn class_of(ty: Option<&Ty>) -> Option<&str> {
    match ty? {
        Ty::Readonly(inner) | Ty::Constructor { owner: inner, .. } => class_of(Some(inner)),
        Ty::Con(n) | Ty::Sum { name: n, .. } => Some(n),
        Ty::App(head, _) => class_of(Some(head)),
        _ => None,
    }
}

/// The parameters of trait method `trait_name::method` that its trait
/// does not declare `readonly`: what a call through the trait may change,
/// as every impl keeps to the trait's `readonly` parameters (#2845).
fn trait_method_mutates(checker: &Checker, trait_name: &str, method: &str) -> u64 {
    let arity = checker.typeclass_method_scheme(trait_name, method).map_or(64, |s| {
        let mut n = 0;
        let mut ty = &s.ty;
        while let Ty::Fun(_, r) = ty {
            n += 1;
            ty = r;
        }
        n
    });
    let all = if arity >= 64 { u64::MAX } else { (1u64 << arity) - 1 };
    all & !checker.trait_readonly_params(trait_name, method)
}

/// How the impls the checker picked for a call decide one of the callee's
/// writes through a bound ([`Summary::bound_writes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
enum BoundWriteAt {
    /// An impl may write the argument, or the impls are not all known.
    Kept,
    /// No impl the call can run writes it.
    Dropped,
    /// The call passes on a bound of the calling body: its own caller's
    /// impls decide.
    Through,
    /// The function, in the terms of the calling body: its own caller
    /// decides.
    By(BoundCallee),
}

/// How the call with instances `dicts` (and dictionaries it passes on
/// from the calling body's bounds, `forwards`) decides a write of argument
/// `arg` of trait method `m`: the impls of it among `dicts`, each by what
/// its body writes (`impl_mutates`, by the instance and the method's key). Every trait
/// among the instances and their superclasses that has the method must
/// have its instance there, so that the callee's call may be none other.
fn bound_write_at(
    checker: &Checker,
    dicts: Option<&[crate::typechecking::generics::InstanceDef]>,
    forwards: bool,
    m: &str,
    arg: u32,
    impl_mutates: &dyn Fn(&crate::typechecking::generics::InstanceDef, &str) -> Option<u64>,
) -> BoundWriteAt {
    let dicts = dicts.unwrap_or(&[]);
    let with_m: Vec<&crate::typechecking::generics::InstanceDef> = dicts.iter().filter(|inst| inst.method_fqns.contains_key(m)).collect();
    match (with_m.is_empty(), forwards) {
        (true, true) => return BoundWriteAt::Through,
        (true, false) | (false, true) => return BoundWriteAt::Kept,
        (false, false) => {}
    }
    let traits = &checker.generics().typeclasses;
    let mut seen: HashSet<&str> = HashSet::default();
    let mut stack: Vec<&str> = dicts.iter().map(|inst| inst.class.as_str()).collect();
    while let Some(t) = stack.pop() {
        if !seen.insert(short_name(t)) {
            continue;
        }
        let Some(def) = traits.get(t).or_else(|| traits.iter().find(|(n, _)| short_name(n) == short_name(t)).map(|(_, d)| d)) else {
            return BoundWriteAt::Kept;
        };
        if def.methods.iter().any(|d| d.name == m) && !with_m.iter().any(|inst| short_name(&inst.class) == short_name(t)) {
            return BoundWriteAt::Kept;
        }
        stack.extend(def.superclasses.iter().map(String::as_str));
    }
    for inst in with_m {
        match impl_mutates(inst, &inst.method_fqns[m]) {
            Some(bits) if arg < 64 && bits & (1u64 << arg) == 0 => {}
            _ => return BoundWriteAt::Kept,
        }
    }
    BoundWriteAt::Dropped
}

/// How a call in `body` that passes `args` decides a write that the
/// function passed as argument `k` makes of its own argument `arg`: by what
/// that function writes (`fn_mutates`) when it is known, else by its type.
fn fn_write_at(body: &HirBody, args: &[HirId], k: u32, arg: u32, fn_mutates: &dyn Fn(HirId, u32) -> Option<FnWrite>) -> BoundWriteAt {
    if any_named(body, args) {
        return BoundWriteAt::Kept;
    }
    let Some(&f) = args.get(k as usize) else { return BoundWriteAt::Kept };
    let taken = fn_param_ty(body.expr(f).ty.as_ref(), arg);
    if taken.is_some_and(unwritable) {
        return BoundWriteAt::Dropped;
    }
    match fn_mutates(f, arg) {
        Some(FnWrite::No) => BoundWriteAt::Dropped,
        Some(FnWrite::Yes) => BoundWriteAt::Kept,
        Some(FnWrite::By(callee)) => BoundWriteAt::By(callee),
        // As [`fn_type_mutates`] leaves a type variable's parameter out.
        None if matches!(taken, Some(Ty::Var(_))) => BoundWriteAt::By(fn_source_of(body, f)),
        None => BoundWriteAt::Kept,
    }
}

/// How a call in `body` that passes `args` decides a `write` by a function
/// not known to the callee: ruled out by the type of what it is passed,
/// else as unknown here.
fn open_write_at(body: &HirBody, args: &[HirId], write: &BoundWrite) -> BoundWriteAt {
    if any_named(body, args) {
        return BoundWriteAt::By(BoundCallee::Open);
    }
    let ty = args.get(write.param as usize).and_then(|a| body.expr(*a).ty.as_ref());
    let dropped = ty.is_some_and(|t| unwritable(t) || (!write.whole && crate::typechecking::ty::vec_element_ty(t).is_some_and(unwritable)));
    if dropped { BoundWriteAt::Dropped } else { BoundWriteAt::By(BoundCallee::Open) }
}

/// Whether `args` holds a named or spread argument, whose parameter is not
/// its position.
fn any_named(body: &HirBody, args: &[HirId]) -> bool {
    args.iter().any(|a| matches!(body.expr(*a).kind, HirKind::Named { .. } | HirKind::Spread(_)))
}

/// Whether nothing given a value of `ty` can write what the giver sees.
fn unwritable(ty: &Ty) -> bool {
    matches!(ty, Ty::Readonly(_)) || passed_by_value(ty)
}

/// `s` for a call that `decide`s each of its writes through a bound
/// ([`bound_write_at`]): its `mutates` without the parameters that only
/// such writes reach, none of them kept. The writes the call passes on to
/// the calling body's own bounds come back apart, for its caller to
/// decide; their parameters stay in `mutates`.
fn resolve_bound_writes(s: Summary, decide: &dyn Fn(&BoundWrite) -> BoundWriteAt) -> (Summary, Vec<BoundWrite>) {
    if s.bound_writes.is_empty() || s.bound_only == 0 {
        return (s, Vec::new());
    }
    let mut kept = 0u64;
    let mut decided = 0u64;
    let mut through = Vec::new();
    for write in s.bound_writes.writes().iter() {
        if write.param >= 64 || s.bound_only & (1 << write.param) == 0 {
            continue;
        }
        decided |= 1 << write.param;
        match decide(write) {
            BoundWriteAt::Dropped => {}
            BoundWriteAt::Kept => kept |= 1 << write.param,
            BoundWriteAt::Through => through.push(write.clone()),
            BoundWriteAt::By(callee) => through.push(BoundWrite { callee, ..write.clone() }),
        }
    }
    // A bit with no write recorded for it stays.
    kept |= s.bound_only & !decided;
    through.retain(|w| kept & (1 << w.param) == 0);
    let through_bits = through.iter().fold(0u64, |b, w| b | (1 << w.param));
    let mutates = (s.mutates & !s.bound_only) | kept | through_bits;
    (Summary { mutates, ..s }, through)
}

/// The parameters `writes` stand for.
fn bound_bits(writes: &[BoundWrite]) -> u64 {
    writes.iter().filter(|w| w.param < 64).fold(0, |b, w| b | (1 << w.param))
}

/// Whether the call `at` passes on a dictionary of the calling body's own
/// bounds.
fn call_forwards(checker: &Checker, body: &HirBody, at: HirId) -> bool {
    let e = body.expr(at);
    e.node
        .and_then(|n| checker.forwarded_dicts_at(n))
        .or_else(|| checker.forwarded_dicts_for_span(e.span.0, e.span.1))
        .is_some_and(|f| !f.is_empty())
}

/// The call in `body` that passes `args`.
fn call_at(body: &HirBody, args: &[HirId]) -> Option<HirId> {
    let first = *args.first()?;
    (0..body.exprs.len()).map(|i| HirId(i as u32)).find(|&id| {
        matches!(&body.expr(id).kind, HirKind::Call { args: a, .. } if a.first() == Some(&first) && a.as_slice() == args)
    })
}

/// What a call of trait method `method` of `trait_name` (of every trait
/// with that method, when not given) mutates, whether or not the trait
/// declares its effects. `None` when no such trait has it.
fn trait_mutates(checker: &Checker, trait_name: Option<&str>, method: &str) -> Option<u64> {
    let mut found = None;
    for (name, def) in checker.generics().typeclasses.iter() {
        if trait_name.is_none_or(|t| short_name(t) == short_name(name)) && def.methods.iter().any(|m| m.name == method) {
            found = Some(found.unwrap_or(0) | trait_method_mutates(checker, name, method));
        }
    }
    found
}

/// What a call through a trait may do that changes the parameters in
/// `mutates` (the ones the trait does not declare `readonly`): code not
/// known here otherwise.
fn trait_call_summary(mutates: u64) -> Summary {
    Summary {
        flags: UNKNOWN,
        visible: UNKNOWN,
        latent: 0,
        dispatch: Dispatch::default(),
        mutates,
        bound_only: 0,
        bound_writes: BoundWrites::default(),
        statics: true,
        param_only: 0,
        escapes: u64::MAX,
        keeps: 0,
        returns_arg: 0,
        returns_inner: 0,
        opaque_args: u64::MAX,
        returns: u64::MAX,
        shared_ret: true,
        shared_beyond_args: true,
    }
}

/// What the call in `body` of trait method `method` on `recv`, a value of a
/// type parameter's type, may do ([`trait_call_summary`]): it changes what
/// the receiver's bound does not declare `readonly`, or, with no bound
/// recorded for the call, what some trait with that method does not.
/// `None` when `recv` is not such a value or no trait has `method`, or,
/// with `bound`, when the checker recorded no bound for the call (a
/// function call that is no trait method's).
fn bound_call_summary(checker: &Checker, body: &HirBody, recv: HirId, method: &str, bound: bool) -> Option<Summary> {
    if !matches!(body.expr(recv).ty.as_ref().map(crate::typechecking::ty::strip_readonly), Some(Ty::Var(_))) {
        return None;
    }
    let call = (0..body.exprs.len()).map(|i| HirId(i as u32)).find(|&id| {
        matches!(&body.expr(id).kind, HirKind::Call { args, .. } if args.first() == Some(&recv))
    });
    let class = call.and_then(|at| bound_trait(checker, body, at, recv));
    if bound && class.is_none() {
        return None;
    }
    trait_mutates(checker, class, method).map(trait_call_summary)
}

/// The trait whose method the call `at` runs on `recv`, when `recv` is a
/// value of a type parameter's type: the bound (or its superclass) the
/// checker dispatched the call through, so that another trait's method of
/// the same name does not come into it (#2921).
fn bound_trait<'c>(checker: &'c Checker, body: &HirBody, at: HirId, recv: HirId) -> Option<&'c str> {
    if !matches!(body.expr(recv).ty.as_ref().map(crate::typechecking::ty::strip_readonly), Some(Ty::Var(_))) {
        return None;
    }
    let e = body.expr(at);
    let call = e
        .node
        .and_then(|n| checker.bound_method_call_at(n))
        .or_else(|| checker.bound_method_call_for_span(e.span.0, e.span.1))?;
    Some(call.class.as_str())
}

struct Cx<'a> {
    module: &'a HirModule,
    checker: &'a Checker,
    module_path: &'a str,
    program: &'a ProgramEffects,
    by_def: HashMap<DefId, usize>,
    by_name: HashMap<&'a str, Option<usize>>,
    /// The bodies of each name that has several (overloads), each with the
    /// checker's id for it.
    overloads: HashMap<&'a str, Vec<(Option<u32>, usize)>>,
    facts: Vec<BodyFacts>,
    /// Trait impl bodies by receiver head and method: `Text for string`'s
    /// `trim` is `("string", "trim")`, `VecSum for Vec<int>`'s `sum` is
    /// `("Vec", "sum")` (#2008).
    instances: HashMap<(String, String), Vec<InstanceBody>>,
}

/// The impl body a trait method call runs ([`Cx::call_impl`]): this
/// module's, or an earlier module's by its full name with its summary.
#[derive(Clone, Copy)]
enum ImplBody<'a> {
    Local(usize),
    Program(&'a str, Summary),
}

/// A trait impl's method body: in this module, or summarised by an earlier one.
#[derive(Clone, Copy)]
enum InstanceBody {
    Local(usize),
    Program(Summary),
}

/// `(receiver head, method)` of an impl method body named
/// `…Trait for Head<…>::method`.
fn instance_key(name: &str) -> Option<(String, String)> {
    let (_, rest) = name.split_once(" for ")?;
    let (owner, method) = rest.rsplit_once("::")?;
    let head = owner.split('<').next()?.trim();
    Some((short_name(head).to_string(), method.to_string()))
}

/// One body's walk: the effects so far and the parameters it calls.
struct Walk<'s> {
    index: usize,
    summaries: &'s [Summary],
    out: Summary,
    /// Why the body has its effects, when [`explain`] asked.
    causes: Option<Vec<Cause>>,
    /// Why the body mutates its parameters, when asked.
    mut_causes: Option<Vec<MutCause>>,
    /// Calls that pass a `readonly` value where the callee mutates it,
    /// when asked.
    ro_hits: Option<Vec<RoHit>>,
    /// [`OWNED_BITS`] seen only from changing what parameters reach, and
    /// seen from anything else ([`Summary::param_only`]).
    through_params: u16,
    elsewhere: u16,
    /// While folding in a call's parameter writes that go through a bound
    /// ([`Summary::bound_writes`]): the trait method (or the parameter
    /// whose function is called), and the argument of
    /// it the writes stand for when that is not the call's own parameter
    /// (a callee's write through a bound, passed on), with whether that
    /// write is of the callee's whole parameter.
    bound: Option<(BoundCallee, Option<(u32, bool)>)>,
    /// The parameters the body writes other than through a bound.
    unbound: u64,
}

/// One place a body mutates what its parameters reach.
#[derive(Debug, Clone)]
struct MutCause {
    /// The parameters reached there.
    bits: u64,
    /// "writes field `x`", "calls `.push()` on a `Vec`".
    what: String,
    /// A callee in this module mutates it as its parameter `.1`.
    callee: Option<(usize, u32)>,
}

/// A value a call passes, the parameters it may fill, and its type.
struct Passed {
    /// One bit, or every parameter from its position on when a
    /// dynamic-length spread comes at or before it (#1681).
    params: u64,
    arg: HirId,
    ty: Option<Ty>,
    /// The local it reads, when the call passes one directly.
    name: Option<String>,
}

/// An argument after named and spread arguments are flattened: its value,
/// its type, the local it names, and whether it is a spread whose length
/// is not known statically.
struct Flat {
    arg: HirId,
    ty: Option<Ty>,
    name: Option<String>,
    dynamic: bool,
}

/// The tuple element `place` is or reaches through fields and elements
/// (`t[0]`, `t[0].x`, `h.t[1][i]`), when it is a place inside a tuple.
/// A value of `ty` is its own copy: a scalar or a string.
fn passed_by_value(ty: &Ty) -> bool {
    let ty = crate::typechecking::ty::strip_readonly(ty);
    crate::hir::classify::is_scalar(ty) || matches!(ty, Ty::Con(n) if n == crate::typechecking::ty::STRING)
}

fn tuple_element(body: &HirBody, mut place: HirId) -> Option<HirId> {
    loop {
        match &body.expr(place).kind {
            HirKind::Index { kind: IndexKind::Tuple, .. } => return Some(place),
            HirKind::Field { base, .. } | HirKind::Index { base, .. } => place = *base,
            _ => return None,
        }
    }
}

/// How to write what a write through tuple element `elem` meant: bind the
/// element, change it, build a new tuple. Names the tuple and the element
/// when they are a local and a literal index.
fn tuple_rewrite_help(checker: &Checker, body: &HirBody, elem: HirId) -> String {
    let generic = "bind the element, change it and build a new tuple: `let c = t[0]; c.x = 9; t = (c, t[1]);`".to_string();
    let HirKind::Index { base, index, .. } = &body.expr(elem).kind else { return generic };
    let (HirKind::Local(l), HirKind::Lit(super::Lit::Int(i))) = (&body.expr(*base).kind, &body.expr(*index).kind) else {
        return generic;
    };
    let ty = body.expr(*base).ty.as_ref().map(|t| crate::typechecking::subst::apply_ty_prune(checker.subst(), t));
    let Some(Ty::Tuple(items)) = ty.as_ref().map(crate::typechecking::ty::strip_readonly) else { return generic };
    let t = &body.local(*l).name;
    let n = if *i >= 0 { *i as usize } else { return generic };
    if n >= items.len() {
        return generic;
    }
    let e = if t == "e" { "x" } else { "e" };
    let parts: Vec<String> = (0..items.len()).map(|k| if k == n { e.to_string() } else { format!("{t}[{k}]") }).collect();
    format!("bind the element, change it and build a new tuple: `let {e} = {t}[{n}]; …change {e}…; {t} = ({});`", parts.join(", "))
}

/// Every parameter from `j` on.
fn bits_from(j: usize) -> u64 {
    if j >= 64 { 0 } else { u64::MAX << j }
}

/// A call that passes a `readonly` value where the callee mutates it.
#[derive(Debug, Clone)]
struct RoHit {
    span: super::Span,
    message: String,
    help: String,
}

/// One reason a body is not pure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    pub span: super::Span,
    /// What the body does there: "calls `write_all`".
    pub what: String,
    pub flags: EffectFlags,
    /// The user-visible part of `flags` ([`Summary::visible`]).
    pub visible: EffectFlags,
    /// The function called there, for a call.
    pub callee: Option<Called>,
}

/// A called function: its name as shown, and its body when it is this
/// module's (so a call chain can go on through it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Called {
    pub name: String,
    pub body: Option<usize>,
}

impl Cx<'_> {
    fn body(&self, index: usize, summaries: &[Summary]) -> Summary {
        let w = self.walk(index, summaries, false);
        let (escapes, returns, shared_ret, shared_beyond_args) = escape::summarize(self, &w);
        let (keeps, returns_arg, opaque_args, returns_inner) = {
            let body = &self.module.bodies[index];
            let lookup = |callee: &Callee, args: &[HirId]| match callee {
                Callee::Named { name, def, .. } => Some(self.named(&w, name, *def)),
                Callee::Method { name } => self.method(&w, None, *args.first()?, name).map(|(s, _)| s),
                Callee::Value(f) => self.fn_value(&w, *f),
                Callee::Resolved(_) => None,
            };
            let k = cow::keeps(self.module, body, &lookup, w.out.mutates);
            if std::env::var("COIL_COW_TRACE").is_ok() {
                eprintln!("keeps {} = {:b} returns {:b} opaque {:b}", body.name, k.0, k.1, k.2);
            }
            k
        };
        Summary {
            escapes,
            keeps,
            returns_arg,
            returns_inner,
            opaque_args,
            returns,
            shared_ret,
            shared_beyond_args,
            ..w.out
        }
    }

    fn walk<'s>(&self, index: usize, summaries: &'s [Summary], explain: bool) -> Walk<'s> {
        let body = &self.module.bodies[index];
        let mut w = Walk {
            index,
            summaries,
            out: Summary::default(),
            causes: explain.then(Vec::new),
            mut_causes: None,
            ro_hits: None,
            through_params: 0,
            elsewhere: 0,
            bound: None,
            unbound: 0,
        };
        if let Some(root) = body.root {
            self.expr(&mut w, root);
        }
        w.out.param_only = w.through_params & !w.elsewhere;
        w.out.bound_only = w.out.mutates & !w.unbound;
        w
    }

    /// Body `index` walked for its parameter mutations and its calls that
    /// mutate a `readonly` value, with the solved summaries.
    fn walk_mutations<'s>(&self, index: usize, summaries: &'s [Summary]) -> Walk<'s> {
        let body = &self.module.bodies[index];
        let mut w = Walk {
            index,
            summaries,
            out: Summary::default(),
            causes: None,
            mut_causes: Some(Vec::new()),
            ro_hits: Some(Vec::new()),
            through_params: 0,
            elsewhere: 0,
            bound: None,
            unbound: 0,
        };
        if let Some(root) = body.root {
            self.expr(&mut w, root);
        }
        w.out.param_only = w.through_params & !w.elsewhere;
        w.out.bound_only = w.out.mutates & !w.unbound;
        w
    }

    /// The parameters `id` may reach in the walked body.
    fn roots(&self, w: &Walk<'_>, id: HirId) -> u64 {
        param_roots(&self.module.bodies[w.index], &self.facts[w.index].derived, id)
    }

    /// The body mutates what `bits` of its parameters reach.
    fn mutate(&self, w: &mut Walk<'_>, bits: u64, callee: Option<(usize, u32)>, what: impl FnOnce() -> String) {
        if bits == 0 {
            return;
        }
        w.out.mutates |= bits;
        if w.bound.is_none() {
            w.unbound |= bits;
        }
        if let Some(causes) = w.mut_causes.as_mut() {
            causes.push(MutCause { bits, what: what(), callee });
        }
    }

    /// Fold callee `shown`'s parameter mutations into `w`: an argument it
    /// mutates is mutated here too, and one that is `readonly` is E0107.
    /// `key` names an earlier module's callee, for its reasons.
    #[allow(clippy::too_many_arguments)]
    fn call_mutates(
        &self,
        w: &mut Walk<'_>,
        at: HirId,
        shown: &str,
        mutates: u64,
        callee_body: Option<usize>,
        key: Option<&str>,
        args: &[HirId],
        trait_decl: bool,
    ) {
        if mutates == 0 {
            return;
        }
        let body = &self.module.bodies[w.index];
        let rest = self.rest_param(body, at, callee_body, key, args);
        let Some(passed) = self.passed_args(body, at, args, rest) else {
            let all = args.iter().fold(0, |m, a| m | self.roots(w, *a));
            self.mutate(w, all, None, || format!("passes it to `{shown}`"));
            // Not one write the call site can rule out.
            w.unbound |= all;
            return;
        };
        for Passed { params, arg, ty, name } in passed {
            let hit = params & mutates;
            // A scalar or a string is passed by value: no callee changes
            // anything of the caller's through it (#3040). Nor through an
            // enum, a tuple or an `Option` that holds no object.
            if hit == 0
                || ty.as_ref().is_some_and(passed_by_value)
                || holds_no_object(self.checker, ty.as_ref(), &mut HashSet::default())
            {
                continue;
            }
            let bits = self.roots(w, arg);
            for j in (0..64u32).filter(|j| hit & (1 << j) != 0) {
                if let Some((callee, through)) = &w.bound {
                    let (to, whole) = through.unwrap_or((j, true));
                    let whole = whole && matches!(body.expr(arg).kind, HirKind::Local(_));
                    for i in (0..64u32).filter(|i| bits & (1 << i) != 0) {
                        let write = BoundWrite { param: i, callee: callee.clone(), arg: to, whole };
                        w.out.bound_writes = w.out.bound_writes.with(write);
                    }
                }
                self.mutate(w, bits, callee_body.map(|b| (b, j)), || {
                    if trait_decl && callee_body.is_none() && shown.starts_with('.') && j == 0 {
                        format!("calls `{shown}`, whose trait does not declare `self` `readonly`")
                    } else {
                        format!("passes it to `{shown}`")
                    }
                });
            }
            // The checker types the function passed with the argument's own
            // `readonly`: the call that passes it is where one is an error.
            if w.bound.as_ref().is_some_and(|(callee, _)| !matches!(callee, BoundCallee::Method(_))) {
                continue;
            }
            let tuple = tuple_element(body, arg);
            if w.ro_hits.is_none() || !(tuple.is_some() || readonly_at_top(self.checker, ty.as_ref())) {
                continue;
            }
            // One error for the argument, at the first parameter it mutates.
            let j = hit.trailing_zeros();
            let (what, mut param) = self.callee_param(callee_body, key, j);
            if trait_decl && j == 0 {
                param = "`self`".to_string();
            }
            let reason = match callee_body {
                Some(b) => Some(self.mutation_reason(b, j, w.summaries)),
                None => key.and_then(|k| {
                    // An earlier module's impl the call runs says why itself.
                    let picked = self.receiver_class(body, args).and_then(|owner| self.call_impl(body, at, k, &owner));
                    if let Some(ImplBody::Program(name, _)) = picked
                        && let Some(reason) = self.program.reason_of(name, j)
                    {
                        return Some(reason);
                    }
                    let method = k.starts_with('.');
                    let owner = if method || (!self.imported_host_fn(k) && self.is_trait_method(k)) { self.receiver_class(body, args) } else { None };
                    let trait_name = if method || owner.is_none() { None } else { self.call_trait(body, at, short_name(k)) };
                    self.program.mutation_reason(k, owner.as_deref(), trait_name, self.module_path, j)
                }),
            };
            let because = reason.map_or_else(String::new, |r| format!(" ({r})"));
            // A method call's receiver is what it is called on; any other
            // argument is passed to it, by name when it is a local (#1681).
            if let Some(elem) = tuple {
                let message = if trait_decl && j == 0 {
                    format!("Cannot call `{shown}` on a tuple element: its trait does not declare {param} `readonly`, so it may change it")
                } else if shown.starts_with('.') && j == 0 {
                    format!("Cannot call `{shown}` on a tuple element: it mutates {param}{because}")
                } else {
                    format!("Cannot pass a tuple element to `{shown}`: it mutates {param}{because}")
                };
                self.push_tuple_hit(w, at, elem, message);
                continue;
            }
            let message = if shown.starts_with('.') && j == 0 {
                format!("Cannot call `{shown}` on a `readonly` value: it mutates {param}{because}")
            } else if let Some(n) = name {
                format!("Cannot pass the `readonly` `{n}` to `{shown}`: it mutates {param}{because}")
            } else {
                format!("Cannot pass a `readonly` value to `{shown}`: it mutates {param}{because}")
            };
            let help = if trait_decl && j != 0 {
                format!("a trait method may be passed a `readonly` value only where its trait declares that parameter `readonly` (`fn {what}(A self, readonly B b)`)")
            } else if trait_decl {
                format!(
                    "a trait method may be called on a `readonly` value only when the trait declares that parameter `readonly` (`fn {what}(readonly A self)`)"
                )
            } else {
                "only a function or method that does not mutate it accepts a `readonly` value; mutate through a name that is not `readonly`".to_string()
            };
            let span = body.expr(at).span;
            if let Some(hits) = w.ro_hits.as_mut() {
                hits.push(RoHit { span, message, help });
            }
        }
    }

    /// Each value a call passes, with the parameter it fills: a named
    /// argument goes to the parameter the checker matched it to, a spread
    /// of a tuple or a fixed array passes each item in turn (#1646), and
    /// arguments packed into a rest parameter all fill it (#1681). A spread
    /// whose length is not known fills the rest parameter when the callee
    /// has one, and may fill any parameter from its position on otherwise.
    /// `None` when named arguments' parameters are not known.
    fn passed_args(&self, body: &HirBody, at: HirId, args: &[HirId], rest: Option<usize>) -> Option<Vec<Passed>> {
        let mut flat: Vec<Flat> = Vec::with_capacity(args.len());
        let mut named = false;
        let local = |id: HirId| match body.expr(id).kind {
            HirKind::Local(l) => Some(body.local(l).name.clone()),
            _ => None,
        };
        for &arg in args {
            match &body.expr(arg).kind {
                HirKind::Named { value, .. } => {
                    named = true;
                    flat.push(Flat { arg: *value, ty: body.expr(*value).ty.clone(), name: local(*value), dynamic: false });
                }
                HirKind::Spread(inner) => match self.spread_items(body, *inner) {
                    Some(items) => {
                        flat.extend(items.into_iter().map(|(arg, ty)| Flat { arg, ty, name: None, dynamic: false }))
                    }
                    None => flat.push(Flat {
                        arg: *inner,
                        ty: self.spread_element(body, *inner),
                        name: local(*inner).map(|n| format!("...{n}")),
                        dynamic: true,
                    }),
                },
                _ => flat.push(Flat { arg, ty: body.expr(arg).ty.clone(), name: local(arg), dynamic: false }),
            }
        }
        let passed = |params: u64, f: Flat| Passed { params, arg: f.arg, ty: f.ty, name: f.name };
        if !named {
            // Where a spread of unknown length starts that does not fill
            // the rest parameter: it and every later argument may fill any
            // parameter from there on.
            let mut unknown: Option<usize> = None;
            let mut out = Vec::with_capacity(flat.len());
            for (j, f) in flat.into_iter().enumerate() {
                let params = match (unknown, rest) {
                    (Some(k), _) => bits_from(k),
                    (None, Some(r)) if j >= r => bits_from(r) & !bits_from(r + 1),
                    (None, _) if f.dynamic => {
                        unknown = Some(j);
                        bits_from(j)
                    }
                    (None, _) => bits_from(j) & !bits_from(j + 1),
                };
                out.push(passed(params, f));
            }
            return Some(out);
        }
        let (start, end) = body.expr(at).span;
        let record = self.checker.named_arg_slots(start, end)?;
        // A method call's receiver comes before the matched arguments.
        let skip = flat.len().checked_sub(record.slots.len()).filter(|&k| k <= 1)?;
        Some(
            flat.into_iter()
                .enumerate()
                .map(|(i, f)| {
                    let j = if i < skip { i } else { skip + record.slots[i - skip] };
                    passed(bits_from(j) & !bits_from(j + 1), f)
                })
                .collect(),
        )
    }

    /// The parameter a call's trailing arguments are packed into, when the
    /// callee ends in a rest parameter (`T... xs`).
    fn rest_param(
        &self,
        body: &HirBody,
        at: HirId,
        callee_body: Option<usize>,
        key: Option<&str>,
        args: &[HirId],
    ) -> Option<usize> {
        let method = key.is_some_and(|k| k.starts_with('.'));
        let name = match callee_body {
            Some(b) => self.module.bodies[b].name.clone(),
            None if method => {
                let owner = self.receiver_class(body, args)?;
                format!("{owner}::{}", key?.trim_start_matches('.').trim_end_matches("()"))
            }
            None => key?.to_string(),
        };
        let candidates = self.checker.overload_candidates(&name)?;
        let (fixed, is_rest) = match candidates {
            [c] => (c.fixed_arity, c.is_rest),
            _ => {
                let (start, end) = body.expr(at).span;
                let (fixed, is_rest, _) = self.checker.selected_overload_at(start, end)?;
                (fixed, is_rest)
            }
        };
        // A method's fixed parameters leave out its receiver.
        is_rest.then_some(fixed + usize::from(method))
    }

    /// What each item of `...inner` may be, for a spread whose length is
    /// not known: the element of a `Vec` or an array, `readonly` when the
    /// spread value is.
    fn spread_element(&self, body: &HirBody, inner: HirId) -> Option<Ty> {
        let ty = crate::typechecking::subst::apply_ty_prune(self.checker.subst(), body.expr(inner).ty.as_ref()?);
        let (bare, ro) = match &ty {
            Ty::Readonly(t) => (t.as_ref(), true),
            t => (t, false),
        };
        let element = match bare {
            Ty::App(head, items) if matches!(head.as_ref(), Ty::Con(n) if n == common::BUILTIN_VEC_TYPE) => items.first()?,
            Ty::Array { element, .. } => element.as_ref(),
            _ => return Some(ty),
        };
        let element = element.clone();
        Some(if ro && may_hold_mutable(Some(&element)) { Ty::Readonly(Box::new(element)) } else { element })
    }

    /// The items `...inner` passes, each with its type: a literal's own
    /// items, or a tuple's or fixed array's elements (each read from
    /// `inner`, so it reaches what `inner` does).
    fn spread_items(&self, body: &HirBody, inner: HirId) -> Option<Vec<(HirId, Option<Ty>)>> {
        use crate::typechecking::ty::ArrayLength;
        let e = body.expr(inner);
        if let HirKind::Make { kind: MakeKind::Array | MakeKind::Tuple, args: items } = &e.kind {
            return Some(items.iter().map(|&it| (it, body.expr(it).ty.clone())).collect());
        }
        let ty = crate::typechecking::subst::apply_ty_prune(self.checker.subst(), e.ty.as_ref()?);
        let (ty, ro) = match ty {
            Ty::Readonly(t) => (*t, true),
            t => (t, false),
        };
        let wrap = |t: Ty| Some(if ro && may_hold_mutable(Some(&t)) { Ty::Readonly(Box::new(t)) } else { t });
        match ty {
            Ty::Tuple(elems) => Some(elems.into_iter().map(|t| (inner, wrap(t))).collect()),
            Ty::Array { element, length: ArrayLength::Static(n) } => {
                Some((0..n).map(|_| (inner, wrap((*element).clone()))).collect())
            }
            _ => None,
        }
    }

    /// The class a method call's receiver (its first argument) is.
    fn receiver_class(&self, body: &HirBody, args: &[HirId]) -> Option<String> {
        let recv = body.expr(*args.first()?);
        self.checker.class_owner_at_span(recv.span).or_else(|| class_of(recv.ty.as_ref()).map(str::to_string))
    }

    /// How a diagnostic names parameter `j` of a callee: `self` or
    /// parameter `p`, and the callee's short name.
    fn callee_param(&self, callee_body: Option<usize>, key: Option<&str>, j: u32) -> (String, String) {
        let short = |n: &str| n.rsplit("::").next().unwrap_or(n).trim_end_matches("()").trim_start_matches('.').to_string();
        match callee_body {
            Some(b) => {
                let body = &self.module.bodies[b];
                let name = body.params.get(j as usize).map(|p| body.local(*p).name.clone());
                let param = match name.as_deref() {
                    Some("self") => "`self`".to_string(),
                    Some(n) => format!("parameter `{n}`"),
                    None => format!("argument {}", j + 1),
                };
                (short(&body.name), param)
            }
            None => {
                let param = if j == 0 && key.is_some_and(|k| k.starts_with('.')) {
                    "`self`".to_string()
                } else if j == 0 {
                    "its first argument".to_string()
                } else {
                    format!("argument {}", j + 1)
                };
                (key.map(short).unwrap_or_default(), param)
            }
        }
    }

    /// Why body `index` mutates its parameter `j`, following calls in this
    /// module: "writes field `x`", "calls `inner`, which writes field `x`".
    fn mutation_reason(&self, index: usize, j: u32, summaries: &[Summary]) -> String {
        let mut seen = HashSet::from_iter([(index, j)]);
        let mut parts: Vec<String> = Vec::new();
        let (mut i, mut j) = (index, j);
        loop {
            let w = self.walk_mutations(i, summaries);
            let found = w.mut_causes.unwrap_or_default().into_iter().find(|c| c.bits & (1 << j) != 0);
            let Some(cause) = found else {
                parts.push("mutates it".to_string());
                break;
            };
            match cause.callee {
                Some((b, k)) if seen.insert((b, k)) => {
                    let callee = &self.module.bodies[b];
                    if callee.kind == BodyKind::Lambda {
                        parts.push("passes it to a lambda, which".to_string());
                    } else {
                        let name = local_name(self.module_path, &callee.name).unwrap_or(&callee.name);
                        parts.push(format!("calls `{name}`, which"));
                    }
                    (i, j) = (b, k);
                }
                _ => {
                    parts.push(cause.what);
                    break;
                }
            }
        }
        parts.join(" ")
    }

    /// Add `bits` for the node `at`; `what` says why, when explaining.
    fn note(&self, w: &mut Walk<'_>, at: HirId, bits: u16, what: impl FnOnce() -> String) {
        self.record(w, at, Summary::of(EffectFlags::from_bits(bits)), 0, || None, what);
    }

    /// As [`Self::note`], for a write of `values` into what the place
    /// `base` reaches. One through a parameter path ([`Self::param_path`])
    /// that stores only [`inert`] values is [`Summary::param_only`]: it
    /// cannot make an object the caller owns reach anything shared.
    fn note_write(
        &self,
        w: &mut Walk<'_>,
        at: HirId,
        base: HirId,
        values: &[HirId],
        bits: u16,
        what: impl FnOnce() -> String,
    ) {
        let body = &self.module.bodies[w.index];
        let through = if self.param_path(w, base) && values.iter().all(|v| inert(body, *v)) { bits } else { 0 };
        self.record(w, at, Summary::of(EffectFlags::from_bits(bits)), through, || None, what);
    }

    /// Whether `id` is a parameter the body never reassigns, or a field or
    /// element read from one.
    fn param_path(&self, w: &Walk<'_>, id: HirId) -> bool {
        let body = &self.module.bodies[w.index];
        match &body.expr(id).kind {
            HirKind::Local(l) => body.params.contains(l) && !self.facts[w.index].assigned.contains(l),
            HirKind::Field { base, .. } | HirKind::Index { base, .. } => self.param_path(w, *base),
            _ => false,
        }
    }

    fn is_owned(&self, w: &Walk<'_>, id: HirId) -> bool {
        let body = &self.module.bodies[w.index];
        match &body.expr(id).kind {
            HirKind::Local(l) => self.facts[w.index].owned.contains(l) && self.made_here(w, *l),
            // A new object, array or `Vec` of inert values passed on as it
            // is made (`f(Vec::new())`, `f([1])`, `f(new C(1))`), as a local
            // bound to one is ([`BodyFacts::new`]): nothing else reaches it
            // (#3640).
            HirKind::Make {
                kind: MakeKind::Array | MakeKind::Tuple | MakeKind::Class(_) | MakeKind::Record(_),
                ..
            } => inert(body, id),
            HirKind::Call { callee: Callee::Named { name, .. }, .. } if is_vec_ctor(name) => inert(body, id),
            // A new object passed on as it is made (`s.lines().to_vec()`):
            // nothing else reaches it (#3110).
            HirKind::Call { args, .. } => args.iter().all(|a| inert(body, *a)) && self.fresh_call(w, id),
            _ => false,
        }
    }

    /// Whether local `l` holds an object this body made: bound to `new`
    /// or a literal, or to a call whose result is fresh (#3110).
    fn made_here(&self, w: &Walk<'_>, l: LocalId) -> bool {
        let facts = &self.facts[w.index];
        // A view's object was made where what it was read from was.
        let mut l = l;
        for _ in 0..=facts.views.len() {
            match facts.views.get(&l) {
                Some(&from) => l = from,
                None => break,
            }
        }
        facts.fresh_calls.get(&l).is_none_or(|&call| self.fresh_call(w, call))
    }

    /// Whether the call `call` returns an object only it made, or one that
    /// reaches nothing but its arguments.
    fn fresh_call(&self, w: &Walk<'_>, call: HirId) -> bool {
        let body = &self.module.bodies[w.index];
        let HirKind::Call { callee, args } = &body.expr(call).kind else { return false };
        let s = match callee {
            Callee::Named { name, def, overload } => match self.overload(name, *overload) {
                Some(i) => Some(w.summaries[i]),
                None => self.known_named(w, name, *def),
            },
            Callee::Method { name } => args.first().and_then(|&recv| self.method(w, Some(call), recv, name)).map(|(s, _)| s),
            _ => None,
        };
        s.is_some_and(|s| !s.shared_beyond_args && !s.flags.contains(EffectFlags::UNKNOWN))
    }

    /// As [`Self::note`], for an access to a mutable static.
    fn note_static(&self, w: &mut Walk<'_>, at: HirId, bits: u16, what: impl FnOnce() -> String) {
        let s = Summary {
            statics: true,
            ..Summary::of(EffectFlags::from_bits(bits))
        };
        self.record(w, at, s, 0, || None, what);
    }

    /// An object made at `at` runs its class's `drop` when its last
    /// reference goes, inside this body or a later one: what that `drop`
    /// does is an effect of making it, so two equal calls that each make
    /// one are not merged (#3527). Its writes through `self` touch only the
    /// new object, so only its flags and statics count.
    fn made_drop(&self, w: &mut Walk<'_>, at: HirId) {
        let body = &self.module.bodies[w.index];
        let Some(class) = class_of(body.expr(at).ty.as_ref()) else { return };
        let name = format!("{class}::drop");
        let Some(s) = self.local_body(&name, None).map(|i| w.summaries[i]).or_else(|| self.known_named(w, &name, None)) else {
            return;
        };
        if s.flags.is_pure() {
            return;
        }
        let cost = Summary {
            flags: s.flags,
            visible: s.visible,
            statics: s.statics,
            ..Summary::default()
        };
        self.record(w, at, cost, 0, || None, || format!("makes a `{class}`, whose `drop` has effects"));
    }

    /// As [`Self::note`], for effects no user sees (a panic, a `defer`).
    fn note_hidden(&self, w: &mut Walk<'_>, at: HirId, bits: u16, what: impl FnOnce() -> String) {
        let s = Summary {
            flags: EffectFlags::from_bits(bits),
            ..Summary::default()
        };
        self.record(w, at, s, 0, || None, what);
    }

    /// Add `s`'s effects (not its latent parameters) for the node `at`;
    /// those of `through` come only from changing what parameters reach.
    fn record(
        &self,
        w: &mut Walk<'_>,
        at: HirId,
        s: Summary,
        through: u16,
        callee: impl FnOnce() -> Option<Called>,
        what: impl FnOnce() -> String,
    ) {
        let owned_bits = s.flags.bits() & OWNED_BITS;
        w.through_params |= owned_bits & through;
        w.elsewhere |= owned_bits & !through;
        w.out.flags = w.out.flags.union(s.flags);
        w.out.visible = w.out.visible.union(s.visible);
        w.out.statics |= s.statics;
        if let Some(causes) = w.causes.as_mut()
            && !s.flags.is_pure()
        {
            let span = self.module.bodies[w.index].expr(at).span;
            causes.push(Cause {
                span,
                what: what(),
                flags: s.flags,
                visible: s.visible,
                callee: callee(),
            });
        }
    }

    fn expr(&self, w: &mut Walk<'_>, id: HirId) {
        // Walks recurse through here once per level of the tree.
        common::deep_stack(|| self.expr_level(w, id))
    }

    fn expr_level(&self, w: &mut Walk<'_>, id: HirId) {
        let body = &self.module.bodies[w.index];
        let e = body.expr(id);
        match &e.kind {
            HirKind::Call { callee, args } => self.call(w, id, callee, args),
            HirKind::Assign { place, value } => match &body.expr(*place).kind {
                HirKind::Field { base, .. } | HirKind::Index { base, .. } if self.tuple_element_write(w, id, *base, || "Cannot assign through a tuple element".to_string()) => {}
                HirKind::Field { base, name } if self.roots(w, *base) != 0 => {
                    let bits = self.roots(w, *base);
                    self.mutate(w, bits, None, || format!("writes field `{name}`"));
                    if !self.is_private(w, *base) {
                        self.note_write(w, id, *base, &[*value], EffectFlags::HEAP_MUT, || {
                            format!("writes field `{name}` of a shared object")
                        })
                    }
                }
                HirKind::Index { base, .. } if self.roots(w, *base) != 0 => {
                    let bits = self.roots(w, *base);
                    self.mutate(w, bits, None, || "writes an element".to_string());
                    if !self.is_private(w, *base) {
                        self.note_write(w, id, *base, &[*value], EffectFlags::HEAP_MUT, || {
                            "writes an element of a shared array".into()
                        })
                    }
                }
                HirKind::Field { base, name } if !self.is_private(w, *base) => {
                    self.note(w, id, EffectFlags::HEAP_MUT, || format!("writes field `{name}` of a shared object"))
                }
                HirKind::Index { base, .. } if !self.is_private(w, *base) => {
                    self.note(w, id, EffectFlags::HEAP_MUT, || "writes an element of a shared array".into())
                }
                HirKind::Local(l) if body.local(*l).kind == LocalKind::Capture => {
                    let name = &body.local(*l).name;
                    self.note(w, id, EffectFlags::HEAP_MUT, || format!("writes captured `{name}`"))
                }
                HirKind::Global { name, .. } => {
                    self.note_static(w, id, EffectFlags::HEAP_MUT, || format!("writes static `{name}`"))
                }
                _ => {}
            },
            // `let w = mut place`: `w` writes the place's object.
            HirKind::Let { local, init: Some(init) } if body.local(*local).borrow => {
                self.tuple_element_write(w, id, *init, || "Cannot borrow a tuple element with `mut`".to_string());
            }
            // `new View(mut place, …)`: the view writes the place's object.
            HirKind::Make { .. } => {
                for a in crate::hir::view_lint::borrow_args(self.checker, body, id) {
                    if self.tuple_element_write(w, a, a, || "Cannot borrow a tuple element with `mut`".to_string()) {
                        continue;
                    }
                    let bits = self.roots(w, a);
                    self.mutate(w, bits, None, || "borrows it in a view".to_string());
                }
                self.made_drop(w, id);
            }
            HirKind::Append { base, .. } if self.tuple_element_write(w, id, *base, || "Cannot append through a tuple element".to_string()) => {}
            HirKind::Append { base, value } if !self.is_private(w, *base) => {
                let bits = self.roots(w, *base);
                self.mutate(w, bits, None, || "appends to an array".to_string());
                self.note_write(w, id, *base, &[*value], EffectFlags::HEAP_MUT | EffectFlags::RESIZE, || {
                    "appends to a shared array".into()
                })
            }
            // A lambda that mutates what it captured mutates the captured
            // local's values here, whenever it is called.
            HirKind::Lambda { body: inner } => {
                let lambda = &self.module.bodies[*inner];
                let mutates = w.summaries[*inner].mutates >> lambda.params.len().min(63);
                for (k, (outer, _)) in lambda.captures.iter().enumerate().take(64) {
                    if mutates & (1 << k) != 0 {
                        let bits = local_roots(body, &self.facts[w.index].derived, *outer);
                        let name = &body.local(*outer).name;
                        self.mutate(w, bits, Some((*inner, (lambda.params.len() + k) as u32)), || {
                            format!("captures `{name}` in a lambda that mutates it")
                        });
                    }
                }
            }
            HirKind::Yield { .. } => self.note(w, id, EffectFlags::YIELD | EffectFlags::RESIZE, || "yields".into()),
            HirKind::Resume { .. } => {
                self.note(w, id, EffectFlags::YIELD | EffectFlags::RESIZE, || "resumes a generator".into())
            }
            HirKind::ForIn { pat, iterable, kind, .. } => {
                // `for mut x in place`: each `x` writes its item in place.
                let mut borrows = false;
                pat.for_each_bind(&mut |l| borrows |= body.local(l).borrow);
                if borrows {
                    self.tuple_element_write(w, id, *iterable, || "Cannot iterate a tuple element with `for mut`".to_string());
                }
                if !matches!(
                    kind,
                    Some(ForInKind::Array | ForInKind::Tuple { .. } | ForInKind::Range { .. })
                ) {
                    self.note(w, id, EffectFlags::UNKNOWN | EffectFlags::RESIZE, || {
                        "iterates a generator or a custom iterator".into()
                    });
                }
            }
            // As the AST walk: the deferred body is still walked.
            HirKind::Defer { .. } => self.note_hidden(w, id, EffectFlags::UNKNOWN, || "has a `defer`".into()),
            HirKind::Builtin { op, .. } => match op {
                // A failed `requires` / `ensures` / `invariant` check: the
                // function is as pure as its body, as it is with the
                // checks compiled out. The clause itself is walked like
                // any other code.
                Builtin::Panic { .. } if body.contract_spans.contains(&body.expr(id).span) => {}
                // Not a user-visible effect: bounds checks panic almost
                // anywhere.
                Builtin::Panic { .. } => self.note_hidden(w, id, EffectFlags::UNKNOWN, || "may panic".into()),
                Builtin::TypeOf | Builtin::Done | Builtin::Default | Builtin::Retype | Builtin::Stringify { .. } | Builtin::Relayout | Builtin::FreeEarly { .. } | Builtin::Cow { .. } | Builtin::CowPin | Builtin::CowUnpin => {}
                Builtin::Print => self.note(w, id, EffectFlags::WRITE, || "prints".into()),
                // The heap's region state: nothing moves across it.
                Builtin::RegionEnter | Builtin::RegionExit => self.note(w, id, EffectFlags::HOST, || "opens or closes a memory region".into()),
            },
            // Workers of a parallel region have no statics, and another
            // call may change one (coil-lang#793).
            HirKind::Global { name, .. } if self.checker.is_mutable_static(name) => {
                self.note_static(w, id, EffectFlags::HOST, || format!("reads static `{name}`"))
            }
            // A trait operator runs user code this pass does not resolve,
            // unless both operands are built-in: an element-wise `a + b`,
            // `o == Option::None`, an `int` with a `float`. No user impl
            // can stand behind those (the orphan rule).
            HirKind::Bin { op: BinOp::Overloaded(op), lhs, rhs } => {
                let user = |operand: HirId| crate::effects::operator_runs_user_code(body.expr(operand).ty.as_ref());
                if user(*lhs) || user(*rhs) {
                    self.note(w, id, EffectFlags::UNKNOWN | EffectFlags::RESIZE, || format!("uses a trait operator `{op}`"));
                    self.operator_mutates(w, id, op, *lhs, *rhs);
                }
            }
            // As is `-a` or `~a` on anything but a built-in scalar.
            HirKind::Un { op: op @ (UnOp::Neg | UnOp::BitNot), operand }
                if crate::effects::operator_runs_user_code(body.expr(*operand).ty.as_ref()) =>
            {
                let sym = if *op == UnOp::Neg { "-" } else { "~" };
                self.note(w, id, EffectFlags::UNKNOWN | EffectFlags::RESIZE, || format!("uses a trait operator `{sym}`"));
            }
            HirKind::Unsupported(what) => {
                self.note(w, id, UNKNOWN.bits(), || format!("uses {what}, which this analysis does not model"))
            }
            _ => {}
        }
        for k in body.children(id) {
            self.expr(w, k);
        }
    }

    /// E0107 when `place` is a tuple element or reaches one through
    /// fields and elements (#2791): a tuple cannot be changed in place, and
    /// a write to what one of its elements holds is a change to the tuple.
    /// True when it reported one.
    fn tuple_element_write(&self, w: &mut Walk<'_>, at: HirId, place: HirId, message: impl FnOnce() -> String) -> bool {
        if w.ro_hits.is_none() {
            return false;
        }
        let body = &self.module.bodies[w.index];
        let Some(elem) = tuple_element(body, place) else { return false };
        self.push_tuple_hit(w, at, elem, message());
        true
    }

    /// Record the tuple element write at `at` through element `elem`, with
    /// the rewrite that does what it meant.
    fn push_tuple_hit(&self, w: &mut Walk<'_>, at: HirId, elem: HirId, message: String) {
        let body = &self.module.bodies[w.index];
        let help = tuple_rewrite_help(self.checker, body, elem);
        let span = body.expr(at).span;
        if let Some(hits) = w.ro_hits.as_mut() {
            hits.push(RoHit { span, message: format!("{message}; a tuple cannot be changed in place"), help });
        }
    }

    fn is_private(&self, w: &Walk<'_>, base: HirId) -> bool {
        let body = &self.module.bodies[w.index];
        let facts = &self.facts[w.index];
        match body.expr(base).kind {
            HirKind::Local(l) => (facts.private.contains(&l) || facts.owned.contains(&l)) && self.made_here(w, l),
            // `v1.v.push(3)`, `v1.v[0] = 3`: into an object a deep local
            // holds, made here as it was (#3645).
            HirKind::Field { .. } | HirKind::Index { .. } => {
                place_root(body, base).is_some_and(|l| facts.deep.contains(&l) && self.made_here(w, l))
            }
            _ => false,
        }
    }

    fn call(&self, w: &mut Walk<'_>, at: HirId, callee: &Callee, args: &[HirId]) {
        let body = &self.module.bodies[w.index];
        match callee {
            Callee::Named { name, def, overload } => {
                let picked = self.overload(name, *overload);
                // `Trait::m(b.v)` on a value of a type parameter's type (in
                // a bounded generic instance) runs the impl that type
                // picks, never the trait's own declaration of `m` the name
                // also finds (#3644).
                let through_bound = picked.is_none() && args.first().is_some_and(|&a| self.trait_call_on_var(body, name, a));
                let mut s = match picked {
                    Some(i) => w.summaries[i],
                    None if through_bound => Summary {
                        mutates: name.rsplit_once("::").and_then(|(t, m)| self.trait_mutates(Some(t), m)).unwrap_or(u64::MAX),
                        ..Summary::of(UNKNOWN)
                    },
                    None => self.named(w, name, *def),
                };
                let callee = picked.or_else(|| self.local_body(name, *def)).filter(|_| !through_bound);
                if callee.is_none() {
                    s = open_mode_summary(body, name, args, s);
                }
                let host = callee.is_none() && (through_bound || self.known_named(w, name, *def).is_none());
                // An imported function that shares a trait method's name,
                // such as `thread::close` and `Close::close`, is not one
                // (#3717).
                let trait_decl = host && !self.imported_host_fn(name) && self.is_trait_method(name);
                let (owner, method) = name.rsplit_once("::").map_or((None, name.as_str()), |(o, m)| (Some(o), m));
                // `Trait::m(p)` on a value of a type parameter's type costs
                // what the bound the checker dispatched it through declares,
                // as `p.m()`, never another trait's `m`.
                let bound = args.first().filter(|_| trait_decl).and_then(|&recv| self.bound_trait(w, at, recv));
                let owner = bound.or(owner);
                if let Some(class) = bound {
                    match self.trait_method(Some(class), method) {
                        Some(declared) => s = declared,
                        None => s.mutates = self.trait_mutates(Some(class), method).unwrap_or(s.mutates),
                    }
                }
                // A callee's writes through its bounds, as this call's impls
                // decide them (#2921).
                let mut through = Vec::new();
                if bound.is_none() {
                    (s, through) = self.bound_resolved(w, at, s);
                }
                // `Trait::m(p)` with an undeclared `m`, on a value of a
                // type parameter's type: as `p.m()`, the call site's impl.
                let dispatch = args
                    .first()
                    .filter(|_| trait_decl && self.trait_method(owner, method).is_none())
                    .and_then(|&recv| self.dispatch_param(w, recv));
                match dispatch {
                    Some((param, path)) => {
                        w.out.dispatch = w.out.dispatch.with(DispatchCall {
                            param,
                            path,
                            method: method.to_string(),
                            class: owner.map(str::to_string),
                        })
                    }
                    None => {
                        // `Trait::m(x)` on a concrete receiver costs what the
                        // impl the checker picked does, as `x.m()` (#3110).
                        let picked = args
                            .first()
                            .filter(|_| trait_decl && bound.is_none())
                            .and_then(|&recv| class_of(body.expr(recv).ty.as_ref()))
                            .and_then(|class| self.call_impl(body, at, name, class));
                        match picked {
                            Some(ImplBody::Local(i)) => self.apply(w, at, name, w.summaries[i], Some(i), args),
                            Some(ImplBody::Program(_, cost)) => self.apply(w, at, name, cost, None, args),
                            None => self.apply(w, at, name, s, callee, args),
                        }
                    }
                }
                // `Trait::m(p)` on a concrete receiver runs its impl, whose
                // body says what it mutates, as `p.m()` (#1647).
                if trait_decl && let Some((mutates, through, impl_body)) = self.named_instance_mutates(w, at, name, args) {
                    self.call_mutates(w, at, name, mutates & !bound_bits(&through), impl_body, Some(name), args, false);
                    self.call_bound_through(w, at, name, &through, impl_body, Some(name), args);
                    return;
                }
                // Through a bound: the impl the caller's type picks decides.
                w.bound = bound.map(|_| (BoundCallee::Method(method.to_string()), None));
                self.call_mutates(w, at, name, s.mutates & !bound_bits(&through), callee, Some(name), args, trait_decl);
                w.bound = None;
                self.call_bound_through(w, at, name, &through, callee, Some(name), args);
            }
            Callee::Method { name } => {
                let Some(&recv) = args.first() else { return };
                let recv_ty = body.expr(recv).ty.as_ref();
                // The structural length read has no effect.
                if name == "len" && args.len() == 1 && recv_ty.is_some_and(Checker::is_structural_len_ty_for_codegen) {
                    return;
                }
                if is_vec(recv_ty) {
                    if name == "capacity" {
                        return;
                    }
                    if VEC_MUTATORS.contains(&name.as_str()) {
                        if self.tuple_element_write(w, at, recv, || format!("Cannot call `.{name}()` on a tuple element: it changes the `Vec`")) {
                            return;
                        }
                        let bits = self.roots(w, recv);
                        self.mutate(w, bits, None, || format!("calls `.{name}()` on a `Vec`"));
                        if !self.is_private(w, recv) {
                            self.note_write(w, at, recv, &args[1..], EffectFlags::HEAP_MUT | EffectFlags::RESIZE, || {
                                format!("calls `.{name}()` on a shared `Vec`")
                            });
                        }
                        return;
                    }
                }
                let shown = format!(".{name}()");
                // On a value of a type parameter's type, the impl the
                // caller's type picks decides what the call writes (#2921).
                let bound = self.bound_trait(w, at, recv).is_some();
                match self.method(w, Some(at), recv, name) {
                    Some((s, callee)) => {
                        let (s, through) = if bound { (s, Vec::new()) } else { self.bound_resolved(w, at, s) };
                        self.apply(w, at, &shown, s, callee, args);
                        let trait_decl = callee.is_none() && self.method_is_trait_dispatch(w, recv, name);
                        w.bound = bound.then(|| (BoundCallee::Method(name.clone()), None));
                        self.call_mutates(w, at, &shown, s.mutates & !bound_bits(&through), callee, Some(&shown), args, trait_decl);
                        w.bound = None;
                        self.call_bound_through(w, at, &shown, &through, callee, Some(&shown), args);
                    }
                    None => {
                        match self.dispatch_param(w, recv) {
                            // On a value of a type parameter's type: the
                            // impl of the type a call site passes there.
                            Some((param, path)) => {
                                w.out.dispatch = w.out.dispatch.with(DispatchCall {
                                    param,
                                    path,
                                    method: name.clone(),
                                    class: self.bound_trait(w, at, recv).map(str::to_string),
                                })
                            }
                            // As the AST walk: an unresolved method is
                            // unknown code, but `len` / `capacity` cannot
                            // resize.
                            None => {
                                let bits = if matches!(name.as_str(), "len" | "capacity") {
                                    EffectFlags::UNKNOWN
                                } else {
                                    EffectFlags::UNKNOWN | EffectFlags::RESIZE
                                };
                                self.note(w, at, bits, || format!("calls `{shown}`, which this analysis does not resolve"));
                            }
                        }
                        // A trait method whose trait leaves its effects
                        // undeclared still says which parameters it keeps
                        // `readonly`.
                        if let Some((mutates, callee)) = self.trait_call_mutates(w, at, recv, name) {
                            let trait_decl = callee.is_none();
                            w.bound = bound.then(|| (BoundCallee::Method(name.clone()), None));
                            self.call_mutates(w, at, &shown, mutates, callee, Some(&shown), args, trait_decl);
                            w.bound = None;
                        }
                    }
                }
            }
            Callee::Value(f) => {
                // A function value may mutate each argument its type does
                // not declare `readonly`.
                let by_type = fn_type_mutates(body.expr(*f).ty.as_ref());
                if let Some(i) = self.param_index(w.index, *f) {
                    w.out.latent |= 1 << i;
                    self.call_mutates(w, at, "a function value", by_type, None, None, args, false);
                    self.open_call(w, at, *f, args);
                    return;
                }
                match self.fn_value(w, *f) {
                    Some(s) => {
                        let callee = self.fn_value_body(w.index, *f);
                        self.apply(w, at, "a function value", s, callee, args);
                        let mut writes = s.mutates;
                        for i in (0..64u32).filter(|i| fn_only(&s) & (1 << i) != 0) {
                            if let FnWrite::By(by) = fn_write(body, &s, i) {
                                writes &= !(1 << i);
                                w.bound = Some((by, None));
                                self.call_mutates(w, at, "a function value", 1 << i, callee, None, args, false);
                                w.bound = None;
                            }
                        }
                        self.call_mutates(w, at, "a function value", writes, callee, None, args, false);
                    }
                    None => {
                        self.note(w, at, UNKNOWN.bits(), || "calls a function value it cannot resolve".into());
                        self.call_mutates(w, at, "a function value", by_type, None, None, args, false);
                        self.open_call(w, at, *f, args);
                    }
                }
            }
            // Planned in another module's context: nothing is known of it.
            Callee::Resolved(r) => {
                self.note(w, at, UNKNOWN.bits(), || format!("calls `{}`, planned in another module", r.key));
                self.call_mutates(w, at, &r.key, u64::MAX, None, None, args, false);
            }
        }
    }

    /// Fold into `w` what the call `at` of the function value `f`, not
    /// known here, may write of its arguments of a type parameter's type:
    /// the function this body's caller passes decides, when `f` comes from
    /// a parameter (#3737, #3744).
    fn open_call(&self, w: &mut Walk<'_>, at: HirId, f: HirId, args: &[HirId]) {
        let body = &self.module.bodies[w.index];
        let open = fn_type_open(body.expr(f).ty.as_ref());
        if open == 0 {
            return;
        }
        w.bound = Some((fn_source_of(body, f), None));
        self.call_mutates(w, at, "a function value", open, None, None, args, false);
        w.bound = None;
    }

    /// `s` for the call `at`, its writes through a bound
    /// ([`Summary::bound_writes`]) decided by the impls the checker picked
    /// for the call ([`resolve_bound_writes`]), and the ones it passes on
    /// to this body's own bounds.
    fn bound_resolved(&self, w: &Walk<'_>, at: HirId, s: Summary) -> (Summary, Vec<BoundWrite>) {
        if s.bound_writes.is_empty() {
            return (s, Vec::new());
        }
        let body = &self.module.bodies[w.index];
        let dicts = self.call_dicts(body, at);
        let forwards = call_forwards(self.checker, body, at);
        let impl_mutates = |inst: &crate::typechecking::generics::InstanceDef, fqn: &str| {
            if fqn.contains("__default__") {
                return match self.module.default_fns.get(fqn) {
                    Some(&i) => Some(w.summaries[i].mutates),
                    None => self.program.default_body(fqn).map(|(_, s)| s.mutates),
                };
            }
            if inst.defined_module == self.module_path {
                return self.module.instance_fns.get(fqn).map(|&i| w.summaries[i].mutates);
            }
            self.program.instance_body(&inst.defined_module, fqn).map(|(_, s)| s.mutates)
        };
        let args: &[HirId] = match &body.expr(at).kind {
            HirKind::Call { args, .. } => args,
            _ => &[],
        };
        let fn_mutates = |id: HirId, arg: u32| self.fn_value(w, id).map(|s| fn_write(body, &s, arg));
        resolve_bound_writes(s, &|write| match &write.callee {
            BoundCallee::Method(m) => bound_write_at(self.checker, dicts, forwards, m, write.arg, &impl_mutates),
            BoundCallee::Param(k) => fn_write_at(body, args, *k, write.arg, &fn_mutates),
            BoundCallee::Capture(_) | BoundCallee::Open => open_write_at(body, args, write),
        })
    }

    /// Fold into `w` the writes through a bound that the call `at` passes
    /// on to this body's own bounds (`through`): writes through a bound
    /// here too, for this body's caller to decide.
    #[allow(clippy::too_many_arguments)]
    fn call_bound_through(
        &self,
        w: &mut Walk<'_>,
        at: HirId,
        shown: &str,
        through: &[BoundWrite],
        callee_body: Option<usize>,
        key: Option<&str>,
        args: &[HirId],
    ) {
        for write in through {
            w.bound = Some((write.callee.clone(), Some((write.arg, write.whole))));
            self.call_mutates(w, at, shown, 1 << write.param, callee_body, key, args, false);
            w.bound = None;
        }
    }

    /// The parameter index of `id` when it reads one of `index`'s
    /// parameters (below 64).
    fn param_index(&self, index: usize, id: HirId) -> Option<u32> {
        let body = &self.module.bodies[index];
        let HirKind::Local(l) = body.expr(id).kind else { return None };
        let i = body.params.iter().position(|p| *p == l)?;
        (i < 64).then_some(i as u32)
    }

    /// The summary of calling `callee` (shown as `shown`) with `args`,
    /// folded into `w`: its own effects, plus for each parameter it calls,
    /// the effects of the function passed there.
    fn apply(&self, w: &mut Walk<'_>, at: HirId, shown: &str, callee: Summary, body: Option<usize>, args: &[HirId]) {
        let link = || {
            Some(Called {
                name: shown.to_string(),
                body,
            })
        };
        let body = &self.module.bodies[w.index];
        let positional = args
            .iter()
            .all(|a| !matches!(body.expr(*a).kind, HirKind::Named { .. } | HirKind::Spread(_)));
        let (callee_cost, through) = self.owned_discharge(w, callee, args, positional);
        self.record(w, at, callee_cost, through, link, || format!("calls `{shown}`"));
        if !callee.dispatch.is_empty() {
            for call in callee.dispatch.calls().iter() {
                self.dispatch_call(w, at, shown, call, args, positional);
            }
        }
        if callee.latent == 0 {
            return;
        }
        for i in 0..64 {
            if callee.latent & (1 << i) == 0 {
                continue;
            }
            let arg = args.get(i).copied().filter(|_| positional);
            let Some(arg) = arg else {
                self.note(w, at, UNKNOWN.bits(), || format!("passes `{shown}` a function it cannot resolve"));
                continue;
            };
            if let Some(j) = self.param_index(w.index, arg) {
                w.out.latent |= 1 << j;
                continue;
            }
            match self.fn_value(w, arg) {
                // A function that calls its own function parameters gets
                // arguments this call site does not see.
                Some(s) if !s.depends_on_args() => {
                    let index = w.index;
                    let passed = || {
                        Some(Called {
                            name: self.fn_value_name(index, arg),
                            body: self.fn_value_body(index, arg),
                        })
                    };
                    self.record(w, arg, s, 0, passed, || format!("passes `{shown}` a function that is not pure"))
                }
                _ => self.note(w, arg, UNKNOWN.bits(), || format!("passes `{shown}` a function it cannot resolve")),
            }
        }
    }

    /// Where `recv`, a value of a type parameter's type, comes from among
    /// the walked body's parameters ([`DispatchCall`]): the parameter it
    /// reads (an empty path), or the first parameter whose type holds its
    /// type, and where (`b.v` of `Box<T> b` is `[0]`). A trait method
    /// called on it runs the impl of the type a call site passes there.
    fn dispatch_param(&self, w: &Walk<'_>, recv: HirId) -> Option<(u32, Vec<u32>)> {
        let ty = self.module.bodies[w.index].expr(recv).ty.as_ref();
        let Some(Ty::Var(v)) = ty.map(crate::typechecking::ty::strip_readonly) else {
            return None;
        };
        if let Some(i) = self.param_index(w.index, recv) {
            return Some((i, Vec::new()));
        }
        self.var_param(w.index, *v)
    }

    /// The first of `index`'s parameters (below 64) whose type holds the
    /// type variable `v`, and the path to it there ([`ty_path_to`]).
    fn var_param(&self, index: usize, v: crate::typechecking::ty::TyVarId) -> Option<(u32, Vec<u32>)> {
        let body = &self.module.bodies[index];
        body.params.iter().take(64).enumerate().find_map(|(i, p)| {
            let mut path = Vec::new();
            ty_path_to(body.local(*p).ty.as_ref()?, v, &mut path).then_some((i as u32, path))
        })
    }

    /// Fold into `w` what the call `at` of `shown` costs through the trait
    /// method the callee calls on a value of a type parameter's type in its
    /// parameter `call.param` ([`Summary::dispatch`]): the impl for the type
    /// passed there, or this body's own dispatch when that is a value of a
    /// type parameter's type again.
    fn dispatch_call(&self, w: &mut Walk<'_>, at: HirId, shown: &str, call: &DispatchCall, args: &[HirId], positional: bool) {
        let m = call.method.as_str();
        let unresolved =
            |this: &Self, w: &mut Walk<'_>| this.note(w, at, UNKNOWN.bits(), || format!("calls `{shown}`, whose `.{m}()` on what it is passed this analysis does not resolve"));
        let Some(arg) = args.get(call.param as usize).copied().filter(|_| positional) else {
            unresolved(self, w);
            return;
        };
        if call.path.is_empty() {
            if let Some((param, path)) = self.dispatch_param(w, arg) {
                w.out.dispatch = w.out.dispatch.with(DispatchCall { param, path, ..call.clone() });
                return;
            }
            match self.dispatch_impl(w, at, arg, m, 0) {
                Some((s, called)) => self.record(w, at, s, 0, || Some(called), || format!("calls `{shown}`, which calls `.{m}()`")),
                None => unresolved(self, w),
            }
            return;
        }
        // A value the argument's type holds: the type there decides, or
        // this body's own type parameter there passes the call on (#3644).
        let body = &self.module.bodies[w.index];
        let Some(held) = body.expr(arg).ty.as_ref().and_then(|t| ty_at_path(t, &call.path)) else {
            unresolved(self, w);
            return;
        };
        if let Ty::Var(v) = crate::typechecking::ty::strip_readonly(held) {
            match self.var_param(w.index, *v) {
                Some((param, path)) => w.out.dispatch = w.out.dispatch.with(DispatchCall { param, path, ..call.clone() }),
                None => unresolved(self, w),
            }
            return;
        }
        match call.class.as_deref().and_then(|class| self.held_impl(w, held, class, m, 0)) {
            Some((s, called)) => self.record(w, at, s, 0, || Some(called), || format!("calls `{shown}`, which calls `.{m}()`")),
            None => unresolved(self, w),
        }
    }

    /// The summary of the body `fqn` names, an impl method of instance
    /// `inst` or a trait's default method, and how a cause names it.
    fn impl_body(&self, w: &Walk<'_>, inst: &crate::typechecking::generics::InstanceDef, fqn: &str, m: &str) -> Option<(Summary, Called)> {
        let local = |i: usize| {
            let name = &self.module.bodies[i].name;
            let shown = local_name(self.module_path, name).unwrap_or(name).to_string();
            (w.summaries[i], Called { name: shown, body: Some(i) })
        };
        if fqn.ends_with(&format!("__default__{m}")) {
            // A default body is its trait's, in the trait's module.
            return match self.module.default_fns.get(fqn) {
                Some(&i) => Some(local(i)),
                None => {
                    let (name, s) = self.program.default_body(fqn)?;
                    Some((s, Called { name: name.to_string(), body: None }))
                }
            };
        }
        if inst.defined_module == self.module_path {
            return Some(local(*self.module.instance_fns.get(fqn)?));
        }
        let (name, s) = self.program.instance_body(&inst.defined_module, fqn)?;
        Some((s, Called { name: name.to_string(), body: None }))
    }

    /// What `.m()` of trait `class` costs on a value of the concrete type
    /// `ty`, and the impl body that says so: the method of `class`'s
    /// instance for `ty`, its own trait method calls on its receiver (or
    /// on what its receiver's type holds) resolved the same way, `depth`
    /// levels so far. `None` (unknown) when `ty` has no instance with a
    /// body for `m`, or the body's effects depend on what it is passed
    /// other than its receiver, or on calls past [`DISPATCH_DEPTH`] levels.
    fn held_impl(&self, w: &Walk<'_>, ty: &Ty, class: &str, m: &str, depth: u32) -> Option<(Summary, Called)> {
        let ty = crate::typechecking::ty::nominal_enum(crate::typechecking::ty::strip_readonly(ty).clone());
        if ty.has_var() || depth >= DISPATCH_DEPTH {
            return None;
        }
        let generics = self.checker.generics();
        let args = std::slice::from_ref(&ty);
        let inst = generics.find_instance(class, args).or_else(|| generics.find_generic_instance(class, args))?;
        let (mut s, called) = self.impl_body(w, inst, inst.method_fqns.get(m)?, m)?;
        if s.latent != 0 {
            return None;
        }
        for call in s.dispatch.calls().iter() {
            if call.param != 0 {
                return None;
            }
            let held = ty_at_path(&ty, &call.path)?;
            let (r, _) = self.held_impl(w, held, call.class.as_deref()?, &call.method, depth + 1)?;
            s = s.join(r);
        }
        s.dispatch = Dispatch::default();
        Some((s, called))
    }

    /// What `.m()` costs on the value `arg` the call `at` passes, and the
    /// impl body that says so: the impls of `m` for `arg`'s type among the
    /// instances the checker picked for the call, joined. A default body
    /// the instance leaves `m` to has its own trait method calls on its
    /// receiver resolved against the same instances, `depth` levels so
    /// far. `None` (unknown) when the call has no such instance, one of
    /// them runs a builtin body, a bound reaches another trait's `m`
    /// through its superclasses, or an impl's own effects depend on what
    /// it is passed other than its receiver, or on calls past
    /// [`DISPATCH_DEPTH`] levels of defaults.
    fn dispatch_impl(&self, w: &Walk<'_>, at: HirId, arg: HirId, m: &str, depth: u32) -> Option<(Summary, Called)> {
        let body = &self.module.bodies[w.index];
        let owner = class_of(body.expr(arg).ty.as_ref())?;
        let of_owner: Vec<&crate::typechecking::generics::InstanceDef> =
            self.call_dicts(body, at)?.iter().filter(|inst| class_of(inst.args.first()) == Some(owner)).collect();
        // Every trait among the bounds and their superclasses that has an
        // `m` must have its instance here: the callee's `.m()` may be any
        // of theirs.
        let traits = &self.checker.generics().typeclasses;
        let mut seen: HashSet<&str> = HashSet::default();
        let mut stack: Vec<&str> = of_owner.iter().map(|inst| inst.class.as_str()).collect();
        while let Some(t) = stack.pop() {
            if !seen.insert(short_name(t)) {
                continue;
            }
            let def = traits.get(t).or_else(|| traits.iter().find(|(n, _)| short_name(n) == short_name(t)).map(|(_, d)| d))?;
            if def.methods.iter().any(|d| d.name == m)
                && !of_owner.iter().any(|inst| short_name(&inst.class) == short_name(t) && inst.method_fqns.contains_key(m))
            {
                return None;
            }
            stack.extend(def.superclasses.iter().map(String::as_str));
        }
        let mut out: Option<(Summary, Called)> = None;
        for inst in of_owner {
            let Some(fqn) = inst.method_fqns.get(m) else { continue };
            let (mut s, called) = self.impl_body(w, inst, fqn, m)?;
            if s.latent != 0 {
                return None;
            }
            // A body generic in its receiver (a default) calls trait
            // methods on it: those of the same instances, a few deep. One
            // on what its receiver's type holds (a bounded generic
            // instance's) runs the impl for the type there (#3644).
            if !s.dispatch.is_empty() {
                if depth >= DISPATCH_DEPTH {
                    return None;
                }
                for call in s.dispatch.calls().iter() {
                    if call.param != 0 {
                        return None;
                    }
                    let (r, _) = if call.path.is_empty() {
                        self.dispatch_impl(w, at, arg, &call.method, depth + 1)?
                    } else {
                        let held = ty_at_path(body.expr(arg).ty.as_ref()?, &call.path)?;
                        self.held_impl(w, held, call.class.as_deref()?, &call.method, depth + 1)?
                    };
                    s = s.join(r);
                }
                s.dispatch = Dispatch::default();
            }
            out = Some(match out {
                Some((o, first)) => (o.join(s), first),
                None => (s, called),
            });
        }
        out
    }

    /// What a call of `callee` costs here, and which of that comes only
    /// from changing what this body's parameters reach (design §3.7,
    /// #1648). When the callee's `mutate` comes only from changing what
    /// its parameters reach, and each argument it mutates is an object
    /// this body owns, those writes are invisible to every caller and cost
    /// nothing. When some are this body's own parameter paths instead,
    /// the writes are this body's parameter writes.
    fn owned_discharge(&self, w: &Walk<'_>, callee: Summary, args: &[HirId], positional: bool) -> (Summary, u16) {
        let bits = callee.flags.bits() & OWNED_BITS & callee.param_only;
        if bits == 0 || callee.mutates == 0 || !positional {
            return (callee, 0);
        }
        // A value made as it is passed is the callee's alone only while the
        // call's other arguments give it nothing shared to reach, as for an
        // owned local ([`owned_locals`]).
        let body = &self.module.bodies[w.index];
        let others_inert = || args.iter().all(|&a| self.inert_arg(w, a));
        let mut all_owned = true;
        for j in 0..64 {
            if callee.mutates & (1 << j) == 0 {
                continue;
            }
            match args.get(j) {
                Some(&a) if self.is_owned(w, a) && (matches!(body.expr(a).kind, HirKind::Local(_)) || others_inert()) => {}
                Some(&a) if self.param_path(w, a) => all_owned = false,
                _ => return (callee, 0),
            }
        }
        if !all_owned {
            return (callee, bits);
        }
        let keep = |f: EffectFlags| EffectFlags::from_bits(f.bits() & !bits);
        let cost = Summary {
            flags: keep(callee.flags),
            visible: keep(callee.visible),
            ..callee
        };
        (cost, 0)
    }

    /// Whether the argument `id` gives a callee nothing shared to reach:
    /// [`inert`] or owned here, a value of a type that holds no object
    /// ([`holds_no_object`]: `Sh::B(1)`, `(3, 9)`, `none()`), or a variant,
    /// tuple or object made of such values (`Hold::H(new Cell(1))`), so a
    /// value made as it is passed beside it stays the callee's alone
    /// (#3640).
    fn inert_arg(&self, w: &Walk<'_>, id: HirId) -> bool {
        let body = &self.module.bodies[w.index];
        if inert(body, id) || self.is_owned(w, id) {
            return true;
        }
        let e = body.expr(id);
        if holds_no_object(self.checker, e.ty.as_ref(), &mut HashSet::default()) {
            return true;
        }
        match &e.kind {
            HirKind::Named { value, .. } => self.inert_arg(w, *value),
            HirKind::Make {
                kind: MakeKind::Variant { .. } | MakeKind::Array | MakeKind::Tuple | MakeKind::Class(_) | MakeKind::Record(_),
                args,
            } => args.iter().all(|a| self.inert_arg(w, *a)),
            _ => false,
        }
    }

    /// The summary of the function value `id` evaluates to, when known.
    fn fn_value(&self, w: &Walk<'_>, id: HirId) -> Option<Summary> {
        let body = &self.module.bodies[w.index];
        match &body.expr(id).kind {
            HirKind::Lambda { body: inner } => Some(w.summaries[*inner]),
            HirKind::Global { name, def } => self.known_named(w, name, *def),
            HirKind::Local(l) => {
                let init = *self.facts[w.index].fn_values.get(l)?;
                self.fn_value(w, init)
            }
            _ => None,
        }
    }

    /// This module's body for the function value `id`, when it has one.
    fn fn_value_body(&self, index: usize, id: HirId) -> Option<usize> {
        let body = &self.module.bodies[index];
        match &body.expr(id).kind {
            HirKind::Lambda { body: inner } => Some(*inner),
            HirKind::Global { name, def } => self.local_body(name, *def),
            HirKind::Local(l) => self.fn_value_body(index, *self.facts[index].fn_values.get(l)?),
            _ => None,
        }
    }

    /// How a call chain shows the function value `id`.
    fn fn_value_name(&self, index: usize, id: HirId) -> String {
        let body = &self.module.bodies[index];
        match &body.expr(id).kind {
            HirKind::Global { name, .. } => name.clone(),
            HirKind::Local(l) => match self.facts[index].fn_values.get(l) {
                Some(init) if matches!(body.expr(*init).kind, HirKind::Global { .. }) => {
                    self.fn_value_name(index, *init)
                }
                _ => body.local(*l).name.clone(),
            },
            _ => "a lambda".into(),
        }
    }

    /// This module's body for the function `name`.
    /// The body a call of the overloaded `name` runs, when the checker
    /// said which (`id`) and it is this module's.
    fn overload(&self, name: &str, id: Option<u32>) -> Option<usize> {
        let id = id?;
        self.overloads.get(name)?.iter().find(|(body_id, _)| *body_id == Some(id)).map(|(_, i)| *i)
    }

    /// What a call of the overloaded `name` costs when it may run any of
    /// its bodies: a method call, or a function not called by its id.
    fn any_overload(&self, w: &Walk<'_>, name: &str) -> Option<Summary> {
        self.overloads.get(name)?.iter().map(|(_, i)| w.summaries[*i]).reduce(Summary::join)
    }

    fn local_body(&self, name: &str, def: Option<DefId>) -> Option<usize> {
        let def = def.or_else(|| {
            (self.checker.current_module_name() == self.module_path)
                .then(|| self.checker.def_id_of(name))
                .flatten()
        });
        if let Some(i) = def.and_then(|d| self.by_def.get(&d)) {
            return Some(*i);
        }
        // An impl method called by its key (a `for` stepping a class's
        // `Iterator::next`, #3110).
        if let Some(&i) = self.module.instance_fns.get(name) {
            return Some(i);
        }
        self.by_name.get(name).copied().flatten()
    }

    /// What a call of trait method `method` costs, from the declarations
    /// of every trait with that method (of `trait_name` only, when given).
    /// `None` when there is no such trait or one leaves it undeclared.
    fn trait_method(&self, trait_name: Option<&str>, method: &str) -> Option<Summary> {
        let short = |n: &str| short_name(n).to_string();
        let full: Vec<String> = self
            .checker
            .generics()
            .typeclasses
            .iter()
            .filter(|(name, def)| {
                trait_name.is_none_or(|t| short(t) == short(name)) && def.methods.iter().any(|m| m.name == method)
            })
            .map(|(name, _)| name.clone())
            .collect();
        if full.is_empty() {
            return None;
        }
        // A call through the trait mutates every parameter the trait does
        // not declare `readonly` (#1558).
        let mutates = full.iter().fold(0u64, |m, t| m | trait_method_mutates(self.checker, t, method));
        let traits: Vec<String> = full.iter().map(|n| short(n)).collect();
        let mut visible = EffectFlags::empty();
        for t in &traits {
            let decl = self
                .module
                .trait_effects
                .iter()
                .chain(&self.program.traits)
                .find(|d| short(&d.trait_name) == *t && d.method == method)?;
            visible = visible.union(allowed(&decl.declared.as_ref()?.names));
        }
        // Panics in the impls stay unknown to auto-par.
        Some(Summary {
            flags: visible.union(UNKNOWN),
            visible,
            latent: 0,
            dispatch: Dispatch::default(),
            mutates,
            bound_only: 0,
            bound_writes: BoundWrites::default(),
            // An impl may reach a static wherever its declaration allows
            // reads or writes.
            statics: visible.contains(EffectFlags::HOST) || visible.contains(EffectFlags::HEAP_MUT),
            param_only: 0,
            escapes: u64::MAX,
            keeps: 0,
            // Unknown code is covered by `opaque_args`, as for `keeps`.
            returns_arg: 0,
            returns_inner: 0,
            opaque_args: u64::MAX,
            returns: u64::MAX,
            shared_ret: true,
            shared_beyond_args: true,
        })
    }

    /// What a call of trait method `method` (of `trait_name` only, when
    /// given) mutates, whether or not the trait declares its effects.
    fn trait_mutates(&self, trait_name: Option<&str>, method: &str) -> Option<u64> {
        trait_mutates(self.checker, trait_name, method)
    }

    /// The trait whose method the call `at` runs on `recv`, when `recv` is
    /// a value of a type parameter's type: the bound the checker
    /// dispatched it through ([`bound_trait`]).
    fn bound_trait(&self, w: &Walk<'_>, at: HirId, recv: HirId) -> Option<&str> {
        bound_trait(self.checker, &self.module.bodies[w.index], at, recv)
    }

    /// What `recv.name()` mutates when it dispatches through a trait: the
    /// impl body's own summary on a concrete receiver whose impl was seen,
    /// else what the trait declares: the receiver's bound's, on a value of
    /// a type parameter's type.
    fn trait_call_mutates(&self, w: &Walk<'_>, at: HirId, recv: HirId, name: &str) -> Option<(u64, Option<usize>)> {
        let e = self.module.bodies[w.index].expr(recv);
        if let Some(Ty::Existential { class }) = e.ty.as_ref().map(crate::typechecking::ty::strip_readonly) {
            return self.trait_mutates(Some(class), name).map(|m| (m, None));
        }
        if let Some(class) = self.bound_trait(w, at, recv) {
            return self.trait_mutates(Some(class), name).map(|m| (m, None));
        }
        let owner = self.checker.class_owner_at_span(e.span).or_else(|| class_of(e.ty.as_ref()).map(str::to_string));
        if let Some(owner) = owner.as_deref()
            && let Some(found) = self.instance_mutates(w, owner, name)
        {
            return Some(found);
        }
        self.trait_mutates(None, name).map(|m| (m, None))
    }

    /// Whether the call `Trait::m(recv)` named `name` calls a method of
    /// trait `Trait` on `recv`, a value of a type parameter's type.
    fn trait_call_on_var(&self, body: &HirBody, name: &str, recv: HirId) -> bool {
        let Some((owner, m)) = name.rsplit_once("::") else { return false };
        matches!(body.expr(recv).ty.as_ref().map(crate::typechecking::ty::strip_readonly), Some(Ty::Var(_)))
            && self
                .checker
                .generics()
                .typeclasses
                .iter()
                .any(|(t, def)| short_name(t) == short_name(owner) && def.methods.iter().any(|d| d.name == m))
    }

    /// Whether bare `name` is a function a `use` of a built-in module
    /// brought in (`use thread::close`), never a trait's method of the
    /// same name.
    fn imported_host_fn(&self, name: &str) -> bool {
        use crate::typechecking::virtual_modules::BuiltinExport as E;
        !name.contains("::")
            && self.checker.current_module_name() == self.module_path
            && matches!(
                self.checker.scope_binding(name),
                Some(E::Fn { .. } | E::IoFn { .. } | E::StringFn { .. } | E::ThreadFn { .. } | E::GcFn { .. } | E::HostFn { .. })
            )
    }

    /// Whether `name` (`m`, `Trait::m`) names a trait method.
    fn is_trait_method(&self, name: &str) -> bool {
        let (owner, m) = name.rsplit_once("::").map_or((None, name), |(o, m)| (Some(o), m));
        self.checker.generics().typeclasses.iter().any(|(t, def)| {
            owner.is_none_or(|o| short_name(o) == short_name(t)) && def.methods.iter().any(|d| d.name == m)
        })
    }

    /// Whether `recv.name()` dispatches through a trait rather than to a
    /// body this analysis sees.
    fn method_is_trait_dispatch(&self, w: &Walk<'_>, recv: HirId, name: &str) -> bool {
        let e = self.module.bodies[w.index].expr(recv);
        if matches!(e.ty.as_ref().map(crate::typechecking::ty::strip_readonly), Some(Ty::Existential { .. })) {
            return true;
        }
        self.is_trait_method(name)
    }

    /// What trait method `name` (`m`, `Trait::m`) mutates when called on
    /// `args`, from the impl body of its first argument's class, when that
    /// is a class whose impl was seen, with the writes among them that this
    /// body's own caller decides ([`Self::bound_resolved`]).
    fn named_instance_mutates(&self, w: &Walk<'_>, at: HirId, name: &str, args: &[HirId]) -> Option<(u64, Vec<BoundWrite>, Option<usize>)> {
        let recv = *args.first()?;
        let body = &self.module.bodies[w.index];
        if matches!(body.expr(recv).kind, HirKind::Named { .. } | HirKind::Spread(_)) {
            return None;
        }
        let owner = class_of(body.expr(recv).ty.as_ref())?;
        // The impl the checker picked for the call, wherever the trait, the
        // class and the impl are declared (#2468).
        if let Some(found) = self.call_impl(body, at, name, owner) {
            let (s, i) = match found {
                ImplBody::Local(i) => (w.summaries[i], Some(i)),
                ImplBody::Program(_, s) => (s, None),
            };
            let (s, through) = self.bound_resolved(w, at, s);
            return Some((s.mutates, through, i));
        }
        let (mutates, i) = match name.rsplit_once("::") {
            Some((trait_name, method)) => {
                let mut traits: Vec<&String> =
                    self.checker.generics().typeclasses.keys().filter(|t| short_name(t) == short_name(trait_name)).collect();
                traits.sort_unstable();
                traits.into_iter().find_map(|t| self.instance_mutates_of(w, t, owner, method))
            }
            // `Trait::m(x)` lowered under the bare `m`: the instance the
            // checker picked for the call says which trait's `m` (#2464).
            None => self
                .call_trait(body, at, name)
                .and_then(|t| self.instance_mutates_of(w, t, owner, name))
                .or_else(|| self.instance_mutates(w, owner, name)),
        }?;
        Some((mutates, Vec::new(), i))
    }

    /// The trait whose method `name` the call `at` runs, when the checker
    /// discharged an instance for it.
    fn call_trait(&self, body: &HirBody, at: HirId, name: &str) -> Option<&str> {
        self.call_dicts(body, at)?.iter().find(|inst| inst.method_fqns.contains_key(name)).map(|inst| inst.class.as_str())
    }

    /// The instances the checker discharged for the call `at`.
    fn call_dicts(&self, body: &HirBody, at: HirId) -> Option<&[crate::typechecking::generics::InstanceDef]> {
        let e = body.expr(at);
        let dicts = e.node.and_then(|n| self.checker.call_dicts_at(n)).or_else(|| self.checker.call_dicts_for_span(e.span.0, e.span.1))?;
        Some(dicts)
    }

    /// The impl body the call `at` of trait method `name` (`m`, `Trait::m`,
    /// `.m()`) runs on a receiver of class `owner`: the method of the
    /// instance the checker picked for the call, in this module or an
    /// earlier one. The instance names its module and the body's key, so
    /// neither how the impl spells the trait and the class nor another
    /// module's class of the same name comes into it (#2468). `None` when
    /// the call has no instance for `owner` (a bound receiver), or the
    /// instance no body for `name` (a builtin's).
    ///
    /// A method the impl leaves to its trait runs the trait's default
    /// body, in the trait's module. That body is generic in its receiver:
    /// its trait method calls on it are its [`Summary::dispatch`], which
    /// [`Self::apply`] resolves against the same call's instances, so the
    /// receiver's own impls decide them (#3639).
    fn call_impl(&self, body: &HirBody, at: HirId, name: &str, owner: &str) -> Option<ImplBody<'_>> {
        let name = name.trim_start_matches('.').trim_end_matches("()");
        let (trait_name, method) = name.rsplit_once("::").map_or((None, name), |(t, m)| (Some(t), m));
        let (inst, fqn) = self.call_dicts(body, at)?.iter().find_map(|inst| {
            let fqn = inst.method_fqns.get(method)?;
            let fits = trait_name.is_none_or(|t| short_name(t) == short_name(&inst.class))
                && class_of(inst.args.first()) == Some(owner);
            fits.then_some((inst, fqn))
        })?;
        if fqn.ends_with(&format!("__default__{method}")) {
            if let Some(&i) = self.module.default_fns.get(fqn) {
                return Some(ImplBody::Local(i));
            }
            return self.program.default_body(fqn).map(|(name, s)| ImplBody::Program(name, s));
        }
        if inst.defined_module == self.module_path {
            return self.module.instance_fns.get(fqn).map(|&i| ImplBody::Local(i));
        }
        self.program.instance_body(&inst.defined_module, fqn).map(|(name, s)| ImplBody::Program(name, s))
    }

    /// Fold what the trait operator `lhs op rhs` mutates into `w`, as the
    /// call `lhs.method(rhs)` of its instance would (#1645). Only an operand
    /// of a user class whose impl body was seen says: the built-in operator
    /// traits cannot declare their parameters `readonly`, so a bound
    /// operand's operator is not checked.
    fn operator_mutates(&self, w: &mut Walk<'_>, at: HirId, op: &str, lhs: HirId, rhs: HirId) {
        let (class, method) = match op {
            "==" => ("Eq", "eq"),
            "!=" => ("Eq", "ne"),
            "<" => ("Lt", "lt"),
            ">" => ("Gt", "gt"),
            "<=" => ("Le", "le"),
            ">=" => ("Ge", "ge"),
            _ => match crate::typechecking::generics::Generics::operator_trait(op) {
                Some(found) => found,
                None => return,
            },
        };
        let e = self.module.bodies[w.index].expr(lhs);
        let Some(owner) = class_of(e.ty.as_ref()) else { return };
        let Some((mutates, callee)) = self.instance_mutates_of(w, class, owner, method) else { return };
        let shown = format!("{class}::{method}");
        self.call_mutates(w, at, &shown, mutates, callee, Some(&shown), &[lhs, rhs], false);
    }

    /// What the impl of trait method `name` for class `owner` mutates, when
    /// its body was seen (this module's or an earlier one's).
    fn instance_mutates(&self, w: &Walk<'_>, owner: &str, name: &str) -> Option<(u64, Option<usize>)> {
        let mut traits: Vec<&String> = self
            .checker
            .generics()
            .typeclasses
            .iter()
            .filter(|(_, def)| def.methods.iter().any(|m| m.name == name))
            .map(|(t, _)| t)
            .collect();
        // Two traits with a method `name`, both implemented for `owner`:
        // the same one on every run.
        traits.sort_unstable();
        traits.into_iter().find_map(|t| self.instance_mutates_of(w, t, owner, name))
    }

    /// What the impl of `trait_name::name` for class `owner` mutates, when
    /// its body was seen.
    fn instance_mutates_of(&self, w: &Walk<'_>, trait_name: &str, owner: &str, name: &str) -> Option<(u64, Option<usize>)> {
        for tn in [trait_name, short_name(trait_name)] {
            let key = format!("{tn} for {owner}::{name}");
            if let Some(Some(i)) = self.by_name.get(key.as_str()) {
                return Some((w.summaries[*i].mutates, Some(*i)));
            }
            let qualified = format!("{}::{key}", self.module_path);
            for k in [key.as_str(), qualified.as_str()] {
                if let Some(s) = self.program.by_name.get(k) {
                    return Some((s.mutates, None));
                }
            }
        }
        None
    }

    fn named(&self, w: &Walk<'_>, name: &str, def: Option<DefId>) -> Summary {
        if let Some(s) = self.known_named(w, name, def) {
            return s;
        }
        // A function of the program with no summary (an `extern`, or one
        // whose module was rejected or is compiled later) is unknown code,
        // whatever host native shares its name.
        if self.declared_fn(name, def) {
            return Summary::of(UNKNOWN);
        }
        let member = name.rsplit_once("::");
        let (owner, method) = (member.map(|(owner, _)| owner), member.map_or(name, |(_, m)| m));
        // `thread::close` imported as `close` is not `Close::close` (#3717).
        let imported = self.imported_host_fn(name);
        if !imported && let Some(s) = self.trait_method(owner, method) {
            return s;
        }
        let mut s = self.named_host(name);
        // An undeclared trait method still keeps its `readonly` parameters;
        // a host native that writes the heap may write any argument.
        s.mutates = match if imported { None } else { self.trait_mutates(owner, method) } {
            Some(m) => m,
            None if s.flags.contains(EffectFlags::HEAP_MUT) && escape::writes_first_arg_only(name) => 1,
            None if s.flags.contains(EffectFlags::HEAP_MUT) => u64::MAX,
            None => 0,
        };
        s
    }

    /// Whether `name` (with the def its call carries, if any) is a `fn` or
    /// an `extern` function some module declares.
    fn declared_fn(&self, name: &str, def: Option<DefId>) -> bool {
        use crate::typechecking::DefKind;
        let def = def.or_else(|| {
            (self.checker.current_module_name() == self.module_path)
                .then(|| self.checker.def_id_of(name))
                .flatten()
        });
        def.and_then(|d| self.checker.def_interner().info(d)).is_some_and(|info| matches!(info.kind, DefKind::Fn | DefKind::Ffi))
    }

    /// Whether a call named `name` runs a trait's method: `Trait::m(..)`,
    /// `Type::m(..)` or `T::m(..)` for a method `m` some trait has, or the
    /// bare `m` that `Trait::m(x)` lowers under. A bare `m` bound to a
    /// builtin in this module's scope is that builtin: the checker names
    /// the trait call `Trait::m` then.
    fn names_trait_method(&self, name: &str) -> bool {
        let traits = &self.checker.generics().typeclasses;
        match name.rsplit_once("::") {
            Some((owner, m)) => {
                short_name(owner).starts_with(|c: char| c.is_ascii_uppercase()) && traits.values().any(|t| t.methods.iter().any(|d| d.name == m))
            }
            None => {
                let builtin = self.checker.current_module_name() == self.module_path && self.checker.scope_binding(name).is_some();
                !builtin && traits.values().any(|t| t.methods.iter().any(|d| d.name == name))
            }
        }
    }

    /// [`Self::named`] for a name that is no user function or trait method.
    fn named_host(&self, name: &str) -> Summary {
        // A new `Vec` or variant holds its arguments and nothing else.
        let holds_args = Summary {
            returns: u64::MAX,
            ..Summary::default()
        };
        if is_vec_ctor(name) || name == "Vec::from" {
            return holds_args;
        }
        if let Some((owner, member)) = name.rsplit_once("::")
            && self.checker.tag_for(owner, member).is_some()
        {
            return holds_args;
        }
        // `use string::{to_bytes as tb}`: classify the builtin by its export
        // name, not the local alias (#1075).
        let short = if self.checker.current_module_name() == self.module_path
            && let Some(export) = self.checker.scope_binding(name)
        {
            escape::fresh_registry(export).unwrap_or(export.short_name()).to_string()
        } else {
            name.to_string()
        };
        // A user type's static is unknown code here, whatever its short
        // name: `Pool::with_capacity` is not the `with_capacity` native.
        // So is a trait's method called through the trait, a type or a
        // type parameter (#2437).
        if user_type_member(self.checker, name) || self.names_trait_method(name) {
            return Summary::of(UNKNOWN);
        }
        escape::host_summary(&short, Summary::of(classify_host_name(&short)))
    }

    /// A user function's summary: this module's or an earlier module's.
    fn known_named(&self, w: &Walk<'_>, name: &str, def: Option<DefId>) -> Option<Summary> {
        // A `use`d name has no def on the call; the module's def table has it.
        let def = def.or_else(|| {
            (self.checker.current_module_name() == self.module_path)
                .then(|| self.checker.def_id_of(name))
                .flatten()
        });
        if let Some(def) = def {
            if let Some(&i) = self.by_def.get(&def) {
                return Some(w.summaries[i]);
            }
            if let Some(&s) = self.program.fns.get(&def) {
                return Some(s);
            }
        }
        if let Some(Some(i)) = self.by_name.get(name) {
            return Some(w.summaries[*i]);
        }
        // An impl method called by its key (a `for` stepping a class's
        // `Iterator::next`): its body, here or in an earlier module (#3110).
        if let Some(&i) = self.module.instance_fns.get(name) {
            return Some(w.summaries[i]);
        }
        if let Some(inst) = self.checker.generics().instance_of_method(name)
            && let Some((_, s)) = self.program.instance_body(&inst.defined_module, name)
        {
            return Some(s);
        }
        if let Some(s) = self.any_overload(w, name) {
            return Some(s);
        }
        // An imported function: its def names the module it is in.
        let interner = self.checker.def_interner();
        let declared = def
            .and_then(|d| interner.info(d))
            .and_then(|info| Some((interner.module_path(info.module)?, info.name.as_str())))
            .map(|(module, short)| if module.is_empty() { short.to_string() } else { format!("{module}::{short}") });
        let qualified = format!("{}::{name}", self.module_path);
        // An imported type's static (`Pool::with_capacity`): the type's
        // key names the module it is in.
        let owned = name
            .rsplit_once("::")
            .and_then(|(owner, member)| Some(format!("{}::{member}", self.checker.resolve_class_key(owner)?)));
        for key in [Some(name), declared.as_deref(), Some(qualified.as_str()), owned.as_deref()].into_iter().flatten() {
            if let Some(&s) = self.program.by_name.get(key) {
                return Some(s);
            }
        }
        // An earlier module's trait impl method by its instance key.
        self.program.instance_by_key.get(name).and_then(|n| self.program.by_name.get(n)).copied()
    }

    /// The summary of `recv.name(..)` when the receiver is a user class or
    /// a trait existential, and the method's body when it is this module's.
    /// What the impls of method `name` for receiver head `owner` cost, when
    /// their bodies were seen: one local body as itself, several joined.
    fn instance_summary(&self, w: &Walk<'_>, owner: &str, name: &str) -> Option<(Summary, Option<usize>)> {
        let bodies = self.instances.get(&(short_name(owner).to_string(), name.to_string()))?;
        if let [InstanceBody::Local(i)] = bodies.as_slice() {
            return Some((w.summaries[*i], Some(*i)));
        }
        let mut out: Option<Summary> = None;
        for body in bodies {
            let s = match *body {
                InstanceBody::Local(i) => w.summaries[i],
                InstanceBody::Program(s) => s,
            };
            out = Some(out.map_or(s, |o| o.join(s)));
        }
        out.map(|s| (s, None))
    }

    /// The summary of `recv.name(..)`. `at` is the call, when the caller has
    /// it: the instance the checker picked there names the impl a trait
    /// method runs.
    fn method(&self, w: &Walk<'_>, at: Option<HirId>, recv: HirId, name: &str) -> Option<(Summary, Option<usize>)> {
        let body = &self.module.bodies[w.index];
        let e = body.expr(recv);
        if let Some(Ty::Existential { class }) = e.ty.as_ref().map(crate::typechecking::ty::strip_readonly) {
            return self.trait_method(Some(class), name).map(|s| (s, None));
        }
        // On a value of a type parameter's type: what its bound declares.
        if let Some(class) = at.and_then(|at| self.bound_trait(w, at, recv)) {
            return self.trait_method(Some(class), name).map(|s| (s, None));
        }
        let owner = self
            .checker
            .class_owner_at_span(e.span)
            .or_else(|| class_of(e.ty.as_ref()).map(str::to_string));
        if let Some(owner) = owner.as_deref() {
            let key = format!("{owner}::{name}");
            if let Some(Some(i)) = self.by_name.get(key.as_str()) {
                return Some((w.summaries[*i], Some(*i)));
            }
            // An overloaded method: the call does not say which body.
            if let Some(s) = self.any_overload(w, &key) {
                return Some((s, None));
            }
            let qualified = format!("{}::{key}", self.module_path);
            // The prelude's `Option` / `Result` methods live in `core`.
            let core = format!("core::{key}");
            for k in [key.as_str(), qualified.as_str(), core.as_str()] {
                if let Some(&s) = self.program.by_name.get(k) {
                    return Some((s, None));
                }
            }
        }
        // A trait method on a concrete receiver costs what the impl the
        // checker picked for the call does, as `Trait::m(recv)` (#2468).
        if let (Some(owner), Some(at)) = (owner.as_deref(), at)
            && let Some(found) = self.call_impl(body, at, name, owner)
        {
            return Some(match found {
                ImplBody::Local(i) => (w.summaries[i], Some(i)),
                ImplBody::Program(_, s) => (s, None),
            });
        }
        // With no instance on the call: every impl body known for the
        // receiver's head together (`Vec<int>` and `Vec<float>` alike), as
        // an inherent method (#2008).
        if let Some(owner) = owner.as_deref()
            && let Some(found) = self.instance_summary(w, owner, name)
        {
            return Some(found);
        }
        // Not an inherent method: a trait method on a bound or a concrete
        // receiver costs what the trait declares, as `name(recv)` does. On
        // a concrete receiver whose impl body is known, that body says what
        // it mutates.
        let mut s = self.trait_method(None, name)?;
        if let Some(owner) = owner.as_deref()
            && let Some((mutates, _)) = self.instance_mutates(w, owner, name)
        {
            s.mutates = mutates;
        }
        Some((s, None))
    }
}

#[cfg(test)]
#[path = "effects.tests.rs"]
mod tests;

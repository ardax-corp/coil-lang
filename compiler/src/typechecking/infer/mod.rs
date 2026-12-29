//! Constraint-based type inference over the coil AST.
//!
//! Generics are explicit (`fn f<T>`, `class Cell<T>`). `let` bindings are
//! monomorphic; this is not Algorithm W.
//!
//! [`Checker`] owns the substitution, accumulates diagnostics with error
//! recovery, and caches inferred types keyed by pre-walk [`NodeId`]s.

use std::collections::{BTreeMap, BTreeSet};
use rustc_hash::{FxHashMap as HashMap, FxHashSet as HashSet};
use std::ops::Range;

use parser::ast::{Expression, Output, Visibility};
use reporting::Message;

use crate::typechecking::def_id::{DefId, DefInterner, ModuleId};
use crate::typechecking::env::{Env, TyVarCounter};
use crate::typechecking::generics::InstanceDef;
use crate::typechecking::id::{IdTable, NodeId};
use crate::typechecking::kind::Kind;
use crate::typechecking::subst::Subst;
use crate::typechecking::ty::{AssocProjection, Constraint, Scheme};

/// Code-generation recipe for a trait method call in a generic body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundMethodCall {
    pub dict_index: usize,
    pub method_slot: usize,
    pub arity: usize,
    pub has_receiver: bool,
    /// Trait that owns the method (may be a superclass of the bound dict).
    pub class: String,
}

/// Code-generation recipe for an operator dispatched through a typeclass
/// dictionary in a shared generic body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundOperatorCall {
    pub dict_index: usize,
    pub method_slot: usize,
}

/// Code-generation recipe for a `%v` format argument dispatched through
/// an active `Show` dictionary in a shared generic body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoundDisplayCall {
    pub dict_index: usize,
    pub method_slot: usize,
}

/// Code-generation recipe for a trait method call on an existential pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistentialMethodCall {
    pub method_slot: usize,
    pub arity: usize,
    pub has_receiver: bool,
}

/// Code-generation recipe for packing a concrete value as a bare-class existential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExistentialPack {
    pub class: String,
    pub value_ty: Ty,
}

/// How a `?` in a test body fails the case when the operand is not `string`
/// error-typed (#628).
#[derive(Debug, Clone)]
pub enum TestTry {
    /// `Err(e)` fails with `e`'s `Show` text (`e: Show`, of this type).
    ShowErr(Ty),
    /// `None` fails the case.
    NoneValue,
}

/// A `?` whose `Err` payload converts to the function's error type through
/// `impl Into<Target> for Err` before it returns.
#[derive(Debug, Clone)]
pub struct TryInto {
    /// The impl's `into` method (`Into__Low_High__into`).
    pub fqn: String,
    /// The function's error type the converted value has.
    pub target: Ty,
}

/// Runtime lowering strategy for `for x in expr` (unified Iterator protocol).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForInKind {
    /// Index loop over `[T; N]` / `Vec<T>` (observationally `ArrayIter`).
    Array,
    /// Materialise homogeneous tuple elements into a temp array, then array path.
    Tuple { arity: usize },
    /// Resume/Done loop (completion value excluded from body).
    Coroutine,
    /// Lazy range counter loop (`0..n` / `0..=n`).
    /// `float` selects LEF/LEQF/ADDF + step `1.0`; otherwise int/byte
    /// opcodes (LE/LEQ/ADD + step `1`).
    Range { inclusive: bool, float: bool },
    /// User `IntoIterator`: `into_iter` then a counted builtin `IntoIter`
    /// (array / tuple / numeric range) or `Iterator::next` → `Option<Item>`.
    Custom {
        /// `None` for an `Iterator` that is not `IntoIterator`: the loop
        /// calls `next` on the iterable itself.
        into_iter_fqn: Option<String>,
        /// `None` when [`Self::Custom::counted`] desugars `IntoIter`.
        next_fqn: Option<String>,
        counted: Option<ForInCounted>,
    },
    /// A value of a type parameter bounded by `Iterator` (#2820): the loop
    /// calls the bound's `next` through its dictionary, as `it.next()` does
    /// (a [`BoundMethodCall`] at the iterable's span). HIR build lowers it
    /// to a `loop` over that call.
    Bound,
}

/// Counted `IntoIter` shapes for user `into_iter` (C2b).
/// Coro stays on `Iterator::next` or refuse — not this desugar.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ForInCounted {
    Array,
    Tuple {
        arity: usize,
    },
    Range {
        inclusive: bool,
        float: bool,
    },
}

/// Side-table entry for for-in codegen, keyed by the Loop node id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForInInfo {
    pub kind: ForInKind,
    /// Resolved item type used by representation-specialized `next` loops.
    pub item_ty: Ty,
}
use crate::typechecking::ty::{EnumVariantPayloadTy, STRING, Ty, TyVarId};
use crate::typechecking::virtual_modules::{BuiltinExport, VirtualModules};

/// Binding frame recorded for identifiers bound inside an isolated lambda env
/// (captures, parameters, body locals): always deeper than any static.
const LAMBDA_LOCAL_FRAME: usize = usize::MAX;

/// The active constraint standing for a context-free instance's own
/// dictionary (`__dict0`) while its methods are inferred: no trait has this
/// name, so no goal is ever served by it (#1471).
const OWN_DICT_PLACEHOLDER: &str = "$instance";

/// One candidate in a compile-time overload set (arity and/or parameter types).
///
/// Stored in [`Checker::overload_sets`] keyed by the function's simple
/// (or qualified) name.  Codegen uses the call site's selection
/// ([`Checker::selected_overload_at`]) to decide which ABI to emit.
#[derive(Clone, Debug)]
pub struct OverloadCandidate {
    /// Unique id within the overload family (registration order).
    pub id: u32,
    /// Number of fixed (non-rest) parameters.
    pub fixed_arity: usize,
    /// True when the last parameter is a rest pack (`T... name`).
    pub is_rest: bool,
    /// The function's HM scheme (monomorphic for non-generic functions,
    /// poly for generics).
    pub scheme: Scheme,
    /// Declaration-order parameter names (including the rest name when
    /// present).
    pub param_names: Vec<String>,
}

/// Result of selecting among same-name overload candidates.
#[derive(Clone, Copy, Debug)]
pub enum OverloadSelect<'a> {
    /// Exactly one candidate fits.
    Selected(&'a OverloadCandidate),
    /// No candidate accepts this arity / argument types.
    NoMatch,
    /// Two or more candidates still fit after filtering.
    Ambiguous,
}

/// A parametric type alias (`type Pair<T> = (T, T)`).
#[derive(Clone, Debug)]
struct GenericAliasDef {
    /// Parameter names in declaration order.
    params: Vec<String>,
    /// Fresh variables used while parsing the RHS (parallel to `params`).
    param_vars: Vec<TyVarId>,
    /// RHS type with `param_vars` free.
    body: Ty,
}

/// A generic generator, or a generic function with no declared result,
/// declared later in the same file. Its inferred slots (a generator's
/// yield, send and completion, a function's result) are private to each
/// use, not extra public type parameters.
#[derive(Clone)]
struct ForwardGenerator {
    slots: Vec<TyVarId>,
    uses: Vec<ForwardGeneratorUse>,
}

#[derive(Clone)]
struct ForwardGeneratorUse {
    args: Vec<TyVarId>,
    slots: Vec<TyVarId>,
    signature: Ty,
    /// The call, once one applies this use (#3637).
    at: Option<Range<usize>>,
}

/// The fields of each class.
type ClassFields = rustc_hash::FxHashMap<String, Vec<(Visibility, String, Ty)>>;

/// The typechecker. Owns the environment, the fresh-variable counter, the
/// running substitution, and the accumulated diagnostic messages.
#[derive(Clone)]
pub struct Checker {
    env: Env,
    counter: TyVarCounter,
    subst: Subst,
    messages: Vec<Message>,
    /// Spans of this module's E0200s for a type declaration that takes a
    /// reserved built-in name: the module then reports only those (#1701).
    rejected_builtin_type_decls: Vec<std::ops::Range<usize>>,
    /// Annotation names that resolved to no type when parsed, with their
    /// spans; reported as E0110 at the end of the module if still unknown
    /// (#1961).
    unknown_type_names: Vec<(String, std::ops::Range<usize>)>,
    /// Every type parameter name brought into scope while checking the
    /// module: a pre-pass parses `Tree<T>` before `T` is in scope.
    type_param_names_seen: rustc_hash::FxHashSet<String>,

    /// Type that the enclosing function expects to return, if any.
    /// `None` outside of a function body. Set when entering a function
    /// declaration.
    current_return_ty: Option<Ty>,

    /// Module path currently being typechecked. The entry file uses `""`.
    current_module: String,

    /// Compiler virtual modules (`prelude`, `ffi`, …).
    virtual_modules: VirtualModules,

    /// Short names currently in scope from the prelude and explicit
    /// `use` of virtual exports. Reset + re-injected each `check_program`.
    scope_bindings: HashMap<String, BuiltinExport>,
    /// Names of [`Self::scope_bindings`] a `use` bound (not the
    /// auto-prelude): an alias of the same export leaves them bound.
    used_bindings: HashSet<String>,

    /// `use m::x` whose `x` was no value of `m` when the `use` ran: the
    /// local, its FQN and the placeholder variable it is bound to. A value
    /// use of it is an error unless `m::x` turned out to be a value (#1338).
    unresolved_imports: HashMap<String, (String, TyVarId)>,
    /// Module path -> every name its top level declares (persists across
    /// files): a disk `use` of a name not in it is an error (#1851).
    module_item_names: HashMap<String, HashSet<String>>,
    /// Module path -> the locals its plain `use`s bind (local -> the module
    /// imported from): a `use` of one is an error naming the `pub use` that
    /// would re-export it (#2864).
    module_private_imports: HashMap<String, HashMap<String, String>>,
    /// Local name -> FQN of every `use` in the current file. A second `use`
    /// binding the same local to another item is an error (#1354).
    import_locals: HashMap<String, String>,
    /// Local name -> enum key of every `use` of another module's enum, bound
    /// before enums are registered so a payload type that names one resolves
    /// to it (#1947).
    imported_enum_keys: crate::typechecking::stamped::Stamped<HashMap<String, String>>,
    /// Local name -> class key of every `use` of another module's class,
    /// bound before enums are registered so a payload type that names one
    /// resolves to it, as a field type does (#2780).
    imported_class_keys: crate::typechecking::stamped::Stamped<HashMap<String, String>>,
    /// Every top-level class and enum name of the current file -> its number of type
    /// parameters, collected before any signature or enum payload is parsed:
    /// a forward reference to one is the module's own `m::Name` before the
    /// class itself is registered (#1980, #1983).
    module_class_names: HashMap<String, usize>,
    /// Every top-level trait of the current file with one type parameter
    /// of kind `Type`, collected with [`Self::module_class_names`]: an enum
    /// payload, parsed before traits are registered, names one as its
    /// bare-class existential (#2744).
    module_trait_names: rustc_hash::FxHashSet<String>,
    /// Local names bound by disk-module `use` (e.g. `io::sync::write_all`).
    /// Like virtual imports and module-visible named `fn`s, these are
    /// file-level globals — not lambda/defer captures — and must be rebound
    /// after `take_and_isolate`.
    disk_imports: HashSet<String>,

    /// Interned module / def identities. Persists across multi-file
    /// `check_program` so `use` binds the defining module's [`DefId`].
    def_interner: DefInterner,
    /// Schemes keyed by interned [`DefId`] (persist across files).
    schemes_by_def: HashMap<DefId, Scheme>,
    /// Current-file local name → [`DefId`] (reset each `check_program`).
    local_defs: HashMap<String, DefId>,
    /// Per-module snapshot of [`local_defs`] after resolve (persists across files).
    module_locals: HashMap<ModuleId, HashMap<String, DefId>>,
    /// Sidecar: pre-walk [`NodeId`] → interned def (reset each `check_program`).
    def_ids_by_node: HashMap<NodeId, DefId>,
    /// Names that appear as a function *value* in this module — not just
    /// as a direct `Call` target. Package-wide proof is the pipeline seed
    /// on [`crate::Compiler`]; this set is the per-file snapshot.
    pub(crate) fn_value_escaped: HashSet<String>,
    /// `arr[i]` nodes proven `0 <= i < arr.len()` with a stable length.
    pub(crate) in_bounds_index: HashSet<NodeId>,
    /// Expressions proven `>= 0` at the use site (Q4 skip Euclidean rem).
    pub(crate) nonneg_expr: HashSet<NodeId>,
    /// Free functions of the module being walked whose `ensures` bounds
    /// the result `>= 0` and holds at run time
    /// ([`crate::typechecking::index_facts`]).
    pub(crate) nonneg_result_fns: HashSet<String>,
    /// `(fn_name, param_name)` for helper pins (survives mono AST clones).
    pub(crate) pin_params: HashSet<(String, String)>,
    /// `for x in arr` loops whose synthetic index is in-bounds (length stable).
    pub(crate) for_in_pin: HashSet<NodeId>,
    /// For-in pin by source span (emit_idx / clone fallback).
    pub(crate) for_in_pin_spans: HashSet<(usize, usize)>,
    /// The AST walk's effect bits of every function checked so far (not
    /// reset per file), so its calls into an already-checked module resolve
    /// by [`DefId`] (`purity::record_length_stability`).
    pub(crate) program_fn_effects: HashMap<DefId, common::EffectFlags>,
    /// Fixed parameter count and rest flag of every function and method
    /// checked so far, by module-qualified name (`m::f`, `m::C::f`; the
    /// entry file's unqualified), so a call into an already-checked module
    /// knows when it under-applies.
    program_fn_params: HashMap<String, (usize, bool)>,
    /// Parameter names of every typed `T... xs` free function, by module
    /// path; kept across modules so importers pack their calls (#1990).
    program_typed_rest: HashMap<String, Vec<String>>,
    /// Impl method effects for every file checked so far, keyed
    /// `module::Owner::method` (methods have no [`DefId`] of their own).
    pub(crate) program_method_effects: HashMap<String, common::EffectFlags>,
    /// Functions that cannot change an array length, and whether allocation
    /// (which can run finalizers) is length-stable. Recomputed per file.
    pub(crate) length_stability: crate::effects::LengthStability,
    /// Whole-compile "some `fn drop()` may resize an array" from the pipeline
    /// (every file in the use graph). `None` = this file is the program.
    pub(crate) program_finalizers_resize: Option<bool>,
    /// Some module of the program registers a signal handler
    /// ([`crate::typechecking::control_flow::registers_signal_handlers`]):
    /// E0123 is not reported, since a stop runs those defers.
    pub(crate) program_signal_handlers: bool,
    /// What each function of the file being checked ensures about its
    /// `int` result ([`crate::typechecking::covered_checks::result_bounds`]).
    pub(crate) result_bounds: HashMap<String, Vec<crate::typechecking::covered_checks::Bound>>,
    /// [`ModuleId`] for [`Self::current_module`].
    current_module_id: ModuleId,

    /// Host grants applied at typecheck (deny-all until `set_host_grants`).
    host_grants: crate::HostGrants,
    /// The blocks `#[memory(Arena)] region { … }` became in a counting
    /// program, by module and the block's start: HIR build makes each a
    /// region (`docs/internals/memory-strategy.md`, step 4c).
    pub(crate) arena_regions: HashSet<(String, usize)>,
    /// Extra compile-time `dload` stems from Pipeline host/test grants.
    dload_host_stems: Vec<String>,
    /// Coil names whose FFI symbol is process-exec (`system`, `execve`, …).
    ffi_exec_names: HashSet<String>,

    /// Type of the surrounding `match`'s LHS, if any. Used by
    /// [`Expression::Default`] arms.
    current_match_lhs: Option<Ty>,

    /// Class declarations: name → list of (visibility, field name, type).
    classes: crate::typechecking::stamped::Stamped<ClassFields>,
    /// What `hir::classify` found out of the types in the tables.
    checked: std::cell::RefCell<crate::hir::classify::Checked>,
    /// Compile-time type ids for class instances (`InitTyped`). Never 0.
    class_type_ids: rustc_hash::FxHashMap<String, u32>,
    next_class_type_id: u32,
    /// Slotted record shapes (fields sorted by name, with their word
    /// kinds): their `InitTyped` type id, from the class ids' counter.
    record_type_ids: rustc_hash::FxHashMap<(Vec<String>, Vec<u8>), u32>,
    /// Classes that declared inherent `fn drop(self)`.
    classes_with_drop: rustc_hash::FxHashSet<String>,
    /// Subset of [`Self::classes_with_drop`] whose owner is an enum.
    enums_with_drop: rustc_hash::FxHashSet<String>,

    /// Method declarations: owner class → method name →
    /// (visibility, scheme). Methods are stored here so they can be
    /// resolved by member-access expressions in a future phase; for
    /// now we only register them.
    methods:
        rustc_hash::FxHashMap<String, rustc_hash::FxHashMap<String, (Visibility, Scheme)>>,

    /// Inherent `static fn` methods: owner → set of method names.
    /// Used to type `Class::method(...)` Construct sites and to reject
    /// `obj.static_method()` instance calls.
    static_methods: rustc_hash::FxHashMap<String, rustc_hash::FxHashSet<String>>,

    /// Pre-walk IDs consumed in lockstep by [`infer`](Self::infer).
    ids: IdTable,

    next_id_idx: usize,
    /// Inside an `ensures` clause, where `old(e)` reads `e` at entry.
    in_ensures: bool,

    /// Native call-stack depth of [`infer`](Self::infer)'s recursion, guarded
    /// against a fixed limit so a pathologically nested expression gets a
    /// clean diagnostic instead of a stack overflow.
    infer_depth: u32,
    /// Set when [`infer`](Self::infer) passed its depth limit: how many
    /// messages there were with its diagnostic. Every later `infer` returns
    /// at once, and `check_program` drops what the rest of the walk said.
    too_deep: Option<usize>,

    /// Span-indexed inferred types for codegen ([`lookup_at`](Self::lookup_at)).
    cache: rustc_hash::FxHashMap<NodeId, Ty>,

    /// Source-span fallback for codegen when pre-walk IDs are misaligned.
    codegen_types_by_span: HashMap<(usize, usize), Ty>,
    /// Identifier site span → env frame its binding was found in
    /// ([`LAMBDA_LOCAL_FRAME`] inside an isolated lambda env). A site bound
    /// deeper than a same-named static's declaration frame is a local that
    /// shadows the static.
    ident_binding_frames: HashMap<(usize, usize), usize>,
    /// Static FQN → env frame its `static let` / startup `const` was bound in.
    static_decl_frames: HashMap<String, usize>,
    /// Span → NodeId so post-infer coercions can retarget `cache` (B2 sidecar).
    node_ids_by_span: HashMap<(usize, usize), NodeId>,
    /// Span of a generic function's name passed to a `forall` parameter →
    /// that parameter's type at the call (#2621).
    rank_n_args: HashMap<(usize, usize), Ty>,
    /// Bounds of `forall` arguments on open variables, checked at the end
    /// of their call (#2639).
    rank_n_deferred: Vec<(Constraint, Range<usize>)>,

    /// Variable types for codegen when infer cache is misaligned in function bodies.
    codegen_var_types: rustc_hash::FxHashMap<String, Ty>,

    /// Let/const binding spans whose bound type had open type-parameter
    /// arguments (or was `forall`) at the binding site. Keyed by the
    /// `Variable`/`Constant` span — not the binder name — so an inner
    /// `{ let f = capture_show(0); }` cannot poison an outer `f`.
    /// Codegen seeds `polyfn_vars` from this when emitting the matching let.
    polyfn_binding_spans: rustc_hash::FxHashSet<(usize, usize)>,

    /// Per-scope save of prior [`codegen_var_types`] entries for names
    /// overwritten in that scope. On pop, shadowed names are restored so
    /// Access after a block sees the outer type again. Newly introduced
    /// names stay in the flat map (codegen runs after check_program).
    codegen_var_types_scopes: Vec<rustc_hash::FxHashMap<String, Option<Ty>>>,

    /// Names bound as parameters (or `self`) in the current function.
    /// Block overlays restore these on pop even when no outer *block*
    /// introduced them — without treating flat-map leftovers from other
    /// functions as restore-worthy (PolyFn `let f = id`).
    fn_codegen_baselines: Vec<rustc_hash::FxHashSet<String>>,

    /// Declaration-order parameter names for each function, keyed by the
    /// same name used at call resolution (simple name for free functions,
    /// `Owner::method` for inherent methods). Used to reorder named
    /// call-site arguments (Phase P2).
    fn_param_names: rustc_hash::FxHashMap<String, Vec<String>>,
    /// Forward-declared module `fn` schemes for calls from earlier `impl`
    /// bodies (COI-109). Kept out of `env` so stubbing cannot perturb
    /// unrelated programs' codegen.
    forward_free_fn_schemes: rustc_hash::FxHashMap<String, Scheme>,
    // The first quantified variable uniquely identifies a provisional scheme.
    forward_generators: HashMap<TyVarId, ForwardGenerator>,
    /// Calls that pass a monomorphic forward stub more arguments than its
    /// parameters (#3607), by the stub's result variable: the call's
    /// range. Allowed when the body's result is a function, E0119 once
    /// the body shows it is not.
    forward_over_applications: Vec<(TyVarId, Range<usize>)>,
    /// The first call of each forward stub whose result variable all its
    /// calls share, by that variable: where a mismatch with the result the
    /// body infers is reported (#3637).
    forward_call_sites: HashMap<TyVarId, Range<usize>>,
    /// Schemes of a later module's methods and instance methods this
    /// checker took with that module's types ([`Checker::adopt_later_types`],
    /// #3207): the last place [`Checker::lookup_fn_scheme`] looks.
    adopted_fn_schemes: rustc_hash::FxHashMap<String, Scheme>,
    /// Env index of the frame `check_program` pushed for this module. The
    /// frames between the natives (0) and it are earlier modules' leftovers.
    module_frame: usize,

    /// Whether the last parameter of `fn_name` is a rest pack (`T... name`).
    /// When true, call sites pack trailing args into a single `Vec<T>` (P4).
    fn_has_rest: rustc_hash::FxHashMap<String, bool>,

    /// When the last parameter is bare `... name`, trailing args pack into a
    /// heterogeneous tuple instead of `[T]`.
    fn_tuple_rest: rustc_hash::FxHashMap<String, bool>,

    /// Variadic `... xs` templates and their per-pack instances (#1281).
    variadic: checker::variadic::VariadicState,
    /// Templates and copies other modules can call (#1386); kept across modules.
    variadic_exports: checker::variadic::VariadicExports,

    /// Shared tuple-pack type for the current function's bare `...args` param
    /// and any `fn(...args) -> R` parameter types in its signature.
    current_tuple_pack: Option<Ty>,


    /// Tuple bases expanded by [`flatten_spread_call_args`] (by span).
    spread_expanded_bases: rustc_hash::FxHashSet<(usize, usize)>,

    /// Whether the call being flattened takes a `T... xs` rest, which a
    /// trailing `...vec` fills whole.
    vec_rest_spread: bool,

    /// `Vec`s spread whole into a rest parameter (by span).
    vec_rest_spreads: rustc_hash::FxHashSet<(usize, usize)>,

    /// All overload candidates for each function name.
    ///
    /// Populated at the end of each `infer_function` call.  When a name has
    /// exactly one candidate this is functionally equivalent to the legacy
    /// `fn_param_names` / `fn_has_rest` path; when there are multiple
    /// candidates, call-site resolution uses [`Checker::select_overload_for_args`].
    overload_sets: rustc_hash::FxHashMap<String, Vec<OverloadCandidate>>,

    /// Call-site overload selections: `(fixed_arity, is_rest,
    /// candidate_id)`. Populated during inference; consumed by codegen for
    /// the mangled table key.
    selected_overloads: SideTable<(usize, bool, u32)>,

    /// Declaration span → `(candidate_id, fixed_arity, is_rest)` for
    /// overloaded functions so codegen can mangle each body uniquely.
    pub overload_decl_by_span: rustc_hash::FxHashMap<(usize, usize), (u32, usize, bool)>,

    /// Concrete trait dictionaries selected at each generic call site.
    call_site_dicts: SideTable<Vec<InstanceDef>>,

    /// Open dictionaries forwarded from the enclosing generic function.
    call_site_forward_dicts: SideTable<Vec<usize>>,

    /// Per forwarded dictionary, the class the callee asks for: a
    /// superclass of the enclosing body's bound when only that bound
    /// covers it, which the call projects out of the bound's dictionary
    /// (#2962).
    call_site_forward_classes: SideTable<Vec<String>>,

    /// A trait method body's dictionaries by its FQN, in frame order
    /// (`__dict0..`): the instance's (or the trait's, for a default
    /// body), the context, then the method's own bounds. What
    /// `dict_index_for` numbers a forwarded goal by (#2594).
    trait_body_dicts: HashMap<String, Vec<crate::typechecking::ty::Constraint>>,

    /// The active constraints when the last `infer_function` left its body.
    last_body_dicts: Vec<crate::typechecking::ty::Constraint>,

    /// Calls resolved through an active trait constraint.
    bound_method_calls: SideTable<BoundMethodCall>,

    /// Operators resolved through an active trait constraint.
    bound_operator_calls: SideTable<BoundOperatorCall>,

    /// Aggregate (tuple/array) element-wise / broadcast arithmetic.
    aggregate_arith: SideTable<crate::typechecking::aggregate_arith::AggregateArithInfo>,

    /// Named linear-algebra helpers (`dot` / `matmul` / `cross`).
    linear_algebra: SideTable<crate::typechecking::aggregate_arith::LinearAlgebraInfo>,

    /// `%v` arguments resolved through an active `Show` constraint.
    bound_display_calls: SideTable<BoundDisplayCall>,

    /// Expressions whose result must be packed as `(boxed_value, dict)`.
    existential_packs: SideTable<ExistentialPack>,

    /// Calls dispatched through an existential argument/receiver dictionary.
    existential_method_calls: SideTable<ExistentialMethodCall>,

    /// `for x in` lowering info (Iterator protocol).
    for_in_infos: SideTable<ForInInfo>,

    /// Typeclass method signatures, keyed by `(class, method)`.
    typeclass_method_schemes: HashMap<(String, String), Scheme>,
    /// Per trait method, bit `i`: parameter `i` is declared `readonly`
    /// (`fn area(readonly A self)`), so no impl may mutate it (#1558).
    trait_readonly_params: HashMap<(String, String), u64>,

    /// Expected type pushed by annotated `let` / `const` initializers so
    /// ground trait calls like `x.into()` can pin the conversion target
    /// before constraint discharge (`let y: T = x.into();`).
    current_expected: Option<Ty>,
    /// The expected type the node now inside `infer` was entered with; its
    /// operands see `current_expected` cleared (see `forwards_expected`).
    expected_here: Option<Ty>,

    /// `type Name = T` aliases (substituted at typecheck time).
    ///
    /// Mirrors lexical scopes: lookup walks from the innermost frame
    /// outward, and duplicate declarations are rejected only within
    /// the current frame.
    type_aliases: Vec<HashMap<String, Ty>>,

    /// `type Name<T, …> = RHS` generic aliases.
    ///
    /// Stored as parameter names (declaration order), the fresh
    /// `TyVarId`s used while parsing the RHS, and the RHS template.
    /// `parse_type_app` substitutes concrete args for those vars.
    generic_aliases: HashMap<String, GenericAliasDef>,

    /// Module-level aliases of non-entry modules under `module::Name`, so a
    /// qualified `module::Name` annotation resolves in any later module.
    /// Kept across `check_program` (unlike `type_aliases`).
    qualified_type_aliases: HashMap<String, Ty>,
    /// Generic counterpart of [`Self::qualified_type_aliases`].
    qualified_generic_aliases: HashMap<String, GenericAliasDef>,

    /// Foldable values for `const` bindings (loop-condition const eval).
    const_fold_env: HashMap<String, crate::typechecking::const_eval::ConstVal>,

    /// Global static slots (`static let`, a module `const` set at startup, class `static` fields).
    /// Key = FQN (`module::name` or `Class::field`). Persists across modules.
    static_slots: HashMap<String, (u32, bool)>,
    static_slot_types: HashMap<String, Ty>,
    /// Compiler-allocated statics (FFI library / fn-id handles): their
    /// declared type does not describe the word, so their kind stays unknown.
    synthetic_statics: rustc_hash::FxHashSet<String>,
    next_static_slot: u32,
    /// The tail slot of each `static let` of a closed two-word type, which
    /// holds its second word ([`Checker::finalize_static_tails`]).
    static_tails: HashMap<String, u32>,

    /// `const` class fields: class name → field names (immutable for everyone).
    const_class_fields: HashMap<String, HashSet<String>>,

    /// `readonly class` keys: every instance is immutable after `new`, its
    /// fields read `readonly` and `readonly C` is `C` (#1558).
    readonly_classes: HashSet<String>,
    /// A readonly class's invariants as any module checks them, by class
    /// key ([`crate::typechecking::class_facts`]).
    class_facts: HashMap<String, crate::typechecking::class_facts::ClassFacts>,

    /// `shared class` keys: identity types copy-on-write never copies
    /// (resources, channels, `Ref<T>`).
    shared_classes: HashSet<String>,
    /// `view class` keys: classes whose `mut` fields hold borrows.
    view_classes: HashSet<String>,
    /// Each view class's `mut` (borrow) field names.
    borrow_fields: HashMap<String, HashSet<String>>,

    /// Owner class while typechecking an `impl` block (`self` exception for readonly).
    impl_owner: Option<String>,

    // Enum registry: Vec preserves source-declaration order for tags;
    // BTreeMap indexes variant name → tag.
    enums: crate::typechecking::stamped::Stamped<BTreeMap<String, Vec<String>>>,
    enum_tags: BTreeMap<String, BTreeMap<String, u32>>,
    /// The module-qualified keys of [`Self::enum_tags`] by their last
    /// `::` segment (`m::E` under `E`), kept in step by
    /// [`Checker::insert_enum_tags`] and [`Checker::remove_enum_tags`].
    enum_tag_leaves: HashMap<String, BTreeSet<String>>,
    enum_payloads: crate::typechecking::stamped::Stamped<BTreeMap<String, Vec<EnumVariantPayloadTy>>>,
    enum_arities: BTreeMap<String, Vec<usize>>,
    /// Present only for scalar-backed enums (unboxed Int/Float/String/Bool).
    enum_scalar: crate::typechecking::stamped::Stamped<BTreeMap<String, Vec<crate::typechecking::ty::ScalarBacking>>>,

    /// Bare `Some`/`Ok`/`Red` (Call or Identifier) resolved to `Enum::Case`.
    bare_constructs_by_span: HashMap<(usize, usize), (String, String)>,
    /// `Trait::method(args)`, resolved as `x.method(rest)` is but limited
    /// to `Trait`: span → the callee name lowering gives it.
    qualified_trait_calls_by_span: HashMap<(usize, usize), String>,
    /// `m::F(args)` / `C::f(args)` calling the function value of a
    /// `const` or `static` (#1705): span → the callee's type.
    qualified_value_calls_by_span: HashMap<(usize, usize), Ty>,
    /// `o.f(args)` calling the function instance field `f` holds, with no
    /// method `f` on the receiver (#2752): span → the field's type.
    field_value_calls_by_span: HashMap<(usize, usize), Ty>,
    /// A bare `C::f` naming static method `f` (#2746): its function
    /// value, as a free function's name is. Span → the method's key.
    static_method_values_by_span: HashMap<(usize, usize), String>,

    /// Bare constructor patterns (`Some(v)`, `None`, `Red`) resolved to their
    /// enum's registry key, by pattern span (#1352).
    bare_patterns_by_span: HashMap<(usize, usize), String>,
    /// Pattern names that name an integer `const` (#3503), by span: the
    /// arm matches the const's value.
    const_patterns_by_span: HashMap<(usize, usize), i64>,

    /// The stub the impl pre-pass registered for each `impl Trait for ..`,
    /// by module, trait and the impl's span (in source order where a macro
    /// gives several one span): the instance
    /// [`Checker::infer_typeclass_impl`] claims for that impl (#2480).
    impl_stubs: HashMap<(String, String, usize, usize), Vec<usize>>,

    /// Bare unit case patterns (`None`, `Red`) of each checked module, by
    /// span: the one record of which bare pattern names are cases rather
    /// than bindings, for passes that walk the AST after the checker (#1394).
    bare_cases_by_module: HashMap<ModuleId, crate::typechecking::bare_cases::BareCases>,

    /// Match exhaustiveness checks deferred until substitution is closed.
    pending_exhaustive: Vec<PendingExhaustive>,

    /// Arithmetic operands whose type was still open at the operator, with
    /// the operator and its span: the enclosing function rejects any that
    /// its body never resolves (#1845).
    open_operands: Vec<(Ty, &'static str, Range<usize>)>,

    /// Empty `[]` call arguments, typed by the parameter they meet rather
    /// than an expected type: the enclosing function rejects any that do
    /// not resolve to a `Vec<T>` or `[T; 0]` (#1876).
    open_empty_arrays: Vec<(Ty, Range<usize>)>,

    /// `%v` arguments whose type still had variables at the call
    /// (`format("%v", Vec::new())`): the enclosing function rejects any it
    /// never pins down, at the argument, since the value's `Show`
    /// dictionary cannot be built for an unknown type (#3592).
    open_shown: Vec<(Ty, Range<usize>)>,

    /// `class Pool<T: Send>`: each class's `Send` / `Sync` bounds, by
    /// parameter index, required of the type arguments at every `new`
    /// ([`send_sync`](checker::send_sync)).
    class_marker_bounds: HashMap<String, Vec<(usize, checker::send_sync::ThreadProp)>>,

    /// The bounds on a class's type parameters (`class Sorted<T: Ord>`),
    /// by class FQN, each argument schemaized to its parameter name
    /// (`Ord<T>`): checked at every `new` and shared by the class's
    /// inherent impls (#2085).
    class_param_bounds: HashMap<String, Vec<Constraint>>,

    /// Call-site goals whose arguments were all still open at the call
    /// (`Ord<a>` for `let h: Heap<int> = Heap::new()`), with the call's
    /// node and span: the enclosing body retries them once its later
    /// statements have had the chance to pin the variables (#2085).
    deferred_goals: Vec<(Option<NodeId>, Vec<Constraint>, Range<usize>)>,

    /// Set while the deferred goals are retried: one still open then
    /// resolves or reports as it would have at the call.
    retrying_deferred_goals: bool,

    /// Set by `infer_call_arg` for an empty `[]` argument, taken by
    /// `infer_array_literal`.
    defer_empty_array: bool,

    /// Array literals whose elements are different types, waiting for the
    /// element type to resolve: a trait object packs each element (#1853),
    /// anything else is the element mismatch.
    mixed_literals: Vec<MixedLiteral>,
    /// Function bodies being checked: a mixed literal outside one (a type
    /// alias's right-hand side) is reported where it stands.
    fn_body_depth: usize,
    /// Inside an annotated `static let`'s initializer: an open goal there
    /// waits for the annotation, as one in a body waits for a later
    /// statement (#3168).
    static_init_defers: bool,

    /// Operands that must have a property (`gc::weak`'s argument is
    /// weakable, a value handed to another thread is `Send`), declared
    /// `Send` / `Sync` bounds, and generic instantiations, checked once
    /// substitution is closed: directly, or through the type parameters the
    /// requirement moves to (#1670, `docs/internals/send-sync.md`).
    param_reqs: checker::requirements::ParamRequirements,

    /// The goals a structural instance with open items met (`Show<Option<T>>`
    /// under `T: Show`, #2554), at the goal's types: a per-type clone of
    /// the body asks for each at its types, whose ground structural
    /// instance codegen has registered first
    /// ([`Checker::ensure_clone_structural_goals`]).
    open_structural_goals: Vec<Constraint>,

    /// Nesting depth inside `gen fn` bodies (for `yield` validation).
    async_depth: usize,

    /// Yield value type for the enclosing `gen fn`, if any.
    current_yield_ty: Option<Ty>,

    /// True while inferring a `gen fn`'s own body (not a lambda or test
    /// case nested in it): a bare `return;` there finishes the coroutine
    /// whatever it yields (#2088).
    coro_body: bool,

    /// Send/resume-in value type for the enclosing `gen fn`, if any.
    current_send_ty: Option<Ty>,

    /// True when the enclosing `gen fn` uses `let x = yield …`.
    yield_receives_used: bool,

    /// C-layout struct declarations for FFI (`extern struct`).
    c_structs: Vec<CStructDef>,
    /// Top-level `extern struct`s registered before the main walk, which
    /// then skips them.
    pre_registered_c_structs: Vec<String>,
    /// The keys of the `extern struct`s this module's check declared (a
    /// second one of a key is an error; one from an earlier check of the
    /// module is redeclared in place).
    c_structs_this_module: HashSet<String>,
    /// `use m::{S}` of another module's `extern struct`: local name to key.
    imported_c_structs: HashMap<String, String>,

    /// Functions declared in `extern` blocks: a `Vec<T>` param there
    /// also takes a fixed `[T; N]`, passed as the same pointer.
    extern_fns: HashSet<String>,

    /// Extern functions declared with bare `...` (C varargs).
    extern_variadic: HashSet<String>,

    /// Fixed-prefix arity for [`Self::extern_variadic`] entries.
    extern_variadic_nfixed: HashMap<String, usize>,

    /// `ConstBytes` parameters of `extern` functions, as `(fixed arity,
    /// variadic, index)` per name: typed `readonly Vec<byte>`, they also
    /// take a `string`, lent in place as `invoke` lends it (#1665).
    extern_const_bytes: HashMap<String, Vec<(usize, bool, usize)>>,
    /// Per extern fn: the indices of its `mut S` parameters (#3272), whose
    /// arguments are written `mut place`.
    extern_mut_params: HashMap<String, Vec<usize>>,
    /// Every module's `extern` functions with a `mut S` parameter, by
    /// qualified name, for the modules that `use` them.
    extern_mut_params_by_key: HashMap<String, Vec<usize>>,
    /// `use m::{f}` of another module's `extern` function with a `mut S`
    /// parameter: local name to those parameters.
    imported_extern_mut_params: HashMap<String, Vec<usize>>,
    /// The `extern fn(...)` C function pointer types (#3272), by the name
    /// their `Ty::Con` carries (their signature as written).
    extern_fn_types: HashMap<String, ExternFnSig>,
    /// The callback (`fn(...) -> T`) parameters of `extern` functions, by
    /// index per name: each takes a named top-level function, whose entry
    /// C calls.
    extern_callbacks: HashMap<String, Vec<usize>>,
    /// [`Self::extern_callbacks`] by the FQN of each extern (`m::apply_cb`),
    /// kept across files: a module that imports one checks its callback
    /// arguments too (#3171).
    module_extern_callbacks: HashMap<String, Vec<usize>>,

    /// Per-call-site FFI type tags for variadic FFI invokes (keyed by call span).
    /// Used by codegen because runtime `Value`s are untagged.
    variadic_call_arg_tags: HashMap<(usize, usize), Vec<(u32, u32)>>,

    /// Enclosing function is in Result mode: bare `return` wraps `Ok`,
    /// `raise` produces `Err`. Holds `(Ok_ty, Err_ty)`.
    fn_result_mode: Option<(Ty, Ty)>,
    /// Inside a `test("…") { … }` body (not a nested function or lambda):
    /// `?` there may unwrap any showable error or an `Option` (#628).
    in_test_case: bool,
    /// Expression statements whose value was still an open type when they
    /// were checked, with the function a plain call names and whether each
    /// is in a test body: a call to a
    /// function declared later learns it returns a `Result` only once that
    /// function's body is checked (#2111). Read at the end of the module.
    open_unused_results: Vec<(Ty, Option<String>, Range<usize>, bool)>,
    /// Module-level `const`s of other modules, by `module::NAME` (#1207).
    module_consts: HashMap<String, Ty>,
    /// Local names this module's `use`s import that name a macro of the
    /// providing module: no value binding is made up for them (#1203).
    macro_imports: HashSet<String>,
    /// Built-in module -> the program's own file of that name, which no
    /// `use` reaches (#3691).
    hidden_modules: HashMap<String, std::path::PathBuf>,
    /// Test-body `?` sites that fail the case themselves, by operand span.
    test_try_sites: HashMap<(usize, usize), TestTry>,
    /// `?` sites whose error converts to the function's error type through
    /// an `Into` impl, by `?` span: the impl's `into` FQN and its target.
    try_into_sites: HashMap<(usize, usize), TryInto>,

    /// Enclosing function is in Option mode: `?` propagates `None`.
    fn_option_mode: Option<Ty>,

    /// Functions whose success returns must be Ok-wrapped at codegen.
    result_mode_fns: HashSet<String>,
    /// Result-mode functions whose Ok payload is itself a `Result` (nested).
    /// Explicit `return Result::Ok(…)` is still Ok-wrapped for these.
    result_mode_ok_is_result: HashSet<String>,
    /// Spans of result-mode `return` values that already have the whole
    /// `Result` type (`return r;` with `r: Result<T, E>`): returned as is,
    /// not Ok-wrapped (#786).
    whole_result_returns: HashSet<(usize, usize)>,

    /// Literal descriptions from top-level `test("…") { … }` declarations
    /// (source order). Used by codegen / the test harness.
    test_case_names: Vec<String>,
    /// Span of a user-written `fn main` when present (conflict with test cases).
    main_decl_span: Option<Range<usize>>,

    /// Type parameters currently in scope (name → fresh TyVarId).
    /// Pushed when entering a generic function, popped on exit.
    type_params_in_scope: Vec<HashMap<String, TyVarId>>,
    /// Active trait constraints on in-scope type params.
    /// `(TyVarId, class_name)` — checked when applying arithmetic ops.
    active_constraints: Vec<Constraint>,
    /// Bindings from abstract constraint parameters (`c: * -> Constraint`)
    /// to the concrete class selected by method use inside the current scope.
    abstract_constraint_bindings: Vec<HashMap<String, String>>,
    /// Kind of each type variable currently in play.
    var_kinds: HashMap<TyVarId, Kind>,
    /// Generics registry: typeclasses, instances, generic type ctors.
    generics: crate::typechecking::generics::Generics,
    /// Generic function names registered during typechecking.
    pub generic_fns: HashSet<String>,
    /// Number of *user-defined* trait dict slots expected by each
    /// generic function.  Built-in classes (Num, Ord, Eq, Show) are
    /// handled via Dyn* opcodes and do NOT count toward this arity.
    ///
    /// Persists across `check_program` calls (same lifetime as
    /// `generics.generic_fns`) so codegen can query it after the
    /// typechecking pass.
    pub fn_dict_arity: HashMap<String, usize>,

    /// Typeclass currently being defined (Phase 6 — bare/`Class::` assoc resolution).
    current_typeclass: Option<String>,

    /// Bare name of the trait instance method whose body is being inferred.
    /// Its recursion binding is not a free fn: a bare `third(4, w)` in
    /// `Pass for Box<T>`'s `third` is the trait's method, so E0153.
    current_instance_method: Option<String>,

    /// Set to `true` only when `infer_function` is called for a genuine
    /// top-level user function (not a trait prototype, typeclass impl method,
    /// or class impl method). Checked inside `infer_function` to decide
    /// whether the candidate should be added to `overload_sets`.
    registering_overloadable_fn: bool,

    /// When inside a lambda body: names that exist in the outer env but were
    /// not listed in `use (…)`. Looking them up yields a capture diagnostic
    /// instead of a generic "Cannot find value".
    lambda_uncaptured_outer: Option<rustc_hash::FxHashSet<String>>,

    /// When inside a lambda body: module `static let`s rebound as bare
    /// names (#1177). A read of one is the static, not a capture.
    lambda_rebound_statics: rustc_hash::FxHashSet<String>,

    /// Call sites that under-applied a fixed-arity (or rest) function and
    /// produced a residual `Fun` / partial. Value is the bitmask of filled
    /// fixed-parameter slots (bit i ⇒ param i bound). Used by codegen for
    /// `MakeFn` partials (positional and named holes).
    pub partial_fills_by_span: rustc_hash::FxHashMap<(usize, usize), u32>,

    /// Calls and constructors with named arguments, by span: where each
    /// argument goes. The one place named arguments are matched to
    /// parameters or fields; later stages read this instead.
    named_arg_slots_by_span: rustc_hash::FxHashMap<(usize, usize), NamedArgSlots>,

    /// The `Vec<T>` a call packs its rest arguments into (`T... xs`), by
    /// the call's span (#2537): an empty pack has no item to type it, and
    /// its element is the callee's `T` as the call bound it.
    rest_pack_tys_by_span: rustc_hash::FxHashMap<(usize, usize), Ty>,

    /// Per-slot types for [`partial_fills_by_span`] entries (slot index, ty).
    /// Needed when named holes are non-prefix (`add(b: 2)`) so typing does
    /// not feed args into `apply_function` in the wrong order.
    partial_filled_tys_by_span: rustc_hash::FxHashMap<(usize, usize), Vec<(usize, Ty)>>,

    /// Projections encountered while building a scheme. Each is quantified
    /// alongside the method/function binders and later pinned from the selected
    /// instance.
    current_assoc_projections: Option<Vec<AssocProjection>>,

    /// Open associated-type projections `(owner_var, assoc_name, args) →
    /// (assoc_var, arg_tys)` (Phase 6 + GATs). Used for `T::Elem` /
    /// `T::Ref<A>` when `T: Collect` is active; pinned when a ground instance
    /// is discharged.
    open_assoc_projections: OpenAssocProjections,
}

type OpenAssocProjections = HashMap<(TyVarId, String, Vec<String>), (TyVarId, Vec<Ty>)>;

/// An `extern fn(...)` type's C signature (#3272): what a call through a
/// value of it passes, and the coil function type it is called as.
#[derive(Clone, Debug)]
pub struct ExternFnSig {
    /// Each parameter's encoded FFI tag.
    pub params: Vec<u32>,
    /// The result's encoded FFI tag (`VOID` for none).
    pub ret: u32,
    /// The coil function type a call checks against.
    pub fn_ty: Ty,
}

/// C-layout struct registered via `extern struct Name { ... }`.
#[derive(Clone, Debug)]
pub struct CStructDef {
    /// The C name (`Vec2`), as `--emit` headers declare it.
    pub name: String,
    /// The module-qualified name (`geom::Vec2`; bare in the entry file):
    /// another module names the struct through it (`use geom::{Vec2}`).
    pub key: String,
    pub fields: Vec<(String, u32)>,
    /// The `ptr<T>` fields' types by field name: C sees a plain pointer
    /// ([`common::tag::PTR`]), the record field the typed one.
    pub typed_pointers: Vec<(String, crate::typechecking::ty::Ty)>,
}

/// An array literal of differently typed elements, checked once its
/// element type is known (#1853).
#[derive(Debug, Clone)]
struct MixedLiteral {
    /// The literal's element type: an open variable at the literal.
    element: Ty,
    /// Each element's type, node and span, as its pack is recorded.
    items: Vec<(Ty, Option<NodeId>, (usize, usize))>,
    /// The first mismatch, reported if no trait object takes them all.
    mismatch: String,
    range: Range<usize>,
}

/// One pending exhaustiveness check, recorded at the match site and
/// run in [`Checker::run_pending_exhaustiveness`].
///
/// `scrutinee_ty` is captured at the time the match is processed;
/// the post-pass resolves it under the final substitution.
#[derive(Debug, Clone)]
struct PendingExhaustive {
    /// Resolved scrutinee type at the time of the match. The
    /// post-pass re-applies the current substitution so any
    /// variables bound since the match site are visible.
    scrutinee_ty: Ty,
    /// The arms, in order. Each entry says which tag (if any) this
    /// arm covers, the arm's source range, and whether the arm is
    /// a wildcard / binding (which covers all remaining cases).
    arms: Vec<ArmCoverage>,
    /// Source range of the `match` keyword — used for the
    /// non-exhaustive diagnostic.
    match_range: Range<usize>,
}

/// Per-arm coverage info, captured at the match site.
#[derive(Debug, Clone)]
struct ArmCoverage {
    /// The arm pattern's shape (nested payloads included).
    tree: CoverageTree,
    /// True if the arm was `default` or a binding (`name`).
    /// Such arms cover all remaining cases (Rust-style).
    is_catchall: bool,
    /// True for `_` and `default` (not identifier bindings).
    is_keyword_catchall: bool,
    /// The arm's source range — used for the "unreachable arm"
    /// diagnostic.
    range: Range<usize>,
}

impl Default for Checker {
    fn default() -> Self {
        Self::new()
    }
}

mod checker;
pub use checker::InstanceTail;
#[allow(unused_imports)]
pub use checker::send_sync::{NotThreadSafe, NotThreadSafeWhy, ThreadProp};
mod coverage;
mod side_table;
mod sidecar;
use side_table::SideTable;
use coverage::CoverageTree;
pub use sidecar::{SelectedOverload, TypedSidecar};

/// How the checker matched a call's arguments (spreads flattened) to the
/// callee's parameters, or a `new C(..)`'s to the class fields, when some
/// are named: `slots[i]` is the parameter (field) index argument `i` fills,
/// or `params` when it goes into the rest pack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NamedArgSlots {
    pub slots: Vec<usize>,
    /// Fixed parameters (or fields) of the callee.
    pub params: usize,
    /// The callee ends in a rest parameter.
    pub rest: bool,
}

/// Human-readable name of a payload shape, used in
/// typecheck-error messages.
fn payload_kind_name(payload: &EnumVariantPayloadTy) -> &'static str {
    match payload {
        EnumVariantPayloadTy::Unit => "unit",
        EnumVariantPayloadTy::Tuple(_) => "tuple",
        EnumVariantPayloadTy::Record(_) => "record",
    }
}

/// Help hint for missing field diagnostics on record-shaped enums.
fn build_record_field_hint(
    enum_name: &str,
    variants: &[(String, EnumVariantPayloadTy)],
) -> Option<String> {
    let mut lines: Vec<String> = Vec::new();
    for (variant_name, payload) in variants {
        if let EnumVariantPayloadTy::Record(fields) = payload {
            if fields.is_empty() {
                lines.push(format!(
                    "  - `{}::{}` has no fields",
                    enum_name, variant_name
                ));
            } else {
                let names = fields
                    .iter()
                    .map(|(n, _)| format!("`{}`", n))
                    .collect::<Vec<_>>()
                    .join(", ");
                lines.push(format!(
                    "  - `{}::{}` exposes: {}",
                    enum_name, variant_name, names
                ));
            }
        }
    }
    if lines.is_empty() {
        Some(format!(
            "`{}` has no record-shaped variants; only record-shaped variants expose fields",
            enum_name
        ))
    } else {
        Some(format!(
            "the available record fields on `{}` are:\n{}",
            enum_name,
            lines.join("\n")
        ))
    }
}

/// Map a format specifier character to the type it expects.
fn format_specifier_type(spec: char) -> &'static str {
    match spec {
        'i' | 'b' | 'x' | 'u' | 'p' => "int",
        'f' => "float",
        's' => "string",
        'z' => "bool",
        'v' => "a type with a `Show` instance",
        _ => "an unknown type",
    }
}

fn is_string_ty(ty: &Ty) -> bool {
    matches!(ty, Ty::Con(name) if name == STRING)
}

/// True if `ty` (already resolved under the substitution) is the
/// type expected by a concrete `spec`. Open `Ty::Var` is rejected by
/// [`Checker::check_format_arg`] before this is consulted.
fn type_matches_specifier(ty: &Ty, spec: char) -> bool {
    match spec {
        'i' | 'b' | 'x' | 'u' | 'p' => {
            matches!(ty, Ty::Con(n) if n == "int" || n == crate::typechecking::ty::BYTE)
        }
        'f' => matches!(ty, Ty::Con(n) if crate::typechecking::ty::is_float_name(n)),
        's' => matches!(ty, Ty::Con(n) if n == "string"),
        'z' => matches!(ty, Ty::Con(n) if n == "bool"),
        'v' => true, // Show check happens in `check_format_arg`
        // Unknown specifier (including `%d`, which the runtime does not
        // implement) — can't be matched; the caller will still
        // record a diagnostic, but we don't want to say it matches
        // every type.
        _ => false,
    }
}

/// True when `node` is a `yield` expression (possibly wrapped in `Expr`).
fn is_yield_expression(node: &Output) -> bool {
    match node.1.as_ref() {
        Expression::Yield(_) => true,
        Expression::Expr(e) | Expression::Group(e) => is_yield_expression(e),
        _ => false,
    }
}

/// Peel `Expr` / `Group` / `Statement` / `ExprStatement` wrappers so
/// fragment initializers can match the expression underneath.
fn unwrap_expr_wrappers<'a>(node: &'a Output<'a>) -> &'a Output<'a> {
    match node.1.as_ref() {
        Expression::Expr(e)
        | Expression::Group(e)
        | Expression::Statement(e)
        | Expression::ExprStatement(e) => unwrap_expr_wrappers(e),
        _ => node,
    }
}

fn identifier_name<'a>(node: &'a Output<'a>) -> Option<&'a str> {
    match unwrap_expr_wrappers(node).1.as_ref() {
        Expression::Identifier(name) => Some(*name),
        _ => None,
    }
}

/// True for nodes that look like declarations / no-ops rather than
/// initializers. Used by [`Checker::infer_fragment`] to decide whether
/// to consume the next sibling as a `let` initializer.
fn is_declaration_like(node: &Output) -> bool {
    let node = unwrap_expr_wrappers(node);
    matches!(
        node.1.as_ref(),
        Expression::Variable(..)
            | Expression::Constant(..)
            | Expression::Assignment(..)
            | Expression::TypeAlias { .. }
            | Expression::Use { .. }
            | Expression::Noop(..)
    )
}

use std::{borrow::Borrow, fmt::Display};

use chumsky::span::SimpleSpan;
pub type Output<'parser> = (SimpleSpan, Box<Expression<'parser>>);

/// Kind of a type parameter.
///
/// - [`Kind::Type`] (`*`) — ordinary type parameter (`T`, `A`)
/// - [`Kind::Constraint`] — typeclass predicates
/// - [`Kind::Arrow`] — type constructor arrows such as `* -> * -> *`
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub enum Kind {
    /// `*` — a proper type.
    #[default]
    Type,
    /// `Constraint` — a typeclass predicate.
    Constraint,
    /// `domain -> codomain` — a type constructor kind.
    Arrow(Box<Kind>, Box<Kind>),
}

impl std::fmt::Display for Kind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Kind::Type => write!(f, "*"),
            Kind::Constraint => write!(f, "Constraint"),
            Kind::Arrow(domain, codomain) => {
                match domain.as_ref() {
                    Kind::Arrow(_, _) => write!(f, "({})", domain)?,
                    Kind::Type | Kind::Constraint => write!(f, "{}", domain)?,
                }
                write!(f, " -> {}", codomain)
            }
        }
    }
}

/// A generic type parameter with optional bounds and/or an explicit kind.
///
/// `T` → `TypeParam { name: "T", bounds: [], kind: Type }`
/// `T: Num + Eq` → `TypeParam { name: "T", bounds: ["Num", "Eq"], kind: Type }`
/// `F: * -> *` → `TypeParam { name: "F", bounds: [], kind: Arrow(Type, Type) }`
///
/// After `:`, a parameter takes class bounds (`Num + Eq`), a kind annotation
/// (`* -> *`), or a kind annotation followed by class bounds
/// (`F: * -> *, Container`).
#[derive(Clone, PartialEq, Debug)]
pub struct TypeParam<'expr> {
    pub name: &'expr str,
    /// Bound class names, e.g. `["Num", "Eq"]` for `T: Num + Eq`.
    pub bounds: Vec<&'expr str>,
    /// Explicit kind; defaults to [`Kind::Type`].
    pub kind: Kind,
}

/// Effect names a `uses {…}` clause accepts.
pub const EFFECT_NAMES: &[&str] = &["read", "write", "net", "env", "exec", "ffi", "thread", "suspend", "mutate"];

/// A function's declared effects: `pure fn f()` or `fn f() uses {read, write}`.
#[derive(Clone, PartialEq, Debug)]
pub struct EffectDecl<'expr> {
    /// Spelled `pure fn` (no `uses` clause).
    pub pure: bool,
    /// Names in `uses {…}`, each one of [`EFFECT_NAMES`].
    pub uses: Vec<&'expr str>,
    /// The `pure` keyword or the `uses {…}` clause.
    pub span: SimpleSpan,
}

impl Display for EffectDecl<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.pure {
            write!(f, "pure")
        } else {
            write!(f, "uses {{{}}}", self.uses.join(", "))
        }
    }
}

/// Which contract clause: checked on entry or on every return.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ContractKind {
    Requires,
    Ensures,
    /// On a loop: holds before every test of the loop's condition. On a
    /// class: holds after construction and after every `pub` method.
    Invariant,
    /// On a `while` loop: a non-negative `int` that every iteration lowers.
    Decreases,
}

impl ContractKind {
    pub fn keyword(self) -> &'static str {
        match self {
            Self::Requires => "requires",
            Self::Ensures => "ensures",
            Self::Invariant => "invariant",
            Self::Decreases => "decreases",
        }
    }
}

/// `requires expr` / `ensures expr`, with an optional `, "message"`.
/// `requires`, `ensures` and `result` (inside `ensures`) are contextual.
#[derive(Clone, PartialEq, Debug)]
pub struct Contract<'expr> {
    pub kind: ContractKind,
    pub expr: Output<'expr>,
    /// The clause's expression as written: the failure message without one.
    pub text: &'expr str,
    /// The optional string after the expression, without quotes.
    pub message: Option<&'expr str>,
    /// The whole clause, keyword included.
    pub span: SimpleSpan,
}

impl Display for Contract<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.kind.keyword(), self.expr.1)?;
        if let Some(m) = self.message {
            write!(f, ", \"{m}\"")?;
        }
        Ok(())
    }
}

/// A `where` clause constraint: `Convert<A, B>` or unary `Num<T>`.
#[derive(Clone, PartialEq, Debug)]
pub struct WhereConstraint<'expr> {
    pub class: &'expr str,
    pub args: Vec<Output<'expr>>,
}

impl<'a> Display for WhereConstraint<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.class)?;
        if !self.args.is_empty() {
            write!(f, "<")?;
            for (i, arg) in self.args.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{}", arg.1)?;
            }
            write!(f, ">")?;
        }
        Ok(())
    }
}

/// Compound assignment operator (`+=`, `-=`, …).
/// How a function type is written ([`Expression::TypeFn`]). Both spell the
/// same type; the formatter and tools print it back the way it was written.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FnTypeSpelling {
    /// `A -> B`.
    Arrow,
    /// `fn(T x) -> R`.
    Fn,
    /// `extern fn(T x) -> R`: a C function pointer, not a coil function
    /// value. A `void` one is written with no `->` (its `ret` is `()`).
    Extern,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AssignOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
    Shl,
    Shr,
    BitAnd,
    BitOr,
    BitXor,
}

/// Prefix/postfix increment or decrement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum AdjustOp {
    Inc,
    Dec,
}

#[derive(Clone, PartialEq, Debug, Copy, Default)]
pub enum Visibility {
    #[default]
    Private,
    Public,
}

/// Class field modifier: instance (default), `const`, or `static`.
#[derive(Clone, PartialEq, Eq, Debug, Copy, Default)]
pub enum FieldModifier {
    #[default]
    Instance,
    Const,
    Static,
}

/// The attribute an `extern fn` (a function the host calls through the C
/// ABI) carries. `#[extern]` is not valid source: only `extern fn` makes it.
pub const EXPORT_ATTR: &str = "extern";

/// One `#[name]` / `#[name(args)]` attribute on a declaration.
#[derive(Clone, PartialEq, Debug)]
pub struct Attribute<'expr> {
    pub name: &'expr str,
    pub args: AttrArgs<'expr>,
}

impl Attribute<'_> {
    pub fn is_doc_hidden(&self) -> bool {
        self.name == "doc" && matches!(&self.args, AttrArgs::Idents(ids) if ids.as_slice() == ["hidden"])
    }
}

/// Argument shapes for attributes.
#[derive(Clone, PartialEq, Debug)]
pub enum AttrArgs<'expr> {
    /// `#[test]` — no parentheses.
    Empty,
    /// `#[derive(Show, Eq)]` — comma-separated identifiers.
    Idents(Vec<&'expr str>),
    /// A leading identifier followed by named literal options.
    Named(&'expr str, Vec<(&'expr str, AttrLit<'expr>)>),
    /// `#[ffi(lib = "c", name = "sym")]` — key/value pairs. In a mix with
    /// positional literals (`#[retry(3, times = 2)]`), each positional one
    /// has an empty key, in the order written.
    KeyValues(Vec<(&'expr str, AttrLit<'expr>)>),
    /// `#[log("msg")]` / `#[retry(3, times = 2)]` — positional literals.
    Positional(Vec<AttrLit<'expr>>),
    /// `#[test("description")]` — single string literal.
    String(&'expr str),
}

/// Literal values in attribute key/value pairs.
#[derive(Clone, PartialEq, Debug)]
pub enum AttrLit<'expr> {
    String(&'expr str),
    Int(i64),
    Float(f64),
    Bool(bool),
}

/// Syntactic category a `quote` template parses as.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QuoteKind {
    /// `quote items { … }` — top-level declarations.
    Items,
    /// `quote expr { … }` — one expression.
    Expr,
    /// `quote stmts { … }` — statements inside a block.
    Stmts,
    /// `quote type { … }` — one type annotation.
    Type,
}

impl QuoteKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Items => "items",
            Self::Expr => "expr",
            Self::Stmts => "stmts",
            Self::Type => "type",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "items" => Some(Self::Items),
            "expr" => Some(Self::Expr),
            "stmts" => Some(Self::Stmts),
            "type" => Some(Self::Type),
            _ => None,
        }
    }
}

/// One piece of a `quote` template.
#[derive(Clone, PartialEq, Debug)]
pub enum QuotePart<'expr> {
    /// Template text, copied verbatim.
    Lit(&'expr str),
    /// `${expr}` — splice one fragment.
    Splice(Output<'expr>),
    /// `$(expr) sep *` — splice every fragment of a list, `sep` between them.
    Repeat { list: Output<'expr>, sep: &'expr str },
}

/// A `use`'s module path, name and alias as written ([`Expression::Use`]'s `written`).
pub type UseSpelling = (Vec<String>, String, Option<String>);

#[derive(PartialEq, Debug)]
pub enum Expression<'expr> {
    Noop(Output<'expr>),
    Integer(i64),
    Float(f64),
    String(&'expr str),
    Bool(bool),
    Module(String, Output<'expr>),

    /// Function parameter `T name`, homogeneous rest `T... name`, or tuple
    /// rest `... name` (`ty` is `None` for bare tuple rest).
    Argument {
        /// Leading `///` documentation lines for this parameter.
        docs: Vec<&'expr str>,
        ty: Option<Output<'expr>>,
        name: &'expr str,
        is_rest: bool,
    },

    /// Call-site spread: `f(...expr)`.
    Spread(Output<'expr>),

    /// Function type in annotations, either spelling (`spelling` keeps
    /// which, for the formatter): `A -> B`, where `params` is the one
    /// parameter type, or `fn(T x, ...args) -> R`, where `params` is a
    /// `Fragment` of `Argument`s whose names are documentation only.
    TypeFn {
        params: Output<'expr>,
        ret: Output<'expr>,
        spelling: FnTypeSpelling,
    },

    /// User-defined attribute declaration.
    AttrDecl {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        args: Output<'expr>,
        returns: Option<Output<'expr>>,
        where_constraints: Vec<WhereConstraint<'expr>>,
        body: Output<'expr>,
    },
    /// Derive macro: `derive Name(TypeDecl t) -> Items attrs(h, …) { body }`.
    ///
    /// Runs at compile time on a `#[derive(Name)]` declaration; `helpers`
    /// are the field / variant attributes it owns (`#[h(...)]`).
    DeriveDecl {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        name: &'expr str,
        args: Output<'expr>,
        returns: Option<Output<'expr>>,
        helpers: Vec<&'expr str>,
        body: Output<'expr>,
    },
    /// Function-style macro: `macro name(Expr a, Vec<Expr> rest) -> Code { body }`.
    ///
    /// Runs at compile time on each `name!(…)`; its arguments arrive as
    /// `Expr` (source text + coarse kind).
    FnMacroDecl {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        name: &'expr str,
        args: Output<'expr>,
        returns: Option<Output<'expr>>,
        body: Output<'expr>,
    },
    /// Function-style macro use `name!(args)`, replaced by the macro's output
    /// before typechecking. Each argument parses as an ordinary expression.
    MacroCall {
        name: &'expr str,
        args: Vec<Output<'expr>>,
    },
    /// `quote items|expr|stmts|type { template }` — coil source as a value.
    Quote {
        kind: QuoteKind,
        parts: Vec<QuotePart<'expr>>,
    },
    Identifier(&'expr str),
    Type(&'expr str),
    /// Generic type application in annotations: `Option<int>`, `Result<int, string>`.
    TypeApp {
        name: &'expr str,
        args: Vec<Output<'expr>>,
    },
    /// Associated-type projection in annotations: `Collect::Elem`, `C::Elem`.
    TypeProjection {
        owner: &'expr str,
        name: &'expr str,
        args: Vec<Output<'expr>>,
    },
    Return(Output<'expr>),
    ImplicitReturn(Output<'expr>),
    /// `raise expr` — early-return `Err(expr)` from a Result-mode function.
    Raise(Output<'expr>),
    /// `panic expr` — abort the program with a string message.
    Panic(Output<'expr>),
    Yield(Output<'expr>),
    YieldFrom(Output<'expr>),
    Resume(Output<'expr>, Option<Output<'expr>>),
    /// Postfix `expr?` — propagate `Err`/`None` from Result/Option.
    Try(Output<'expr>),
    /// `lhs ?? rhs` — coalesce: Some/Ok unwrap, None/Err → rhs.
    Coalesce(Output<'expr>, Output<'expr>),
    /// `expr as Ty` — primitive cast (`int` / `float` / `byte` / `bool`).
    Cast(Output<'expr>, Output<'expr>),
    /// `typeof expr` — compile-time fully-qualified type name as `string`.
    TypeOf(Output<'expr>),
    /// `comptime expr` — evaluated while compiling; the program sees the
    /// value (a hidden module `const` after expansion).
    Comptime(Output<'expr>),
    /// `expr?.field` — optional field access on `Option`.
    OptionalAccess(Output<'expr>, &'expr str),
    Negate(Output<'expr>),
    Not(Output<'expr>),
    LogicalNot(Output<'expr>),
    Positive(Output<'expr>),
    Default(&'expr str),
    /// `target += rhs` and related compound assignments.
    CompoundAssign(Output<'expr>, AssignOp, Output<'expr>),
    /// Prefix/postfix `++` / `--`.
    Adjust {
        op: AdjustOp,
        prefix: bool,
        target: Output<'expr>,
    },
    Add(Output<'expr>, Output<'expr>),
    Sub(Output<'expr>, Output<'expr>),
    Mul(Output<'expr>, Output<'expr>),
    Div(Output<'expr>, Output<'expr>),
    Mod(Output<'expr>, Output<'expr>),
    Pow(Output<'expr>, Output<'expr>),
    Shl(Output<'expr>, Output<'expr>),
    Shr(Output<'expr>, Output<'expr>),
    Xor(Output<'expr>, Output<'expr>),
    And(Output<'expr>, Output<'expr>),
    BitAnd(Output<'expr>, Output<'expr>),
    Or(Output<'expr>, Output<'expr>),
    BitOr(Output<'expr>, Output<'expr>),
    Eq(Output<'expr>, Output<'expr>),
    Neq(Output<'expr>, Output<'expr>),
    Leq(Output<'expr>, Output<'expr>),
    Geq(Output<'expr>, Output<'expr>),
    Le(Output<'expr>, Output<'expr>),
    Gt(Output<'expr>, Output<'expr>),

    /// Lazy `int`/`byte` range: `start..end` (half-open) or `start..=end` (closed).
    Range {
        start: Output<'expr>,
        end: Output<'expr>,
        inclusive: bool,
    },

    Array(Vec<Output<'expr>>),
    Expr(Output<'expr>),
    Group(Output<'expr>),
    ExprStatement(Output<'expr>),
    Statement(Output<'expr>),
    Fragment(Vec<Output<'expr>>),
    Block(Vec<Output<'expr>>),
    Program(Vec<Output<'expr>>),
    /// `defer { … }` or `defer use (a, b) { … }` — runs on enclosing function exit.
    ///
    /// - `captures` — variable names from the optional `use (a, b)` list (same
    ///   explicit-capture rules as [`Self::Lambda`]): each is copied when the
    ///   `defer` statement runs.
    /// - `borrows` — the captures written `use (mut x)`: borrowed, so the
    ///   deferred block sees their value when it runs (a subset of `captures`).
    /// - `body` — the deferred block.
    Defer {
        captures: Vec<&'expr str>,
        borrows: Vec<&'expr str>,
        body: Output<'expr>,
    },

    /// `#[memory(Strategy)] region { … }`: a block whose allocations a
    /// strategy of its own makes (`docs/internals/memory-strategy.md`).
    /// Without an attribute it uses the program's strategy and is a scope.
    ///
    /// Also a plain block with attributes, `#[allow(E0141)] { … }`
    /// (`bare`): the block it holds, and nothing about memory.
    Region {
        attrs: Vec<Attribute<'expr>>,
        body: Output<'expr>,
        /// Written without the word `region`.
        bare: bool,
    },

    Assignment(Output<'expr>, Output<'expr>),

    /// Tuple literal or FFI arg-type / arg-value bundle.
    Tuple(Vec<Output<'expr>>),

    /// Anonymous record literal `{ name: expr, ... }`.
    Dict(Vec<RecordFieldValue<'expr>>),

    /// Element access `target[index]`; `index = None` means append LHS (`arr[] = v`).
    Index(Output<'expr>, Option<Output<'expr>>),

    /// `readonly expr` — sealed against external mutation.
    Readonly(Output<'expr>),

    /// `ClassName::member` — static field or method reference.
    QualifiedAccess {
        owner: &'expr str,
        member: &'expr str,
    },

    /// Top-level `static let` / `static const` singleton binding.
    StaticDecl {
        /// `///` lines above the declaration (#1843).
        docs: Vec<&'expr str>,
        attrs: Vec<Attribute<'expr>>,
        is_const: bool,
        name: &'expr str,
        ty: Option<Output<'expr>>,
        init: Output<'expr>,
        /// A module `const` whose initializer does not fold, made a slot
        /// set once at startup (`const_fold::lift_startup_consts`, #1558);
        /// `false` when written `static`.
        lifted: bool,
    },

    /// Coroutine completion check: `done(handle)`.
    Done(Output<'expr>),

    /// `use path::name as alias;`, or `pub use …;` (`public`), which
    /// re-exports the imported name from this module.
    Use {
        path: Vec<String>,
        name: String,
        alias: Option<String>,
        public: bool,
        /// The `path`, `name` and `alias` as written, when the pipeline
        /// resolved this `use` of a re-exported name to the item it names
        /// (`path` and `name` then name the defining module). `None` as
        /// parsed.
        written: Option<Box<UseSpelling>>,
    },

    /// `extern "libname" { fn name(args) -> ret; ... }`.
    ExternBlock {
        library: String,
        declarations: Vec<ExternFunction<'expr>>,
    },

    Function {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        attrs: Vec<Attribute<'expr>>,
        name: &'expr str,
        is_coro: bool,
        /// `static fn` inside an `impl` block.
        is_static: bool,
        type_params: Vec<TypeParam<'expr>>,
        args: Output<'expr>,
        returns: Option<Output<'expr>>,
        /// Constraints from a trailing `where` clause (after returns).
        where_constraints: Vec<WhereConstraint<'expr>>,
        /// `pure fn` or a `uses {…}` clause (after `where`).
        effects: Option<EffectDecl<'expr>>,
        /// `requires` / `ensures` clauses (after `uses`), in source order.
        contracts: Vec<Contract<'expr>>,
        /// `None` = signature-only (`fn f(...) -> T;`); `Some` = block body.
        body: Option<Output<'expr>>,
    },

    Branch(Option<Output<'expr>>, Output<'expr>),

    If(Vec<Output<'expr>>),

    Call {
        name: Output<'expr>,
        args: Option<Vec<Output<'expr>>>,
    },

    /// Named call-site argument: `name: value` (Phase P2).
    ///
    /// Only valid inside [`Call`] argument lists (and other `params()`
    /// sites that reuse the same parser). Display renders as `name: value`.
    NamedArg(&'expr str, Output<'expr>),

    Break,
    Continue,

    Loop {
        identifier: Option<Output<'expr>>,
        /// Irrefutable `for` pattern when the binding is not a bare ident
        /// (`for (k, v) in d`). `None` for `for x in` and for `while`.
        pattern: Option<LetPattern<'expr>>,
        iterable: Output<'expr>,
        body: Output<'expr>,
        /// `invariant` / `decreases` clauses between the header and body.
        contracts: Vec<Contract<'expr>>,
    },

    /// `if let P = e { then } [else …]`. `else_arm` is always present
    /// (`default => {}` when the source has no `else`) so NodeId lockstep holds.
    IfLet {
        scrutinee: Output<'expr>,
        then_arm: MatchArm<'expr>,
        else_arm: MatchArm<'expr>,
    },

    /// `while let P = e { body }`. `on_miss` is `default => break`.
    WhileLet {
        scrutinee: Output<'expr>,
        then_arm: MatchArm<'expr>,
        on_miss: MatchArm<'expr>,
    },

    Variable(&'expr str, Option<Output<'expr>>),
    /// `const name[: T]`; the value is the next item of the enclosing
    /// `Fragment`. The last fields hold the `///` lines and attributes.
    Constant(Output<'expr>, Option<Output<'expr>>, Vec<&'expr str>, Vec<Attribute<'expr>>),

    /// `let (a, b) = expr;` / `let { x, y } = expr;` — irrefutable
    /// destructuring (Phase P1). Distinct from match [`Pattern`] so
    /// enum constructors stay match-only.
    LetDestructure {
        pattern: LetPattern<'expr>,
        rhs: Output<'expr>,
    },

    Class {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        attrs: Vec<Attribute<'expr>>,
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        fields: Vec<Output<'expr>>,
        /// `invariant` clauses between the header and the fields.
        invariants: Vec<Contract<'expr>>,
        /// `readonly class`: every instance is immutable after `new`.
        readonly: bool,
    },
    Implementation {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        /// Unused trait slot (`""` for inherent impls).
        what: &'expr str,
        owner: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        methods: Vec<Output<'expr>>,
    },
    Field {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        /// `#[helper(...)]` attributes owned by a derive macro.
        attrs: Vec<Attribute<'expr>>,
        visibility: Visibility,
        modifier: FieldModifier,
        name: Output<'expr>,
        ty: Output<'expr>,
        /// Required initializer for `static` fields.
        init: Option<Output<'expr>>,
    },
    /// Method in an `impl` / trait body. Docs live on the inner [`Function`].
    Method(Visibility, Output<'expr>),
    Member(Output<'expr>),
    Access(Output<'expr>, &'expr str),

    Instantiate(Output<'expr>, Option<Vec<Output<'expr>>>),

    /// `type Name = T;` — type alias declaration.
    TypeAlias {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        ty: Box<Output<'expr>>,
    },

    /// Top-level `test("description") { … }` case for `coil test`.
    ///
    /// The name expression should be a string literal; the body is a block
    /// typechecked in Result mode (`Result<(), string>`).
    TestCase {
        name: Output<'expr>,
        body: Output<'expr>,
    },

    /// `comptime { … }`. At the top level, a block run while compiling
    /// whose returned `Code` replaces it (comptime step 9), expanded with
    /// the macros before typechecking. In an expression, a block whose
    /// returned value is computed like `comptime e` (it becomes a hidden
    /// function and const, `comptime_expr::hoist`). The tree walkers leave
    /// the body alone: it is not code of the enclosing function.
    ComptimeBlock(Output<'expr>),

    /// `comptime if COND { … } else if … else { … }`: the branches are
    /// `Branch`es as in `If`, each body a `Block` of items (declarations at
    /// the top level, statements in a body). The target gate
    /// (`compiler::target_gate`) evaluates the conditions right after
    /// parsing and splices the taken branch's items into the enclosing
    /// list; the others are parsed and formatted but never typechecked.
    ComptimeIf(Vec<Output<'expr>>),


    /// Top-level `enum` declaration.
    EnumDecl {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        attrs: Vec<Attribute<'expr>>,
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        variants: Vec<Output<'expr>>,
    },

    /// `extern struct Name { field: type, ... };` — C-layout FFI struct.
    ExternStruct(ExternStructDecl<'expr>),

    /// One variant inside an `enum` body.
    EnumVariant {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        /// `#[helper(...)]` attributes owned by a derive macro.
        attrs: Vec<Attribute<'expr>>,
        name: &'expr str,
        payload: EnumVariantPayload<'expr>,
        /// Optional `= lit` scalar discriminant (`Ok = 200`).
        discriminant: Option<Output<'expr>>,
    },
    /// Qualified constructor application `EnumName::Variant(...)`.
    Construct {
        enum_name: &'expr str,
        variant_name: &'expr str,
        fields: EnumConstructPayload<'expr>,
    },
    /// Pattern match expression.
    Match {
        scrutinee: Output<'expr>,
        arms: Vec<MatchArm<'expr>>,
    },

    /// `forall T. T` / `forall T: Num + Eq, U. (T, U)` in type annotations.
    Forall {
        params: Vec<TypeParam<'expr>>,
        ty: Box<Output<'expr>>,
    },

    /// `trait Name<T> { type Elem; fn ...; fn ... { default } }`
    TypeClass {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        /// Body items: `AssocTypeDecl`, and `Function` nodes (empty `Block` = sig-only).
        methods: Vec<Output<'expr>>,
    },

    /// `impl Num for int { … }` / `impl Show for Point { … }` — trait instance.
    ///
    /// For the `impl Trait<A, B> for T` form, `args` is `[T, A, B]` (Self first).
    TypeClassImpl {
        /// Leading `///` doc lines (without the `///` prefix).
        docs: Vec<&'expr str>,
        class: &'expr str,
        /// Type annotations for the class type arguments, e.g. `[int]`.
        args: Vec<Output<'expr>>,
        /// The instance's own type parameters when the head is generic with
        /// bounds (`impl Show for Box<T: Show>`); `args[0]` is then
        /// `Box<T>`. Empty for concrete and unbounded heads.
        type_params: Vec<TypeParam<'expr>>,
        /// Body items: `AssocTypeDef` and method `Function`/`Method` nodes.
        methods: Vec<Output<'expr>>,
    },

    /// Associated type declaration inside a trait: `type Elem;` or `type Ref<T>;`.
    AssocTypeDecl {
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
    },

    /// Associated type definition inside an impl: `type Elem = int;` or `type Ref<T> = T;`.
    AssocTypeDef {
        name: &'expr str,
        type_params: Vec<TypeParam<'expr>>,
        ty: Box<Output<'expr>>,
    },

    /// Anonymous function: `fn (T x) use (y) => expr` or `fn (T x) { block }`.
    ///
    /// - `args` — a `Fragment` of `Argument` nodes (same layout as `Function`).
    /// - `captures` — variable names from the optional `use (a, b)` capture list.
    /// - `body` — the function body: either a short expression (after `=>`) or
    ///   a `Block`.
    Lambda {
        args: Output<'expr>,
        captures: Vec<&'expr str>,
        /// The captures written `use (mut x)`: borrowed, not copied
        /// (a subset of `captures`).
        borrows: Vec<&'expr str>,
        body: Output<'expr>,
    },
}

/// A derived `Clone` recurses once per level of the tree on the thread's
/// stack, so cloning a chain of thousands of operators (a call argument
/// the checker copies) would overflow it: each level goes through
/// [`common::deep_stack`] instead.
impl Clone for Expression<'_> {
    // Every field clones the same way, `Copy` ones too, as a derive does.
    #[allow(clippy::clone_on_copy)]
    fn clone(&self) -> Self {
        use Expression as E;
        common::deep_stack(|| match self {
            E::Noop(a0) => E::Noop(Clone::clone(a0)),
            E::Integer(a0) => E::Integer(Clone::clone(a0)),
            E::Float(a0) => E::Float(Clone::clone(a0)),
            E::String(a0) => E::String(Clone::clone(a0)),
            E::Bool(a0) => E::Bool(Clone::clone(a0)),
            E::Module(a0, a1) => E::Module(Clone::clone(a0), Clone::clone(a1)),
            E::Argument { docs, ty, name, is_rest } => E::Argument {
                docs: Clone::clone(docs),
                ty: Clone::clone(ty),
                name: Clone::clone(name),
                is_rest: Clone::clone(is_rest),
            },
            E::Spread(a0) => E::Spread(Clone::clone(a0)),
            E::TypeFn { params, ret, spelling } => E::TypeFn {
                params: Clone::clone(params),
                ret: Clone::clone(ret),
                spelling: Clone::clone(spelling),
            },
            E::AttrDecl { docs, name, type_params, args, returns, where_constraints, body } => E::AttrDecl {
                docs: Clone::clone(docs),
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                args: Clone::clone(args),
                returns: Clone::clone(returns),
                where_constraints: Clone::clone(where_constraints),
                body: Clone::clone(body),
            },
            E::DeriveDecl { docs, name, args, returns, helpers, body } => E::DeriveDecl {
                docs: Clone::clone(docs),
                name: Clone::clone(name),
                args: Clone::clone(args),
                returns: Clone::clone(returns),
                helpers: Clone::clone(helpers),
                body: Clone::clone(body),
            },
            E::FnMacroDecl { docs, name, args, returns, body } => E::FnMacroDecl {
                docs: Clone::clone(docs),
                name: Clone::clone(name),
                args: Clone::clone(args),
                returns: Clone::clone(returns),
                body: Clone::clone(body),
            },
            E::MacroCall { name, args } => E::MacroCall { name: Clone::clone(name), args: Clone::clone(args) },
            E::Quote { kind, parts } => E::Quote { kind: Clone::clone(kind), parts: Clone::clone(parts) },
            E::Identifier(a0) => E::Identifier(Clone::clone(a0)),
            E::Type(a0) => E::Type(Clone::clone(a0)),
            E::TypeApp { name, args } => E::TypeApp { name: Clone::clone(name), args: Clone::clone(args) },
            E::TypeProjection { owner, name, args } => E::TypeProjection {
                owner: Clone::clone(owner),
                name: Clone::clone(name),
                args: Clone::clone(args),
            },
            E::Return(a0) => E::Return(Clone::clone(a0)),
            E::ImplicitReturn(a0) => E::ImplicitReturn(Clone::clone(a0)),
            E::Raise(a0) => E::Raise(Clone::clone(a0)),
            E::Panic(a0) => E::Panic(Clone::clone(a0)),
            E::Yield(a0) => E::Yield(Clone::clone(a0)),
            E::YieldFrom(a0) => E::YieldFrom(Clone::clone(a0)),
            E::Resume(a0, a1) => E::Resume(Clone::clone(a0), Clone::clone(a1)),
            E::Try(a0) => E::Try(Clone::clone(a0)),
            E::Coalesce(a0, a1) => E::Coalesce(Clone::clone(a0), Clone::clone(a1)),
            E::Cast(a0, a1) => E::Cast(Clone::clone(a0), Clone::clone(a1)),
            E::TypeOf(a0) => E::TypeOf(Clone::clone(a0)),
            E::Comptime(a0) => E::Comptime(Clone::clone(a0)),
            E::OptionalAccess(a0, a1) => E::OptionalAccess(Clone::clone(a0), Clone::clone(a1)),
            E::Negate(a0) => E::Negate(Clone::clone(a0)),
            E::Not(a0) => E::Not(Clone::clone(a0)),
            E::LogicalNot(a0) => E::LogicalNot(Clone::clone(a0)),
            E::Positive(a0) => E::Positive(Clone::clone(a0)),
            E::Default(a0) => E::Default(Clone::clone(a0)),
            E::CompoundAssign(a0, a1, a2) => E::CompoundAssign(Clone::clone(a0), Clone::clone(a1), Clone::clone(a2)),
            E::Adjust { op, prefix, target } => E::Adjust {
                op: Clone::clone(op),
                prefix: Clone::clone(prefix),
                target: Clone::clone(target),
            },
            E::Add(a0, a1) => E::Add(Clone::clone(a0), Clone::clone(a1)),
            E::Sub(a0, a1) => E::Sub(Clone::clone(a0), Clone::clone(a1)),
            E::Mul(a0, a1) => E::Mul(Clone::clone(a0), Clone::clone(a1)),
            E::Div(a0, a1) => E::Div(Clone::clone(a0), Clone::clone(a1)),
            E::Mod(a0, a1) => E::Mod(Clone::clone(a0), Clone::clone(a1)),
            E::Pow(a0, a1) => E::Pow(Clone::clone(a0), Clone::clone(a1)),
            E::Shl(a0, a1) => E::Shl(Clone::clone(a0), Clone::clone(a1)),
            E::Shr(a0, a1) => E::Shr(Clone::clone(a0), Clone::clone(a1)),
            E::Xor(a0, a1) => E::Xor(Clone::clone(a0), Clone::clone(a1)),
            E::And(a0, a1) => E::And(Clone::clone(a0), Clone::clone(a1)),
            E::BitAnd(a0, a1) => E::BitAnd(Clone::clone(a0), Clone::clone(a1)),
            E::Or(a0, a1) => E::Or(Clone::clone(a0), Clone::clone(a1)),
            E::BitOr(a0, a1) => E::BitOr(Clone::clone(a0), Clone::clone(a1)),
            E::Eq(a0, a1) => E::Eq(Clone::clone(a0), Clone::clone(a1)),
            E::Neq(a0, a1) => E::Neq(Clone::clone(a0), Clone::clone(a1)),
            E::Leq(a0, a1) => E::Leq(Clone::clone(a0), Clone::clone(a1)),
            E::Geq(a0, a1) => E::Geq(Clone::clone(a0), Clone::clone(a1)),
            E::Le(a0, a1) => E::Le(Clone::clone(a0), Clone::clone(a1)),
            E::Gt(a0, a1) => E::Gt(Clone::clone(a0), Clone::clone(a1)),
            E::Range { start, end, inclusive } => E::Range {
                start: Clone::clone(start),
                end: Clone::clone(end),
                inclusive: Clone::clone(inclusive),
            },
            E::Array(a0) => E::Array(Clone::clone(a0)),
            E::Expr(a0) => E::Expr(Clone::clone(a0)),
            E::Group(a0) => E::Group(Clone::clone(a0)),
            E::ExprStatement(a0) => E::ExprStatement(Clone::clone(a0)),
            E::Statement(a0) => E::Statement(Clone::clone(a0)),
            E::Fragment(a0) => E::Fragment(Clone::clone(a0)),
            E::Block(a0) => E::Block(Clone::clone(a0)),
            E::Program(a0) => E::Program(Clone::clone(a0)),
            E::Defer { captures, borrows, body } => E::Defer {
                captures: Clone::clone(captures),
                borrows: Clone::clone(borrows),
                body: Clone::clone(body),
            },
            E::Region { attrs, body, bare } => E::Region { attrs: Clone::clone(attrs), body: Clone::clone(body), bare: *bare },
            E::Assignment(a0, a1) => E::Assignment(Clone::clone(a0), Clone::clone(a1)),
            E::Tuple(a0) => E::Tuple(Clone::clone(a0)),
            E::Dict(a0) => E::Dict(Clone::clone(a0)),
            E::Index(a0, a1) => E::Index(Clone::clone(a0), Clone::clone(a1)),
            E::Readonly(a0) => E::Readonly(Clone::clone(a0)),
            E::QualifiedAccess { owner, member } => E::QualifiedAccess {
                owner: Clone::clone(owner),
                member: Clone::clone(member),
            },
            E::StaticDecl { docs, attrs, is_const, name, ty, init, lifted } => E::StaticDecl {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                is_const: Clone::clone(is_const),
                name: Clone::clone(name),
                ty: Clone::clone(ty),
                init: Clone::clone(init),
                lifted: Clone::clone(lifted),
            },
            E::Done(a0) => E::Done(Clone::clone(a0)),
            E::Use { path, name, alias, public, written } => E::Use {
                path: Clone::clone(path),
                name: Clone::clone(name),
                alias: Clone::clone(alias),
                public: *public,
                written: Clone::clone(written),
            },
            E::ExternBlock { library, declarations } => E::ExternBlock {
                library: Clone::clone(library),
                declarations: Clone::clone(declarations),
            },
            E::Function { docs, attrs, name, is_coro, is_static, type_params, args, returns, where_constraints, effects, contracts, body } => E::Function {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                name: Clone::clone(name),
                is_coro: Clone::clone(is_coro),
                is_static: Clone::clone(is_static),
                type_params: Clone::clone(type_params),
                args: Clone::clone(args),
                returns: Clone::clone(returns),
                where_constraints: Clone::clone(where_constraints),
                effects: Clone::clone(effects),
                contracts: Clone::clone(contracts),
                body: Clone::clone(body),
            },
            E::Branch(a0, a1) => E::Branch(Clone::clone(a0), Clone::clone(a1)),
            E::If(a0) => E::If(Clone::clone(a0)),
            E::ComptimeIf(a0) => E::ComptimeIf(Clone::clone(a0)),
            E::Call { name, args } => E::Call { name: Clone::clone(name), args: Clone::clone(args) },
            E::NamedArg(a0, a1) => E::NamedArg(Clone::clone(a0), Clone::clone(a1)),
            E::Break => E::Break,
            E::Continue => E::Continue,
            E::Loop { identifier, pattern, iterable, body, contracts } => E::Loop {
                identifier: Clone::clone(identifier),
                pattern: Clone::clone(pattern),
                iterable: Clone::clone(iterable),
                body: Clone::clone(body),
                contracts: Clone::clone(contracts),
            },
            E::IfLet { scrutinee, then_arm, else_arm } => E::IfLet {
                scrutinee: Clone::clone(scrutinee),
                then_arm: Clone::clone(then_arm),
                else_arm: Clone::clone(else_arm),
            },
            E::WhileLet { scrutinee, then_arm, on_miss } => E::WhileLet {
                scrutinee: Clone::clone(scrutinee),
                then_arm: Clone::clone(then_arm),
                on_miss: Clone::clone(on_miss),
            },
            E::Variable(a0, a1) => E::Variable(Clone::clone(a0), Clone::clone(a1)),
            E::Constant(a0, a1, a2, a3) => E::Constant(Clone::clone(a0), Clone::clone(a1), Clone::clone(a2), Clone::clone(a3)),
            E::LetDestructure { pattern, rhs } => E::LetDestructure {
                pattern: Clone::clone(pattern),
                rhs: Clone::clone(rhs),
            },
            E::Class { docs, attrs, name, type_params, fields, invariants, readonly } => E::Class {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                fields: Clone::clone(fields),
                invariants: Clone::clone(invariants),
                readonly: Clone::clone(readonly),
            },
            E::Implementation { docs, what, owner, type_params, methods } => E::Implementation {
                docs: Clone::clone(docs),
                what: Clone::clone(what),
                owner: Clone::clone(owner),
                type_params: Clone::clone(type_params),
                methods: Clone::clone(methods),
            },
            E::Field { docs, attrs, visibility, modifier, name, ty, init } => E::Field {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                visibility: Clone::clone(visibility),
                modifier: Clone::clone(modifier),
                name: Clone::clone(name),
                ty: Clone::clone(ty),
                init: Clone::clone(init),
            },
            E::Method(a0, a1) => E::Method(Clone::clone(a0), Clone::clone(a1)),
            E::Member(a0) => E::Member(Clone::clone(a0)),
            E::Access(a0, a1) => E::Access(Clone::clone(a0), Clone::clone(a1)),
            E::Instantiate(a0, a1) => E::Instantiate(Clone::clone(a0), Clone::clone(a1)),
            E::TypeAlias { docs, name, type_params, ty } => E::TypeAlias {
                docs: Clone::clone(docs),
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                ty: Clone::clone(ty),
            },
            E::TestCase { name, body } => E::TestCase { name: Clone::clone(name), body: Clone::clone(body) },
            E::ComptimeBlock(a0) => E::ComptimeBlock(Clone::clone(a0)),
            E::EnumDecl { docs, attrs, name, type_params, variants } => E::EnumDecl {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                variants: Clone::clone(variants),
            },
            E::ExternStruct(a0) => E::ExternStruct(Clone::clone(a0)),
            E::EnumVariant { docs, attrs, name, payload, discriminant } => E::EnumVariant {
                docs: Clone::clone(docs),
                attrs: Clone::clone(attrs),
                name: Clone::clone(name),
                payload: Clone::clone(payload),
                discriminant: Clone::clone(discriminant),
            },
            E::Construct { enum_name, variant_name, fields } => E::Construct {
                enum_name: Clone::clone(enum_name),
                variant_name: Clone::clone(variant_name),
                fields: Clone::clone(fields),
            },
            E::Match { scrutinee, arms } => E::Match { scrutinee: Clone::clone(scrutinee), arms: Clone::clone(arms) },
            E::Forall { params, ty } => E::Forall { params: Clone::clone(params), ty: Clone::clone(ty) },
            E::TypeClass { docs, name, type_params, methods } => E::TypeClass {
                docs: Clone::clone(docs),
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                methods: Clone::clone(methods),
            },
            E::TypeClassImpl { docs, class, args, type_params, methods } => E::TypeClassImpl {
                docs: Clone::clone(docs),
                class: Clone::clone(class),
                args: Clone::clone(args),
                type_params: Clone::clone(type_params),
                methods: Clone::clone(methods),
            },
            E::AssocTypeDecl { name, type_params } => E::AssocTypeDecl {
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
            },
            E::AssocTypeDef { name, type_params, ty } => E::AssocTypeDef {
                name: Clone::clone(name),
                type_params: Clone::clone(type_params),
                ty: Clone::clone(ty),
            },
            E::Lambda { args, captures, borrows, body } => E::Lambda {
                args: Clone::clone(args),
                captures: Clone::clone(captures),
                borrows: Clone::clone(borrows),
                body: Clone::clone(body),
            },
        })
    }
}

/// Payload shape for an `enum` variant declaration.
#[derive(Clone, PartialEq, Debug)]
pub enum EnumVariantPayload<'expr> {
    /// No fields: `Foo`.
    Unit,
    /// Tuple of typed expressions (each `Output` is typically an
    /// `Expression::Type`): `Foo(T1, T2, ...)`.
    Tuple(Vec<Output<'expr>>),
    /// Record of named typed fields: `Foo { x: T, y: T }`.
    Record(Vec<RecordFieldDecl<'expr>>),
}

/// One typed field in an `enum` record variant declaration.
#[derive(Clone, PartialEq, Debug)]
pub struct RecordFieldDecl<'expr> {
    pub name: &'expr str,
    pub value: Output<'expr>,
}

/// One function declaration inside an `ExternBlock`.
#[derive(Clone, PartialEq, Debug)]
pub struct ExternFunction<'expr> {
    /// Source span of the whole declaration, `fn` through `;`.
    pub span: SimpleSpan,
    /// `#[owned]` / `#[owned(free = "lib_free")]` before `fn`: C returns a
    /// string the caller frees (see `ExternFunction::owned_free`).
    pub attrs: Vec<Attribute<'expr>>,
    pub name: &'expr str,
    /// The C symbol when it differs from the Coil name (`#[symbol("sym")]`),
    /// so one C function can be declared with two Coil signatures.
    pub symbol: Option<&'expr str>,
    pub args: Output<'expr>,
    pub returns: Option<Output<'expr>>,
    /// C-style varargs (`fn printf(string fmt, ...)`) — bare `...`, not language `T... xs`.
    pub variadic: bool,
}

/// The attribute on an extern declaration whose C function returns a
/// string the caller owns.
pub const OWNED_ATTR: &str = "owned";

/// `#[symbol("C_name")]` on an extern function: the C symbol it binds.
pub const SYMBOL_ATTR: &str = "symbol";

/// The C symbol a well-formed `#[symbol("C_name")]` names; the checker
/// reports any other shape.
pub fn extern_symbol_attr<'expr>(attrs: &[Attribute<'expr>]) -> Option<&'expr str> {
    match attrs.iter().find(|a| a.name == SYMBOL_ATTR)?.args {
        AttrArgs::String(s) if !s.is_empty() => Some(s),
        _ => None,
    }
}

/// How an `#[owned]` extern result is freed, once copied into a Coil string.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OwnedFree<'expr> {
    /// `#[owned]`: the C library's `free`.
    Libc,
    /// `#[owned(free = "name")]`: the extern function `name`, declared in
    /// the same block, which takes the pointer.
    Named(&'expr str),
}

impl<'expr> ExternFunction<'expr> {
    /// The declaration's `#[owned]` attribute: `None` without one,
    /// `Some(Err(()))` for one of another shape.
    pub fn owned_free(&self) -> Option<Result<OwnedFree<'expr>, ()>> {
        let attr = self.attrs.iter().find(|a| a.name == OWNED_ATTR)?;
        Some(match &attr.args {
            AttrArgs::Empty => Ok(OwnedFree::Libc),
            AttrArgs::KeyValues(kv) => match kv.as_slice() {
                [("free", AttrLit::String(name))] if !name.is_empty() => Ok(OwnedFree::Named(name)),
                _ => Err(()),
            },
            _ => Err(()),
        })
    }
}

/// C-layout struct for FFI: `extern struct Name { field: type, ... }`.
#[derive(Clone, PartialEq, Debug)]
pub struct ExternStructDecl<'expr> {
    pub name: &'expr str,
    pub fields: Vec<(String, Output<'expr>)>,
}

/// One field in a record constructor.
#[derive(Clone, PartialEq, Debug)]
pub struct RecordFieldValue<'expr> {
    pub name: &'expr str,
    pub value: Output<'expr>,
}

/// One field in a record pattern. Shorthand `x` desugars to `x: x`.
#[derive(Clone, PartialEq, Debug)]
pub struct PatternField<'expr> {
    pub name: &'expr str,
    pub pattern: (SimpleSpan, Pattern<'expr>),
}

/// Payload shape for a qualified constructor application.
#[derive(Clone, PartialEq, Debug)]
pub enum EnumConstructPayload<'expr> {
    /// `Foo` (no fields — bare qualified enum value). Of a static
    /// method, its function value (#2746).
    Unit,
    /// `Foo()`: empty parentheses. A unit variant or a static field reads
    /// as [`Self::Unit`]; a static method is called with no arguments.
    Empty,
    /// `Foo(arg1, arg2, ...)`.
    Tuple(Vec<Output<'expr>>),
    /// `Foo { name: expr, ... }` — fields may appear in any order.
    Record(Vec<RecordFieldValue<'expr>>),
}

/// One arm inside a `match` expression.
#[derive(Clone, PartialEq, Debug)]
pub struct MatchArm<'expr> {
    pub pattern: (SimpleSpan, Pattern<'expr>),
    pub body: Output<'expr>,
}

/// Irrefutable pattern for `let` destructuring (`let (a, b) = …`,
/// `let { x, y } = …`). Nested tuples/records and `_` wildcards are
/// allowed; enum constructors are not (use `match`).
#[derive(Clone, PartialEq, Debug)]
pub enum LetPattern<'expr> {
    Wildcard,
    Binding { name: &'expr str },
    Tuple(Vec<LetPattern<'expr>>),
    Record(Vec<LetFieldPattern<'expr>>),
}

/// One field in a [`LetPattern::Record`]. Shorthand `x` desugars to
/// `x: Binding(x)`.
#[derive(Clone, PartialEq, Debug)]
pub struct LetFieldPattern<'expr> {
    pub name: &'expr str,
    pub pattern: LetPattern<'expr>,
}

/// Match pattern: wildcard, binding, or qualified constructor.
#[derive(Clone, PartialEq, Debug)]
pub enum Pattern<'expr> {
    Wildcard,
    /// `default =>` match-arm catch-all. Whole-arm `_` is illegal.
    Default,
    Binding {
        name: &'expr str,
    },
    /// Integer literal pattern (`200 =>`). Unifies with the scrutinee type
    /// (so `match status { 200 => … }` is a type error, not a Status case).
    Integer(i64),
    Constructor {
        enum_name: &'expr str,
        variant_name: &'expr str,
        payload: PatternPayload<'expr>,
    },
}

/// Payload shape for a constructor pattern.
#[derive(Clone, PartialEq, Debug)]
pub enum PatternPayload<'expr> {
    /// `Foo` (no sub-patterns — bare qualified enum pattern).
    Unit,
    /// `Foo(p1, p2, ...)`.
    Tuple(Vec<(SimpleSpan, Pattern<'expr>)>),
    /// `Foo { name (shorthand) or name: pattern, ... }`.
    /// Shorthand `x` desugars at parse time to
    /// `PatternField { name: "x", pattern: Binding("x") }`.
    Record(Vec<PatternField<'expr>>),
}

pub type PatternOutput<'expr> = (SimpleSpan, Pattern<'expr>);

/// Synthetic match patterns (attribute expansion, etc.) with a dummy span.
pub fn spanned_pattern<'expr>(pattern: Pattern<'expr>) -> PatternOutput<'expr> {
    (SimpleSpan::from(0..0), pattern)
}

fn fmt_attrs(attrs: &[Attribute<'_>]) -> String {
    if attrs.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for attr in attrs {
        out.push_str(&format!("{}\n", attr));
    }
    out
}

fn fmt_attr_lit<'a>(lit: &AttrLit<'a>) -> String {
    match lit {
        AttrLit::String(s) => format!("\"{}\"", s),
        AttrLit::Int(i) => i.to_string(),
        AttrLit::Float(v) => v.to_string(),
        AttrLit::Bool(b) => b.to_string(),
    }
}

impl<'a> Display for Attribute<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#[{}", self.name)?;
        match &self.args {
            AttrArgs::Empty => {}
            AttrArgs::Idents(idents) => {
                write!(f, "({})", idents.join(", "))?;
            }
            AttrArgs::Named(name, pairs) => {
                write!(f, "({name}")?;
                for (key, value) in pairs {
                    write!(f, ", {key} = {}", fmt_attr_lit(value))?;
                }
                write!(f, ")")?;
            }
            AttrArgs::KeyValues(kvs) => {
                let parts: Vec<String> = kvs
                    .iter()
                    .map(|(k, v)| match v {
                        _ if k.is_empty() => fmt_attr_lit(v),
                        AttrLit::String(s) => format!("{} = \"{}\"", k, s),
                        AttrLit::Int(i) => format!("{} = {}", k, i),
                        AttrLit::Float(v) => format!("{} = {}", k, v),
                        AttrLit::Bool(b) => format!("{} = {}", k, b),
                    })
                    .collect();
                write!(f, "({})", parts.join(", "))?;
            }
            AttrArgs::Positional(lits) => {
                let parts: Vec<String> = lits.iter().map(fmt_attr_lit).collect();
                write!(f, "({})", parts.join(", "))?;
            }
            AttrArgs::String(s) => write!(f, "(\"{}\")", s)?,
        }
        write!(f, "]")
    }
}

/// Description for `#[test]` / `#[test("desc")]` on a function declaration.
pub fn attr_test_desc<'expr>(attrs: &[Attribute<'expr>], fn_name: &str) -> Option<String> {
    let attr = attrs.iter().find(|a| a.name == "test")?;
    let desc = match &attr.args {
        AttrArgs::String(s) => (*s).to_string(),
        AttrArgs::Positional(lits) if lits.len() == 1 => match &lits[0] {
            AttrLit::String(s) => (*s).to_string(),
            AttrLit::Int(n) => n.to_string(),
            AttrLit::Float(f) => f.to_string(),
            AttrLit::Bool(b) => b.to_string(),
        },
        AttrArgs::Empty => fn_name.to_string(),
        _ => fn_name.to_string(),
    };
    Some(desc)
}

/// Attached `///` documentation lines for a declaration node, if any.
///
/// For [`Expression::Method`], docs are taken from the wrapped [`Expression::Function`].
pub fn item_docs<'expr>(expr: &'expr Expression<'expr>) -> Option<&'expr [&'expr str]> {
    let docs = match expr {
        Expression::Function { docs, .. }
        | Expression::Class { docs, .. }
        | Expression::Field { docs, .. }
        | Expression::TypeAlias { docs, .. }
        | Expression::EnumDecl { docs, .. }
        | Expression::EnumVariant { docs, .. }
        | Expression::TypeClass { docs, .. }
        | Expression::AttrDecl { docs, .. }
        | Expression::DeriveDecl { docs, .. }
        | Expression::FnMacroDecl { docs, .. } => docs.as_slice(),
        Expression::Method(_, inner) => return item_docs(inner.1.as_ref()),
        _ => return None,
    };
    if docs.is_empty() {
        None
    } else {
        Some(docs)
    }
}

fn fmt_docs(docs: &[&str]) -> String {
    if docs.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for line in docs {
        out.push_str("///");
        if !line.is_empty() {
            out.push(' ');
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

/// Format a `Vec<TypeParam>` as `<T, U: Num + Eq, F: * -> *>`.
fn fmt_type_params(params: &[TypeParam<'_>]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let inner: Vec<String> = params.iter().map(|p| p.to_string()).collect();
    format!("<{}>", inner.join(", "))
}

impl<'a> Display for TypeParam<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.kind != Kind::Type {
            write!(f, "{}: {}", self.name, self.kind)?;
            if !self.bounds.is_empty() {
                write!(f, ", {}", self.bounds.join(" + "))?;
            }
            Ok(())
        } else if !self.bounds.is_empty() {
            write!(f, "{}: {}", self.name, self.bounds.join(" + "))
        } else {
            write!(f, "{}", self.name)
        }
    }
}

impl<'a> Display for LetPattern<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wildcard => write!(f, "_"),
            Self::Binding { name } => write!(f, "{}", name),
            Self::Tuple(parts) => write!(
                f,
                "({})",
                parts
                    .iter()
                    .map(|p| p.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Record(fields) => {
                let parts: Vec<String> = fields
                    .iter()
                    .map(|pf| match &pf.pattern {
                        LetPattern::Binding { name } if *name == pf.name => name.to_string(),
                        _ => format!("{}: {}", pf.name, pf.pattern),
                    })
                    .collect();
                write!(f, "{{ {} }}", parts.join(", "))
            }
        }
    }
}

impl<'a> Display for Pattern<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Wildcard => write!(f, "_"),
            Self::Default => write!(f, "default"),
            Self::Binding { name } => write!(f, "{}", name),
            Self::Integer(n) => write!(f, "{}", n),
            Self::Constructor {
                enum_name,
                variant_name,
                payload,
            } => {
                // A bare pattern (`Some(v)`, #1352) has no enum prefix; its
                // empty `()` stays, since a bare `Name` alone is a binding.
                if enum_name.is_empty() {
                    write!(f, "{}", variant_name)?;
                } else {
                    write!(f, "{}::{}", enum_name, variant_name)?;
                }
                match payload {
                    PatternPayload::Unit if enum_name.is_empty() => write!(f, "()"),
                    PatternPayload::Unit => Ok(()),
                    PatternPayload::Tuple(parts) => {
                        if !parts.is_empty() {
                            write!(
                                f,
                                "({})",
                                parts
                                    .iter()
                                    .map(|p| p.1.to_string())
                                    .collect::<Vec<String>>()
                                    .join(", ")
                            )?;
                        }
                        Ok(())
                    }
                    PatternPayload::Record(fields) => {
                        let parts: Vec<String> = fields
                            .iter()
                            .map(|pf| match &pf.pattern.1 {
                                // Shorthand `x`: render as just `x`.
                                Pattern::Binding { name } if *name == pf.name => name.to_string(),
                                _ => format!("{}: {}", pf.name, pf.pattern.1),
                            })
                            .collect();
                        if parts.is_empty() {
                            write!(f, " {{}}")
                        } else {
                            write!(f, " {{ {} }}", parts.join(", "))
                        }
                    }
                }
            }
        }
    }
}

impl<'a> Display for Expression<'a> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Integer(n) => write!(f, "{}", n),
            Self::Float(n) => write!(f, "{:.?}", n),
            Self::Bool(b) => write!(f, "{}", if *b { "true" } else { "false" }),
            Self::Identifier(id) => write!(f, "{}", id),
            Self::Not(n) => write!(f, "~{}", n.1),
            Self::LogicalNot(n) => write!(f, "!{}", n.1),
            Self::Sub(lhs, rhs) => write!(f, "{} - {}", lhs.borrow().1, rhs.borrow().1),
            Self::Add(lhs, rhs) => write!(f, "{} + {}", lhs.borrow().1, rhs.borrow().1),
            Self::Mul(lhs, rhs) => write!(f, "{} * {}", lhs.borrow().1, rhs.borrow().1),
            Self::Div(lhs, rhs) => write!(f, "{} / {}", lhs.borrow().1, rhs.borrow().1),
            Self::Mod(lhs, rhs) => write!(f, "{} % {}", lhs.borrow().1, rhs.borrow().1),
            Self::Shl(lhs, rhs) => write!(f, "{} << {}", lhs.borrow().1, rhs.borrow().1),
            Self::Shr(lhs, rhs) => write!(f, "{} >> {}", lhs.borrow().1, rhs.borrow().1),
            Self::BitOr(lhs, rhs) => write!(f, "{} | {}", lhs.borrow().1, rhs.borrow().1),
            Self::Or(lhs, rhs) => write!(f, "{} || {}", lhs.borrow().1, rhs.borrow().1),
            Self::And(lhs, rhs) => write!(f, "{} && {}", lhs.borrow().1, rhs.borrow().1),
            Self::BitAnd(lhs, rhs) => write!(f, "{} & {}", lhs.borrow().1, rhs.borrow().1),
            Self::Xor(lhs, rhs) => write!(f, "{} ^ {}", lhs.borrow().1, rhs.borrow().1),
            Self::Pow(lhs, rhs) => write!(f, "{} ** {}", lhs.borrow().1, rhs.borrow().1),
            Self::Gt(lhs, rhs) => write!(f, "{} > {}", lhs.borrow().1, rhs.borrow().1),
            Self::Le(lhs, rhs) => write!(f, "{} < {}", lhs.borrow().1, rhs.borrow().1),
            Self::Eq(lhs, rhs) => write!(f, "{} == {}", lhs.borrow().1, rhs.borrow().1),
            Self::Neq(lhs, rhs) => write!(f, "{} != {}", lhs.borrow().1, rhs.borrow().1),
            Self::Range {
                start,
                end,
                inclusive,
            } => {
                if *inclusive {
                    write!(f, "{}..={}", start.borrow().1, end.borrow().1)
                } else {
                    write!(f, "{}..{}", start.borrow().1, end.borrow().1)
                }
            }
            Self::CompoundAssign(lhs, op, rhs) => {
                let sym = match op {
                    AssignOp::Add => "+=",
                    AssignOp::Sub => "-=",
                    AssignOp::Mul => "*=",
                    AssignOp::Div => "/=",
                    AssignOp::Mod => "%=",
                    AssignOp::Pow => "**=",
                    AssignOp::Shl => "<<=",
                    AssignOp::Shr => ">>=",
                    AssignOp::BitAnd => "&=",
                    AssignOp::BitOr => "|=",
                    AssignOp::BitXor => "^=",
                };
                write!(f, "{} {} {}", lhs.borrow().1, sym, rhs.borrow().1)
            }
            Self::Adjust { op, prefix, target } => {
                let sym = match op {
                    AdjustOp::Inc => "++",
                    AdjustOp::Dec => "--",
                };
                if *prefix {
                    write!(f, "{}{}", sym, target.borrow().1)
                } else {
                    write!(f, "{}{}", target.borrow().1, sym)
                }
            }
            Self::Negate(n) => write!(f, "-{}", n.borrow().1),
            Self::Positive(n) => write!(f, "+{}", n.borrow().1),
            Self::Expr(e) => write!(f, "{}", e.1),
            Self::Return(e) => write!(f, "return {}", e.1),
            Self::ImplicitReturn(e) => write!(f, "{}", e.1),
            Self::ExprStatement(e) => write!(f, "{};", e.1),
            Self::LetDestructure { pattern, rhs } => {
                write!(f, "let {} = {}", pattern, rhs.1)
            }
            Self::Fragment(list) | Self::Block(list) => write!(
                f,
                "{}",
                list.iter()
                    .map(|e| e.1.to_string())
                    .collect::<Vec<String>>()
                    .join(" ")
            ),
            Self::Group(g) => write!(f, "({})", g.1),
            // `ExprStatement` already renders its trailing `;`; avoid `;;`.
            Self::Statement(s) => match s.1.as_ref() {
                Self::ExprStatement(_) => writeln!(f, "{}", s.1),
                _ => writeln!(f, "{};", s.1),
            },
            Self::String(s) => write!(f, "\"{}\"", s),
            Self::Done(handle) => write!(f, "done({})", handle.1),
            Self::Tuple(items) => write!(
                f,
                "({})",
                items
                    .iter()
                    .map(|a| a.1.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Array(items) => write!(
                f,
                "[{}]",
                items
                    .iter()
                    .map(|a| a.1.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Self::Index(target, index) => match index {
                Some(idx) => write!(f, "{}[{}]", target.1, idx.1),
                None => write!(f, "{}[]", target.1),
            },
            Self::Readonly(inner) => write!(f, "readonly {}", inner.1),
            Self::QualifiedAccess { owner, member } => write!(f, "{}::{}", owner, member),
            Self::StaticDecl {
                is_const,
                name,
                ty,
                init,
                lifted,
                ..
            } => {
                let ty_str = ty
                    .as_ref()
                    .map(|t| format!(": {}", t.1))
                    .unwrap_or_default();
                let kw = if *lifted {
                    "const"
                } else if *is_const {
                    "static const"
                } else {
                    "static let"
                };
                write!(f, "{}{} {} = {};", kw, ty_str, name, init.1)
            }
            Self::Function {
                docs,
                attrs,
                name,
                is_coro,
                is_static,
                type_params,
                args,
                returns,
                where_constraints,
                effects,
                contracts,
                body,
            } => {
                let async_kw = if *is_coro { "gen " } else { "" };
                let static_kw = if *is_static { "static " } else { "" };
                let (pure_kw, mut uses_str) = match effects {
                    Some(e) if e.pure => ("pure ", String::new()),
                    Some(e) => ("", format!(" {e}")),
                    None => ("", String::new()),
                };
                for c in contracts {
                    uses_str.push_str(&format!(" {c}"));
                }
                let tp = if type_params.is_empty() {
                    String::new()
                } else {
                    fmt_type_params(type_params)
                };
                let ret_str = returns
                    .as_ref()
                    .map(|ret| format!(" -> {}", ret.1))
                    .unwrap_or_default();
                let where_str = if where_constraints.is_empty() {
                    String::new()
                } else {
                    format!(
                        " where {}",
                        where_constraints
                            .iter()
                            .map(|c| c.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                };
                let attr_prefix = format!("{}{}", fmt_docs(docs), fmt_attrs(attrs));
                match body {
                    Some(b) => write!(
                        f,
                        "{}{}{}{}fn {}{}({}){}{}{} {{\n{}}}",
                        attr_prefix,
                        async_kw,
                        static_kw,
                        pure_kw,
                        name,
                        tp,
                        args.1,
                        ret_str,
                        where_str,
                        uses_str,
                        b.1
                    ),
                    None => write!(
                        f,
                        "{}{}{}{}fn {}{}({}){}{}{};",
                        attr_prefix, async_kw, static_kw, pure_kw, name, tp, args.1, ret_str, where_str, uses_str
                    ),
                }
            }
            Self::Defer { captures, borrows, body } => {
                write!(f, "defer")?;
                if !captures.is_empty() {
                    let caps: Vec<String> = captures.iter().map(|c| if borrows.contains(c) { format!("mut {c}") } else { (*c).to_string() }).collect();
                    write!(f, " use ({})", caps.join(", "))?;
                }
                write!(f, " {}", body.1)
            }
            Self::Region { attrs, body, bare } => {
                write!(f, "{}{}{}", fmt_attrs(attrs), if *bare { "" } else { "region " }, body.1)
            }
            Self::TestCase { name, body } => {
                write!(f, "test({}) {{\n{}}}", name.1, body.1)
            }
            Self::ComptimeBlock(body) => write!(f, "comptime {}", body.1),
            Self::Call { name, args: Some(args) } if matches!(name.1.as_ref(), Self::Identifier("__mut")) && args.len() == 1 => {
                write!(f, "mut {}", args[0].1)
            }
            Self::Call { name, args } => {
                write!(
                    f,
                    "{}({})",
                    name.1,
                    args.clone().map_or(String::default(), |p| p
                        .iter()
                        .map(|p| p.1.to_string())
                        .collect::<Vec<String>>()
                        .join(", "))
                )
            }
            Self::NamedArg(name, value) => write!(f, "{}: {}", name, value.1),
            Self::Argument {
                docs,
                ty,
                name,
                is_rest,
            } => {
                write!(f, "{}", fmt_docs(docs))?;
                if *is_rest {
                    match ty {
                        None => write!(f, "... {}", name),
                        Some(t) => write!(f, "{}... {}", t.1, name),
                    }
                } else {
                    let ty = &ty.as_ref().expect("fixed param").1;
                    if name.is_empty() {
                        write!(f, "{}", ty)
                    } else {
                        write!(f, "{} {}", ty, name)
                    }
                }
            }
            Self::Spread(inner) => write!(f, "...{}", inner.1),
            // `fn(int x, string) -> R`; an empty list stays `fn() -> R` (#1525).
            Self::TypeFn { params, ret, spelling: FnTypeSpelling::Arrow } => match params.1.as_ref() {
                Self::TypeFn { .. } | Self::Forall { .. } => write!(f, "({}) -> {}", params.1, ret.1),
                _ => write!(f, "{} -> {}", params.1, ret.1),
            },
            Self::TypeFn { params, ret, spelling: FnTypeSpelling::Fn } => match params.1.as_ref() {
                Self::Fragment(items) => write!(
                    f,
                    "fn({}) -> {}",
                    items.iter().map(|p| p.1.to_string()).collect::<Vec<_>>().join(", "),
                    ret.1
                ),
                other => write!(f, "fn({}) -> {}", other, ret.1),
            },
            // `extern fn(int32 a) -> int32`; a `void` one has no `->`.
            Self::TypeFn { params, ret, spelling: FnTypeSpelling::Extern } => {
                let params = match params.1.as_ref() {
                    Self::Fragment(items) => items.iter().map(|p| p.1.to_string()).collect::<Vec<_>>().join(", "),
                    other => other.to_string(),
                };
                match ret.1.as_ref() {
                    Self::Tuple(items) if items.is_empty() => write!(f, "extern fn({params})"),
                    r => write!(f, "extern fn({params}) -> {r}"),
                }
            }
            Self::DeriveDecl {
                docs,
                name,
                args,
                returns,
                helpers,
                body,
            } => {
                write!(f, "{}derive {}{}", fmt_docs(docs), name, args.1)?;
                if let Some(ret) = returns {
                    write!(f, " -> {}", ret.1)?;
                }
                if !helpers.is_empty() {
                    write!(f, " attrs({})", helpers.join(", "))?;
                }
                write!(f, " {}", body.1)
            }
            Self::FnMacroDecl {
                docs,
                name,
                args,
                returns,
                body,
            } => {
                write!(f, "{}macro {}{}", fmt_docs(docs), name, args.1)?;
                if let Some(ret) = returns {
                    write!(f, " -> {}", ret.1)?;
                }
                write!(f, " {}", body.1)
            }
            Self::MacroCall { name, args } => write!(
                f,
                "{}!({})",
                name,
                args.iter().map(|a| a.1.to_string()).collect::<Vec<_>>().join(", ")
            ),
            Self::Quote { kind, parts } => {
                write!(f, "quote {} {{", kind.as_str())?;
                for part in parts {
                    match part {
                        QuotePart::Lit(text) => write!(f, "{text}")?,
                        QuotePart::Splice(e) => write!(f, "${{{}}}", e.1)?,
                        QuotePart::Repeat { list, sep } => write!(f, "$({}){sep}*", list.1)?,
                    }
                }
                write!(f, "}}")
            }
            Self::AttrDecl {
                docs,
                name,
                type_params,
                args,
                returns,
                where_constraints,
                body,
            } => {
                write!(f, "{}attr {}", fmt_docs(docs), name)?;
                if !type_params.is_empty() {
                    write!(
                        f,
                        "<{}>",
                        type_params
                            .iter()
                            .map(|p| p.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
                write!(f, "{}", args.1)?;
                if let Some(ret) = returns {
                    write!(f, " -> {}", ret.1)?;
                }
                if !where_constraints.is_empty() {
                    write!(
                        f,
                        " where {}",
                        where_constraints
                            .iter()
                            .map(|c| c.to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )?;
                }
                write!(f, " {}", body.1)
            }
            Self::Loop {
                identifier,
                pattern,
                iterable,
                body,
                contracts,
            } => {
                match (identifier, pattern) {
                    (Some(ident), _) => write!(f, "for {} in {}", ident.1, iterable.1)?,
                    (None, Some(pat)) => write!(f, "for {} in {}", pat, iterable.1)?,
                    (None, None) => write!(f, "while {}", iterable.1)?,
                }
                for c in contracts {
                    write!(f, " {c}")?;
                }
                write!(f, " {{\n{}}}", body.1)
            }
            Self::IfLet {
                scrutinee,
                then_arm,
                else_arm,
            } => write!(
                f,
                "if let {} = {} {{\n{}}} else {{\n{}}}",
                then_arm.pattern.1, scrutinee.1, then_arm.body.1, else_arm.body.1
            ),
            Self::WhileLet {
                scrutinee,
                then_arm,
                ..
            } => write!(
                f,
                "while let {} = {} {{\n{}}}",
                then_arm.pattern.1, scrutinee.1, then_arm.body.1
            ),
            Self::Break => write!(f, "break"),
            Self::Continue => write!(f, "continue"),
            Self::Assignment(n, e) => {
                write!(f, "{} = {}", n.1, e.1)
            }
            Self::Noop(n) => write!(f, "@{{ {} }}@", n.1),
            Self::TypeAlias {
                docs,
                name,
                type_params,
                ty,
            } => {
                write!(f, "{}", fmt_docs(docs))?;
                if type_params.is_empty() {
                    write!(f, "type {} = {};", name, ty.1)
                } else {
                    write!(
                        f,
                        "type {}{} = {};",
                        name,
                        fmt_type_params(type_params),
                        ty.1
                    )
                }
            }
            Self::Dict(items) => {
                let parts: Vec<String> = items
                    .iter()
                    .map(|f| format!("{}: {}", f.name, f.value.1))
                    .collect();
                write!(f, "{{ {} }}", parts.join(", "))
            }
            Self::EnumDecl {
                docs,
                attrs,
                name,
                type_params,
                variants,
            } => {
                let tp = if type_params.is_empty() {
                    String::new()
                } else {
                    fmt_type_params(type_params)
                };
                let attr_prefix = format!("{}{}", fmt_docs(docs), fmt_attrs(attrs));
                let vs = variants
                    .iter()
                    .map(|v| match v.1.as_ref() {
                        Self::EnumVariant {
                            name,
                            payload,
                            discriminant,
                            ..
                        } => {
                            let mut s = match payload {
                                EnumVariantPayload::Unit => name.to_string(),
                                EnumVariantPayload::Tuple(parts) => {
                                    if parts.is_empty() {
                                        name.to_string()
                                    } else {
                                        format!(
                                            "{}({})",
                                            name,
                                            parts
                                                .iter()
                                                .map(|p| p.1.to_string())
                                                .collect::<Vec<String>>()
                                                .join(", ")
                                        )
                                    }
                                }
                                EnumVariantPayload::Record(fields) => {
                                    let parts: Vec<String> = fields
                                        .iter()
                                        .map(|rf| format!("{}: {}", rf.name, rf.value.1))
                                        .collect();
                                    format!("{} {{ {} }}", name, parts.join(", "))
                                }
                            };
                            if let Some(disc) = discriminant {
                                s.push_str(" = ");
                                s.push_str(&disc.1.to_string());
                            }
                            s
                        }
                        _ => String::from("?"),
                    })
                    .collect::<Vec<String>>()
                    .join(", ");
                write!(f, "{}enum {}{} {{ {} }}", attr_prefix, name, tp, vs)
            }
            Self::EnumVariant {
                docs,
                attrs: _,
                name,
                payload,
                discriminant,
            } => {
                write!(f, "{}", fmt_docs(docs))?;
                match payload {
                    EnumVariantPayload::Unit => write!(f, "{}", name)?,
                    EnumVariantPayload::Tuple(parts) => {
                        if parts.is_empty() {
                            write!(f, "{}", name)?;
                        } else {
                            write!(
                                f,
                                "{}({})",
                                name,
                                parts
                                    .iter()
                                    .map(|p| p.1.to_string())
                                    .collect::<Vec<String>>()
                                    .join(", ")
                            )?;
                        }
                    }
                    EnumVariantPayload::Record(fields) => {
                        let parts: Vec<String> = fields
                            .iter()
                            .map(|rf| format!("{}: {}", rf.name, rf.value.1))
                            .collect();
                        write!(f, "{} {{ {} }}", name, parts.join(", "))?;
                    }
                }
                if let Some(disc) = discriminant {
                    write!(f, " = {}", disc.1)?;
                }
                Ok(())
            }
            Self::Construct {
                enum_name,
                variant_name,
                fields,
            } => {
                write!(f, "{}::{}", enum_name, variant_name)?;
                match fields {
                    EnumConstructPayload::Unit => Ok(()),
                    EnumConstructPayload::Empty => write!(f, "()"),
                    EnumConstructPayload::Tuple(args) => {
                        write!(
                            f,
                            "({})",
                            args.iter()
                                .map(|a| a.1.to_string())
                                .collect::<Vec<String>>()
                                .join(", ")
                        )
                    }
                    EnumConstructPayload::Record(parts) => {
                        let strs: Vec<String> = parts
                            .iter()
                            .map(|rf| format!("{}: {}", rf.name, rf.value.1))
                            .collect();
                        write!(f, "{{ {} }}", strs.join(", "))
                    }
                }
            }
            Self::Match { scrutinee, arms } => {
                let as_str = arms
                    .iter()
                    .map(|a| {
                        let pat = a.pattern.1.to_string();
                        let body = a.body.1.to_string();
                        format!("{} => {}", pat, body)
                    })
                    .collect::<Vec<String>>()
                    .join(", ");
                write!(f, "match {} {{ {} }}", scrutinee.1, as_str)
            }
            Self::Access(receiver, field) => {
                write!(f, "{}.{}", receiver.1, field)
            }
            Self::OptionalAccess(receiver, field) => {
                write!(f, "{}?.{}", receiver.1, field)
            }
            Self::Try(inner) => write!(f, "{}?", inner.1),
            Self::Coalesce(lhs, rhs) => write!(f, "{} ?? {}", lhs.1, rhs.1),
            Self::Cast(expr, ty) => write!(f, "{} as {}", expr.1, ty.1),
            Self::TypeOf(inner) => write!(f, "typeof {}", inner.1),
            Self::Comptime(inner) => write!(f, "comptime {}", inner.1),
            Self::Raise(inner) => write!(f, "raise {}", inner.1),
            Self::Panic(inner) => write!(f, "panic {}", inner.1),
            Self::Yield(inner) => write!(f, "yield {}", inner.1),
            Self::YieldFrom(inner) => write!(f, "yield from {}", inner.1),
            Self::Resume(target, None) => write!(f, "resume {}", target.1),
            Self::Resume(target, Some(arg)) => write!(f, "resume {} with {}", target.1, arg.1),
            Self::Type(n) => write!(f, "{}", n),
            Self::TypeApp { name, args } => {
                let args_s = args
                    .iter()
                    .map(|a| a.1.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(f, "{}<{}>", name, args_s)
            }
            Self::TypeProjection { owner, name, args } => {
                if args.is_empty() {
                    write!(f, "{}::{}", owner, name)
                } else {
                    let args_s = args
                        .iter()
                        .map(|a| a.1.to_string())
                        .collect::<Vec<_>>()
                        .join(", ");
                    write!(f, "{}::{}<{}>", owner, name, args_s)
                }
            }
            Self::AssocTypeDecl { name, type_params } => {
                write!(f, "type {}{};", name, fmt_type_params(type_params))
            }
            Self::AssocTypeDef {
                name,
                type_params,
                ty,
            } => write!(
                f,
                "type {}{} = {};",
                name,
                fmt_type_params(type_params),
                ty.1
            ),
            Self::Class {
                docs,
                attrs,
                name,
                type_params,
                fields,
                invariants,
                readonly,
            } => {
                let tp = if type_params.is_empty() {
                    String::new()
                } else {
                    fmt_type_params(type_params)
                };
                let attr_prefix = format!("{}{}", fmt_docs(docs), fmt_attrs(attrs));
                let fs: Vec<String> = fields.iter().map(|f| f.1.to_string()).collect();
                let inv: String = invariants.iter().map(|c| format!(" {c}")).collect();
                write!(
                    f,
                    "{}{}class {}{}{} {{ {} }}",
                    attr_prefix,
                    if *readonly { "readonly " } else { "" },
                    name,
                    tp,
                    inv,
                    fs.join(", ")
                )
            }
            Self::Implementation {
                docs: _,
                what,
                owner,
                type_params,
                methods,
            } => {
                let tp = if type_params.is_empty() {
                    String::new()
                } else {
                    fmt_type_params(type_params)
                };
                let ms: Vec<String> = methods.iter().map(|m| m.1.to_string()).collect();
                if what.is_empty() {
                    write!(f, "impl {}{} {{ {} }}", owner, tp, ms.join(" "))
                } else {
                    write!(
                        f,
                        "impl {} for {}{} {{ {} }}",
                        what,
                        owner,
                        tp,
                        ms.join(" ")
                    )
                }
            }
            Self::Forall { params, ty } => {
                write!(
                    f,
                    "forall {}. {}",
                    params
                        .iter()
                        .map(|p| p.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    ty.1
                )
            }
            Self::TypeClass {
                docs,
                name,
                type_params,
                methods,
            } => {
                write!(f, "{}", fmt_docs(docs))?;
                let tp = if type_params.is_empty() {
                    String::new()
                } else {
                    fmt_type_params(type_params)
                };
                let ms: Vec<String> = methods.iter().map(|m| m.1.to_string()).collect();
                write!(f, "trait {}{} {{ {} }}", name, tp, ms.join(" "))
            }
            Self::TypeClassImpl {
                docs: _,
                class,
                args,
                type_params,
                methods,
            } => {
                // Prefer `impl Trait for T` / `impl Trait<A, B> for T` when
                // there is at least one type argument (Self-first convention).
                let ms: Vec<String> = methods.iter().map(|m| m.1.to_string()).collect();
                if let Some((for_ty, rest)) = args.split_first() {
                    let for_s = if type_params.is_empty() {
                        for_ty.1.to_string()
                    } else {
                        // `Box<T: Show>`: the head name with its bounded params.
                        let head = match for_ty.1.as_ref() {
                            Self::TypeApp { name, .. } => (*name).to_string(),
                            other => other.to_string(),
                        };
                        let ps: Vec<String> = type_params.iter().map(|p| p.to_string()).collect();
                        format!("{}<{}>", head, ps.join(", "))
                    };
                    if rest.is_empty() {
                        write!(f, "impl {} for {} {{ {} }}", class, for_s, ms.join(" "))
                    } else {
                        let rest_s: Vec<String> = rest.iter().map(|a| a.1.to_string()).collect();
                        write!(
                            f,
                            "impl {}<{}> for {} {{ {} }}",
                            class,
                            rest_s.join(", "),
                            for_s,
                            ms.join(" ")
                        )
                    }
                } else {
                    write!(f, "impl {} {{ {} }}", class, ms.join(" "))
                }
            }
            Self::Lambda {
                args,
                captures,
                borrows,
                body,
            } => {
                // Prefer comma-separated params for round-trip with `arg_list`.
                let params = match args.1.as_ref() {
                    Self::Fragment(items) => items
                        .iter()
                        .map(|a| a.1.to_string())
                        .collect::<Vec<_>>()
                        .join(", "),
                    other => other.to_string(),
                };
                write!(f, "fn ({})", params)?;
                if !captures.is_empty() {
                    let caps: Vec<String> = captures.iter().map(|c| if borrows.contains(c) { format!("mut {c}") } else { (*c).to_string() }).collect();
                    write!(f, " use ({})", caps.join(", "))?;
                }
                match body.1.as_ref() {
                    Self::Block(_) => write!(f, " {{\n{}}}", body.1),
                    _ => write!(f, " => {}", body.1),
                }
            }
            Self::Use { path, name, alias, public, .. } => {
                if *public {
                    write!(f, "pub ")?;
                }
                write!(f, "use ")?;
                for (i, seg) in path.iter().enumerate() {
                    if i > 0 {
                        write!(f, "::")?;
                    }
                    write!(f, "{}", seg)?;
                }
                if !path.is_empty() {
                    write!(f, "::")?;
                }
                write!(f, "{}", name)?;
                if let Some(a) = alias {
                    write!(f, " as {}", a)?;
                }
                write!(f, ";")
            }
            Self::Field {
                docs,
                attrs: _,
                visibility,
                modifier,
                name,
                ty,
                init,
            } => {
                write!(f, "{}", fmt_docs(docs))?;
                if matches!(visibility, Visibility::Public) {
                    write!(f, "pub ")?;
                }
                match modifier {
                    FieldModifier::Static => write!(f, "static ")?,
                    FieldModifier::Const => write!(f, "const ")?,
                    FieldModifier::Instance => {}
                }
                write!(f, "{}: {}", name.1, ty.1)?;
                if let Some(init) = init {
                    write!(f, " = {}", init.1)?;
                }
                Ok(())
            }
            Self::Program(items) => {
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        writeln!(f)?;
                        writeln!(f)?;
                    }
                    write!(f, "{}", item.1)?;
                }
                Ok(())
            }
            // Everything else prints as the formatter would write it.
            e => write!(f, "{}", crate::fmt::format_program(e).trim_end()),
        }
    }
}

impl<'expr> Expression<'expr> {
    /// Visit every direct child node, in source order where it matters.
    ///
    /// Covers every variant with no `_` arm, so a new variant must decide
    /// its children here. Tooling (LSP hover, rename, spans) walks the tree
    /// through this instead of hand-rolled partial matches.
    ///
    /// A walk recurses through here once per level of the tree, so past the
    /// thread's stack it continues on a new segment ([`common::deep_stack`]):
    /// a chain of thousands of operators is that many levels.
    pub fn for_each_child<'a>(&'a self, f: &mut dyn FnMut(&'a Output<'expr>)) {
        common::deep_stack(|| self.visit_children(f));
    }

    fn visit_children<'a>(&'a self, f: &mut dyn FnMut(&'a Output<'expr>)) {
        use Expression as E;
        match self {
            E::Integer(_)
            | E::Float(_)
            | E::String(_)
            | E::Bool(_)
            | E::Identifier(_)
            | E::Type(_)
            | E::Default(_)
            | E::QualifiedAccess { .. }
            | E::Use { .. }
            | E::Break
            | E::Continue
            | E::AssocTypeDecl { .. } => {}
            E::Noop(a)
            | E::Module(_, a)
            | E::Spread(a)
            | E::Return(a)
            | E::ImplicitReturn(a)
            | E::Raise(a)
            | E::Panic(a)
            | E::Yield(a)
            | E::YieldFrom(a)
            | E::Try(a)
            | E::TypeOf(a)
            | E::Comptime(a)
            | E::OptionalAccess(a, _)
            | E::Negate(a)
            | E::Not(a)
            | E::LogicalNot(a)
            | E::Positive(a)
            | E::Expr(a)
            | E::Group(a)
            | E::ExprStatement(a)
            | E::Statement(a)
            | E::Readonly(a)
            | E::Done(a)
            | E::NamedArg(_, a)
            | E::Method(_, a)
            | E::Member(a)
            | E::Access(a, _) => f(a),
            E::Argument { ty, .. } => {
                if let Some(ty) = ty {
                    f(ty);
                }
            }
            E::TypeFn { params, ret, .. } => {
                f(params);
                f(ret);
            }
            E::AttrDecl { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                f(body);
            }
            E::DeriveDecl { args, returns, body, .. } | E::FnMacroDecl { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                f(body);
            }
            E::Quote { parts, .. } => {
                for part in parts {
                    match part {
                        QuotePart::Lit(_) => {}
                        QuotePart::Splice(e) | QuotePart::Repeat { list: e, .. } => f(e),
                    }
                }
            }
            E::TypeApp { args, .. } | E::TypeProjection { args, .. } | E::MacroCall { args, .. } => {
                args.iter().for_each(f)
            }
            E::Coalesce(a, b)
            | E::Cast(a, b)
            | E::Add(a, b)
            | E::Sub(a, b)
            | E::Mul(a, b)
            | E::Div(a, b)
            | E::Mod(a, b)
            | E::Pow(a, b)
            | E::Shl(a, b)
            | E::Shr(a, b)
            | E::Xor(a, b)
            | E::And(a, b)
            | E::BitAnd(a, b)
            | E::Or(a, b)
            | E::BitOr(a, b)
            | E::Eq(a, b)
            | E::Neq(a, b)
            | E::Leq(a, b)
            | E::Geq(a, b)
            | E::Le(a, b)
            | E::Gt(a, b)
            | E::Assignment(a, b)
            | E::CompoundAssign(a, _, b) => {
                f(a);
                f(b);
            }
            E::Resume(a, b) | E::Index(a, b) => {
                f(a);
                if let Some(b) = b {
                    f(b);
                }
            }
            E::Adjust { target, .. } => f(target),
            E::Range { start, end, .. } => {
                f(start);
                f(end);
            }
            E::Array(items)
            | E::Fragment(items)
            | E::Block(items)
            | E::Program(items)
            | E::Tuple(items)
            | E::If(items)
            | E::ComptimeIf(items) => items.iter().for_each(f),
            E::Defer { body, .. } | E::Region { body, .. } => f(body),
            E::Dict(fields) => fields.iter().for_each(|field| f(&field.value)),
            E::StaticDecl { ty, init, .. } => {
                if let Some(ty) = ty {
                    f(ty);
                }
                f(init);
            }
            E::ExternBlock { declarations, .. } => {
                for decl in declarations {
                    f(&decl.args);
                    if let Some(r) = &decl.returns {
                        f(r);
                    }
                }
            }
            E::Function { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                if let Some(body) = body {
                    f(body);
                }
            }
            E::Branch(cond, body) => {
                if let Some(cond) = cond {
                    f(cond);
                }
                f(body);
            }
            E::Call { name, args } | E::Instantiate(name, args) => {
                f(name);
                if let Some(args) = args {
                    args.iter().for_each(f);
                }
            }
            E::Loop { identifier, iterable, body, .. } => {
                if let Some(id) = identifier {
                    f(id);
                }
                f(iterable);
                f(body);
            }
            E::IfLet { scrutinee, then_arm, else_arm } => {
                f(scrutinee);
                f(&then_arm.body);
                f(&else_arm.body);
            }
            E::WhileLet { scrutinee, then_arm, on_miss } => {
                f(scrutinee);
                f(&then_arm.body);
                f(&on_miss.body);
            }
            E::Variable(_, ty) => {
                if let Some(ty) = ty {
                    f(ty);
                }
            }
            E::Constant(a, b, ..) => {
                f(a);
                if let Some(b) = b {
                    f(b);
                }
            }
            E::LetDestructure { rhs, .. } => f(rhs),
            E::Class { fields, .. } => fields.iter().for_each(f),
            E::Implementation { methods, .. }
            | E::TypeClass { methods, .. } => methods.iter().for_each(f),
            E::TypeClassImpl { args, methods, .. } => {
                args.iter().for_each(&mut *f);
                methods.iter().for_each(f);
            }
            E::Field { name, ty, init, .. } => {
                f(name);
                f(ty);
                if let Some(init) = init {
                    f(init);
                }
            }
            E::TypeAlias { ty, .. } | E::Forall { ty, .. } | E::AssocTypeDef { ty, .. } => f(ty),
            E::TestCase { name, body } => {
                f(name);
                f(body);
            }
            // Not this module's code: it runs in the expansion program.
            E::ComptimeBlock(_) => {}
            E::EnumDecl { variants, .. } => variants.iter().for_each(f),
            E::ExternStruct(decl) => decl.fields.iter().for_each(|(_, ty)| f(ty)),
            E::EnumVariant { payload, discriminant, .. } => {
                match payload {
                    EnumVariantPayload::Unit => {}
                    EnumVariantPayload::Tuple(items) => items.iter().for_each(&mut *f),
                    EnumVariantPayload::Record(fields) => {
                        fields.iter().for_each(|field| f(&field.value))
                    }
                }
                if let Some(d) = discriminant {
                    f(d);
                }
            }
            E::Construct { fields, .. } => match fields {
                EnumConstructPayload::Unit | EnumConstructPayload::Empty => {}
                EnumConstructPayload::Tuple(items) => items.iter().for_each(f),
                EnumConstructPayload::Record(fields) => {
                    fields.iter().for_each(|field| f(&field.value))
                }
            },
            E::Match { scrutinee, arms } => {
                f(scrutinee);
                arms.iter().for_each(|arm| f(&arm.body));
            }
            E::Lambda { args, body, .. } => {
                f(args);
                f(body);
            }
        }
    }

    /// Mutable twin of [`Self::for_each_child`] (same children, same order).
    pub fn for_each_child_mut(&mut self, f: &mut dyn FnMut(&mut Output<'expr>)) {
        common::deep_stack(|| self.visit_children_mut(f));
    }

    fn visit_children_mut(&mut self, f: &mut dyn FnMut(&mut Output<'expr>)) {
        use Expression as E;
        match self {
            E::Integer(_)
            | E::Float(_)
            | E::String(_)
            | E::Bool(_)
            | E::Identifier(_)
            | E::Type(_)
            | E::Default(_)
            | E::QualifiedAccess { .. }
            | E::Use { .. }
            | E::Break
            | E::Continue
            | E::AssocTypeDecl { .. } => {}
            E::Noop(a)
            | E::Module(_, a)
            | E::Spread(a)
            | E::Return(a)
            | E::ImplicitReturn(a)
            | E::Raise(a)
            | E::Panic(a)
            | E::Yield(a)
            | E::YieldFrom(a)
            | E::Try(a)
            | E::TypeOf(a)
            | E::Comptime(a)
            | E::OptionalAccess(a, _)
            | E::Negate(a)
            | E::Not(a)
            | E::LogicalNot(a)
            | E::Positive(a)
            | E::Expr(a)
            | E::Group(a)
            | E::ExprStatement(a)
            | E::Statement(a)
            | E::Readonly(a)
            | E::Done(a)
            | E::NamedArg(_, a)
            | E::Method(_, a)
            | E::Member(a)
            | E::Access(a, _) => f(a),
            E::Argument { ty, .. } => {
                if let Some(ty) = ty {
                    f(ty);
                }
            }
            E::TypeFn { params, ret, .. } => {
                f(params);
                f(ret);
            }
            E::AttrDecl { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                f(body);
            }
            E::DeriveDecl { args, returns, body, .. } | E::FnMacroDecl { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                f(body);
            }
            E::Quote { parts, .. } => {
                for part in parts {
                    match part {
                        QuotePart::Lit(_) => {}
                        QuotePart::Splice(e) | QuotePart::Repeat { list: e, .. } => f(e),
                    }
                }
            }
            E::TypeApp { args, .. } | E::TypeProjection { args, .. } | E::MacroCall { args, .. } => {
                args.iter_mut().for_each(f)
            }
            E::Coalesce(a, b)
            | E::Cast(a, b)
            | E::Add(a, b)
            | E::Sub(a, b)
            | E::Mul(a, b)
            | E::Div(a, b)
            | E::Mod(a, b)
            | E::Pow(a, b)
            | E::Shl(a, b)
            | E::Shr(a, b)
            | E::Xor(a, b)
            | E::And(a, b)
            | E::BitAnd(a, b)
            | E::Or(a, b)
            | E::BitOr(a, b)
            | E::Eq(a, b)
            | E::Neq(a, b)
            | E::Leq(a, b)
            | E::Geq(a, b)
            | E::Le(a, b)
            | E::Gt(a, b)
            | E::Assignment(a, b)
            | E::CompoundAssign(a, _, b) => {
                f(a);
                f(b);
            }
            E::Resume(a, b) | E::Index(a, b) => {
                f(a);
                if let Some(b) = b {
                    f(b);
                }
            }
            E::Adjust { target, .. } => f(target),
            E::Range { start, end, .. } => {
                f(start);
                f(end);
            }
            E::Array(items)
            | E::Fragment(items)
            | E::Block(items)
            | E::Program(items)
            | E::Tuple(items)
            | E::If(items)
            | E::ComptimeIf(items) => items.iter_mut().for_each(f),
            E::Defer { body, .. } | E::Region { body, .. } => f(body),
            E::Dict(fields) => fields.iter_mut().for_each(|field| f(&mut field.value)),
            E::StaticDecl { ty, init, .. } => {
                if let Some(ty) = ty {
                    f(ty);
                }
                f(init);
            }
            E::ExternBlock { declarations, .. } => {
                for decl in declarations {
                    f(&mut decl.args);
                    if let Some(r) = &mut decl.returns {
                        f(r);
                    }
                }
            }
            E::Function { args, returns, body, .. } => {
                f(args);
                if let Some(r) = returns {
                    f(r);
                }
                if let Some(body) = body {
                    f(body);
                }
            }
            E::Branch(cond, body) => {
                if let Some(cond) = cond {
                    f(cond);
                }
                f(body);
            }
            E::Call { name, args } | E::Instantiate(name, args) => {
                f(name);
                if let Some(args) = args {
                    args.iter_mut().for_each(f);
                }
            }
            E::Loop { identifier, iterable, body, .. } => {
                if let Some(id) = identifier {
                    f(id);
                }
                f(iterable);
                f(body);
            }
            E::IfLet { scrutinee, then_arm, else_arm } => {
                f(scrutinee);
                f(&mut then_arm.body);
                f(&mut else_arm.body);
            }
            E::WhileLet { scrutinee, then_arm, on_miss } => {
                f(scrutinee);
                f(&mut then_arm.body);
                f(&mut on_miss.body);
            }
            E::Variable(_, ty) => {
                if let Some(ty) = ty {
                    f(ty);
                }
            }
            E::Constant(a, b, ..) => {
                f(a);
                if let Some(b) = b {
                    f(b);
                }
            }
            E::LetDestructure { rhs, .. } => f(rhs),
            E::Class { fields, .. } => fields.iter_mut().for_each(f),
            E::Implementation { methods, .. }
            | E::TypeClass { methods, .. } => methods.iter_mut().for_each(f),
            E::TypeClassImpl { args, methods, .. } => {
                args.iter_mut().for_each(&mut *f);
                methods.iter_mut().for_each(f);
            }
            E::Field { name, ty, init, .. } => {
                f(name);
                f(ty);
                if let Some(init) = init {
                    f(init);
                }
            }
            E::TypeAlias { ty, .. } | E::Forall { ty, .. } | E::AssocTypeDef { ty, .. } => f(ty),
            E::TestCase { name, body } => {
                f(name);
                f(body);
            }
            // Not this module's code: it runs in the expansion program.
            E::ComptimeBlock(_) => {}
            E::EnumDecl { variants, .. } => variants.iter_mut().for_each(f),
            E::ExternStruct(decl) => decl.fields.iter_mut().for_each(|(_, ty)| f(ty)),
            E::EnumVariant { payload, discriminant, .. } => {
                match payload {
                    EnumVariantPayload::Unit => {}
                    EnumVariantPayload::Tuple(items) => items.iter_mut().for_each(&mut *f),
                    EnumVariantPayload::Record(fields) => {
                        fields.iter_mut().for_each(|field| f(&mut field.value))
                    }
                }
                if let Some(d) = discriminant {
                    f(d);
                }
            }
            E::Construct { fields, .. } => match fields {
                EnumConstructPayload::Unit | EnumConstructPayload::Empty => {}
                EnumConstructPayload::Tuple(items) => items.iter_mut().for_each(f),
                EnumConstructPayload::Record(fields) => {
                    fields.iter_mut().for_each(|field| f(&mut field.value))
                }
            },
            E::Match { scrutinee, arms } => {
                f(scrutinee);
                arms.iter_mut().for_each(|arm| f(&mut arm.body));
            }
            E::Lambda { args, body, .. } => {
                f(args);
                f(body);
            }
        }
    }
}

/// Move every span in `node` and below `delta` bytes later: node spans and
/// the ones [`Expression::for_each_child_mut`] does not reach (patterns,
/// contracts, effects, `where` arguments).
pub fn shift_spans(node: &mut Output<'_>, delta: usize) {
    shift_span(&mut node.0, delta);
    node.1.shift_own_spans(delta);
    node.1.for_each_child_mut(&mut |child| shift_spans(child, delta));
}

fn shift_span(span: &mut SimpleSpan, delta: usize) {
    *span = SimpleSpan::from(span.start + delta..span.end + delta);
}

fn shift_pattern(pattern: &mut PatternOutput<'_>, delta: usize) {
    shift_span(&mut pattern.0, delta);
    if let Pattern::Constructor { payload, .. } = &mut pattern.1 {
        match payload {
            PatternPayload::Unit => {}
            PatternPayload::Tuple(parts) => parts.iter_mut().for_each(|p| shift_pattern(p, delta)),
            PatternPayload::Record(fields) => fields.iter_mut().for_each(|f| shift_pattern(&mut f.pattern, delta)),
        }
    }
}

fn shift_contracts(contracts: &mut [Contract<'_>], delta: usize) {
    for c in contracts {
        shift_span(&mut c.span, delta);
        shift_spans(&mut c.expr, delta);
    }
}

fn shift_where(constraints: &mut [WhereConstraint<'_>], delta: usize) {
    for c in constraints {
        c.args.iter_mut().for_each(|a| shift_spans(a, delta));
    }
}

impl Expression<'_> {
    /// [`shift_spans`] for what is not a child node. No `_` arm: a new
    /// variant with a span outside its child nodes must shift it here.
    fn shift_own_spans(&mut self, delta: usize) {
        use Expression as E;
        match self {
            E::AttrDecl { where_constraints, .. } => shift_where(where_constraints, delta),
            // The walkers skip its body.
            E::ComptimeBlock(body) => shift_spans(body, delta),
            E::Function { where_constraints, effects, contracts, .. } => {
                shift_where(where_constraints, delta);
                if let Some(effects) = effects {
                    shift_span(&mut effects.span, delta);
                }
                shift_contracts(contracts, delta);
            }
            E::Loop { contracts, .. } => shift_contracts(contracts, delta),
            E::Class { invariants, .. } => shift_contracts(invariants, delta),
            E::IfLet { then_arm, else_arm, .. } => {
                shift_pattern(&mut then_arm.pattern, delta);
                shift_pattern(&mut else_arm.pattern, delta);
            }
            E::WhileLet { then_arm, on_miss, .. } => {
                shift_pattern(&mut then_arm.pattern, delta);
                shift_pattern(&mut on_miss.pattern, delta);
            }
            E::Match { arms, .. } => arms.iter_mut().for_each(|arm| shift_pattern(&mut arm.pattern, delta)),
            E::Noop(..)
            | E::Integer(..)
            | E::Float(..)
            | E::String(..)
            | E::Bool(..)
            | E::Module(..)
            | E::Argument { .. }
            | E::Spread(..)
            | E::TypeFn { .. }
            | E::DeriveDecl { .. }
            | E::FnMacroDecl { .. }
            | E::MacroCall { .. }
            | E::Quote { .. }
            | E::Identifier(..)
            | E::Type(..)
            | E::TypeApp { .. }
            | E::TypeProjection { .. }
            | E::Return(..)
            | E::ImplicitReturn(..)
            | E::Raise(..)
            | E::Panic(..)
            | E::Yield(..)
            | E::YieldFrom(..)
            | E::Resume(..)
            | E::Try(..)
            | E::Coalesce(..)
            | E::Cast(..)
            | E::TypeOf(..)
            | E::Comptime(..)
            | E::OptionalAccess(..)
            | E::Negate(..)
            | E::Not(..)
            | E::LogicalNot(..)
            | E::Positive(..)
            | E::Default(..)
            | E::CompoundAssign(..)
            | E::Adjust { .. }
            | E::Add(..)
            | E::Sub(..)
            | E::Mul(..)
            | E::Div(..)
            | E::Mod(..)
            | E::Pow(..)
            | E::Shl(..)
            | E::Shr(..)
            | E::Xor(..)
            | E::And(..)
            | E::BitAnd(..)
            | E::Or(..)
            | E::BitOr(..)
            | E::Eq(..)
            | E::Neq(..)
            | E::Leq(..)
            | E::Geq(..)
            | E::Le(..)
            | E::Gt(..)
            | E::Range { .. }
            | E::Array(..)
            | E::Expr(..)
            | E::Group(..)
            | E::ExprStatement(..)
            | E::Statement(..)
            | E::Fragment(..)
            | E::Block(..)
            | E::Program(..)
            | E::Defer { .. }
            | E::Region { .. }
            | E::Assignment(..)
            | E::Tuple(..)
            | E::Dict(..)
            | E::Index(..)
            | E::Readonly(..)
            | E::QualifiedAccess { .. }
            | E::StaticDecl { .. }
            | E::Done(..)
            | E::Use { .. }
            | E::ExternBlock { .. }
            | E::Branch(..)
            | E::If(..)
            | E::ComptimeIf(..)
            | E::Call { .. }
            | E::NamedArg(..)
            | E::Break
            | E::Continue
            | E::Variable(..)
            | E::Constant(..)
            | E::LetDestructure { .. }
            | E::Implementation { .. }
            | E::Field { .. }
            | E::Method(..)
            | E::Member(..)
            | E::Access(..)
            | E::Instantiate(..)
            | E::TypeAlias { .. }
            | E::TestCase { .. }
            | E::EnumDecl { .. }
            | E::ExternStruct(..)
            | E::EnumVariant { .. }
            | E::Construct { .. }
            | E::Forall { .. }
            | E::TypeClass { .. }
            | E::TypeClassImpl { .. }
            | E::AssocTypeDecl { .. }
            | E::AssocTypeDef { .. }
            | E::Lambda { .. } => {}
        }
    }
}

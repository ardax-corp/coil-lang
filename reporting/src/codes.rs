//! Stable diagnostic error codes for coil.

/// Stable machine-readable diagnostic code.
///
/// Codes are grouped by family:
/// - `E00xx` — parse / syntax
/// - `E01xx` — name resolution & types
/// - `E02xx` — enums / match / constructs
/// - `E03xx` — format strings & builtins
/// - `E04xx` — aggregates / records / FFI tags
/// - `E08xx` — codegen
/// - `E09xx` — CLI / I/O / archive
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    ParseError,

    UnknownValue,
    UnknownFunction,
    TypeMismatch,
    InfiniteType,
    NotAFunction,
    TooManyArguments,
    UndeclaredAssignment,
    InvalidAssignment,
    VariableRedeclaration,
    ConstantRedeclaration,
    UnknownType,
    ReturnMismatch,
    YieldOutsideAsync,
    ResumeTypeMismatch,
    InvalidTry,
    InvalidCoalesce,
    InvalidOptionalAccess,
    ConflictingErrorType,
    GenericTypeError,
    /// No overload of a function accepts the given argument count.
    WrongArity,
    /// Two overloads of the same function have conflicting arities.
    DuplicateOverload,
    /// A function name used in value position is ambiguous among overloads.
    AmbiguousOverload,

    /// `use path::*` — wildcards are banned; prelude is auto-imported instead.
    WildcardImport,

    /// Code after a diverging statement (`return` / `raise` / `panic` / infinite loop).
    UnreachableCode,
    /// `defer` that cannot run on function exit (dominated by / inside infinite loop).
    DeferNeverRuns,
    /// A single expression is nested deep enough to risk overflowing the
    /// compiler's own native stack (typecheck or codegen recursion) — not to
    /// be confused with [`Self::UnboundedRecursion`], which is about the
    /// *compiled program's* runtime call stack.
    ExpressionNestingTooDeep,
    /// Invalid `fn drop(self)` (wrong owner, arity, static, duplicate, …).
    InvalidDrop,
    /// Generic `fn` taken as a value when a type parameter is nested in its
    /// signature (`Vec<T>`, `Option<T>`, tuples, classes). Not supported yet:
    /// call it directly or wrap it in a lambda at a concrete type. Also a
    /// non-curried generic `fn` held as a polymorphic value and called with
    /// more arguments than it declares (its result at a function type).
    UnsupportedGenericFnValue,
    /// Private field or inherent method used outside its type's `impl`.
    PrivateMember,
    /// Call to a deprecated function (warning; the help names the replacement).
    Deprecated,
    /// `byte` arithmetic whose result wraps modulo 256 (warning).
    ByteWrap,
    /// A shift count known at compile time is outside `0..=63`.
    ShiftCountOutOfRange,
    /// A type-only `let x: T;` of a non-scalar type read where it may not
    /// have been assigned yet.
    UnassignedLocal,
    /// Two `use` imports bind the same local name to different items.
    DuplicateImport,
    /// A `const` initializer that cannot be evaluated at compile time: it
    /// has effects, panics, runs out of budget, or its value holds a
    /// function, handle or other value with no compile-time form.
    ConstNotComputable,
    /// `--comptime-refresh` computed a cached compile-time result again
    /// and it differs from the cached one (a note, not an error).
    ComptimeResultChanged,
    /// An expression statement drops a `Result` (warning; `let _ = …;`
    /// discards one on purpose).
    UnusedResult,
    /// An `if` whose value is used (`let x = if c { 1 } else { 2 };`) has
    /// no `else`: there is no value on the false path.
    IfWithoutElse,
    ComptimeFoldBudget,
    /// A function states an escape fact (`#[noescape(x)]`, `#[fresh]`)
    /// that the inferred escape facts do not support.
    EscapeMismatch,
    /// Retired: `region { … }` blocks were removed (reference counts free
    /// garbage at its last use).
    RegionEscape,
    /// A write copies an object another name shares (copy-on-write).
    CowCopy,
    /// A write lands on a temporary copy and is dropped.
    CowDroppedWrite,
    /// A closure assigns a `use (mut x)` capture: the outer local keeps
    /// its value.
    CaptureAssign,
    /// `symbol::fn_key` read outside a function body, or not called.
    FnKeyOutsideFunction,
    /// A generic function that calls `symbol::fn_key()` used as a value.
    KeyedGenericFnValue,
    /// `return`, `raise`, `?`, or a `break` / `continue` that would leave
    /// the body, inside a `defer`.
    ExitInDefer,
    /// Retired: a `defer` runs at the end of its block, so one in a loop
    /// body runs every iteration.
    DeferInLoop,
    /// A local `Stream` the body opens is never closed or handed on.
    UnclosedStream,
    /// A `mut` borrow's source is shared or replaced while the borrow lives.
    BorrowConflict,
    /// `mut` where it borrows nothing: outside a `let` / `for` binding, or
    /// of a value that is copied (a scalar).
    MisplacedMut,
    /// A view value stored, captured, nested in another type or returned
    /// where it would outlive the borrows it holds.
    ViewEscape,
    /// A `defer` body assigns a capture that is gone when it runs: a copy
    /// (`use (x)`), or a local of the block the defer ends.
    DeferAssignsCapture,
    /// A bare `m(args)` that names only a trait method: write `x.m(rest)`
    /// or `Trait::m(args)`.
    BareTraitCall,
    /// Modules that import each other, directly or through others
    /// (`a -> b -> a`): each module is checked after those it imports.
    ImportCycle,
    /// A `break` or `continue` outside every loop of its own function (a
    /// lambda body is a function of its own).
    JumpOutsideLoop,
    /// A `comptime if` condition (or a `target::` call) that cannot be
    /// decided from the build target's facts, or a `comptime if` where no
    /// item or statement may stand.
    TargetGate,
    CoveredCheck,

    DuplicateEnum,
    DuplicateConstructor,
    UnknownEnum,
    UnknownVariant,
    ConstructorArity,
    PayloadShapeMismatch,
    MissingField,
    UnknownField,
    DuplicateField,
    NonExhaustiveMatch,
    UnreachableArm,
    UnknownConstructorPattern,
    AmbiguousField,
    /// `#[repr(...)]` / `=` scalar enum is invalid (mixed backing, missing `=`).
    InvalidEnumRepr,
    /// Two scalar enum cases share the same backing value.
    DuplicateEnumDiscriminant,
    /// More than one `default` catch-all in a match.
    MultipleMatchCatchall,
    /// `_` used as a whole match arm; catch-all is `default` only.
    UnderscoreMatchArm,

    FormatSpecifierMismatch,
    FormatArityMismatch,

    IndexOutOfBounds,
    CannotIndex,
    ArrayElementMismatch,
    InvalidFfiType,
    DeclareArity,
    InvokeArity,
    /// Running a program (`process`) without `--allow-exec`.
    HostExecDenied,
    /// `env::exit` without `--allow-exit`.
    HostExitDenied,
    /// Retired: `Stream.attach` without `--allow-attach` (both removed).
    HostAttachDenied,
    /// FFI process-exec symbol without `--allow-ffi-exec`.
    HostFfiExecDenied,
    /// `dload` of a const stem that is not granted (or a libc alias).
    HostDloadDenied,
    /// `dload` path is not a compile-time string (would leak the runtime allowlist).
    HostDloadNonConst,
    /// Length-changing method (`push` / `insert` / …) on a fixed `[T; N]`.
    FixedArrayGrow,
    /// A function's effects are not all in its `pure fn` / `uses {…}`
    /// declaration (or its trait method's).
    EffectMismatch,
    /// A host call reachable from `main` / tests needs `--allow-read`,
    /// `--allow-write`, `--allow-net` or `--allow-env`.
    HostCapDenied,
    /// A `#[no_alloc]` function allocates, counts, copies on write, frees,
    /// or calls code that may.
    NoAllocViolation,
    /// `#[memory(...)]`: an unknown strategy, one outside the entry
    /// module's `fn main`, or one that disagrees with `--memory`.
    MemoryStrategy,

    UnknownExpression,
    CodegenError,
    /// Retired: recursion depth no longer needs a proof (stack need is checked at run time).
    UnboundedRecursion,
    /// Retired: stack need is checked at run time, not estimated at compile time.
    StackDepthExceeded,
    /// Monomorphization per-fn or total cap was hit; extra specs were not emitted.
    MonomorphizeCap,
    /// Auto-par / call-bag refused on a shared escape; lock this resource (F3).
    ParLockHint,
    /// `#[cold]` together with `#[inline]` or `#[hot]` on one function.
    ConflictingOptHints,
    /// An `#[inline]` function whose direct call cannot be spliced.
    InlineRefused,
    /// A two-word value boxed where no layout can keep its two words: a
    /// shared body's parameter, an existential pack, a `forall` function
    /// value's argument, or a class field typed by a class parameter.
    BoxedResidue,

    IoError,
    ArchiveVersionMismatch,
    InvalidCliFlags,
    MissingInputFile,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ParseError => "E0001",
            Self::UnknownValue => "E0100",
            Self::UnknownFunction => "E0101",
            Self::TypeMismatch => "E0102",
            Self::InfiniteType => "E0103",
            Self::NotAFunction => "E0104",
            Self::TooManyArguments => "E0105",
            Self::UndeclaredAssignment => "E0106",
            Self::InvalidAssignment => "E0107",
            Self::VariableRedeclaration => "E0108",
            Self::ConstantRedeclaration => "E0109",
            Self::UnknownType => "E0110",
            Self::ReturnMismatch => "E0111",
            Self::YieldOutsideAsync => "E0112",
            Self::ResumeTypeMismatch => "E0113",
            Self::InvalidTry => "E0114",
            Self::InvalidCoalesce => "E0115",
            Self::InvalidOptionalAccess => "E0116",
            Self::ConflictingErrorType => "E0117",
            Self::GenericTypeError => "E0119",
            Self::WrongArity => "E0120",
            Self::DuplicateOverload => "E0121",
            Self::AmbiguousOverload => "E0122",
            Self::WildcardImport => "E0124",
            Self::UnreachableCode => "E0118",
            Self::DeferNeverRuns => "E0123",
            Self::ExpressionNestingTooDeep => "E0125",
            Self::InvalidDrop => "E0126",
            Self::UnsupportedGenericFnValue => "E0127",
            Self::PrivateMember => "E0128",
            Self::Deprecated => "E0129",
            Self::ByteWrap => "E0130",
            Self::ShiftCountOutOfRange => "E0131",
            Self::UnassignedLocal => "E0132",
            Self::DuplicateImport => "E0133",
            Self::ConstNotComputable => "E0134",
            Self::ComptimeResultChanged => "E0135",
            Self::UnusedResult => "E0136",
            Self::IfWithoutElse => "E0137",
            Self::ComptimeFoldBudget => "E0138",
            Self::EscapeMismatch => "E0139",
            Self::RegionEscape => "E0140",
            Self::CowCopy => "E0141",
            Self::CowDroppedWrite => "E0142",
            Self::CaptureAssign => "E0143",
            Self::FnKeyOutsideFunction => "E0144",
            Self::KeyedGenericFnValue => "E0145",
            Self::ExitInDefer => "E0146",
            Self::DeferInLoop => "E0147",
            Self::UnclosedStream => "E0148",
            Self::BorrowConflict => "E0149",
            Self::MisplacedMut => "E0150",
            Self::ViewEscape => "E0151",
            Self::DeferAssignsCapture => "E0152",
            Self::BareTraitCall => "E0153",
            Self::ImportCycle => "E0154",
            Self::JumpOutsideLoop => "E0155",
            Self::TargetGate => "E0156",
            Self::CoveredCheck => "E0157",
            Self::DuplicateEnum => "E0200",
            Self::DuplicateConstructor => "E0201",
            Self::UnknownEnum => "E0202",
            Self::UnknownVariant => "E0203",
            Self::ConstructorArity => "E0204",
            Self::PayloadShapeMismatch => "E0205",
            Self::MissingField => "E0206",
            Self::UnknownField => "E0207",
            Self::DuplicateField => "E0208",
            Self::NonExhaustiveMatch => "E0209",
            Self::UnreachableArm => "E0210",
            Self::UnknownConstructorPattern => "E0211",
            Self::AmbiguousField => "E0212",
            Self::InvalidEnumRepr => "E0213",
            Self::DuplicateEnumDiscriminant => "E0214",
            Self::MultipleMatchCatchall => "E0215",
            Self::UnderscoreMatchArm => "E0216",
            Self::FormatSpecifierMismatch => "E0300",
            Self::FormatArityMismatch => "E0301",
            Self::IndexOutOfBounds => "E0400",
            Self::CannotIndex => "E0401",
            Self::ArrayElementMismatch => "E0402",
            Self::InvalidFfiType => "E0403",
            Self::DeclareArity => "E0404",
            Self::InvokeArity => "E0405",
            Self::HostExecDenied => "E0406",
            Self::HostExitDenied => "E0407",
            Self::HostAttachDenied => "E0408",
            Self::HostFfiExecDenied => "E0409",
            Self::HostDloadDenied => "E0410",
            Self::HostDloadNonConst => "E0411",
            Self::FixedArrayGrow => "E0412",
            Self::EffectMismatch => "E0413",
            Self::HostCapDenied => "E0414",
            Self::NoAllocViolation => "E0415",
            Self::MemoryStrategy => "E0416",
            Self::UnknownExpression => "E0800",
            Self::CodegenError => "E0801",
            Self::UnboundedRecursion => "E0802",
            Self::StackDepthExceeded => "E0803",
            Self::MonomorphizeCap => "E0804",
            Self::ParLockHint => "E0805",
            Self::ConflictingOptHints => "E0806",
            Self::InlineRefused => "E0807",
            Self::BoxedResidue => "E0808",
            Self::IoError => "E0900",
            Self::ArchiveVersionMismatch => "E0901",
            Self::InvalidCliFlags => "E0902",
            Self::MissingInputFile => "E0903",
        }
    }

    /// Numeric form for LSP `Diagnostic.code` (number variant).
    pub fn as_number(self) -> i32 {
        let s = self.as_str();
        s.trim_start_matches('E').parse().unwrap_or(0)
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::ParseError => "parse error",
            Self::UnknownValue => "cannot find value in this scope",
            Self::UnknownFunction => "cannot find function",
            Self::TypeMismatch => "type mismatch",
            Self::InfiniteType => "infinite type",
            Self::NotAFunction => "not a function",
            Self::TooManyArguments => "too many arguments",
            Self::UndeclaredAssignment => "assignment to undeclared variable",
            Self::InvalidAssignment => "invalid assignment target",
            Self::VariableRedeclaration => "variable redeclaration",
            Self::ConstantRedeclaration => "constant redeclaration",
            Self::UnknownType => "unknown type",
            Self::ReturnMismatch => "return type mismatch",
            Self::YieldOutsideAsync => "yield outside gen fn",
            Self::ResumeTypeMismatch => "resume type mismatch",
            Self::InvalidTry => "invalid try operator",
            Self::InvalidCoalesce => "invalid coalesce operator",
            Self::InvalidOptionalAccess => "invalid optional access",
            Self::ConflictingErrorType => "conflicting error types",
            Self::GenericTypeError => "type error",
            Self::WrongArity => "no matching overload for argument count",
            Self::DuplicateOverload => "duplicate overload: conflicting arities",
            Self::AmbiguousOverload => "ambiguous overload in value position",
            Self::WildcardImport => "wildcard import is not allowed",
            Self::UnreachableCode => "unreachable code",
            Self::DeferNeverRuns => "defer will never run on function exit",
            Self::ExpressionNestingTooDeep => "expression nested too deeply for the compiler",
            Self::InvalidDrop => "invalid drop method",
            Self::UnsupportedGenericFnValue => "generic function value with a nested type parameter",
            Self::PrivateMember => "private member is not accessible",
            Self::Deprecated => "deprecated function",
            Self::ByteWrap => "byte arithmetic wraps",
            Self::ShiftCountOutOfRange => "shift count out of range",
            Self::UnassignedLocal => "local read before it is assigned",
            Self::DuplicateImport => "local name imported twice",
            Self::ConstNotComputable => "const value cannot be computed at compile time",
            Self::ComptimeResultChanged => "compile-time result changed on refresh",
            Self::UnusedResult => "unused `Result` value",
            Self::IfWithoutElse => "`if` used as a value has no `else`",
            Self::ComptimeFoldBudget => "call too long to compute while compiling without `comptime`",
            Self::EscapeMismatch => "stated escape fact does not hold",
            Self::RegionEscape => "object made in a region leaves it",
            Self::CowCopy => "write copies a shared object",
            Self::CowDroppedWrite => "write to a temporary copy is dropped",
            Self::CaptureAssign => "assignment to a captured local stays in the closure",
            Self::FnKeyOutsideFunction => "`fn_key()` outside a function body",
            Self::KeyedGenericFnValue => "generic function using `fn_key()` used as a value",
            Self::ExitInDefer => "`defer` body leaves its block",
            Self::DeferInLoop => "`defer` inside a loop runs once",
            Self::UnclosedStream => "local `Stream` is never closed",
            Self::BorrowConflict => "borrowed object shared or replaced while the borrow lives",
            Self::MisplacedMut => "`mut` borrows nothing here",
            Self::ViewEscape => "view value outlives its borrows",
            Self::DeferAssignsCapture => "`defer` assigns a variable that is gone when it runs",
            Self::BareTraitCall => "a trait method called as a free function",
            Self::ImportCycle => "modules import each other",
            Self::JumpOutsideLoop => "`break` or `continue` outside a loop",
            Self::TargetGate => "`comptime if` cannot be decided for the target",
            Self::CoveredCheck => "a contract already decides this check",
            Self::DuplicateEnum => "duplicate enum",
            Self::DuplicateConstructor => "duplicate constructor",
            Self::UnknownEnum => "unknown enum",
            Self::UnknownVariant => "unknown variant",
            Self::ConstructorArity => "constructor arity mismatch",
            Self::PayloadShapeMismatch => "payload shape mismatch",
            Self::MissingField => "missing field",
            Self::UnknownField => "unknown field",
            Self::DuplicateField => "duplicate field",
            Self::NonExhaustiveMatch => "non-exhaustive match",
            Self::UnreachableArm => "unreachable match arm",
            Self::UnknownConstructorPattern => "unknown constructor in pattern",
            Self::AmbiguousField => "ambiguous field access",
            Self::InvalidEnumRepr => "invalid scalar enum representation",
            Self::DuplicateEnumDiscriminant => "duplicate scalar enum discriminant",
            Self::MultipleMatchCatchall => "multiple match catch-all arms",
            Self::UnderscoreMatchArm => "`_` is not a match catch-all",
            Self::FormatSpecifierMismatch => "format specifier type mismatch",
            Self::FormatArityMismatch => "format argument count mismatch",
            Self::IndexOutOfBounds => "index out of bounds",
            Self::CannotIndex => "cannot index non-aggregate",
            Self::ArrayElementMismatch => "array element type mismatch",
            Self::InvalidFfiType => "invalid FFI type",
            Self::DeclareArity => "declare argument mismatch",
            Self::InvokeArity => "invoke argument mismatch",
            Self::HostExecDenied => "running a program is not granted",
            Self::HostExitDenied => "env::exit is not granted",
            Self::HostAttachDenied => "Stream.attach is not granted",
            Self::HostFfiExecDenied => "FFI process-exec is not granted",
            Self::HostDloadDenied => "dload stem is not granted",
            Self::HostDloadNonConst => "dload path must be a string literal",
            Self::FixedArrayGrow => "[T; N] cannot grow",
            Self::EffectMismatch => "effects exceed the declaration",
            Self::HostCapDenied => "host call needs a capability that was not granted",
            Self::NoAllocViolation => "a `#[no_alloc]` function allocates or may",
            Self::MemoryStrategy => "the program's memory strategy is not one it can use",
            Self::UnknownExpression => "unknown expression in codegen",
            Self::CodegenError => "codegen error",
            Self::UnboundedRecursion => "unbounded recursion depth",
            Self::StackDepthExceeded => "stack depth exceeds the limit",
            Self::MonomorphizeCap => "generic call uses the shared body (polymorphic recursion or clone budget)",
            Self::ParLockHint => "parallelization hint: lock a shared escape",
            Self::ConflictingOptHints => "`#[cold]` cannot be combined with `#[inline]` or `#[hot]`",
            Self::InlineRefused => "an `#[inline]` function is not inlined",
            Self::BoxedResidue => "a two-word value is boxed where its layout cannot keep two words",
            Self::IoError => "I/O error",
            Self::ArchiveVersionMismatch => "bytecode archive version mismatch",
            Self::InvalidCliFlags => "invalid CLI flags",
            Self::MissingInputFile => "missing input file",
        }
    }
}

impl std::fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exhaustive list — adding a variant without updating this match fails to compile.
    fn all_error_codes() -> Vec<ErrorCode> {
        use ErrorCode::*;
        let sample = ParseError;
        match sample {
            ParseError
            | UnknownValue
            | UnknownFunction
            | TypeMismatch
            | InfiniteType
            | NotAFunction
            | TooManyArguments
            | UndeclaredAssignment
            | InvalidAssignment
            | VariableRedeclaration
            | ConstantRedeclaration
            | UnknownType
            | ReturnMismatch
            | YieldOutsideAsync
            | ResumeTypeMismatch
            | InvalidTry
            | InvalidCoalesce
            | InvalidOptionalAccess
            | ConflictingErrorType
            | GenericTypeError
            | WrongArity
            | DuplicateOverload
            | AmbiguousOverload
            | WildcardImport
            | UnreachableCode
            | DeferNeverRuns
            | ExpressionNestingTooDeep
            | InvalidDrop
            | UnsupportedGenericFnValue
            | PrivateMember
            | Deprecated
            | ByteWrap
            | ShiftCountOutOfRange
            | UnassignedLocal
            | DuplicateImport
            | ConstNotComputable
            | ComptimeResultChanged
            | UnusedResult
            | IfWithoutElse
            | ComptimeFoldBudget
            | EscapeMismatch
            | RegionEscape
            | CowCopy
            | CowDroppedWrite
            | CaptureAssign
            | FnKeyOutsideFunction
            | KeyedGenericFnValue
            | ExitInDefer
            | DeferInLoop
            | UnclosedStream
            | BorrowConflict
            | MisplacedMut
            | ViewEscape
            | DeferAssignsCapture
            | BareTraitCall
            | ImportCycle
            | JumpOutsideLoop
            | TargetGate
            | CoveredCheck
            | DuplicateEnum
            | DuplicateConstructor
            | UnknownEnum
            | UnknownVariant
            | ConstructorArity
            | PayloadShapeMismatch
            | MissingField
            | UnknownField
            | DuplicateField
            | NonExhaustiveMatch
            | UnreachableArm
            | UnknownConstructorPattern
            | AmbiguousField
            | InvalidEnumRepr
            | DuplicateEnumDiscriminant
            | MultipleMatchCatchall
            | UnderscoreMatchArm
            | FormatSpecifierMismatch
            | FormatArityMismatch
            | IndexOutOfBounds
            | CannotIndex
            | ArrayElementMismatch
            | InvalidFfiType
            | DeclareArity
            | InvokeArity
            | HostExecDenied
            | HostExitDenied
            | HostAttachDenied
            | HostFfiExecDenied
            | HostDloadDenied
            | HostDloadNonConst
            | FixedArrayGrow
            | EffectMismatch
            | HostCapDenied
            | NoAllocViolation
            | MemoryStrategy
            | UnknownExpression
            | CodegenError
            | UnboundedRecursion
            | StackDepthExceeded
            | MonomorphizeCap
            | ParLockHint
            | ConflictingOptHints
            | InlineRefused
            | BoxedResidue
            | IoError
            | ArchiveVersionMismatch
            | InvalidCliFlags
            | MissingInputFile => {}
        }
        vec![
            ParseError,
            UnknownValue,
            UnknownFunction,
            TypeMismatch,
            InfiniteType,
            NotAFunction,
            TooManyArguments,
            UndeclaredAssignment,
            InvalidAssignment,
            VariableRedeclaration,
            ConstantRedeclaration,
            UnknownType,
            ReturnMismatch,
            YieldOutsideAsync,
            ResumeTypeMismatch,
            InvalidTry,
            InvalidCoalesce,
            InvalidOptionalAccess,
            ConflictingErrorType,
            GenericTypeError,
            WrongArity,
            DuplicateOverload,
            AmbiguousOverload,
            UnreachableCode,
            DeferNeverRuns,
            ExpressionNestingTooDeep,
            InvalidDrop,
            UnsupportedGenericFnValue,
            PrivateMember,
            Deprecated,
            ByteWrap,
            ShiftCountOutOfRange,
            UnassignedLocal,
            DuplicateImport,
            ConstNotComputable,
            ComptimeResultChanged,
            UnusedResult,
            IfWithoutElse,
            ComptimeFoldBudget,
            EscapeMismatch,
            RegionEscape,
            CowCopy,
            CowDroppedWrite,
            CaptureAssign,
            FnKeyOutsideFunction,
            KeyedGenericFnValue,
            ExitInDefer,
            DeferInLoop,
            UnclosedStream,
            BorrowConflict,
            MisplacedMut,
            ViewEscape,
            DeferAssignsCapture,
            BareTraitCall,
            ImportCycle,
            JumpOutsideLoop,
            TargetGate,
            CoveredCheck,
            DuplicateEnum,
            DuplicateConstructor,
            UnknownEnum,
            UnknownVariant,
            ConstructorArity,
            PayloadShapeMismatch,
            MissingField,
            UnknownField,
            DuplicateField,
            NonExhaustiveMatch,
            UnreachableArm,
            UnknownConstructorPattern,
            AmbiguousField,
            InvalidEnumRepr,
            DuplicateEnumDiscriminant,
            MultipleMatchCatchall,
            UnderscoreMatchArm,
            FormatSpecifierMismatch,
            FormatArityMismatch,
            IndexOutOfBounds,
            CannotIndex,
            ArrayElementMismatch,
            InvalidFfiType,
            DeclareArity,
            InvokeArity,
            HostExecDenied,
            HostExitDenied,
            HostAttachDenied,
            HostFfiExecDenied,
            HostDloadDenied,
            HostDloadNonConst,
            FixedArrayGrow,
            EffectMismatch,
            HostCapDenied,
            NoAllocViolation,
            MemoryStrategy,
            UnknownExpression,
            CodegenError,
            UnboundedRecursion,
            StackDepthExceeded,
            MonomorphizeCap,
            ParLockHint,
            ConflictingOptHints,
            InlineRefused,
            BoxedResidue,
            IoError,
            ArchiveVersionMismatch,
            InvalidCliFlags,
            MissingInputFile,
        ]
    }

    #[test]
    fn codes_are_unique_strings() {
        let all = all_error_codes();
        let mut seen = std::collections::HashSet::new();
        for c in &all {
            assert!(
                seen.insert(c.as_str()),
                "duplicate code string {}",
                c.as_str()
            );
            assert!(c.as_number() > 0, "{} should parse as positive", c.as_str());
            assert_eq!(c.to_string(), c.as_str());
            assert!(!c.description().is_empty());
        }
        assert_eq!(all.len(), seen.len());
    }

    #[test]
    fn display_matches_as_str_for_every_code() {
        for c in all_error_codes() {
            assert_eq!(format!("{c}"), c.as_str());
        }
    }
}

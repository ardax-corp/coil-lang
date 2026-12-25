//! SSA instructions for the numeric MIR subset.

use super::ty::MirTy;

/// SSA value name. Dense, function-local.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ValueId(pub u32);

impl ValueId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl std::fmt::Display for ValueId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "v{}", self.0)
    }
}

/// Basic-block id. Dense, function-local.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlockId(pub u32);

impl BlockId {
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

impl std::fmt::Display for BlockId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "bb{}", self.0)
    }
}

/// Named mutable source local (IL slot) during SSA construction.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalId(pub u32);

/// Typed immediate.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum MirConst {
    I64(i64),
    /// IEEE bits (Eq/Hash-friendly).
    F64(u64),
    Bool(bool),
}

impl MirConst {
    pub fn ty(self) -> MirTy {
        match self {
            Self::I64(_) => MirTy::I64,
            Self::F64(_) => MirTy::F64,
            Self::Bool(_) => MirTy::Bool,
        }
    }

    pub fn f64(v: f64) -> Self {
        Self::F64(v.to_bits())
    }

    #[allow(dead_code)]
    pub fn as_f64(self) -> Option<f64> {
        match self {
            Self::F64(b) => Some(f64::from_bits(b)),
            _ => None,
        }
    }
}

impl Eq for MirConst {}

impl std::hash::Hash for MirConst {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::mem::discriminant(self).hash(state);
        match *self {
            Self::I64(v) => v.hash(state),
            Self::F64(v) => v.hash(state),
            Self::Bool(v) => v.hash(state),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    BitAnd,
    BitOr,
    Xor,
    Shl,
    Shr,
    /// `**`: an int `**` traps on overflow and on a negative exponent, as
    /// the stack `Pow`.
    Pow,
}

impl MirBinOp {
    pub fn as_str(self, ty: MirTy) -> &'static str {
        match (self, ty.is_float()) {
            (Self::Add, false) => "iadd",
            (Self::Add, true) => "fadd",
            (Self::Sub, false) => "isub",
            (Self::Sub, true) => "fsub",
            (Self::Mul, false) => "imul",
            (Self::Mul, true) => "fmul",
            (Self::Div, false) => "idiv",
            (Self::Div, true) => "fdiv",
            (Self::Rem, false) => "irem",
            (Self::Rem, true) => "frem",
            (Self::BitAnd, _) => "iand",
            (Self::BitOr, _) => "ior",
            (Self::Xor, _) => "ixor",
            (Self::Shl, _) => "ishl",
            (Self::Shr, _) => "ishr",
            (Self::Pow, false) => "ipow",
            (Self::Pow, true) => "fpow",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<(Self, bool)> {
        Some(match s {
            "iadd" => (Self::Add, false),
            "fadd" => (Self::Add, true),
            "isub" => (Self::Sub, false),
            "fsub" => (Self::Sub, true),
            "imul" => (Self::Mul, false),
            "fmul" => (Self::Mul, true),
            "idiv" => (Self::Div, false),
            "fdiv" => (Self::Div, true),
            "irem" => (Self::Rem, false),
            "frem" => (Self::Rem, true),
            "iand" => (Self::BitAnd, false),
            "ior" => (Self::BitOr, false),
            "ixor" => (Self::Xor, false),
            "ishl" => (Self::Shl, false),
            "ishr" => (Self::Shr, false),
            "ipow" => (Self::Pow, false),
            "fpow" => (Self::Pow, true),
            _ => return None,
        })
    }

    /// `**` is a float or an `i64` op (no narrow int `**`).
    pub fn takes(self, ty: MirTy) -> bool {
        self != Self::Pow || ty.is_float() || ty.is_int()
    }

    pub fn requires_int(self) -> bool {
        matches!(
            self,
            Self::BitAnd | Self::BitOr | Self::Xor | Self::Shl | Self::Shr
        )
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirCmpOp {
    Lt,
    Le,
    Gt,
    Ge,
    Eq,
    Ne,
    /// `int` operands compared as unsigned 64-bit words: a negative value
    /// is above every non-negative one. `x <u n` with `n >= 0` is
    /// `0 <= x && x < n` in one compare (a range check). Never on floats.
    ULt,
    ULe,
    UGt,
    UGe,
}

impl MirCmpOp {
    pub fn as_str(self, float: bool) -> &'static str {
        match (self, float) {
            (Self::Lt, false) => "icmp.slt",
            (Self::Le, false) => "icmp.sle",
            (Self::Gt, false) => "icmp.sgt",
            (Self::Ge, false) => "icmp.sge",
            (Self::Eq, false) => "icmp.eq",
            (Self::Ne, false) => "icmp.ne",
            (Self::ULt, _) => "icmp.ult",
            (Self::ULe, _) => "icmp.ule",
            (Self::UGt, _) => "icmp.ugt",
            (Self::UGe, _) => "icmp.uge",
            (Self::Lt, true) => "fcmp.olt",
            (Self::Le, true) => "fcmp.ole",
            (Self::Gt, true) => "fcmp.ogt",
            (Self::Ge, true) => "fcmp.oge",
            (Self::Eq, true) => "fcmp.oeq",
            (Self::Ne, true) => "fcmp.une",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<(Self, bool)> {
        Some(match s {
            "icmp.slt" => (Self::Lt, false),
            "icmp.sle" => (Self::Le, false),
            "icmp.sgt" => (Self::Gt, false),
            "icmp.sge" => (Self::Ge, false),
            "icmp.eq" => (Self::Eq, false),
            "icmp.ne" => (Self::Ne, false),
            "icmp.ult" => (Self::ULt, false),
            "icmp.ule" => (Self::ULe, false),
            "icmp.ugt" => (Self::UGt, false),
            "icmp.uge" => (Self::UGe, false),
            "fcmp.olt" => (Self::Lt, true),
            "fcmp.ole" => (Self::Le, true),
            "fcmp.ogt" => (Self::Gt, true),
            "fcmp.oge" => (Self::Ge, true),
            "fcmp.oeq" => (Self::Eq, true),
            "fcmp.une" => (Self::Ne, true),
            _ => return None,
        })
    }

    /// An unsigned compare (`int` operands only).
    pub fn is_unsigned(self) -> bool {
        matches!(self, Self::ULt | Self::ULe | Self::UGt | Self::UGe)
    }

    /// The compare that holds exactly when `self` fails (on `int`s; a float
    /// compare with a NaN operand fails both ways).
    pub fn negate(self) -> Self {
        match self {
            Self::Lt => Self::Ge,
            Self::Le => Self::Gt,
            Self::Gt => Self::Le,
            Self::Ge => Self::Lt,
            Self::Eq => Self::Ne,
            Self::Ne => Self::Eq,
            Self::ULt => Self::UGe,
            Self::ULe => Self::UGt,
            Self::UGt => Self::ULe,
            Self::UGe => Self::ULt,
        }
    }

    /// The compare with its operands swapped: `a op b` is `b op.swap() a`.
    pub fn swap(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Gt => Self::Lt,
            Self::Ge => Self::Le,
            Self::ULt => Self::UGt,
            Self::ULe => Self::UGe,
            Self::UGt => Self::ULt,
            Self::UGe => Self::ULe,
            Self::Eq | Self::Ne => self,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirUnaryOp {
    Neg,
    Not,
}

/// A lane operand of a [`MirInst::ByteScan`] predicate.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum LaneVal {
    /// Byte `k` of stream `s` in lane `k`.
    Stream(u8),
    /// The same `i64` (an operand of the instruction) in every lane.
    Scalar(u8),
}

/// A [`MirInst::ByteScan`] predicate over 64 byte lanes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum LaneExpr {
    Const(bool),
    /// Integer compare of two lane values (bytes are `0..=255`).
    Cmp {
        op: MirCmpOp,
        lhs: LaneVal,
        rhs: LaneVal,
    },
    And(Box<LaneExpr>, Box<LaneExpr>),
    Or(Box<LaneExpr>, Box<LaneExpr>),
    Not(Box<LaneExpr>),
}

impl LaneExpr {
    /// `a & b`, folding constants, `a & a`, `a & !a`,
    /// `a & (!a | b)` (what a branch chain's masks look like), and on
    /// `&` chains `x & (x & y)` and a term against its negation.
    pub fn and(a: Self, b: Self) -> Self {
        match (a, b) {
            (Self::Const(false), _) | (_, Self::Const(false)) => Self::Const(false),
            (Self::Const(true), x) | (x, Self::Const(true)) => x,
            (a, b) if a == b => a,
            (a, b) if a.is_not_of(&b) => Self::Const(false),
            (a, Self::Or(x, y)) if x.is_not_of(&a) => Self::and(a, *y),
            (Self::Or(x, y), b) if x.is_not_of(&b) => Self::and(*y, b),
            (a, b) => {
                let (ca, cb) = (a.conjuncts(), b.conjuncts());
                if ca.iter().any(|x| cb.iter().any(|y| x.is_not_of(y))) {
                    return Self::Const(false);
                }
                if cb.iter().all(|y| ca.contains(y)) {
                    return a;
                }
                if ca.iter().all(|x| cb.contains(x)) {
                    return b;
                }
                Self::And(Box::new(a), Box::new(b))
            }
        }
    }

    /// The terms of an `&` chain (`self` alone when it is not one).
    fn conjuncts(&self) -> Vec<&Self> {
        match self {
            Self::And(x, y) => {
                let mut out = x.conjuncts();
                out.extend(y.conjuncts());
                out
            }
            e => vec![e],
        }
    }

    /// `terms` joined by `&`; `true` when empty.
    fn all(terms: &[&Self]) -> Self {
        terms.iter().fold(Self::Const(true), |acc, t| Self::and(acc, (*t).clone()))
    }

    /// `a | b`, folding constants, `a | a`, `a | !a`, `a | (!a & b)`,
    /// and the terms two `&` chains share: `(x & a) | (x & b)` is
    /// `x & (a | b)`, so the two ways out of a branch join back to `x`.
    pub fn or(a: Self, b: Self) -> Self {
        match (a, b) {
            (Self::Const(true), _) | (_, Self::Const(true)) => Self::Const(true),
            (Self::Const(false), x) | (x, Self::Const(false)) => x,
            (a, b) if a == b => a,
            (a, b) if a.is_not_of(&b) => Self::Const(true),
            (a, Self::And(x, y)) if x.is_not_of(&a) => Self::or(a, *y),
            (Self::And(x, y), b) if x.is_not_of(&b) => Self::or(*y, b),
            (a, b) => {
                let (ca, cb) = (a.conjuncts(), b.conjuncts());
                let shared: Vec<&Self> = ca.iter().copied().filter(|x| cb.contains(x)).collect();
                if shared.is_empty() {
                    return Self::Or(Box::new(a), Box::new(b));
                }
                let rest = |c: &[&Self]| Self::all(&c.iter().copied().filter(|x| !shared.contains(x)).collect::<Vec<_>>());
                Self::and(Self::all(&shared), Self::or(rest(&ca), rest(&cb)))
            }
        }
    }

    /// Whether one of `self` / `other` is the negation of the other
    /// (`!a`, or a compare with the opposite predicate).
    fn is_not_of(&self, other: &Self) -> bool {
        Self::not(self.clone()) == *other || Self::not(other.clone()) == *self
    }

    #[allow(clippy::should_implement_trait)]
    pub fn not(a: Self) -> Self {
        match a {
            Self::Const(b) => Self::Const(!b),
            Self::Not(x) => *x,
            Self::Cmp { op, lhs, rhs } => Self::Cmp { op: op.negate(), lhs, rhs },
            // De Morgan when it costs no nodes: `!(a | b)` with compares
            // on both sides is `!a & !b`, the shape the runtime's fast scans
            // match (a threaded `&&` chain's mask, #1976).
            Self::And(x, y) => {
                let size = 1 + x.size() + y.size();
                let pushed = Self::or(Self::not((*x).clone()), Self::not((*y).clone()));
                if pushed.size() <= size {
                    pushed
                } else {
                    Self::Not(Box::new(Self::And(x, y)))
                }
            }
            Self::Or(x, y) => {
                let size = 1 + x.size() + y.size();
                let pushed = Self::and(Self::not((*x).clone()), Self::not((*y).clone()));
                if pushed.size() <= size {
                    pushed
                } else {
                    Self::Not(Box::new(Self::Or(x, y)))
                }
            }
        }
    }

    /// Nodes in the tree.
    pub fn size(&self) -> usize {
        match self {
            Self::Const(_) | Self::Cmp { .. } => 1,
            Self::And(a, b) | Self::Or(a, b) => 1 + a.size() + b.size(),
            Self::Not(a) => 1 + a.size(),
        }
    }
}

impl std::fmt::Display for LaneVal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stream(s) => write!(f, "s{s}"),
            Self::Scalar(k) => write!(f, "k{k}"),
        }
    }
}

impl std::fmt::Display for LaneExpr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Const(b) => write!(f, "{b}"),
            Self::Cmp { op, lhs, rhs } => write!(f, "({lhs} {} {rhs})", op.as_str(false)),
            Self::And(a, b) => write!(f, "({a} & {b})"),
            Self::Or(a, b) => write!(f, "({a} | {b})"),
            Self::Not(a) => write!(f, "!{a}"),
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirCastKind {
    /// `CastIntToFloat` — signed int to IEEE float of matching width or widen.
    IntToFloat,
    /// `CastFloatToInt` — `f64` → `i64`, truncating toward zero.
    FloatToInt,
    /// An `f64` rounded to the nearest IEEE single and widened back: the
    /// value a `float32` holds (`docs/internals/float32.md`). After `+ - * /`
    /// and `sqrt` in `f64` it gives the bits the single op would.
    RoundF32,
    /// The same word retyped: a heap pointer or the `i64` zero (`None` /
    /// `Ok(())`) as a `NicheOpt` / `NicheRes` word, such a word known to
    /// hold a pointer as `HeapRef`, or a heap, niche, `bool` or `f64` word
    /// moved through an opaque `i64` pair word and back (its bits as they
    /// are).
    Word,
}

impl MirCastKind {
    /// Whether a cast of this kind from `from` to `to` is legal.
    pub fn allows(self, from: MirTy, to: MirTy) -> bool {
        match self {
            Self::IntToFloat => from.is_int() && to.is_float(),
            Self::FloatToInt => from == MirTy::F64 && to.is_int(),
            Self::RoundF32 => from == MirTy::F64 && to == MirTy::F64,
            // An `i64` and a maybe-object word are the same word.
            Self::Word if from.is_int() && to.is_int() => from != to,
            Self::Word => {
                // A maybe-object word casts as the `i64` it is.
                let (from, to) = (from.word_class(), to.word_class());
                let niche = |t: MirTy| matches!(t, MirTy::NicheOpt | MirTy::NicheRes);
                (niche(to) && matches!(from, MirTy::I64 | MirTy::HeapRef))
                    || (niche(from) && matches!(to, MirTy::HeapRef | MirTy::I64))
                    || matches!((from, to), (MirTy::I64, MirTy::HeapRef) | (MirTy::HeapRef, MirTy::I64))
                    // A `bool` word is 0 or 1: as an `i64` it is the same bits.
                    || matches!((from, to), (MirTy::Bool, MirTy::I64) | (MirTy::I64, MirTy::Bool))
                    // A `float` payload rides an `i64` pair word beside an
                    // `int` one: the same 64 bits, moved and not converted.
                    || matches!((from, to), (MirTy::F64, MirTy::I64) | (MirTy::I64, MirTy::F64))
            }
        }
    }
}

/// Value-producing instruction. Phis occupy the prefix of a block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MirInst {
    Const {
        dest: ValueId,
        c: MirConst,
    },
    Bin {
        dest: ValueId,
        op: MirBinOp,
        ty: MirTy,
        lhs: ValueId,
        rhs: ValueId,
    },
    Cmp {
        dest: ValueId,
        op: MirCmpOp,
        ty: MirTy,
        lhs: ValueId,
        rhs: ValueId,
    },
    Unary {
        dest: ValueId,
        op: MirUnaryOp,
        src: ValueId,
    },
    Cast {
        dest: ValueId,
        kind: MirCastKind,
        to: MirTy,
        src: ValueId,
    },
    Phi {
        dest: ValueId,
        ty: MirTy,
        args: Vec<(BlockId, ValueId)>,
    },
    /// `then` when `cond` (a `bool`) holds, else `els`: one number word
    /// (`ty` is `i64`, `f64` or `bool`, never a word that may hold an
    /// object). Pure, never traps; `form_selects` makes it of a small
    /// value-picking diamond, and native code emits a conditional move.
    Select {
        dest: ValueId,
        ty: MirTy,
        cond: ValueId,
        then: ValueId,
        els: ValueId,
    },
    /// HostInvoke edge. W4 math/packed/axpy may emit dense (box at the
    /// edge). I6 types other natives as barriers; impure never hoists.
    HostInvoke {
        dest: ValueId,
        /// A two-word result (`common::HOST_ENUM_LAYOUT_PAIR`): its tag,
        /// `dest` its payload word.
        dest_hi: Option<ValueId>,
        native_id: u16,
        /// `common::HOST_ENUM_LAYOUT_*` packed on reconstruct.
        layout: u8,
        args: Vec<ValueId>,
    },
    /// An FFI opcode (`extern` calls and `dload` / `declare` / `invoke`):
    /// `args` are its stack operands in push order, `operand` the opcode's
    /// own; `dest` is the boxed `Result` the runtime pushes. A call that may run
    /// a callback: an effect barrier, as an impure HostInvoke; dense refuses.
    Ffi {
        dest: ValueId,
        op: MirFfiOp,
        operand: u32,
        args: Vec<ValueId>,
    },
    /// A call of a function an `extern` block declares: `args` are its
    /// library handle, function id and C address (the module's statics),
    /// then the arguments' words; `dest` is the C function's result word (`0` for
    /// a `void` one). A call the runtime cannot make panics with its
    /// error. `sig` is the declared signature, for a direct C-ABI call.
    /// An effect barrier, as [`MirInst::Ffi`].
    ExternCall {
        dest: ValueId,
        sig: Box<MirExternSig>,
        args: Vec<ValueId>,
    },
    /// `CALL` (COI-291 / B3). Args stay on the operand stack
    /// (LOAD / BinSlotImm convoy). One-word `Entry` uses `dest` only;
    /// two-slot `[payload, tag]` sets `dest_hi`. `STORE` only when a dest
    /// is live in a slot. Same bits as the callee's slots `0..n`.
    Call {
        dest: ValueId,
        dest_hi: Option<ValueId>,
        /// Result words 3.. of a callee that returns more than two
        /// (`MirFunc::ret_more_tys`), in order. Empty unless `dest_hi` is
        /// set; at most [`MAX_RET_MORE`] entries.
        dest_more: Vec<ValueId>,
        target: crate::bodies::Label,
        args: Vec<ValueId>,
    },
    /// `CallIndirect n`: call the function value `callee` (an `ObjFn` /
    /// `PolyFn` heap word, or an `i64` code pointer read from an instance
    /// dictionary) with `args`, pushed in order under it. Dest is
    /// the one word it returns. Opaque: any effect, a GC safepoint in the
    /// callee; never CSE'd or hoisted.
    CallIndirect {
        dest: ValueId,
        callee: ValueId,
        args: Vec<ValueId>,
        /// How many of `args` (the last ones) are instance dictionaries a
        /// `PolyFn` callee takes after its arguments.
        dicts: u32,
        /// A two-word result (`Option<int>`, `(int, int)`): its second
        /// word, and `unpair`, a body taking the result's one word (its
        /// box) and returning its two words. An engine enters the
        /// callee's two-word twin ([`super::MirFunc::pair_twin`]) when it
        /// has one; otherwise it calls the callee and `unpair` on the word.
        pair: Option<(ValueId, crate::bodies::Label)>,
    },
    /// Taken-edge / last-arm payload of [`Terminator::JumpIfMatch`] or
    /// `Unpack` (I2 / D3). `index` is the declaration-order payload word.
    MatchPayload {
        dest: ValueId,
        scrutinee: ValueId,
        index: u32,
    },
    /// Heap `LoadField` of slot `index` on an escaping object (D1 maps).
    /// `object` is [`MirTy::HeapRef`]. Dest is the field word (not SROA).
    ProductLoad {
        dest: ValueId,
        object: ValueId,
        slot: u32,
    },
    /// Heap `SetField` of slot `index`. Dest is the stored value (runtime
    /// leaves it TOS).
    HeapFieldStore {
        dest: ValueId,
        object: ValueId,
        value: ValueId,
        index: u32,
        /// The field's static type is a number (`WORD_SCALAR`): the store
        /// moves no reference count, the old word being a number too.
        scalar: bool,
        /// The object takes the frame's owner of `value` (its last use):
        /// the store counts nothing for it, and the frame releases nothing
        /// after it. Never with `scalar`. The word is the name the frame
        /// counted (`value` itself, or the word a copy-on-write share of it
        /// made `value` from): when that share copied a pinned object the
        /// two differ at run time, and the store counts `value` and
        /// releases the other.
        owned: Option<ValueId>,
    },
    /// Heap index load (S3). `array` is `HeapRef`; `index` is `i64`.
    /// Reconstructs `Index` / `IndexUnchecked` (pin forms lower to the
    /// same unpinned residuals — pin slots do not survive dense Seek).
    Index {
        dest: ValueId,
        array: ValueId,
        index: ValueId,
        unchecked: bool,
    },
    /// Heap index store (S3). Dest is the stored value (runtime leaves it TOS).
    StoreIndex {
        dest: ValueId,
        array: ValueId,
        index: ValueId,
        value: ValueId,
        unchecked: bool,
        /// The element's static type is a number (`WORD_SCALAR`): its old
        /// and new words are numbers, stored with no count change.
        scalar: bool,
        /// The array takes the frame's owner of `value`, as
        /// [`Self::HeapFieldStore`]'s `owned`. Never with `scalar`.
        owned: Option<ValueId>,
    },
    /// Structural `ArrayLen` (S3). Dest is `i64`.
    ArrayLen {
        dest: ValueId,
        array: ValueId,
    },
    /// `ResumeCoro` (C2b). Handle is [`MirTy::HeapRef`]. Dest is the yield
    /// word. `send` is present when the opcode has_send bit is set.
    ResumeCoro {
        dest: ValueId,
        handle: ValueId,
        send: Option<ValueId>,
    },
    /// `YieldCoro` (or `YieldFromCoro` when `from`): suspend the running
    /// coroutine with `value` (a sub-coroutine handle for `from`). The runtime
    /// saves the frame as it stands and resumes at the next instruction,
    /// so this is one instruction, and a GC safepoint as a call is: every
    /// live heap word stays in the frame. With `receive`, dest is the word
    /// the next `resume .. with` sends (stored right after the yield);
    /// otherwise a `bool` unit token.
    Yield {
        dest: ValueId,
        /// Scalar replies use a second result to distinguish silence from zero.
        missing: Option<ValueId>,
        value: ValueId,
        from: bool,
        receive: bool,
    },
    /// Word `idx` (`1..=MAX_YIELD_MORE`) of a yield of more than one word
    /// (a local generator's tuple, `generator_protocol`): put in the
    /// running thread's yield area right before the [`Self::Yield`] that
    /// gives word 0, with nothing between them. Dest is a `bool` unit
    /// token. A side effect.
    YieldWord {
        dest: ValueId,
        idx: u8,
        value: ValueId,
    },
    /// Word `idx` of what the [`Self::ResumeCoro`] right before it took,
    /// read from the yield area, which it leaves `0` (so a resume that
    /// finds the generator done reads `0`). Dest is the word's type. A side
    /// effect: never CSE'd, hoisted or dropped.
    ResumeWord {
        dest: ValueId,
        idx: u8,
    },
    /// `DoneCoro` (C2b). Dest is [`MirTy::Bool`].
    DoneCoro {
        dest: ValueId,
        handle: ValueId,
    },
    /// `LoadStatic slot`: a global static's word. Dest is the static's
    /// word type (a heap word is [`MirTy::HeapRef`]). Reads memory a
    /// [`Self::StoreStatic`] or call may write: never CSE'd or hoisted.
    LoadStatic {
        dest: ValueId,
        slot: u32,
    },
    /// `StoreStatic slot`: write `value` to a global static. Dest is a
    /// `bool` unit token, as [`Self::Print`]. A side effect.
    StoreStatic {
        dest: ValueId,
        slot: u32,
        value: ValueId,
    },
    /// Read home `home` ([`super::MirFunc::homes`]): a frame word past the
    /// body's registers that holds a `defer`'s flag or capture where its
    /// unwind cleanup pad reads it. Never CSE'd or hoisted.
    HomeLoad {
        dest: ValueId,
        home: u16,
    },
    /// Write `value` to home `home`: each definition of a `defer` flag or
    /// capture, so the cleanup pad finds it at any panic. Dest is a `bool`
    /// unit token. A side effect.
    HomeStore {
        dest: ValueId,
        home: u16,
        value: ValueId,
    },
    /// Zero the frame word holding `value` (a spliced heap local past its
    /// last use, HIR `Clear`), so the frame no longer roots its object.
    /// Dest is a `bool` unit token. A side effect; emission writes the zero
    /// only when no value sharing that word is live after it.
    ClearWord {
        dest: ValueId,
        value: ValueId,
    },
    /// Keep `value` live to here: a finalizer object's word, held as long
    /// as HIR emission's frame slot holds it (until the local is rebound
    /// or the function returns), so its `drop` runs no earlier. Dest is a
    /// `bool` unit token. Emits nothing.
    KeepAlive {
        dest: ValueId,
        value: ValueId,
    },
    /// Count one more run of coverage probe `id`
    /// ([`super::coverage::instrument`]). Only a capture holds one, so the
    /// code tiers never see it. Dest is a `bool` unit token.
    Probe {
        dest: ValueId,
        id: u32,
    },
    /// Element `index` of a lane array (`k` words per element): its first
    /// word in `dest`, its second (an enum's tag) in `dest_hi`, words 3..k
    /// of a wide element (the leaves of a tuple nested at any depth) in
    /// `dest_more`, read from its tuple as `shape` says on an array of one
    /// word per element. Out of bounds panics, as [`Self::Index`] does.
    LaneIndex {
        dest: ValueId,
        dest_hi: ValueId,
        dest_more: Vec<ValueId>,
        array: ValueId,
        index: ValueId,
        shape: MirLaneShape,
    },
    /// Store `lo`, `hi` and `more` as element `index` of a lane array
    /// (or, on an array of one word per element, the element boxed as
    /// `shape` says; a wide element as a tuple of its words). Dest is a
    /// `bool` unit token.
    LaneStore {
        dest: ValueId,
        array: ValueId,
        index: ValueId,
        lo: ValueId,
        hi: ValueId,
        more: Vec<ValueId>,
        shape: MirLaneShape,
    },
    /// Append the element `[lo, hi, more..]` to a lane array in place
    /// (boxed as `shape` says on an array of one word per element, a wide
    /// element as a tuple). Dest is the same `HeapRef` identity; a GC
    /// safepoint like [`Self::ArrayPush`].
    LanePush {
        dest: ValueId,
        array: ValueId,
        lo: ValueId,
        hi: ValueId,
        more: Vec<ValueId>,
        shape: MirLaneShape,
    },
    /// Turn a lane array into one word per element in place, each element
    /// boxed as `shape` says, before code that reads it one word per
    /// element; an array that already is one does not change. Dest is the
    /// same `HeapRef` identity; a GC safepoint like [`Self::ArrayPush`].
    LanesToWords {
        dest: ValueId,
        array: ValueId,
        shape: MirLaneShape,
    },
    /// In-place `Vec` / array grow (B6). Dest is the same `HeapRef` identity.
    /// Always a GC safepoint; pair with [`Self::GcBarrier`]. With `owned`,
    /// the array takes the frame's owner of `value` (its last use): the
    /// push counts nothing, and the frame releases nothing after it (the
    /// word is the name the frame counted, as [`Self::HeapFieldStore`]'s).
    ArrayPush {
        dest: ValueId,
        array: ValueId,
        value: ValueId,
        owned: Option<ValueId>,
    },
    /// Heap allocation (I5). Dest is [`MirTy::HeapRef`]. Always a GC
    /// safepoint; pair with [`Self::GcBarrier`].
    Alloc {
        dest: ValueId,
        kind: MirAllocKind,
        /// The object's words in declaration order: an array's elements,
        /// a tuple's items, a variant's payload, a function value's
        /// captures then filled parameters.
        elems: Vec<ValueId>,
        /// Construction word kinds from the source types, as HIR emission
        /// stamps them: an array's element kind (`MakeArrayK`), or a tuple's
        /// / enum's packed payload kinds (`MakeTupleK` / `MakeEnumK`).
        /// `0` = none recorded; emission then reads tuple / enum kinds off
        /// the element words' MIR types.
        kinds: common::PackedKinds,
    },
    /// GC safepoint / write-barrier (I5). Dest is a `HeapRef` token
    /// naming `object`, the word the allocating op right before it made
    /// ([`crate::mir::barrier_pairs`]). `object` is an operand, so the
    /// allocation stays as long as its barrier does.
    GcBarrier {
        dest: ValueId,
        kind: MirGcKind,
        object: ValueId,
    },
    /// Const string-table push (I4 / Q9 R1). Dest is [`MirTy::HeapRef`].
    String {
        dest: ValueId,
        idx: u32,
    },
    /// `CodePtr` of the function at `target`: its entry as an `int` word,
    /// as an instance dictionary holds its methods. Dest is
    /// [`MirTy::I64`].
    CodePtr {
        dest: ValueId,
        target: crate::bodies::Label,
    },
    /// `PRINT` (I4 / Q9 R1). Dest is a `bool` unit token. IO barrier.
    Print {
        dest: ValueId,
        src: ValueId,
    },
    /// `FreeEarly` (escape step 2): give `value`'s object back to the heap
    /// (with what it reaches when `deep`); the compiler proved nothing
    /// reads it again. Dest is a `bool` unit token. A side effect; never
    /// collects.
    FreeEarly {
        dest: ValueId,
        value: ValueId,
        deep: bool,
    },
    /// `Panic` of the string `msg`: the frame never continues, so the
    /// block ends in [`Terminator::Unreachable`]. Dest is a `bool` unit
    /// token, as [`Self::Print`]. A side effect. `explicit`: a `panic` the
    /// program wrote, whose report prints its call stack only under
    /// `COIL_BACKTRACE`; otherwise a check the compiler made, reported with
    /// its stack as any runtime error (#2859).
    Panic {
        dest: ValueId,
        msg: ValueId,
        explicit: bool,
    },
    /// `STRINGIFY` (I4 / Q9 R1). Dest is [`MirTy::HeapRef`].
    /// Allocating safepoint (R3); pair with [`Self::GcBarrier`].
    Stringify {
        dest: ValueId,
        src: ValueId,
        /// The immediate's static scalar type (`ValueTag`), or `None` to
        /// inspect the word (`common::stringify_operand`).
        tag: Option<u32>,
    },
    /// The `Cow` instruction: copy-on-write share (`unique: false`) or
    /// unique of `src`'s object. Dest is `src`'s word, or a copy's for
    /// unique. A side effect and an allocating safepoint; pair with
    /// [`Self::GcBarrier`].
    ///
    /// With `field: Some(i)` (unique only), `src` is an object and the op
    /// makes its field `i` unique in place, writing the field back only
    /// when it copied: `src.f = unique(src.f)` in one instruction. Dest is
    /// then `src`'s word.
    Cow {
        dest: ValueId,
        src: ValueId,
        unique: bool,
        field: Option<u32>,
    },
    /// Copy-on-write unique of element `index` of the array `array`, in
    /// place (archive 8.17): `array[index] = unique(array[index])` in one
    /// instruction, writing the element back only when it copied. Traps
    /// out of bounds as [`Self::Index`] does. Dest is the element once
    /// unique (the copy when it copied), what an `Index` of `array` at
    /// `index` reads right after it (archive 8.18; 8.17's dest was `array`'s
    /// word). Neither takes nor drops an owner of `array` (a copy replaces a
    /// shared element, whose other owner keeps it); the dest is read out of
    /// `array` as an `Index` reads, which owns it. A side effect and an
    /// allocating safepoint; pair with [`Self::GcBarrier`].
    CowIndex {
        dest: ValueId,
        array: ValueId,
        index: ValueId,
    },
    /// Copy-on-write pin (archive 8.2): `dest` (a `bool`) is whether
    /// `src`'s object was pinned, and the op pins it, so a share of it
    /// hands out a copy instead of marking it shared until [`Self::CowUnpin`]
    /// (`machine::Object::is_pinned`). `false` and no effect for a word that
    /// is no class instance or array. Allocates nothing; a header byte.
    CowPin {
        dest: ValueId,
        src: ValueId,
    },
    /// Copy-on-write unpin: clears `src`'s pin when `saved` (the `bool` its
    /// [`Self::CowPin`] gave) is `false`, so an outer pin stays. Dest is a
    /// `bool` unit token.
    CowUnpin {
        dest: ValueId,
        src: ValueId,
        saved: ValueId,
    },
    /// Reference count increment (reference counts plan step 3, archive
    /// 8.5): `src`'s object gains an owner. A word that names no object
    /// (`0`, a scalar, an interned or immortal object) is left alone; a
    /// `Result` niche word's `Err` bit is cleared first. With `guard` (a
    /// `bool`: a shared generic body's bit of its `kinds` word, a pair's
    /// tag test) the op applies only when it is `true`, for a word that may
    /// be a scalar or an object. Dest is a `bool` unit token.
    RcInc {
        dest: ValueId,
        src: ValueId,
        guard: Option<ValueId>,
    },
    /// Reference count decrement: `src`'s object loses an owner, and when
    /// that was its last, the runtime releases it (`machine::Heap::rc_drop`:
    /// what it names loses an owner in turn, then it is freed). The same
    /// words and `guard` as [`Self::RcInc`]. Dest is a `bool` unit token.
    RcDec {
        dest: ValueId,
        src: ValueId,
        guard: Option<ValueId>,
    },
    /// Reuse in place: `src`'s object loses an owner, as [`Self::RcDec`].
    /// When that was its last and it is a plain enum or instance (no
    /// `drop`, no weak handle), its words are released but its slot is
    /// kept: dest (`i64`) is the slot's address for the [`Self::AllocAt`]
    /// that follows in the block, else `0` (`machine::Heap::rc_take_slot`).
    ///
    /// `moved`: payload words (bit `i`: word `i`) the body took from the
    /// object without counting them: a kept slot hands its owner to them,
    /// and otherwise each gains an owner before the decrement.
    RcReuse {
        dest: ValueId,
        src: ValueId,
        moved: u32,
    },
    /// [`Self::Alloc`] of an enum into `slot` when there is one and it is
    /// not `0`: a slot [`Self::RcReuse`] kept, of the same layout.
    ///
    /// `owned`: payload words (bit `i`: word `i`) whose owner the frame
    /// hands to the new object, so the allocation counts them no owner
    /// more and the frame decrements them no more.
    AllocAt {
        dest: ValueId,
        slot: Option<ValueId>,
        owned: u32,
        kind: MirAllocKind,
        elems: Vec<ValueId>,
        kinds: common::PackedKinds,
    },
    /// String `==` (`!=` when `ne`): structural equality, which compare strings
    /// by content. Dest is `bool`; `lhs` / `rhs` are string
    /// [`MirTy::HeapRef`] words. Also a user type's `==` with no `Eq`
    /// instance, which the runtime compares structurally: that reads mutable
    /// objects, so it is never CSE'd or hoisted (it is not, as above).
    /// `strings`: both operands are of static type `string` (archive minor
    /// 34), so native code compares them as strings with no structural walk.
    StrEq {
        dest: ValueId,
        lhs: ValueId,
        rhs: ValueId,
        ne: bool,
        strings: bool,
    },
    /// Byte-lane scan (`byte_scan`, archive minor 46). From `p = from` in
    /// steps of 64, while all 64 lanes `p + k` pass the loop's test
    /// (`p + k < bound`, or `<=` when `inclusive`) and every stream holds
    /// them: the first `p + k` (`k` in `0..64`) where `expr` holds at
    /// lane `k`; else the `p` it stopped at. Stream `s` reads byte
    /// `p + streams[s].1 + k` of the string or byte array `streams[s].0`,
    /// and `LaneVal::Scalar(j)` is `scalars[j]`. Pure; reads immutable
    /// bytes only. When `backward` (archive minor 48) the lanes are
    /// `p - 63 + k` and must pass `> bound` (`>=` when `inclusive`), the
    /// match is the highest lane, and `p` steps down by 64.
    ByteScan {
        dest: ValueId,
        from: ValueId,
        bound: ValueId,
        inclusive: bool,
        backward: bool,
        streams: Vec<(ValueId, ValueId)>,
        scalars: Vec<ValueId>,
        expr: LaneExpr,
    },
    /// A counted map or reduce loop over 8 lanes at a time (archive 6.2,
    /// the vector loop): `kind` for `p = from, from + 8, ..` below `to`
    /// (`to - from` a multiple of 8, every read and write in range). A
    /// reduce's `dest` is the accumulator; a store loop's is unused.
    /// `pos` (a second dest) holds the block position while the body
    /// runs, when the body reads the index. May trap (int lanes); a store
    /// loop writes array elements. With `stop` (a third dest, archive
    /// 8.35), a lane that would trap ends the loop instead: the lanes
    /// before it ran whole, it ran none of its stores or its fold, and
    /// `stop` is that lane (`to` when every lane ran), where the scalar
    /// loop picks up and traps at the op that does (#2860).
    VecLoop {
        dest: ValueId,
        pos: Option<ValueId>,
        stop: Option<ValueId>,
        from: ValueId,
        to: ValueId,
        kind: VecLoopKind,
    },
}

/// One 8-lane value of a [`MirInst::VecLoop`] body, at block position
/// `p`. Kinds are `common::simd` / `dense` codes.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VecExpr {
    /// An invariant `i64` / `f64` in every lane (`ty` is the lane type code).
    Splat { v: ValueId, ty: u8 },
    /// The loop index `p + k` in lane `k` (an int lane).
    Index,
    /// `array[p + off + k]`.
    Load { array: ValueId, off: ValueId, ty: u8 },
    Bin { kind: u8, lhs: Box<VecExpr>, rhs: Box<VecExpr> },
    /// A one-register `VBin` ([`common::simd::is_unary_kind`]): a negation
    /// or a lane cast.
    Unary { kind: u8, src: Box<VecExpr> },
    /// `mask ? then : els` per lane (`mask` is `0` / `1` int lanes).
    Select { mask: Box<VecExpr>, then: Box<VecExpr>, els: Box<VecExpr> },
    /// `a * b + c`, two roundings.
    Fma { ty: u8, a: Box<VecExpr>, b: Box<VecExpr>, c: Box<VecExpr> },
}

impl VecExpr {
    /// Its values, in a fixed order.
    pub fn values(&self, out: &mut Vec<ValueId>) {
        match self {
            Self::Splat { v, .. } => out.push(*v),
            Self::Index => {}
            Self::Load { array, off, .. } => out.extend([*array, *off]),
            Self::Bin { lhs, rhs, .. } => {
                lhs.values(out);
                rhs.values(out);
            }
            Self::Unary { src, .. } => src.values(out),
            Self::Select { mask, then, els } => {
                mask.values(out);
                then.values(out);
                els.values(out);
            }
            Self::Fma { a, b, c, .. } => {
                a.values(out);
                b.values(out);
                c.values(out);
            }
        }
    }

    pub fn rewrite(&mut self, map: &mut impl FnMut(ValueId) -> ValueId) {
        match self {
            Self::Splat { v, .. } => *v = map(*v),
            Self::Index => {}
            Self::Load { array, off, .. } => {
                *array = map(*array);
                *off = map(*off);
            }
            Self::Bin { lhs, rhs, .. } => {
                lhs.rewrite(map);
                rhs.rewrite(map);
            }
            Self::Unary { src, .. } => src.rewrite(map),
            Self::Select { mask, then, els } => {
                mask.rewrite(map);
                then.rewrite(map);
                els.rewrite(map);
            }
            Self::Fma { a, b, c, .. } => {
                a.rewrite(map);
                b.rewrite(map);
                c.rewrite(map);
            }
        }
    }

    pub fn uses_index(&self) -> bool {
        match self {
            Self::Index => true,
            Self::Splat { .. } | Self::Load { .. } => false,
            Self::Bin { lhs, rhs, .. } => lhs.uses_index() || rhs.uses_index(),
            Self::Unary { src, .. } => src.uses_index(),
            Self::Select { mask, then, els } => mask.uses_index() || then.uses_index() || els.uses_index(),
            Self::Fma { a, b, c, .. } => a.uses_index() || b.uses_index() || c.uses_index(),
        }
    }
}

/// What a [`MirInst::VecLoop`] does with each block.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum VecLoopKind {
    /// `dest = init`, then `dest = dest ⊕ term` lane by lane, left to
    /// right (`fold` is `simd::REDUCE_*`, `ty` the lane type code). `stores`
    /// (as in [`Self::Store`]) run first in each block: a loop that both
    /// maps and folds.
    Reduce { init: ValueId, ty: u8, fold: u8, term: VecExpr, stores: Vec<(ValueId, ValueId, u8, VecExpr)> },
    /// `array[p + off + k] = value` for each store, in order.
    Store { stores: Vec<(ValueId, ValueId, u8, VecExpr)> },
    /// `out.push(value)` for lanes `k` in order; `dest` is `out` (a push
    /// keeps the array's identity).
    Push { out: ValueId, ty: u8, value: VecExpr },
}

impl VecLoopKind {
    pub fn values(&self) -> Vec<ValueId> {
        let mut out = Vec::new();
        match self {
            Self::Reduce { init, term, stores, .. } => {
                out.push(*init);
                term.values(&mut out);
                for (array, off, _, value) in stores {
                    out.extend([*array, *off]);
                    value.values(&mut out);
                }
            }
            Self::Store { stores } => {
                for (array, off, _, value) in stores {
                    out.extend([*array, *off]);
                    value.values(&mut out);
                }
            }
            Self::Push { out: array, value, .. } => {
                out.push(*array);
                value.values(&mut out);
            }
        }
        out
    }

    pub fn rewrite(&mut self, map: &mut impl FnMut(ValueId) -> ValueId) {
        match self {
            Self::Reduce { init, term, stores, .. } => {
                *init = map(*init);
                term.rewrite(map);
                for (array, off, _, value) in stores {
                    *array = map(*array);
                    *off = map(*off);
                    value.rewrite(map);
                }
            }
            Self::Store { stores } => {
                for (array, off, _, value) in stores {
                    *array = map(*array);
                    *off = map(*off);
                    value.rewrite(map);
                }
            }
            Self::Push { out, value, .. } => {
                *out = map(*out);
                value.rewrite(map);
            }
        }
    }

    pub fn uses_index(&self) -> bool {
        match self {
            Self::Reduce { term, stores, .. } => term.uses_index() || stores.iter().any(|(_, _, _, v)| v.uses_index()),
            Self::Store { stores } => stores.iter().any(|(_, _, _, v)| v.uses_index()),
            Self::Push { value, .. } => value.uses_index(),
        }
    }
}

/// The most words an [`MirInst::ExternCall`] passes the runtime: its
/// library, function id and arguments, and a variadic call's tags. A call
/// with more keeps the argument tuple.
pub const EXTERN_CALL_MAX_WORDS: usize = common::FFI_CALL_MAX_WORDS;

/// The most words past the second a lane element (`LaneIndex::dest_more`,
/// `MirLaneShape`) carries: the wide-value word budget, as many as a
/// direct call carries ([`MAX_CALL_RET_MORE`]).
pub const MAX_RET_MORE: usize = common::PACKED_KIND_WORDS - 2;

/// The most result words past the second a direct `Call` / `Return`
/// carries (`dest_more` / `more` / `MirFunc::ret_more_tys`): a direct call
/// returns at most `2 + MAX_CALL_RET_MORE` words, those past the
/// registers in a return area the caller gives (native code's `tail`
/// convention). As many as a tuple has items
/// ([`common::PACKED_KIND_WORDS`]).
pub const MAX_CALL_RET_MORE: usize = common::PACKED_KIND_WORDS - 2;

/// The highest [`MirInst::YieldWord`] / [`MirInst::ResumeWord`] index: a
/// yield carries word 0 and these.
pub const MAX_YIELD_MORE: usize = common::YIELD_MORE_WORDS;

/// The signature of an [`MirInst::ExternCall`]: the C symbol, the
/// declared parameters' and the result's FFI type tags (each
/// `encode_tag_operand(tag, aux)`) and, for a variadic function, the tags
/// of every argument of this call, and the C layout of each `extern struct`
/// they pass by value.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MirExternSig {
    pub symbol: String,
    pub params: Vec<u32>,
    pub ret: u32,
    pub variadic: Option<Vec<u32>>,
    /// One per struct id the tags name (MIR format 20); empty before.
    pub structs: Vec<MirCStruct>,
}

impl MirExternSig {
    /// The layout of struct `id`, when the signature carries it.
    pub fn struct_layout(&self, id: u32) -> Option<&MirCStruct> {
        self.structs.iter().find(|s| s.id == id)
    }
}

/// An `extern struct`'s C layout as a call passes it by value: its id (the
/// tag's aux), its size and alignment in bytes, and its scalar fields,
/// nested structs flattened, as `(byte offset, FFI tag)` in offset order.
/// What a native direct call needs to place it in registers or memory.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct MirCStruct {
    pub id: u32,
    pub size: u32,
    pub align: u32,
    pub fields: Vec<(u32, u32)>,
}

/// The FFI opcode a [`MirInst::Ffi`] reconstructs.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirFfiOp {
    /// `FfiLoad`: the library name.
    Load,
    /// `DeclareFFI`: library, name, signature tag tuple, return tag.
    Declare,
    /// `FfiInvoke`: library, function id, argument tuple, and a variadic
    /// call's tag tuple.
    Invoke,
    /// The C address of a declared function: library, function id.
    Addr,
}

impl MirFfiOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Load => "load",
            Self::Declare => "declare",
            Self::Invoke => "invoke",
            Self::Addr => "addr",
        }
    }

    /// What the runtime's `coil_native_ffi` calls the op.
    pub fn code(self) -> u8 {
        match self {
            Self::Load => common::FFI_OP_LOAD,
            Self::Declare => common::FFI_OP_DECLARE,
            Self::Invoke => common::FFI_OP_INVOKE,
            Self::Addr => common::FFI_OP_ADDR,
        }
    }
}

/// How a two-word element of a lane array is boxed as one word: an enum
/// variant object (tag `t` carries its payload word when bit `t` of
/// `payload_mask` is set, the empty tuple when bit `t` of `unit_mask` is),
/// or a two-item tuple when `payload_mask` is `0`. `tag_mask` is the lane
/// array's: the tags under which the first word is a heap reference.
///
/// A wide element's (three or more words, the leaves of a tuple at any
/// depth): `tag_mask` has bit `j` set when word `j` is a heap word (the
/// lane array's), and `payload_mask` / `unit_mask` are its tuple's nesting
/// ([`common::lane_nest_pack`]; both `0` for a flat tuple).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct MirLaneShape {
    pub tag_mask: u64,
    pub payload_mask: u64,
    pub unit_mask: u64,
}

/// Heap object constructed by [`MirInst::Alloc`].
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirAllocKind {
    Array,
    /// A lane array of `2 + more` words per element, `elems` their words
    /// in order (`ObjArray::from_lanes`); lane 0 is a heap reference under
    /// the tags set in `tag_mask`, or for a wide element (`more` > 0) lane
    /// `j` is one when bit `j` of `tag_mask` is set ([`MirLaneShape`]).
    Lanes {
        tag_mask: u64,
        more: u8,
    },
    /// `InitTyped` (`type_id`, `nfields`). Heap fields are SSA for maps (D1);
    /// dense Object `DenseMakeObject` is D2.
    Object {
        type_id: u32,
        nfields: u32,
    },
    Enum {
        tag: u32,
    },
    /// A payload variant of an enum with `fn drop()`: `MakeEnum` (`tag`)
    /// then `TagEnumType` (`type_id`), so the collector runs its finalizer.
    DropEnum {
        tag: u32,
        type_id: u32,
    },
    /// `MakeCoro`: args → coroutine handle (C2b). Target is the async body.
    Coro {
        target: crate::bodies::Label,
    },
    /// `MakeFn`: a function value of the code at `target`, elems its
    /// captures then its filled parameters (the `Const mask` fill mask and
    /// `CodePtr` pushed after them). `operand` is the packed `MakeFn`
    /// operand; `mask` has a bit per filled parameter (0: none, a closure
    /// or a named function's value; a prefix: a partial application).
    Fn {
        target: crate::bodies::Label,
        operand: u32,
        mask: u32,
    },
    /// `MakePolyFn`: a generic function's value with no dictionaries.
    PolyFn {
        target: crate::bodies::Label,
    },
    /// `MakePolyFnCapture`: a generic function's value carrying its
    /// instance dictionaries, the elems (a `0` word for evidence the call
    /// fills in); `CodePtr` of `target` is pushed after them. `params` is
    /// its declared parameter count (0: unrecorded), so a call given more
    /// hands the rest to its result (#1589).
    PolyFnCapture {
        target: crate::bodies::Label,
        params: u32,
    },
}

impl MirAllocKind {
    /// A tuple: a product, an enum object of [`common::PRODUCT_TAG`].
    pub const TUPLE: Self = Self::Enum { tag: common::PRODUCT_TAG };

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Array => "array",
            Self::Lanes { .. } => "lanes",
            Self::Object { .. } => "object",
            Self::TUPLE => "tuple",
            Self::Enum { .. } => "enum",
            Self::DropEnum { .. } => "dropenum",
            Self::Coro { .. } => "coro",
            Self::Fn { .. } => "fn",
            Self::PolyFn { .. } => "polyfn",
            Self::PolyFnCapture { .. } => "polyfncap",
        }
    }
}

/// Placeholder GC coordination on an alloc / future call edge (I5).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum MirGcKind {
    Safepoint,
}

impl MirGcKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Safepoint => "safepoint",
        }
    }

    #[cfg(test)]
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "safepoint" => Self::Safepoint,
            _ => return None,
        })
    }
}

impl MirInst {
    pub fn dest(&self) -> ValueId {
        match *self {
            Self::Const { dest, .. }
            | Self::Bin { dest, .. }
            | Self::Cmp { dest, .. }
            | Self::Unary { dest, .. }
            | Self::Cast { dest, .. }
            | Self::Phi { dest, .. }
            | Self::Select { dest, .. }
            | Self::HostInvoke { dest, .. }
            | Self::Ffi { dest, .. }
            | Self::ExternCall { dest, .. }
            | Self::Call { dest, .. }
            | Self::CallIndirect { dest, .. }
            | Self::MatchPayload { dest, .. }
            | Self::ProductLoad { dest, .. }
            | Self::HeapFieldStore { dest, .. }
            | Self::Index { dest, .. }
            | Self::StoreIndex { dest, .. }
            | Self::ArrayLen { dest, .. }
            | Self::ResumeCoro { dest, .. }
            | Self::Yield { dest, .. }
            | Self::DoneCoro { dest, .. }
            | Self::YieldWord { dest, .. }
            | Self::ResumeWord { dest, .. }
            | Self::LoadStatic { dest, .. }
            | Self::StoreStatic { dest, .. }
            | Self::HomeLoad { dest, .. }
            | Self::HomeStore { dest, .. }
            | Self::ClearWord { dest, .. }
            | Self::KeepAlive { dest, .. }
            | Self::Probe { dest, .. }
            | Self::ArrayPush { dest, .. }
            | Self::LaneIndex { dest, .. }
            | Self::LaneStore { dest, .. }
            | Self::LanePush { dest, .. }
            | Self::LanesToWords { dest, .. }
            | Self::Alloc { dest, .. }
            | Self::GcBarrier { dest, .. }
            | Self::String { dest, .. }
            | Self::CodePtr { dest, .. }
            | Self::Print { dest, .. }
            | Self::FreeEarly { dest, .. }
            | Self::Panic { dest, .. }
            | Self::Stringify { dest, .. }
            | Self::Cow { dest, .. }
            | Self::CowIndex { dest, .. }
            | Self::CowPin { dest, .. }
            | Self::CowUnpin { dest, .. }
            | Self::RcInc { dest, .. }
            | Self::RcDec { dest, .. }
            | Self::RcReuse { dest, .. }
            | Self::AllocAt { dest, .. }
            | Self::StrEq { dest, .. }
            | Self::ByteScan { dest, .. }
            | Self::VecLoop { dest, .. } => dest,
        }
    }

    /// [`Self::dest`], to rename it (a cloned instruction's).
    pub fn dest_mut(&mut self) -> &mut ValueId {
        match self {
            Self::Const { dest, .. }
            | Self::Bin { dest, .. }
            | Self::Cmp { dest, .. }
            | Self::Unary { dest, .. }
            | Self::Cast { dest, .. }
            | Self::Phi { dest, .. }
            | Self::Select { dest, .. }
            | Self::HostInvoke { dest, .. }
            | Self::Ffi { dest, .. }
            | Self::ExternCall { dest, .. }
            | Self::Call { dest, .. }
            | Self::CallIndirect { dest, .. }
            | Self::MatchPayload { dest, .. }
            | Self::ProductLoad { dest, .. }
            | Self::HeapFieldStore { dest, .. }
            | Self::Index { dest, .. }
            | Self::StoreIndex { dest, .. }
            | Self::ArrayLen { dest, .. }
            | Self::ResumeCoro { dest, .. }
            | Self::Yield { dest, .. }
            | Self::DoneCoro { dest, .. }
            | Self::YieldWord { dest, .. }
            | Self::ResumeWord { dest, .. }
            | Self::LoadStatic { dest, .. }
            | Self::StoreStatic { dest, .. }
            | Self::HomeLoad { dest, .. }
            | Self::HomeStore { dest, .. }
            | Self::ClearWord { dest, .. }
            | Self::KeepAlive { dest, .. }
            | Self::Probe { dest, .. }
            | Self::ArrayPush { dest, .. }
            | Self::LaneIndex { dest, .. }
            | Self::LaneStore { dest, .. }
            | Self::LanePush { dest, .. }
            | Self::LanesToWords { dest, .. }
            | Self::Alloc { dest, .. }
            | Self::GcBarrier { dest, .. }
            | Self::String { dest, .. }
            | Self::CodePtr { dest, .. }
            | Self::Print { dest, .. }
            | Self::FreeEarly { dest, .. }
            | Self::Panic { dest, .. }
            | Self::Stringify { dest, .. }
            | Self::Cow { dest, .. }
            | Self::CowIndex { dest, .. }
            | Self::CowPin { dest, .. }
            | Self::CowUnpin { dest, .. }
            | Self::RcInc { dest, .. }
            | Self::RcDec { dest, .. }
            | Self::RcReuse { dest, .. }
            | Self::AllocAt { dest, .. }
            | Self::StrEq { dest, .. }
            | Self::ByteScan { dest, .. }
            | Self::VecLoop { dest, .. } => dest,
        }
    }

    /// `dest` plus a two-slot CALL tag / second word when present, then a
    /// CALL's further words (`dest_more`).
    pub fn dests(&self) -> impl Iterator<Item = ValueId> + '_ {
        let hi = match *self {
            Self::Call {
                dest_hi: Some(h), ..
            } => Some(h),
            Self::Yield { missing, .. } => missing,
            Self::VecLoop { pos: Some(p), .. } => Some(p),
            Self::CallIndirect { pair: Some((h, _)), .. } => Some(h),
            Self::HostInvoke { dest_hi: Some(h), .. } => Some(h),
            Self::LaneIndex { dest_hi, .. } => Some(dest_hi),
            _ => None,
        };
        let more: &[ValueId] = match self {
            Self::Call { dest_more, .. } | Self::LaneIndex { dest_more, .. } => dest_more,
            Self::VecLoop { stop: Some(s), .. } => std::slice::from_ref(s),
            _ => &[],
        };
        std::iter::once(self.dest()).chain(hi).chain(more.iter().copied())
    }

    /// Rename every value [`Self::dests`] lists.
    pub fn rewrite_dests(&mut self, mut map: impl FnMut(ValueId) -> ValueId) {
        let d = self.dest_mut();
        *d = map(*d);
        match self {
            Self::Call { dest_hi, dest_more, .. } => {
                if let Some(h) = dest_hi {
                    *h = map(*h);
                }
                for v in dest_more.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::VecLoop { pos, stop, .. } => {
                if let Some(p) = pos {
                    *p = map(*p);
                }
                if let Some(s) = stop {
                    *s = map(*s);
                }
            }
            Self::Yield { missing: Some(h), .. } | Self::CallIndirect { pair: Some((h, _)), .. } => *h = map(*h),
            Self::HostInvoke { dest_hi: Some(h), .. } => *h = map(*h),
            Self::LaneIndex { dest_hi, dest_more, .. } => {
                *dest_hi = map(*dest_hi);
                for v in dest_more.iter_mut() {
                    *v = map(*v);
                }
            }
            _ => {}
        }
    }

    pub fn is_phi(&self) -> bool {
        matches!(self, Self::Phi { .. })
    }

    /// Keep common scalar instructions inline. Calls, φs and vector
    /// operations may have arbitrarily many operands.
    pub fn operands(&self) -> smallvec::SmallVec<[ValueId; 4]> {
        use smallvec::{SmallVec, smallvec};
        match self {
            Self::Const { .. } | Self::Probe { .. } => SmallVec::new(),
            Self::Bin { lhs, rhs, .. } | Self::Cmp { lhs, rhs, .. } | Self::StrEq { lhs, rhs, .. } => smallvec![*lhs, *rhs],
            Self::Unary { src, .. } | Self::Cast { src, .. } => smallvec![*src],
            Self::Select { cond, then, els, .. } => smallvec![*cond, *then, *els],
            Self::Phi { args, .. } => args.iter().map(|(_, v)| *v).collect(),
            Self::HostInvoke { args, .. } | Self::Ffi { args, .. } | Self::ExternCall { args, .. } | Self::Call { args, .. } => SmallVec::from_slice(args),
            Self::CallIndirect { callee, args, .. } => args.iter().copied().chain([*callee]).collect(),
            Self::MatchPayload { scrutinee, .. } => smallvec![*scrutinee],
            Self::ProductLoad { object, .. } => smallvec![*object],
            Self::HeapFieldStore { object, value, owned, .. } => [*object, *value].into_iter().chain(owned.filter(|o| o != value)).collect(),
            Self::Index { array, index, .. } => smallvec![*array, *index],
            Self::StoreIndex {
                array,
                index,
                value,
                owned,
                ..
            } => [*array, *index, *value].into_iter().chain(owned.filter(|o| o != value)).collect(),
            Self::ArrayLen { array, .. } => smallvec![*array],
            Self::ResumeCoro { handle, send, .. } => {
                let mut v = smallvec![*handle];
                if let Some(s) = send {
                    v.push(*s);
                }
                v
            }
            Self::Yield { value, .. } => smallvec![*value],
            Self::DoneCoro { handle, .. } => smallvec![*handle],
            Self::YieldWord { value, .. } => smallvec![*value],
            Self::ResumeWord { .. } => smallvec![],
            Self::LoadStatic { .. } | Self::HomeLoad { .. } => SmallVec::new(),
            Self::StoreStatic { value, .. } | Self::HomeStore { value, .. } | Self::ClearWord { value, .. } | Self::KeepAlive { value, .. } => smallvec![*value],
            Self::ArrayPush { array, value, owned, .. } => [*array, *value].into_iter().chain(owned.filter(|o| o != value)).collect(),
            Self::LaneIndex { array, index, .. } => smallvec![*array, *index],
            Self::LaneStore { array, index, lo, hi, more, .. } => [*array, *index, *lo, *hi].into_iter().chain(more.iter().copied()).collect(),
            Self::LanePush { array, lo, hi, more, .. } => [*array, *lo, *hi].into_iter().chain(more.iter().copied()).collect(),
            Self::LanesToWords { array, .. } => smallvec![*array],
            Self::Alloc { elems, .. } => SmallVec::from_slice(elems),
            Self::GcBarrier { object, .. } => smallvec![*object],
            Self::String { .. } | Self::CodePtr { .. } => SmallVec::new(),
            Self::Print { src, .. } | Self::FreeEarly { value: src, .. } | Self::Stringify { src, .. } | Self::Cow { src, .. } | Self::CowPin { src, .. } | Self::Panic { msg: src, .. } => smallvec![*src],
            Self::CowUnpin { src, saved, .. } => smallvec![*src, *saved],
            Self::CowIndex { array, index, .. } => smallvec![*array, *index],
            Self::RcInc { src, guard, .. } | Self::RcDec { src, guard, .. } => std::iter::once(*src).chain(*guard).collect(),
            Self::RcReuse { src, .. } => smallvec![*src],
            Self::AllocAt { slot, elems, .. } => slot.iter().copied().chain(elems.iter().copied()).collect(),
            Self::ByteScan { from, bound, streams, scalars, .. } => [*from, *bound]
                .into_iter()
                .chain(streams.iter().flat_map(|&(a, i)| [a, i]))
                .chain(scalars.iter().copied())
                .collect(),
            Self::VecLoop { from, to, kind, .. } => [*from, *to].into_iter().chain(kind.values()).collect(),
        }
    }

    pub fn rewrite_values(&mut self, mut map: impl FnMut(ValueId) -> ValueId) {
        match self {
            Self::Const { .. } | Self::Probe { .. } => {}
            Self::Bin { lhs, rhs, .. } | Self::Cmp { lhs, rhs, .. } | Self::StrEq { lhs, rhs, .. } => {
                *lhs = map(*lhs);
                *rhs = map(*rhs);
            }
            Self::Unary { src, .. } | Self::Cast { src, .. } => *src = map(*src),
            Self::Select { cond, then, els, .. } => {
                *cond = map(*cond);
                *then = map(*then);
                *els = map(*els);
            }
            Self::Phi { args, .. } => {
                for (_, v) in args.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::HostInvoke { args, .. } | Self::Ffi { args, .. } | Self::ExternCall { args, .. } | Self::Call { args, .. } => {
                for v in args.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::CallIndirect { callee, args, .. } => {
                for v in args.iter_mut() {
                    *v = map(*v);
                }
                *callee = map(*callee);
            }
            Self::MatchPayload { scrutinee, .. } => *scrutinee = map(*scrutinee),
            Self::ProductLoad { object, .. } => *object = map(*object),
            Self::HeapFieldStore { object, value, owned, .. } => {
                *object = map(*object);
                *value = map(*value);
                if let Some(o) = owned {
                    *o = map(*o);
                }
            }
            Self::Index { array, index, .. } => {
                *array = map(*array);
                *index = map(*index);
            }
            Self::StoreIndex {
                array,
                index,
                value,
                owned,
                ..
            } => {
                *array = map(*array);
                *index = map(*index);
                *value = map(*value);
                if let Some(o) = owned {
                    *o = map(*o);
                }
            }
            Self::ArrayLen { array, .. } => *array = map(*array),
            Self::ResumeCoro { handle, send, .. } => {
                *handle = map(*handle);
                if let Some(s) = send {
                    *s = map(*s);
                }
            }
            Self::Yield { value, .. } => *value = map(*value),
            Self::DoneCoro { handle, .. } => *handle = map(*handle),
            Self::YieldWord { value, .. } => *value = map(*value),
            Self::ResumeWord { .. } => {}
            Self::LoadStatic { .. } | Self::HomeLoad { .. } => {}
            Self::StoreStatic { value, .. } | Self::HomeStore { value, .. } | Self::ClearWord { value, .. } | Self::KeepAlive { value, .. } => *value = map(*value),
            Self::ArrayPush { array, value, owned, .. } => {
                *array = map(*array);
                *value = map(*value);
                if let Some(o) = owned {
                    *o = map(*o);
                }
            }
            Self::LaneIndex { array, index, .. } => {
                *array = map(*array);
                *index = map(*index);
            }
            Self::LaneStore { array, index, lo, hi, more, .. } => {
                *array = map(*array);
                *index = map(*index);
                *lo = map(*lo);
                *hi = map(*hi);
                for v in more.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::LanePush { array, lo, hi, more, .. } => {
                *array = map(*array);
                *lo = map(*lo);
                *hi = map(*hi);
                for v in more.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::LanesToWords { array, .. } => *array = map(*array),
            Self::Alloc { elems, .. } => {
                for v in elems.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::GcBarrier { object, .. } => *object = map(*object),
            Self::String { .. } | Self::CodePtr { .. } => {}
            Self::Print { src, .. } | Self::FreeEarly { value: src, .. } | Self::Stringify { src, .. } | Self::Cow { src, .. } | Self::CowPin { src, .. } | Self::Panic { msg: src, .. } => *src = map(*src),
            Self::CowUnpin { src, saved, .. } => {
                *src = map(*src);
                *saved = map(*saved);
            }
            Self::CowIndex { array, index, .. } => {
                *array = map(*array);
                *index = map(*index);
            }
            Self::RcReuse { src, .. } => *src = map(*src),
            Self::AllocAt { slot, elems, .. } => {
                if let Some(slot) = slot {
                    *slot = map(*slot);
                }
                for e in elems {
                    *e = map(*e);
                }
            }
            Self::RcInc { src, guard, .. } | Self::RcDec { src, guard, .. } => {
                *src = map(*src);
                if let Some(g) = guard {
                    *g = map(*g);
                }
            }
            Self::ByteScan { from, bound, streams, scalars, .. } => {
                *from = map(*from);
                *bound = map(*bound);
                for (a, i) in streams.iter_mut() {
                    *a = map(*a);
                    *i = map(*i);
                }
                for v in scalars.iter_mut() {
                    *v = map(*v);
                }
            }
            Self::VecLoop { from, to, kind, .. } => {
                *from = map(*from);
                *to = map(*to);
                kind.rewrite(&mut map);
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Terminator {
    Jump {
        dest: BlockId,
    },
    /// `cond` is `bool`. `taken` when true.
    Br {
        cond: ValueId,
        taken: BlockId,
        not_taken: BlockId,
    },
    /// Peek-match on a boxed / niche / two-slot enum word (I2 / D3).
    ///
    /// Taken pops the scrutinee and binds `payloads` (declaration order;
    /// last word TOS), including boxed-overlap `JumpIfMatch` arity 0 with
    /// a unary payload. Miss leaves the scrutinee on the stack (same as
    /// code `JumpIfMatch`).
    JumpIfMatch {
        scrutinee: ValueId,
        tag: u32,
        payloads: Vec<ValueId>,
        taken: BlockId,
        not_taken: BlockId,
    },
    /// One-word `Value`/`HeapNiche` (`lo` only) or two-slot (`lo` = payload
    /// or first product word, `hi` = tag / second word on top).
    Return {
        lo: Option<ValueId>,
        hi: Option<ValueId>,
        /// Words 3.. of a body that returns more than two
        /// (`MirFunc::ret_more_tys`), in order. Empty unless `hi` is set; at
        /// most [`MAX_RET_MORE`] entries.
        more: Vec<ValueId>,
    },
    Unreachable,
}

impl Terminator {
    /// Whether `block` is a successor (as [`Self::succs`], without
    /// allocating).
    pub fn targets(&self, block: BlockId) -> bool {
        match *self {
            Self::Jump { dest } => dest == block,
            Self::Br { taken, not_taken, .. } | Self::JumpIfMatch { taken, not_taken, .. } => {
                taken == block || not_taken == block
            }
            Self::Return { .. } | Self::Unreachable => false,
        }
    }

    pub fn succs(&self) -> Vec<BlockId> {
        self.successors().collect()
    }

    /// Successors in branch order, including both edges to a shared target.
    pub fn successors(&self) -> impl Iterator<Item = BlockId> {
        match *self {
            Self::Jump { dest } => [Some(dest), None],
            Self::Br { taken, not_taken, .. } | Self::JumpIfMatch { taken, not_taken, .. } => [Some(taken), Some(not_taken)],
            Self::Return { .. } | Self::Unreachable => [None, None],
        }.into_iter().flatten()
    }

    /// The values this terminator reads: a branch's condition, a match's
    /// scrutinee, the returned words. Not a match's [`Self::binds`].
    pub fn uses(&self) -> impl Iterator<Item = ValueId> + '_ {
        let (words, more): ([Option<ValueId>; 2], &[ValueId]) = match self {
            Self::Br { cond, .. } => ([Some(*cond), None], &[]),
            Self::JumpIfMatch { scrutinee, .. } => ([Some(*scrutinee), None], &[]),
            Self::Return { lo, hi, more } => ([*lo, *hi], more),
            Self::Jump { .. } | Self::Unreachable => ([None, None], &[]),
        };
        words.into_iter().flatten().chain(more.iter().copied())
    }

    /// The payload words a `JumpIfMatch` binds on its taken edge. Each is
    /// the dest of a `MatchPayload` in the same block, which the engines
    /// skip: the terminator writes the word, so it is not live before it.
    /// A pass that deletes dead code still keeps those `MatchPayload`s.
    pub fn binds(&self) -> &[ValueId] {
        match self {
            Self::JumpIfMatch { payloads, .. } => payloads,
            _ => &[],
        }
    }

    pub fn rewrite_values(&mut self, mut map: impl FnMut(ValueId) -> ValueId) {
        match self {
            Self::Br { cond, .. } => *cond = map(*cond),
            Self::JumpIfMatch {
                scrutinee,
                payloads,
                ..
            } => {
                *scrutinee = map(*scrutinee);
                for v in payloads {
                    *v = map(*v);
                }
            }
            Self::Return { lo, hi, more } => {
                if let Some(v) = lo {
                    *v = map(*v);
                }
                if let Some(v) = hi {
                    *v = map(*v);
                }
                for v in more {
                    *v = map(*v);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f64_const_roundtrips_through_f64_view() {
        assert_eq!(MirConst::f64(-2.25).as_f64(), Some(-2.25));
        assert_eq!(MirConst::f64(-2.25).ty(), MirTy::F64);
        assert_eq!(MirConst::I64(1).as_f64(), None);
        assert_eq!(MirConst::Bool(true).as_f64(), None);
    }

    fn ne(k: u8) -> LaneExpr {
        LaneExpr::Cmp { op: MirCmpOp::Ne, lhs: LaneVal::Stream(0), rhs: LaneVal::Scalar(k) }
    }

    /// A four-way `c != a && c != b && ...` chain, as the walk builds it
    /// from its branches and `bool` φs, folds back to the plain chain.
    #[test]
    fn lane_expr_factors_shared_conjuncts() {
        let x = LaneExpr::and(ne(0), ne(1));
        // `(x & !k2) | (x & k2)` is `x`.
        assert_eq!(LaneExpr::or(LaneExpr::and(x.clone(), LaneExpr::not(ne(2))), LaneExpr::and(x.clone(), ne(2))), x);
        // `x & (x & k2)` is `x & k2`; a term against its negation is false.
        let x2 = LaneExpr::and(x.clone(), ne(2));
        assert_eq!(LaneExpr::and(x.clone(), x2.clone()), x2);
        assert_eq!(LaneExpr::and(x2, LaneExpr::and(ne(3), LaneExpr::not(ne(1)))), LaneExpr::Const(false));
        // Nothing shared: left as it is.
        assert_eq!(LaneExpr::or(ne(0), ne(1)).size(), 3);
    }

    /// A match reads its scrutinee; its payloads are words it binds on
    /// the taken edge, not reads.
    #[test]
    fn terminator_uses_and_binds() {
        let (s, p, q) = (ValueId(1), ValueId(2), ValueId(3));
        let m = Terminator::JumpIfMatch { scrutinee: s, tag: 1, payloads: vec![p, q], taken: BlockId(1), not_taken: BlockId(2) };
        assert_eq!(m.uses().collect::<Vec<_>>(), [s]);
        assert_eq!(m.binds(), [p, q]);
        let r = Terminator::Return { lo: Some(p), hi: Some(q), more: Vec::new() };
        assert_eq!(r.uses().collect::<Vec<_>>(), [p, q]);
        assert!(r.binds().is_empty());
        let r4 = Terminator::Return { lo: Some(p), hi: Some(q), more: vec![s, ValueId(4)] };
        assert_eq!(r4.uses().collect::<Vec<_>>(), [p, q, s, ValueId(4)]);
        assert_eq!(Terminator::Jump { dest: BlockId(0) }.uses().count(), 0);
    }

    /// Both engines compute float `!=` unordered (`NaN != x` holds), as
    /// Rust's `!=` and Cranelift's `FloatCC::NotEqual` do: the label says
    /// so, and the text parser reads it back.
    #[test]
    fn float_ne_is_labelled_unordered() {
        let label = MirCmpOp::Ne.as_str(true);
        assert!(label.starts_with("fcmp.u"), "{label}");
        assert_eq!(MirCmpOp::parse(label), Some((MirCmpOp::Ne, true)));
    }
}

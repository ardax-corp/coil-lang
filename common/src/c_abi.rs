//! Where a C call's arguments and result travel, by platform calling
//! convention: x86-64 System V, Windows x64, AAPCS64 and Apple's variant
//! of it. One [`classify`] for every engine, so the code native code emits
//! and anything else that calls C place values the same way
//! (`docs/internals/c-abi-layer.md`).
//!
//! A struct is described by its flattened scalar fields (nested structs and
//! C arrays laid out as their elements), which is all the conventions look
//! at. Bit-fields, `long double`, `__int128` and vector types are not
//! described, and not classified.

use std::fmt;

/// A calling convention.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Abi {
    /// x86-64 System V (Linux, macOS, the BSDs).
    SysV64,
    /// Windows x64.
    Win64,
    /// AArch64 AAPCS64 (Linux, the BSDs).
    Arm64,
    /// AArch64 on Apple platforms: AAPCS64 with stack arguments at their
    /// natural size and alignment, and variadic arguments on the stack.
    AppleArm64,
}

impl Abi {
    /// The convention of the platform this was built for, if it has one.
    pub fn host() -> Option<Self> {
        if cfg!(all(target_arch = "x86_64", windows)) {
            Some(Self::Win64)
        } else if cfg!(target_arch = "x86_64") {
            Some(Self::SysV64)
        } else if cfg!(all(target_arch = "aarch64", target_vendor = "apple")) {
            Some(Self::AppleArm64)
        } else if cfg!(all(target_arch = "aarch64", not(windows))) {
            Some(Self::Arm64)
        } else {
            None
        }
    }

    /// Integer and floating-point argument registers.
    pub fn arg_regs(self) -> (u8, u8) {
        match self {
            Self::SysV64 => (6, 8),
            Self::Win64 => (4, 4),
            Self::Arm64 | Self::AppleArm64 => (8, 8),
        }
    }
}

/// A C scalar.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Scalar {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    Ptr,
    F32,
    F64,
}

impl Scalar {
    pub fn size(self) -> u32 {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::I64 | Self::U64 | Self::Ptr | Self::F64 => 8,
        }
    }

    pub fn is_float(self) -> bool {
        matches!(self, Self::F32 | Self::F64)
    }

    pub fn is_signed(self) -> bool {
        matches!(self, Self::I8 | Self::I16 | Self::I32 | Self::I64)
    }

    /// How a register or stack slot wider than the value is filled.
    fn fill(self) -> Fill {
        if self.is_float() {
            Fill::Bytes
        } else {
            Fill::Int { signed: self.is_signed() }
        }
    }
}

/// A C struct: its size, alignment and flattened scalar fields by byte
/// offset, in order.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CStruct {
    pub size: u32,
    pub align: u32,
    pub fields: Vec<(u32, Scalar)>,
}

impl CStruct {
    /// A struct of `fields` laid out as C lays them out (each at its
    /// natural alignment), with its size rounded to its alignment.
    pub fn of(fields: &[Scalar]) -> Self {
        let mut off: u32 = 0;
        let mut align: u32 = 1;
        let mut out = Vec::with_capacity(fields.len());
        for &f in fields {
            let a = f.size();
            off = off.next_multiple_of(a);
            out.push((off, f));
            off += a;
            align = align.max(a);
        }
        Self { size: off.next_multiple_of(align), align, fields: out }
    }

    /// The register type of a homogeneous floating-point aggregate (one to
    /// four fields of one floating-point type), as AAPCS64 defines it.
    pub fn hfa(&self) -> Option<Scalar> {
        let &(_, first) = self.fields.first()?;
        (first.is_float() && self.fields.len() <= 4 && self.fields.iter().all(|&(_, t)| t == first) && self.size == first.size() * self.fields.len() as u32)
            .then_some(first)
    }

    fn aligned(&self) -> bool {
        self.fields.iter().all(|&(off, t)| off % t.size() == 0)
    }
}

/// An argument's or result's C type.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum CType {
    Scalar(Scalar),
    Struct(CStruct),
}

impl CType {
    pub fn size(&self) -> u32 {
        match self {
            Self::Scalar(s) => s.size(),
            Self::Struct(st) => st.size,
        }
    }

    pub fn align(&self) -> u32 {
        match self {
            Self::Scalar(s) => s.size(),
            Self::Struct(st) => st.align,
        }
    }
}

/// A register: the `n`th integer or floating-point argument register
/// (`rdi`, `rsi`, … / `rcx`, `rdx`, … / `x0`, …; `xmm0`, … / `d0`, …). In a
/// result plan, the `n`th result register of its kind (`rax`, `rdx` /
/// `x0`, `x1`; `xmm0`, `xmm1` / `d0`..`d3`). `Gpr(8)` on AArch64 is `x8`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Reg {
    Gpr(u8),
    Fpr(u8),
}

/// Where a piece of a value goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Loc {
    Reg(Reg),
    /// Bytes from the stack pointer at the call (Windows x64's 32 bytes of
    /// shadow space come first).
    Stack(u32),
}

/// How the bytes of a location the value does not fill are filled.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Fill {
    /// Sign or zero extended, as C callers extend a narrow integer.
    Int { signed: bool },
    /// Left as they are (padding, the upper half of a vector register).
    Bytes,
}

/// `size` bytes of a value from byte `src` of it, into `loc`, which takes
/// `width` bytes (eight for a register).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Piece {
    pub src: u32,
    pub size: u32,
    pub loc: Loc,
    pub width: u32,
    pub fill: Fill,
}

/// How one argument is passed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ArgPlan {
    /// Its bytes, in pieces.
    Direct(Vec<Piece>),
    /// The address of a copy the caller makes, at `loc`.
    Indirect { loc: Loc },
}

/// How the result comes back.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RetPlan {
    Void,
    /// In result registers (pieces' `loc` is a [`Loc::Reg`]).
    Direct(Vec<Piece>),
    /// Into memory the caller provides, whose address goes in `reg` (`rdi`
    /// / `rcx`, which the arguments then do not take, or `x8`).
    Indirect { reg: Reg },
}

/// Where a whole call's values go.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CallPlan {
    pub args: Vec<ArgPlan>,
    pub ret: RetPlan,
    /// Bytes of stack arguments (with Windows x64's shadow space), a
    /// multiple of 16.
    pub stack_size: u32,
    /// Floating-point registers the arguments take: what x86-64 System V
    /// passes in `al` to a variadic function.
    pub fprs_used: u8,
    /// Integer registers the arguments (and an indirect result's address
    /// in `rdi` / `rcx`) take; on Windows x64, the positions.
    pub gprs_used: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbiError {
    /// A struct with no fields or no size.
    EmptyStruct,
    /// A field off its natural alignment (a packed struct).
    Unaligned,
}

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyStruct => f.write_str("an empty struct has no C calling convention"),
            Self::Unaligned => f.write_str("a packed struct (a field off its alignment) has no C calling convention here"),
        }
    }
}

impl std::error::Error for AbiError {}

/// Where a call of a function with parameters `params` (then, for a
/// variadic one, the arguments `variadic` after `...`, as C's default
/// promotions make them) returning `ret` (`None`: `void`) passes each value.
pub fn classify(abi: Abi, params: &[CType], variadic: Option<&[CType]>, ret: Option<&CType>) -> Result<CallPlan, AbiError> {
    for t in params.iter().chain(variadic.unwrap_or_default()).chain(ret) {
        if let CType::Struct(st) = t {
            if st.size == 0 || st.fields.is_empty() {
                return Err(AbiError::EmptyStruct);
            }
            if !st.aligned() {
                return Err(AbiError::Unaligned);
            }
        }
    }
    let mut c = Classifier::new(abi);
    let ret = c.ret(ret);
    let mut args = Vec::with_capacity(params.len() + variadic.map_or(0, <[_]>::len));
    for t in params {
        args.push(c.arg(t, false));
    }
    for t in variadic.unwrap_or_default() {
        args.push(c.arg(t, true));
    }
    let stack_size = c.stack.next_multiple_of(16);
    Ok(CallPlan { args, ret, stack_size, fprs_used: c.fprs, gprs_used: c.gprs })
}

struct Classifier {
    abi: Abi,
    /// Integer and floating-point registers taken (Windows x64: the
    /// position, which both count together).
    gprs: u8,
    fprs: u8,
    /// Bytes of stack arguments laid out.
    stack: u32,
}

/// Eight bytes from `src` (fewer at the end of a value of `size`).
fn word(src: u32, size: u32) -> u32 {
    (size - src).min(8)
}

impl Classifier {
    fn new(abi: Abi) -> Self {
        let stack = if abi == Abi::Win64 { 32 } else { 0 };
        Self { abi, gprs: 0, fprs: 0, stack }
    }

    fn reg_piece(src: u32, size: u32, reg: Reg, fill: Fill) -> Piece {
        Piece { src, size, loc: Loc::Reg(reg), width: 8, fill }
    }

    /// A stack slot for `size` bytes aligned to `align`.
    fn stack_slot(&mut self, size: u32, align: u32) -> u32 {
        let off = self.stack.next_multiple_of(align);
        self.stack = off + size;
        off
    }

    /// A value of `size` bytes (alignment `align`) on the stack, whole.
    fn on_stack(&mut self, t: &CType, variadic: bool) -> Vec<Piece> {
        let (size, align) = (t.size(), t.align());
        // Apple: a named argument at its natural size and alignment; all
        // others take whole 8-byte slots (16-byte aligned when the value is).
        let (width, at) = if self.abi == Abi::AppleArm64 && !variadic {
            (size, align)
        } else {
            (size.next_multiple_of(8), align.max(8))
        };
        let off = self.stack_slot(width, at);
        let fill = match t {
            CType::Scalar(s) => s.fill(),
            CType::Struct(_) => Fill::Bytes,
        };
        vec![Piece { src: 0, size, loc: Loc::Stack(off), width, fill }]
    }

    fn ret(&mut self, ret: Option<&CType>) -> RetPlan {
        let Some(t) = ret else { return RetPlan::Void };
        let st = match t {
            CType::Scalar(s) if s.is_float() => return RetPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Fpr(0), Fill::Bytes)]),
            CType::Scalar(s) => return RetPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Gpr(0), s.fill())]),
            CType::Struct(st) => st,
        };
        match self.abi {
            Abi::SysV64 => match sysv_eightbytes(st) {
                Some(classes) => {
                    let (mut g, mut f) = (0, 0);
                    let pieces = classes
                        .iter()
                        .enumerate()
                        .map(|(w, &sse)| {
                            let src = w as u32 * 8;
                            let reg = if sse {
                                f += 1;
                                Reg::Fpr(f - 1)
                            } else {
                                g += 1;
                                Reg::Gpr(g - 1)
                            };
                            Self::reg_piece(src, word(src, st.size), reg, Fill::Bytes)
                        })
                        .collect();
                    RetPlan::Direct(pieces)
                }
                None => {
                    self.gprs = 1;
                    RetPlan::Indirect { reg: Reg::Gpr(0) }
                }
            },
            Abi::Win64 => {
                if matches!(st.size, 1 | 2 | 4 | 8) {
                    RetPlan::Direct(vec![Self::reg_piece(0, st.size, Reg::Gpr(0), Fill::Bytes)])
                } else {
                    self.gprs = 1;
                    RetPlan::Indirect { reg: Reg::Gpr(0) }
                }
            }
            Abi::Arm64 | Abi::AppleArm64 => {
                if let Some(e) = st.hfa() {
                    let n = st.fields.len() as u32;
                    RetPlan::Direct((0..n).map(|k| Self::reg_piece(k * e.size(), e.size(), Reg::Fpr(k as u8), Fill::Bytes)).collect())
                } else if st.size <= 16 {
                    RetPlan::Direct((0..st.size.div_ceil(8)).map(|w| Self::reg_piece(w * 8, word(w * 8, st.size), Reg::Gpr(w as u8), Fill::Bytes)).collect())
                } else {
                    RetPlan::Indirect { reg: Reg::Gpr(8) }
                }
            }
        }
    }

    fn arg(&mut self, t: &CType, variadic: bool) -> ArgPlan {
        match self.abi {
            Abi::SysV64 => self.sysv_arg(t),
            Abi::Win64 => self.win64_arg(t, variadic),
            Abi::Arm64 => self.arm64_arg(t, false),
            Abi::AppleArm64 => self.arm64_arg(t, variadic),
        }
    }

    fn sysv_arg(&mut self, t: &CType) -> ArgPlan {
        let (ng, nf) = self.abi.arg_regs();
        match t {
            CType::Scalar(s) if s.is_float() && self.fprs < nf => {
                self.fprs += 1;
                ArgPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Fpr(self.fprs - 1), Fill::Bytes)])
            }
            CType::Scalar(s) if !s.is_float() && self.gprs < ng => {
                self.gprs += 1;
                ArgPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Gpr(self.gprs - 1), s.fill())])
            }
            CType::Scalar(_) => ArgPlan::Direct(self.on_stack(t, false)),
            CType::Struct(st) => {
                if let Some(classes) = sysv_eightbytes(st) {
                    let sse = classes.iter().filter(|&&s| s).count() as u8;
                    let ints = classes.len() as u8 - sse;
                    // All of its eightbytes in registers, or none.
                    if self.gprs + ints <= ng && self.fprs + sse <= nf {
                        let pieces = classes
                            .iter()
                            .enumerate()
                            .map(|(w, &is_sse)| {
                                let src = w as u32 * 8;
                                let reg = if is_sse {
                                    self.fprs += 1;
                                    Reg::Fpr(self.fprs - 1)
                                } else {
                                    self.gprs += 1;
                                    Reg::Gpr(self.gprs - 1)
                                };
                                Self::reg_piece(src, word(src, st.size), reg, Fill::Bytes)
                            })
                            .collect();
                        return ArgPlan::Direct(pieces);
                    }
                }
                ArgPlan::Direct(self.on_stack(t, false))
            }
        }
    }

    fn win64_arg(&mut self, t: &CType, variadic: bool) -> ArgPlan {
        // One position per argument: register `n` of the kind the value
        // takes while there are four, then 8-byte stack slots.
        let pos = self.gprs;
        self.gprs += 1;
        let loc_int = |c: &mut Self| if pos < 4 { Loc::Reg(Reg::Gpr(pos)) } else { Loc::Stack(c.stack_slot(8, 8)) };
        match t {
            CType::Scalar(s) if s.is_float() => {
                if pos >= 4 {
                    return ArgPlan::Direct(self.on_stack(t, variadic));
                }
                self.fprs = self.fprs.max(pos + 1);
                let mut pieces = vec![Self::reg_piece(0, s.size(), Reg::Fpr(pos), Fill::Bytes)];
                // A variadic callee reads a `double` from the integer
                // register of its position.
                if variadic {
                    pieces.push(Self::reg_piece(0, s.size(), Reg::Gpr(pos), Fill::Bytes));
                }
                ArgPlan::Direct(pieces)
            }
            CType::Scalar(s) => {
                let loc = loc_int(self);
                ArgPlan::Direct(vec![Piece { src: 0, size: s.size(), loc, width: 8, fill: s.fill() }])
            }
            CType::Struct(st) if matches!(st.size, 1 | 2 | 4 | 8) => {
                let loc = loc_int(self);
                ArgPlan::Direct(vec![Piece { src: 0, size: st.size, loc, width: 8, fill: Fill::Bytes }])
            }
            CType::Struct(_) => ArgPlan::Indirect { loc: loc_int(self) },
        }
    }

    fn arm64_arg(&mut self, t: &CType, on_stack: bool) -> ArgPlan {
        let (ng, nf) = self.abi.arg_regs();
        if on_stack {
            // Apple: every variadic argument in its own stack slot.
            return match t {
                CType::Struct(st) if st.size > 16 && st.hfa().is_none() => ArgPlan::Indirect { loc: Loc::Stack(self.stack_slot(8, 8)) },
                _ => ArgPlan::Direct(self.on_stack(t, true)),
            };
        }
        match t {
            CType::Scalar(s) if s.is_float() => {
                if self.fprs < nf {
                    self.fprs += 1;
                    ArgPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Fpr(self.fprs - 1), Fill::Bytes)])
                } else {
                    ArgPlan::Direct(self.on_stack(t, false))
                }
            }
            CType::Scalar(s) => {
                if self.gprs < ng {
                    self.gprs += 1;
                    ArgPlan::Direct(vec![Self::reg_piece(0, s.size(), Reg::Gpr(self.gprs - 1), s.fill())])
                } else {
                    ArgPlan::Direct(self.on_stack(t, false))
                }
            }
            CType::Struct(st) => {
                if let Some(e) = st.hfa() {
                    let n = st.fields.len() as u8;
                    if self.fprs + n <= nf {
                        let first = self.fprs;
                        self.fprs += n;
                        return ArgPlan::Direct((0..n).map(|k| Self::reg_piece(u32::from(k) * e.size(), e.size(), Reg::Fpr(first + k), Fill::Bytes)).collect());
                    }
                    // No vector register is used after one does not fit.
                    self.fprs = nf;
                    return ArgPlan::Direct(self.on_stack(t, false));
                }
                if st.size > 16 {
                    // A pointer to a copy, as an integer argument.
                    let loc = if self.gprs < ng {
                        self.gprs += 1;
                        Loc::Reg(Reg::Gpr(self.gprs - 1))
                    } else {
                        Loc::Stack(self.stack_slot(8, 8))
                    };
                    return ArgPlan::Indirect { loc };
                }
                let words = st.size.div_ceil(8) as u8;
                if st.align == 16 {
                    self.gprs = self.gprs.next_multiple_of(2);
                }
                if self.gprs + words <= ng {
                    let first = self.gprs;
                    self.gprs += words;
                    return ArgPlan::Direct((0..words).map(|w| Self::reg_piece(u32::from(w) * 8, word(u32::from(w) * 8, st.size), Reg::Gpr(first + w), Fill::Bytes)).collect());
                }
                // No integer register is used after one does not fit.
                self.gprs = ng;
                // A composite on the stack takes whole 8-byte slots on Apple
                // too.
                let width = st.size.next_multiple_of(8);
                let off = self.stack_slot(width, st.align.max(8));
                ArgPlan::Direct(vec![Piece { src: 0, size: st.size, loc: Loc::Stack(off), width, fill: Fill::Bytes }])
            }
        }
    }
}

/// x86-64 System V: whether each eightbyte of a struct of at most 16
/// bytes is SSE (`true`: only floating-point fields) or INTEGER; `None`
/// when it goes in memory.
fn sysv_eightbytes(st: &CStruct) -> Option<Vec<bool>> {
    if st.size > 16 {
        return None;
    }
    let words = st.size.div_ceil(8);
    Some(
        (0..words)
            .map(|w| {
                let (lo, hi) = (w * 8, w * 8 + 8);
                let mut fields = st.fields.iter().filter(|&&(off, _)| off >= lo && off < hi).peekable();
                fields.peek().is_some() && fields.all(|&(_, t)| t.is_float())
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use Scalar::*;

    fn s(fields: &[Scalar]) -> CType {
        CType::Struct(CStruct::of(fields))
    }

    fn regs(plan: &ArgPlan) -> Vec<Loc> {
        match plan {
            ArgPlan::Direct(p) => p.iter().map(|p| p.loc).collect(),
            ArgPlan::Indirect { loc } => vec![*loc],
        }
    }

    const G: fn(u8) -> Loc = |n| Loc::Reg(Reg::Gpr(n));
    const F: fn(u8) -> Loc = |n| Loc::Reg(Reg::Fpr(n));

    #[test]
    fn sysv_mixed_struct_splits_into_int_and_sse_eightbytes() {
        let p = classify(Abi::SysV64, &[s(&[I32, F32, F64])], None, None).unwrap();
        assert_eq!(regs(&p.args[0]), vec![G(0), F(0)]);
        // Two floats in one eightbyte travel in one vector register.
        let p = classify(Abi::SysV64, &[s(&[F32, F32, F32])], None, None).unwrap();
        assert_eq!(regs(&p.args[0]), vec![F(0), F(1)]);
    }

    #[test]
    fn sysv_struct_goes_whole_to_the_stack_when_registers_run_out() {
        let ints: Vec<CType> = (0..5).map(|_| CType::Scalar(I64)).collect();
        let mut params = ints.clone();
        params.push(s(&[I64, I64]));
        params.push(CType::Scalar(I64));
        let p = classify(Abi::SysV64, &params, None, None).unwrap();
        assert_eq!(regs(&p.args[5]), vec![Loc::Stack(0)]);
        // The next integer still takes the register left.
        assert_eq!(regs(&p.args[6]), vec![G(5)]);
        assert_eq!(p.stack_size, 16);
    }

    #[test]
    fn sysv_large_result_goes_through_rdi() {
        let p = classify(Abi::SysV64, &[CType::Scalar(I64)], None, Some(&s(&[I64, I64, I64]))).unwrap();
        assert_eq!(p.ret, RetPlan::Indirect { reg: Reg::Gpr(0) });
        assert_eq!(regs(&p.args[0]), vec![G(1)]);
    }

    #[test]
    fn win64_positions_count_both_kinds() {
        let p = classify(Abi::Win64, &[CType::Scalar(I64), CType::Scalar(F64), s(&[I32, I32, I32]), CType::Scalar(F64), CType::Scalar(I64)], None, None).unwrap();
        assert_eq!(regs(&p.args[1]), vec![F(1)]);
        assert_eq!(p.args[2], ArgPlan::Indirect { loc: G(2) });
        assert_eq!(regs(&p.args[3]), vec![F(3)]);
        assert_eq!(regs(&p.args[4]), vec![Loc::Stack(32)]);
        let v = classify(Abi::Win64, &[CType::Scalar(Ptr)], Some(&[CType::Scalar(F64)]), None).unwrap();
        assert_eq!(regs(&v.args[1]), vec![F(1), G(1)]);
    }

    #[test]
    fn arm64_hfa_and_large_structs() {
        let p = classify(Abi::Arm64, &[s(&[F32, F32, F32]), s(&[I64, I64, I64])], None, Some(&s(&[F64, F64, F64, F64]))).unwrap();
        assert_eq!(regs(&p.args[0]), vec![F(0), F(1), F(2)]);
        assert_eq!(p.args[1], ArgPlan::Indirect { loc: G(0) });
        assert!(matches!(&p.ret, RetPlan::Direct(r) if r.len() == 4));
        let big = classify(Abi::Arm64, &[], None, Some(&s(&[I64, I64, I64]))).unwrap();
        assert_eq!(big.ret, RetPlan::Indirect { reg: Reg::Gpr(8) });
    }

    #[test]
    fn apple_packs_named_stack_arguments_and_slots_variadic_ones() {
        let mut params: Vec<CType> = (0..8).map(|_| CType::Scalar(I64)).collect();
        params.extend([CType::Scalar(I8), CType::Scalar(I16), CType::Scalar(I32)]);
        let p = classify(Abi::AppleArm64, &params, None, None).unwrap();
        assert_eq!(regs(&p.args[8]), vec![Loc::Stack(0)]);
        assert_eq!(regs(&p.args[9]), vec![Loc::Stack(2)]);
        assert_eq!(regs(&p.args[10]), vec![Loc::Stack(4)]);
        let v = classify(Abi::AppleArm64, &[CType::Scalar(Ptr)], Some(&[CType::Scalar(I64), CType::Scalar(F64)]), None).unwrap();
        assert_eq!(regs(&v.args[0]), vec![G(0)]);
        assert_eq!(regs(&v.args[1]), vec![Loc::Stack(0)]);
        assert_eq!(regs(&v.args[2]), vec![Loc::Stack(8)]);
    }

    #[test]
    fn packed_and_empty_structs_are_refused() {
        let packed = CType::Struct(CStruct { size: 5, align: 1, fields: vec![(0, U8), (1, I32)] });
        assert_eq!(classify(Abi::SysV64, &[packed], None, None), Err(AbiError::Unaligned));
        let empty = CType::Struct(CStruct { size: 0, align: 1, fields: vec![] });
        assert_eq!(classify(Abi::Arm64, &[], None, Some(&empty)), Err(AbiError::EmptyStruct));
    }
}
